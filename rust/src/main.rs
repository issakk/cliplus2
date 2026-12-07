#![windows_subsystem = "windows"]

mod autostart;
mod clip;
mod clipboard;
mod desktop;
mod index;
mod log;
mod paste;
mod platform;
mod settings;
mod store;
mod thumb;
mod tray;
mod update;
mod win;

use std::sync::mpsc::channel;
use std::sync::{Arc, OnceLock, RwLock};

/// Deliberately unchanged since the previous build, which used the same name: an
/// older ClipPlus still installed would otherwise run alongside this one and
/// capture every clip twice.
const INSTANCE_MUTEX: &str = "Local\\ClipPlus.SingleInstance";

// A lock rather than a OnceLock: the settings window can change the hotkey at
// runtime, so the settings are not a value that is written once and read
// forever.
static SETTINGS: RwLock<Option<settings::Settings>> = RwLock::new(None);
static STORE: OnceLock<Arc<store::Store>> = OnceLock::new();

fn main() {
    log::init(&settings::app_dir());

    // A GUI binary has no stderr, so a panic would otherwise vanish.
    std::panic::set_hook(Box::new(|info| log::error(&format!("panic: {info}"))));

    log::info("=== ClipPlus (rust) starting ===");

    // `--restart` is written by the tray's restart item. The process that is
    // quitting still owns the mutex for as long as its queue takes to flush, so
    // the new one has to wait instead of refusing to start.
    let restarting = std::env::args().any(|arg| arg == "--restart");

    if !acquire_instance(restarting) {
        log::warn("another ClipPlus instance owns the single-instance mutex; exiting");
        // Silent exit is the worst possible outcome here: the mutex is shared
        // with an older ClipPlus install on purpose, so "nothing happened" is
        // almost always the tray instance still running.
        win::message_box(
            "ClipPlus",
            "另一个 ClipPlus 正在运行，本次启动已退出。\n\n新旧两版共用同一个单实例锁，写的是同一个历史目录，\n同时运行会把每条剪贴捕获两遍。请先在托盘里退出那一个。",
            win::MB_OK | win::MB_ICONWARNING,
        );
        return;
    }

    // Only after the mutex: `Settings::load` rewrites settings.json on every
    // start, and a second launch that is about to exit must not overwrite the
    // file the running instance is still saving.
    let settings = settings::Settings::load();
    log::info(&format!(
        "machine={} syncRoot={} hotkey={}",
        settings.machine_id,
        settings.sync_root.display(),
        settings.hotkey
    ));
    set_settings(settings.clone());

    // CPUI paints its own dark widgets, but the tray menu is still the shell's;
    // asking the process for dark menus is what the old build got from this too.
    win::allow_dark_mode();

    // Only now that we know we are the single running instance. The index is left
    // to a worker (`Desktop::start_indexing`), so the tray is on screen while the
    // history folder is still being read; the writer waits for it, so a capture in
    // that window cannot be stored twice. A second launch that is about to exit
    // never gets that far.
    let store = Arc::new(store::Store::new_pending(settings));
    let _ = STORE.set(Arc::clone(&store));

    // Hashing and disk I/O never touch the window thread. The handle is kept so
    // `shutdown` below can wait for the writer and drain what is left.
    {
        let writer = {
            let store = Arc::clone(&store);
            std::thread::spawn(move || store.run_writer())
        };
        store.set_writer(writer);
    }
    {
        let store = Arc::clone(&store);
        std::thread::spawn(move || store.run_rescan_loop());
    }
    {
        let store = Arc::clone(&store);
        std::thread::spawn(move || store.run_retention_loop());
    }

    // Bound to a named variable on purpose: dropping the watcher silently stops
    // every filesystem event, and `let _ =` would drop it right here.
    let _watcher = store.start_watcher();

    // Off the UI thread and after the tray exists: a release check must never
    // delay startup, and its only effect is a log line plus a balloon.
    update::start_background_check();

    // The platform thread owns the hotkey, the clipboard listener and the tray.
    // It reaches the UI through this queue. `Desktop::update` starts it on the
    // first pass, after CPUI has created its event loop and set DPI awareness.
    let (events_tx, events_rx) = channel();
    let (options, font_preview) = desktop::app_options();
    let app = desktop::Desktop::new(Arc::clone(&store), events_rx, events_tx, font_preview);

    log::info("entering CPUI event loop");
    let result = cpui::run_in_background(options, app);
    if result.is_err() {
        // The event loop never started, so the platform thread is still waiting
        // for its own quit message.
        platform::request_quit();
    }
    platform::shutdown();
    // After the platform thread, so nothing new can arrive; before the process
    // goes, so the last copy is not still sitting in the queue.
    store.shutdown();

    if let Err(err) = result {
        log::error(&format!("CPUI event loop ended with an error: {err}"));
    }
    log::info("=== ClipPlus stopping ===");
}

