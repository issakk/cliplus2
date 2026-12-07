//! 平台线程:全局热键、剪贴板监听和托盘图标住在这里。
//!
//! 它们原本挂在主线程的 message-only 窗口上;UI 换到 winit/eframe 之后主线程
//! 事件循环不归我们,这三样 Win32 消息源整体搬到这个专用线程。它有自己的
//! message-only 窗口和消息循环,事件经 sink 回调交给 UI 线程(弹窗);
//! 反方向的控制只走 PostMessage——Win32 消息队列本身就是线程安全的
//! 命令通道,不必另设队列。
//!
//! 这也是窗口线程亲和的要求:热键与剪贴板回调在平台线程上触发,而弹窗的
//! 显隐必须回到创建它的线程去做,所以事件从不对 UI 窗口直接动手。

use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::mpsc;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::clip::{ClipContext, ClipPayload};
use crate::clipboard::{self, Capture};
use crate::log;
use crate::settings;
use crate::tray;
use crate::win;

/// 沿用旧值:热键 id 出现在日志里,换新没有收益。
pub const HOTKEY_ID: i32 = 0xC1A0;

/// UI→平台命令,投给平台窗口。编号避开托盘的 WM_APP+1 和弹窗的 WM_APP+2/+3,
/// 虽然落在不同窗口上,全应用不重号更好排查。
const WM_APP_APPLY_HOTKEY: u32 = win::WM_APP + 5;
const WM_APP_SUSPEND_HOTKEY: u32 = win::WM_APP + 6;
const WM_APP_QUIT: u32 = win::WM_APP + 7;

/// 平台线程发给 UI 的事件。sink 在平台线程上被调用。
pub enum PlatformEvent {
    /// 全局热键按下:切换弹窗。
    Hotkey,
    /// 托盘左键:切换弹窗。
    TrayToggle,
    /// 托盘菜单的「设置…」:打开设置对话框。
    TraySettings,
    /// 托盘菜单的退出项:各 UI 收尾自己的部分,再回到这里结束进程。
    Quit,
    /// 前台窗口换了:新的进程 id 和窗口句柄。弹窗靠它实现「点别处就收起」,
    /// 设置窗口靠它判断自己是否还在前台——CPUI 把 `WindowEvent::Focused`
    /// 内部消化了,没有失去焦点的回调。
    Foreground { pid: u32, window: win::HWND },
}

/// 事件的去处。
///
/// 事件转成一条针对目标窗口的 PostMessage,保持窗口线程亲和。
/// 退出事件殊途同归:最终都由平台线程上的 `quit_now` 收尾。
/// `Sync` 是 static 存放的要求,顺带把"闭包内含 !Sync 状态"挡在编译期。
pub type Sink = Box<dyn Fn(PlatformEvent) + Send + Sync>;

static SINK: OnceLock<Sink> = OnceLock::new();
static PLATFORM_WINDOW: AtomicIsize = AtomicIsize::new(0);
static THREAD: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);

/// The OS notifies on every format change and one Ctrl+C can raise several;
/// the sequence number filters those for free.
static LAST_CLIPBOARD_SEQUENCE: AtomicU32 = AtomicU32::new(0);

/// `RegisterWindowMessageW("TaskbarCreated")`, or 0 when registration failed.
/// Explorer broadcasts it after a restart, and every tray icon it drew is gone by
/// then — with no icon there is no menu, and the menu is the only way to quit.
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

/// 启动平台线程。`sink` 之后就不再更换——UI 形态在进程生命周期内不变。
pub fn start(sink: Sink) {
    let _ = SINK.set(sink);

    let spawned = std::thread::Builder::new()
        .name("clipplus-platform".into())
        .spawn(platform_main);
    match spawned {
        Ok(handle) => {
            *THREAD.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
        }
        Err(err) => {
            // 没有平台线程就没有热键、剪贴板和托盘,这个进程没有意义。
            log::error(&format!("platform thread could not be spawned: {err}"));
            emit(PlatformEvent::Quit);
        }
    }
}

