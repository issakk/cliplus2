//! Tray icon and context menu.
//!
//! Until this existed there was no way to quit the process short of Task
//! Manager, so the menu is not a convenience feature — it is the exit.

use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::OnceLock;

use crate::autostart;
use crate::log;
use crate::platform::{self, PlatformEvent};
use crate::settings::Settings;
use crate::update;
use crate::win::{self, HWND, LPARAM};

const ICON_ID: u32 = 1;

/// Arbitrary but must stay in the WM_APP range so it cannot collide with a
/// message Windows itself sends.
pub const CALLBACK_MESSAGE: u32 = win::WM_APP + 1;

const CMD_OPEN_FOLDER: i32 = 1;
const CMD_SETTINGS: i32 = 2;
const CMD_AUTOSTART: i32 = 3;
const CMD_QUIT: i32 = 4;
const CMD_OPEN_SETTINGS_FILE: i32 = 5;
const CMD_RESTART: i32 = 6;
const CMD_UPDATE: i32 = 7;

static OWNER: AtomicIsize = AtomicIsize::new(0);
static SYNC_ROOT: OnceLock<String> = OnceLock::new();
static APP_DIR: OnceLock<String> = OnceLock::new();

pub fn add(hwnd: HWND, settings: &Settings) -> bool {
    OWNER.store(hwnd, Ordering::SeqCst);
    let _ = SYNC_ROOT.set(settings.sync_root.to_string_lossy().into_owned());
    let _ = APP_DIR.set(settings.app_dir.to_string_lossy().into_owned());

    // All-zero is the correct "unset" state for every field of this struct.
    let mut data: win::NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    data.cb_size = std::mem::size_of::<win::NOTIFYICONDATAW>() as u32;
    data.hwnd = hwnd;
    data.id = ICON_ID;
    data.flags = win::NIF_MESSAGE | win::NIF_ICON | win::NIF_TIP;
    data.callback_message = CALLBACK_MESSAGE;
    // At the shell's own small-icon size, so the tray draws the entry that was
    // rendered for it instead of resampling a bigger one.
    data.icon = win::app_icon(win::small_icon_size());

    // 只报名字:热键是可配置的,写死在这里迟早和实际配置对不上。
    let tip = win::wide("ClipPlus");
    let copied = tip.len().min(win::TIP_CHARS);
    data.tip[..copied].copy_from_slice(&tip[..copied]);

    let added = unsafe { win::Shell_NotifyIconW(win::NIM_ADD, &mut data) } != 0;

    if added {
        log::info("tray icon added");
    } else {
        log::error("Shell_NotifyIconW(NIM_ADD) failed; no tray icon, so no menu");
    }

    added
}

pub fn remove() {
    let hwnd = OWNER.load(Ordering::SeqCst);
    if hwnd == 0 {
        return;
    }

    let mut data: win::NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    data.cb_size = std::mem::size_of::<win::NOTIFYICONDATAW>() as u32;
    data.hwnd = hwnd;
    data.id = ICON_ID;

    unsafe {
        win::Shell_NotifyIconW(win::NIM_DELETE, &mut data);
    }
}

/// Tray callback: `lparam` carries the mouse message that triggered it.
///
/// Runs on the platform thread. Both actions route through the platform sink
/// rather than touching windows directly: the popup belongs to the main thread.
pub fn handle_callback(lparam: LPARAM) {
    match (lparam as u32) & 0xFFFF {
        win::WM_LBUTTONUP => platform::emit(PlatformEvent::TrayToggle),
        win::WM_RBUTTONUP => show_menu(),
        _ => {}
    }
}

fn show_menu() {
    let hwnd = OWNER.load(Ordering::SeqCst);
    if hwnd == 0 {
        return;
    }

    unsafe {
        let menu = win::CreatePopupMenu();
        if menu == 0 {
            log::warn("CreatePopupMenu failed");
            return;
        }

        // Only present once a check has found one. The item is where the tray
        // already keeps the things that act on the whole app, and it is visible
        // evidence of the balloon that may have been missed.
        if let Some(version) = update::available_version() {
            append(
                menu,
                win::MF_STRING,
                CMD_UPDATE,
                &format!("新版本 {version} — 打开下载页"),
            );
            append(menu, win::MF_SEPARATOR, 0, "");
        }

        append(menu, win::MF_STRING, CMD_OPEN_FOLDER, "打开同步目录");
        append(menu, win::MF_STRING, CMD_SETTINGS, "设置…");
        append(menu, win::MF_STRING, CMD_OPEN_SETTINGS_FILE, "打开设置文件");
        append(menu, win::MF_SEPARATOR, 0, "");
        append(
            menu,
            if autostart::is_enabled() {
                win::MF_STRING | win::MF_CHECKED
            } else {
                win::MF_STRING
            },
            CMD_AUTOSTART,
            "开机自启",
        );
        append(menu, win::MF_SEPARATOR, 0, "");
        append(menu, win::MF_STRING, CMD_RESTART, "重启应用");
        append(menu, win::MF_STRING, CMD_QUIT, "退出");

        let point = win::cursor_position();

        // Required before TrackPopupMenu: without it the menu never notices the
        // user clicking away and stays on screen.
        win::set_foreground(hwnd);

        let chosen = win::TrackPopupMenu(
            menu,
            win::TPM_RIGHTBUTTON | win::TPM_RETURNCMD,
            point.x,
            point.y,
            0,
            hwnd,
            std::ptr::null(),
        );

        win::DestroyMenu(menu);

        // Documented workaround: without this the next click on any window gets
        // swallowed by the menu's dismantling.
        win::post_message(hwnd, win::WM_NULL, 0, 0);

        handle_command(chosen);
    }
}