/// Takes the single-instance mutex, waiting for the previous process when this
/// one is the second half of a restart.
///
/// The wait is bounded and only applies to a restart: a plain second launch is
/// the user double-clicking the exe, and that should say "already running" at
/// once rather than sit there for ten seconds.
fn acquire_instance(restarting: bool) -> bool {
    let name = win::wide(INSTANCE_MUTEX);
    if win::acquire_single_instance(&name) {
        return true;
    }
    if !restarting {
        return false;
    }

    log::info("restart: waiting for the previous process to let go of the mutex");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
        if win::acquire_single_instance(&name) {
            log::info("restart: took over from the previous process");
            return true;
        }
    }

    log::error("restart: the previous process never let go of the mutex");
    false
}

/// Snapshot of the live settings. Cloned, because callers outlive the lock.
pub fn current_settings() -> Option<settings::Settings> {
    SETTINGS.read().unwrap_or_else(|p| p.into_inner()).clone()
}

/// The store handle for the capture worker and other threads outside main.
/// `None` only before startup has finished.
pub fn store() -> Option<Arc<store::Store>> {
    STORE.get().cloned()
}

pub fn set_settings(updated: settings::Settings) {
    // Every settings change arrives here — at startup and again on each save —
    // which makes this the one place that publishes the live snapshot.
    *SETTINGS.write().unwrap_or_else(|p| p.into_inner()) = Some(updated);
}

/// Remembers where the popup was left and how big, so the next open puts it back
/// there instead of jumping to wherever the cursor happens to be.
///
/// Goes into the settings file because that is already the one place this app keeps
/// state between runs. The settings window never touches these fields — it saves a
/// copy of the current settings with only the fields it shows replaced — so a drag
/// and a settings save cannot lose each other's work.
///
/// `position` is in the physical pixels Windows reports, `size` in logical
/// pixels at 96 DPI — the units the popup's own constants are written in, so a
/// monitor with another scale gets the size it would have had rather than the
/// one measured on the display it was stretched on.
pub fn remember_popup_layout(position: (i32, i32), size: (i32, i32)) {
    let Some(mut settings) = current_settings() else {
        return;
    };

    if settings.popup_position == Some(position) && settings.popup_size == Some(size) {
        return;
    }

    settings.popup_position = Some(position);
    settings.popup_size = Some(size);

    if let Err(err) = settings.save() {
        log::error(&format!("popup layout could not be saved: {err}"));
        return;
    }

    set_settings(settings);
}

/// Drops the global hotkey for as long as the settings window is recording a new
/// one. Without this, pressing the combination that is already registered would
/// fire the popup instead of reaching the field.
pub fn suspend_hotkey() {
    platform::request_suspend_hotkey();
}

/// (Re)registers the hotkey from the current settings.
///
/// Called at startup and again whenever the settings window saves, which is
/// what makes a hotkey change take effect without a restart. The registration
/// itself happens on the platform thread, where the hotkey has to live.
pub fn apply_hotkey() {
    platform::request_apply_hotkey();
}