/// 主线程消息循环结束后调用:等平台线程做完收尾(摘托盘、注销剪贴板监听)。
pub fn shutdown() {
    let handle = THREAD.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(handle) = handle {
        // The CPUI loop can end without the tray having asked (a failed event
        // loop, or the last window closing on some path). Post the quit before
        // joining, or this would wait on a message loop nobody stopped.
        let mut hwnd = PLATFORM_WINDOW.load(Ordering::SeqCst);
        // The thread may still be creating its message window.
        let deadline = Instant::now() + Duration::from_secs(2);
        while hwnd == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            hwnd = PLATFORM_WINDOW.load(Ordering::SeqCst);
        }
        if hwnd != 0 {
            win::post_message(hwnd, WM_APP_QUIT, 0, 0);
        }
        let _ = handle.join();
    }
}

/// UI→平台:按当前设置重挂全局热键。设置窗口保存后调用。
pub fn request_apply_hotkey() {
    post_command(WM_APP_APPLY_HOTKEY);
}

/// UI→平台:暂时摘掉热键(热键录制期间),恢复时再 `request_apply_hotkey`。
pub fn request_suspend_hotkey() {
    post_command(WM_APP_SUSPEND_HOTKEY);
}

/// 任意线程可调的退出请求。
pub fn request_quit() {
    post_command(WM_APP_QUIT);
}

fn post_command(message: u32) -> bool {
    let hwnd = PLATFORM_WINDOW.load(Ordering::SeqCst);
    if hwnd == 0 {
        // 平台窗口还没起来(或已经拆掉):命令无处可投。
        log::warn("platform window not ready; command dropped");
        return false;
    }
    win::post_message(hwnd, message, 0, 0)
}

/// 发一个事件给当前 UI。托盘回调与平台线程同线程,直接调用是安全的。
pub(crate) fn emit(event: PlatformEvent) {
    if let Some(sink) = SINK.get() {
        sink(event);
    }
}

fn platform_main() {
    let window_proc: win::WNDPROC = wnd_proc;
    let hwnd = win::create_window(
        "ClipPlus.MessageWindow",
        "ClipPlus",
        window_proc,
        win::WS_POPUP,
        win::WS_EX_TOOLWINDOW,
        0,
        0,
        0,
        0,
        0, // never painted: a message-only window is never shown
    );

    if hwnd == 0 {
        let detail = format!("CreateWindowExW failed, err {}", win::last_error());
        log::error(&detail);
        emit(PlatformEvent::Quit);
        return;
    }
    log::info(&format!("platform window ready (hwnd {hwnd:#x})"));
    PLATFORM_WINDOW.store(hwnd, Ordering::SeqCst);

    // The foreground hook is what replaces WM_ACTIVATE for the popup: it reports
    // which process owns the new foreground window, and the UI decides whether
    // that means "the user clicked elsewhere". Delivered out of context to this
    // thread's queue, the same queue the hotkey uses.
    let hook = unsafe {
        win::SetWinEventHook(
            win::EVENT_SYSTEM_FOREGROUND,
            win::EVENT_SYSTEM_FOREGROUND,
            0,
            Some(foreground_changed),
            0,
            0,
            win::WINEVENT_OUTOFCONTEXT,
        )
    };
    if hook == 0 {
        log::warn(&format!(
            "SetWinEventHook failed, err {}; the popup will not hide when another window is clicked",
            win::last_error()
        ));
    }

    if win::add_clipboard_listener(hwnd) {
        log::info("clipboard listener registered");
    } else {
        log::error(&format!(
            "AddClipboardFormatListener failed, err {}",
            win::last_error()
        ));
    }

    // Registered before the icon goes up, so a restart of Explorer during startup
    // is already covered. The name is Explorer's, not ours: it is the one string
    // both processes agree on.
    let name = win::wide("TaskbarCreated");
    let taskbar_created = unsafe { win::RegisterWindowMessageW(name.as_ptr()) };
    if taskbar_created == 0 {
        log::warn(&format!(
            "RegisterWindowMessageW failed, err {}; the tray icon will not come back if Explorer restarts",
            win::last_error()
        ));
    }
    TASKBAR_CREATED.store(taskbar_created, Ordering::SeqCst);

    if let Some(settings) = crate::current_settings() {
        tray::add(hwnd, &settings);
    }

    register_hotkey_from_settings();

    log::info("platform thread entering message loop");
    win::run_message_loop();

    // 正常退出路径上 quit_now 已经摘过托盘;这里兜底覆盖其余收线方式。
    tray::remove();
    win::remove_clipboard_listener(hwnd);
    win::destroy_window(hwnd);
    if hook != 0 {
        unsafe {
            win::UnhookWinEvent(hook);
        }
    }
    log::info("platform thread stopped");
}

