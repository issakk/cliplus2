//! The two Win32 pieces CPUI does not expose: a global hotkey and the system's
//! foreground-window events.
//!
//! Hand-declared, like `rust/src/win.rs`, for the same reason: a wrong
//! `repr(C)` layout is the one mistake the compiler cannot catch, so there is
//! exactly one source of truth for the shapes. Nothing here is a guess — these
//! declarations are copies of the ones the shipping app already builds with.
//!
//! `RegisterHotKey` with a null window posts `WM_HOTKEY` to the calling
//! thread's queue, so the hotkey needs no window class and no window at all.
//! `SetWinEventHook(.., WINEVENT_OUTOFCONTEXT)` delivers its callbacks to the
//! same queue, which is why one thread runs both.

#![allow(dead_code, non_snake_case)]

use std::sync::Mutex;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Instant;

use cpui::Waker;

// --------------------------------------------------------------------- aliases

pub type HWND = isize;
pub type HMODULE = isize;
/// `HWINEVENTHOOK`, the same handle shape as `HHOOK`.
pub type HHOOK = isize;
pub type WPARAM = usize;
pub type LPARAM = isize;
pub type WINEVENTPROC = unsafe extern "system" fn(HHOOK, u32, HWND, i32, i32, u32, u32);

// ------------------------------------------------------------------- constants

pub const WM_HOTKEY: u32 = 0x0312;

pub const MOD_ALT: u32 = 0x0001;
pub const MOD_CONTROL: u32 = 0x0002;
pub const MOD_SHIFT: u32 = 0x0004;
pub const MOD_NOREPEAT: u32 = 0x4000;

/// `C`: off every hotkey the real app registers (`Win+Alt+V`), so both can run
/// side by side while this is measured.
pub const SPIKE_VK: u32 = 0x43;

const EVENT_SYSTEM_FOREGROUND: u32 = 0x0003;
const WINEVENT_OUTOFCONTEXT: u32 = 0x0000;
const HOTKEY_ID: i32 = 0x5C1;
/// `OBJID_WINDOW`: the window itself, not a caret or a menu inside it.
const OBJID_WINDOW: i32 = 0;

// --------------------------------------------------------------------- structs

#[repr(C)]
#[derive(Default)]
pub struct POINT {
    pub x: i32,
    pub y: i32,
}

#[repr(C)]
#[derive(Default)]
pub struct MSG {
    pub hwnd: HWND,
    pub message: u32,
    pub w_param: WPARAM,
    pub l_param: LPARAM,
    pub time: u32,
    pub pt: POINT,
}

// ---------------------------------------------------------------- declarations

#[link(name = "user32")]
unsafe extern "system" {
    fn RegisterHotKey(hWnd: HWND, id: i32, fsModifiers: u32, vk: u32) -> i32;
    fn UnregisterHotKey(hWnd: HWND, id: i32) -> i32;
    fn GetMessageW(lpMsg: *mut MSG, hWnd: HWND, wMsgFilterMin: u32, wMsgFilterMax: u32) -> i32;
    fn TranslateMessage(lpMsg: *const MSG) -> i32;
    fn DispatchMessageW(lpMsg: *const MSG) -> i32;
    fn GetWindowThreadProcessId(hWnd: HWND, lpdwProcessId: *mut u32) -> u32;
    fn SetWinEventHook(
        eventMin: u32,
        eventMax: u32,
        hmodWinEventProc: HMODULE,
        pfnWinEventProc: Option<WINEVENTPROC>,
        idProcess: u32,
        idThread: u32,
        dwFlags: u32,
    ) -> HHOOK;
    fn UnhookWinEvent(hWinEventHook: HHOOK) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetLastError() -> u32;
}

// ---------------------------------------------------------------------- events

/// What the listening thread reports, stamped where it happened so a stale
/// event can be told apart from a fresh one.
pub enum Event {
    /// The hotkey was pressed.
    Hotkey(Instant),
    /// The system's foreground window changed, to the process `pid`.
    Foreground { at: Instant, pid: u32 },
    /// The hotkey could not be taken; the window says so, with the Win32 code.
    Failed(u32),
}

/// The foreground callback is a bare function pointer, so what it feeds lives
/// in statics. One process, one listener: a second `spawn` replaces them.
static EVENTS: Mutex<Option<Sender<Event>>> = Mutex::new(None);
static WAKE: Mutex<Option<Waker>> = Mutex::new(None);

/// Starts the listening thread and returns what it reports.
///
/// The thread runs until the process exits: its message queue is the one both
/// `RegisterHotKey` and the WinEvent hook post to.
pub fn spawn(wake: Waker) -> Receiver<Event> {
    let (sender, receiver) = channel();
    if let Ok(mut slot) = EVENTS.lock() {
        *slot = Some(sender);
    }
    if let Ok(mut slot) = WAKE.lock() {
        *slot = Some(wake);
    }

    std::thread::Builder::new()
        .name("hotkey".into())
        .stack_size(64 * 1024)
        .spawn(listen)
        .expect("the listening thread starts");

    receiver
}

fn listen() {
    let modifiers = MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT;

    // SAFETY: no window is involved, the id is ours, and no other thread in this
    // process registers it.
    if unsafe { RegisterHotKey(0, HOTKEY_ID, modifiers, SPIKE_VK) } == 0 {
        // SAFETY: the call only reads the calling thread's error.
        let error = unsafe { GetLastError() };
        report(Event::Failed(error));
        return;
    }

    // SAFETY: the callback is a plain function with the documented signature, it
    // never unwinds, and it is installed for this thread's queue only.
    let hook = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            0,
            Some(foreground_changed),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        )
    };

    let mut message = MSG::default();
    loop {
        // SAFETY: `message` is a live, correctly laid out MSG.
        let result = unsafe { GetMessageW(&mut message, 0, 0, 0) };
        if result <= 0 {
            break;
        }
        if message.message == WM_HOTKEY {
            report(Event::Hotkey(Instant::now()));
            continue;
        }
        // SAFETY: `message` came from the queue read above.
        unsafe {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }

    // SAFETY: both handles were taken by this thread.
    unsafe {
        UnregisterHotKey(0, HOTKEY_ID);
        UnhookWinEvent(hook);
    }
}

/// Sends `event` to the app and wakes it to read it.
fn report(event: Event) {
    if let Ok(slot) = EVENTS.lock()
        && let Some(sender) = slot.as_ref()
    {
        let _ = sender.send(event);
    }
    if let Ok(slot) = WAKE.lock()
        && let Some(wake) = slot.as_ref()
    {
        wake.wake();
    }
}

unsafe extern "system" fn foreground_changed(
    _hook: HHOOK,
    _event: u32,
    window: HWND,
    object: i32,
    _child: i32,
    thread: u32,
    _time: u32,
) {
    if object != OBJID_WINDOW || window == 0 || thread == 0 {
        return;
    }

    let mut pid = 0u32;
    // SAFETY: the window belongs to another process and the call only reads its id.
    unsafe { GetWindowThreadProcessId(window, &mut pid) };

    if pid == 0 {
        return;
    }

    report(Event::Foreground {
        at: Instant::now(),
        pid,
    });
}