fn append(menu: win::HMENU, flags: u32, id: i32, label: &str) {
    let text = win::wide(label);
    unsafe {
        win::AppendMenuW(menu, flags, id as usize, text.as_ptr());
    }
}

fn handle_command(command: i32) {
    // 0 means the menu was dismissed without a choice.
    match command {
        CMD_UPDATE => open(Some(update::release_page())),
        CMD_OPEN_FOLDER => open(SYNC_ROOT.get().map(String::as_str)),
        // 走平台事件而不是直接碰窗口:对话框归主线程所有。
        CMD_SETTINGS => platform::emit(PlatformEvent::TraySettings),
        CMD_OPEN_SETTINGS_FILE => open(APP_DIR.get().map(String::as_str)),
        CMD_AUTOSTART => {
            let enable = !autostart::is_enabled();
            if autostart::set_enabled(enable) {
                log::info(&format!(
                    "autostart {}",
                    if enable { "enabled" } else { "disabled" }
                ));
            } else {
                log::error("autostart could not be changed");
            }
        }
        CMD_RESTART => restart(),
        // Routed through the sink so both UIs share one shutdown path; it ends
        // on the platform thread as `WM_APP_QUIT` → `quit_now`.
        CMD_QUIT => platform::emit(PlatformEvent::Quit),
        _ => {}
    }
}

/// Starts a second copy of this exe and lets this one quit.
///
/// The order is the opposite of a normal launch on purpose: the new process is
/// told `--restart`, which makes it wait for this one's single-instance mutex
/// instead of showing "another ClipPlus is running" and exiting. Spawning first
/// and quitting after keeps the gap short — there is never a moment with no
/// ClipPlus to paste from, only one that is not listening yet.
fn restart() {
    let exe = match std::env::current_exe() {
        Ok(path) => path,
        Err(err) => {
            log::error(&format!("restart: cannot resolve the exe path: {err}"));
            return;
        }
    };

    match std::process::Command::new(&exe).arg("--restart").spawn() {
        Ok(_) => {
            log::info("restart: a new process was started; this one is quitting");
            platform::emit(PlatformEvent::Quit);
        }
        Err(err) => log::error(&format!(
            "restart failed to start {}: {err}",
            exe.display()
        )),
    }
}

/// Pops the balloon that says a newer release exists. Called from the update
/// thread; `Shell_NotifyIconW` is safe from any thread, and the guard is the icon
/// only exists once `add` has run.
pub fn notify_new_version(version: &str) {
    let hwnd = OWNER.load(Ordering::SeqCst);
    if hwnd == 0 {
        return;
    }

    let mut data: win::NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    data.cb_size = std::mem::size_of::<win::NOTIFYICONDATAW>() as u32;
    data.hwnd = hwnd;
    data.id = ICON_ID;
    data.flags = win::NIF_INFO;
    data.info_flags = win::NIIF_INFO;
    // Balloon timeout, milliseconds. The shell may cap it.
    data.timeout_or_version = 10_000;

    let title = win::wide("ClipPlus 有新版本");
    let copied_title = title.len().min(win::INFO_TITLE_CHARS - 1);
    data.info_title[..copied_title].copy_from_slice(&title[..copied_title]);

    let text = win::wide(&format!("{version} 已发布。点托盘菜单可以打开下载页。"));
    let copied_text = text.len().min(win::INFO_CHARS - 1);
    data.info[..copied_text].copy_from_slice(&text[..copied_text]);

    unsafe {
        win::Shell_NotifyIconW(win::NIM_MODIFY, &mut data);
    }
}

fn open(path: Option<&str>) {
    let Some(path) = path else {
        return;
    };

    let operation = win::wide("open");
    let target = win::wide(path);

    unsafe {
        win::ShellExecuteW(
            0,
            operation.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            win::SW_SHOWNORMAL,
        );
    }
}