unsafe extern "system" fn foreground_changed(
    _hook: win::HHOOK,
    _event: u32,
    window: win::HWND,
    object: i32,
    _child: i32,
    thread: u32,
    _time: u32,
) {
    // OBJID_WINDOW: the window itself, not a caret or a menu inside it.
    if object != 0 || window == 0 || thread == 0 {
        return;
    }

    let pid = win::window_process_id(window);
    if pid != 0 {
        emit(PlatformEvent::Foreground { pid, window });
    }
}

extern "system" fn wnd_proc(
    hwnd: win::HWND,
    message: u32,
    wparam: win::WPARAM,
    lparam: win::LPARAM,
) -> win::LRESULT {
    // A registered message has no constant to match on, so it is checked before
    // the match below. `message != 0` keeps a failed registration (stored as 0)
    // from swallowing WM_NULL.
    let taskbar_created = TASKBAR_CREATED.load(Ordering::SeqCst);
    if message != 0 && message == taskbar_created {
        if let Some(settings) = crate::current_settings() {
            if tray::add(hwnd, &settings) {
                log::info("tray icon restored after Explorer restarted");
            }
        }
        return 0;
    }

    match message {
        win::WM_CLIPBOARDUPDATE => {
            handle_clipboard_update();
            0
        }

        tray::CALLBACK_MESSAGE => {
            tray::handle_callback(lparam);
            0
        }

        win::WM_HOTKEY => {
            if wparam as i32 == HOTKEY_ID {
                emit(PlatformEvent::Hotkey);
            }
            0
        }

        WM_APP_APPLY_HOTKEY => {
            register_hotkey_from_settings();
            0
        }

        WM_APP_SUSPEND_HOTKEY => {
            log::info("hotkey suspended: settings hotkey field has focus");
            win::unregister_hotkey(hwnd, HOTKEY_ID);
            0
        }

        WM_APP_QUIT => {
            quit_now();
            0
        }

        win::WM_DESTROY => {
            win::post_quit_message(0);
            0
        }

        _ => win::def_window_proc(hwnd, message, wparam, lparam),
    }
}

fn handle_clipboard_update() {
    let sequence = win::clipboard_sequence_number();
    if LAST_CLIPBOARD_SEQUENCE.load(Ordering::SeqCst) == sequence {
        return;
    }

    // The number is only recorded once the read worked. Recording it up front
    // turned one transient `OpenClipboard` conflict — Office and browsers hold
    // the clipboard for a moment after a copy — into a copy lost for good: the
    // repeat `WM_CLIPBOARDUPDATE` that usually follows carries the same number,
    // and it was filtered out here as a duplicate.
    let Some(capture) = clipboard::read() else {
        return;
    };

    LAST_CLIPBOARD_SEQUENCE.store(sequence, Ordering::SeqCst);

    // 来源窗口在捕获那一刻读,也就是这条线程上:等转换线程跑完,用户
    // 早移开了,前台已经是别家窗口。
    let context = clipboard::capture_context();

    match capture_tx() {
        Some(tx) => {
            let _ = tx.send((capture, context));
        }
        None => log::warn("capture worker unavailable; this copy was skipped"),
    }
}

/// 图片捕获的慢半段(像素解码 + PNG 编码)住在这条线程上。
///
/// 平台线程只趁剪贴板开着把 DIB 字节拷出来——那是必须当场做的,句柄只在
/// 剪贴板打开期间有效。之后的解码加编码动辄秒级,一张 4K 截图就能把热键、
/// 托盘消息全吊在后面,所以挪到这里。单条线程串行消化,先后顺序与捕获
/// 顺序一致,不重排。
fn capture_tx() -> Option<&'static mpsc::Sender<(Capture, ClipContext)>> {
    static TX: OnceLock<Option<mpsc::Sender<(Capture, ClipContext)>>> = OnceLock::new();

    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<(Capture, ClipContext)>();

        let spawned = std::thread::Builder::new()
            .name("clipplus-capture".into())
            .spawn(move || {
                while let Ok((capture, context)) = rx.recv() {
                    handle_capture(capture, context);
                }
            });

        match spawned {
            Ok(_) => Some(tx),
            Err(err) => {
                log::error(&format!("capture worker could not be spawned: {err}"));
                None
            }
        }
    })
    .as_ref()
}

/// 捕获的收尾,在捕获线程上跑:开关核查 → 图片转 PNG → 进 writer 队列。
fn handle_capture(capture: Capture, context: ClipContext) {
    if !capture_enabled(&capture) {
        log::info(&format!("ignored {} (switched off)", capture.description()));
        return;
    }

    let payload = match capture {
        Capture::Ready(payload) => payload,
        Capture::RawDib(dib) => {
            let Some(png) = clipboard::dib_to_png(&dib) else {
                // 没转出来就是这条没捕获成,不是丢已存的记录;dib_to_png 记了原因。
                return;
            };
            ClipPayload::Image(png)
        }
    };

    log::info(&format!(
        "captured {}",
        clipboard::payload_description(&payload)
    ));
    if let Some(store) = crate::store() {
        store.enqueue(payload, context);
    }
}

/// The capture switches are consulted before the slow half of an image capture
/// runs, which is what lets the settings window turn a kind off and have it
/// cost nothing at all on the next copy.
fn capture_enabled(capture: &Capture) -> bool {
    let Some(settings) = crate::current_settings() else {
        return true;
    };

    let (enabled, needs_blob) = match capture {
        Capture::Ready(payload) => (
            match payload {
                ClipPayload::Text(_) => settings.capture_text,
                ClipPayload::Files(_) => settings.capture_files,
                ClipPayload::Image(_) => settings.capture_images,
            },
            crate::store::needs_blob(payload, &settings),
        ),
        // 一张还没解码的 DIB 就是图片:整条要 .bin,跟着图片开关和 WriteBlobs 走。
        Capture::RawDib(_) => (settings.capture_images, true),
    };

    // A clip that would need a `.bin` sibling is dropped whole when blobs are
    // off, rather than kept as a stub a search cannot see past.
    enabled && (settings.write_blobs || !needs_blob)
}

/// (Re)registers the global hotkey from the current settings.
///
/// Runs on the platform thread — `RegisterHotKey` 的 WM_HOTKEY 投给注册线程,
/// 窗口也归这条线程,别处调用都走 `request_apply_hotkey` 排队过来。
fn register_hotkey_from_settings() {
    let hwnd = PLATFORM_WINDOW.load(Ordering::SeqCst);
    if hwnd == 0 {
        return;
    }

    let Some(settings) = crate::current_settings() else {
        return;
    };

    let Some(hotkey) = settings::parse_hotkey(&settings.hotkey) else {
        log::error(&format!(
            "hotkey '{}' could not be parsed; expected e.g. Win+Alt+V",
            settings.hotkey
        ));
        return;
    };

    // Drop the old registration first: re-registering the same combination
    // while it is still held by this process fails against ourselves.
    win::unregister_hotkey(hwnd, HOTKEY_ID);

    if win::register_hotkey(
        hwnd,
        HOTKEY_ID,
        hotkey.modifiers | win::MOD_NOREPEAT,
        hotkey.vk,
    ) {
        log::info(&format!("hotkey registered: {}", settings.hotkey));
    } else {
        let detail = format!(
            "RegisterHotKey failed for '{}', err {} (most likely already taken by another program)",
            settings.hotkey,
            win::last_error()
        );
        log::error(&detail);
        win::message_box("ClipPlus 热键", &detail, win::MB_OK | win::MB_ICONERROR);
    }
}

/// 在平台线程上收尾:摘托盘、结束主线程循环、结束自己的循环。
fn quit_now() {
    log::info("quit requested");
    tray::remove();

    let hwnd = PLATFORM_WINDOW.load(Ordering::SeqCst);
    if hwnd != 0 {
        // Destroying the message window raises WM_DESTROY, which is what
        // ends this thread's message loop.
        win::destroy_window(hwnd);
    }
    // Fallback: never leave the UI thread joining a message loop that missed
    // its WM_DESTROY because the window was already gone.
    win::post_quit_message(0);
}
