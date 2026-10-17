//! The cleanup window: a read-only panel over the stored history, then the two
//! one-shot tools that delete parts of it.
//!
//! Reached from the settings window's 清理… button. The panel is not a setting
//! either — it is what the history costs on disk and whether the sync behind it is
//! still working, which is the context the two destructive tools are read in.
//!
//! Each button runs the same shape: a background thread scans (it stats every
//! blob file, and a sync placeholder can turn that into a network round trip,
//! so the window thread stays out of it) and posts the result back; this thread
//! shows the numbers in a yes/no dialog; a yes starts a second background
//! thread that does the deleting and posts a report. The buttons grey out for
//! the whole ride, so two cleanups cannot interleave.
//!
//! Scans see the index the way it was when they started — a capture that lands
//! mid-scan is simply not in the numbers, and the next run will find it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use crate::log;
use crate::store::{BinPreview, BinScan, BinScope, DupeScan, UsageScan};
use crate::win::{self, HWND, LPARAM, LRESULT, WPARAM};

/// One scan-confirm-run ride at a time, across window closes and reopens: the
/// buttons grey out for the normal path, but a window hidden mid-scan and
/// shown again would otherwise allow a second start while the first result is
/// still in the mail. `start_*` claims it, and every path that consumes or
/// drops a scan result releases it.
static CLEANUP_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// Scan finished on the background thread; `lparam` carries a `Box` the window
/// procedure takes ownership of.
const WM_BINS_SCANNED: u32 = win::WM_APP + 1;
const WM_BINS_DONE: u32 = win::WM_APP + 2;
const WM_DUPES_SCANNED: u32 = win::WM_APP + 3;
const WM_DUPES_DONE: u32 = win::WM_APP + 4;
const WM_USAGE_SCANNED: u32 = win::WM_APP + 5;

const ID_BINS_TITLE: usize = 1;
const ID_SEP1: usize = 2;
const ID_BINS_TIME: usize = 3;
const ID_BINS_DAYS: usize = 4;
const ID_BINS_COUNT: usize = 5;
const ID_BINS_KEEP: usize = 6;
const ID_BINS_NOTE: usize = 7;
const ID_BINS_RUN: usize = 8;
const ID_DUPES_TITLE: usize = 9;
const ID_SEP2: usize = 10;
const ID_DUPES_NOTE: usize = 11;
const ID_DUPES_RUN: usize = 12;
const ID_STATUS: usize = 13;
const ID_CLOSE: usize = 14;
/// The usage panel above everything else: this window's numbers come before the
/// two things that delete, so it opens on what the history costs and whether the
/// sync behind it is still working.
const ID_USAGE_TITLE: usize = 15;
const ID_SEP0: usize = 16;
const ID_USAGE_LIST: usize = 17;
const ID_USAGE_RUN: usize = 18;
/// The two labels beside the numeric fields, one per row.
const SUFFIX_ID_BASE: usize = 100;

/// Defaults the way a first run wants them; the fields keep whatever the user
/// last typed until the window is closed for good (they are never saved —
/// these are one-shot numbers, not settings).
const DEFAULT_DAYS: u32 = 30;
const DEFAULT_KEEP: u32 = 100;

/// `WS_CLIPCHILDREN` like the settings window: every child paints its own
/// rectangle — statics erase with the brush their CTLCOLOR answer hands them —
/// so the parent's background pass can skip the child rects without anything
/// staying unpainted. (It used to be off because the old group boxes never
/// filled their interiors; the sections below are statics, and those do.)
const WINDOW_STYLE: u32 = win::WS_CAPTION | win::WS_SYSMENU | win::WS_CLIPCHILDREN;

const MARGIN: i32 = 16;
const CONTENT_WIDTH: i32 = 560;
const ROW_HEIGHT: i32 = 24;
const BUTTON_WIDTH: i32 = 120;
const BUTTON_HEIGHT: i32 = 26;
const RADIO_WIDTH: i32 = 84;
const FIELD_WIDTH: i32 = 64;
/// Room for three lines of the bins note; the dupes note wraps to two, and
/// the status grows to three while a run reports. The gaps ahead of the
/// buttons and the next header are written as offsets below, not absolutes.
const NOTE1_HEIGHT: i32 = 54;
const NOTE2_HEIGHT: i32 = 36;
const STATUS_HEIGHT: i32 = 54;
/// Between the two option rows, and ahead of the note under them.
const ROW_STEP: i32 = 30;

/// A section is a bold header over a hairline; its content starts a fixed
/// step below the line. No group boxes: their etched frame drew straight
/// through the caption under the dark palette, and a light heading plus a
/// one-pixel line groups the same content with less noise.
const HEADER_HEIGHT: i32 = 22;
const HEADER_TO_SEP: i32 = 26;
const SEP_TO_CONTENT: i32 = 14;

const CLIENT_WIDTH: i32 = MARGIN * 2 + CONTENT_WIDTH;
const EDIT_X: i32 = MARGIN + RADIO_WIDTH + 8;
const SUFFIX_X: i32 = EDIT_X + FIELD_WIDTH + 8;
const SUFFIX_WIDTH: i32 = MARGIN + CONTENT_WIDTH - SUFFIX_X;
// The usage panel comes first, and everything below is measured from `H1_TOP`,
// which is why it is defined here rather than woven into the offsets: adding a
// section on top is one constant and no arithmetic on the ones below.
const H0_TOP: i32 = MARGIN;
const SEP0_Y: i32 = H0_TOP + HEADER_TO_SEP;
const LIST0_Y: i32 = SEP0_Y + SEP_TO_CONTENT;
/// A fixed height, not one row per machine: the panel scrolls instead of growing,
/// because this window's size is computed from constants and a machine that showed
/// up overnight must not push the buttons off the bottom.
const LIST0_HEIGHT: i32 = 96;
const BTN0_Y: i32 = LIST0_Y + LIST0_HEIGHT + 10;


const H1_TOP: i32 = BTN0_Y + BUTTON_HEIGHT + 16;
const SEP1_Y: i32 = H1_TOP + HEADER_TO_SEP;
const R1_Y: i32 = SEP1_Y + SEP_TO_CONTENT;
const R2_Y: i32 = R1_Y + ROW_STEP;
const NOTE1_Y: i32 = R2_Y + ROW_STEP + 2;
const BTN1_Y: i32 = NOTE1_Y + NOTE1_HEIGHT + 10;

const H2_TOP: i32 = BTN1_Y + BUTTON_HEIGHT + 16;
const SEP2_Y: i32 = H2_TOP + HEADER_TO_SEP;
const NOTE2_Y: i32 = SEP2_Y + SEP_TO_CONTENT;
const BTN2_Y: i32 = NOTE2_Y + NOTE2_HEIGHT + 10;

const STATUS_Y: i32 = BTN2_Y + BUTTON_HEIGHT + 16;
const BUTTON_TOP: i32 = STATUS_Y + STATUS_HEIGHT + 14;
const CLIENT_HEIGHT: i32 = BUTTON_TOP + BUTTON_HEIGHT + MARGIN;

/// The frame this window is created with; the outside size is computed from it
/// in more than one place, same as the settings window.
fn frame_size(scale: f64) -> (i32, i32) {
    let mut frame = win::RECT {
        left: 0,
        top: 0,
        right: win::scaled(CLIENT_WIDTH, scale),
        bottom: win::scaled(CLIENT_HEIGHT, scale),
    };

    unsafe {
        win::AdjustWindowRectEx(&mut frame, WINDOW_STYLE, 0, 0);
    }

    (frame.right - frame.left, frame.bottom - frame.top)
}

static WINDOW: OnceLock<HWND> = OnceLock::new();

fn field(id: usize) -> HWND {
    WINDOW
        .get()
        .map(|hwnd| win::child_by_id(*hwnd, id))
        .unwrap_or(0)
}

pub fn create() -> bool {
    let (width, height) = frame_size(1.0);

    let window_proc: win::WNDPROC = window_proc;
    let hwnd = win::create_window(
        "ClipPlus.Cleanup",
        "ClipPlus 清理",
        window_proc,
        WINDOW_STYLE,
        0,
        0,
        0,
        width,
        height,
        win::dialog_brush(),
    );

    if hwnd == 0 {
        log::error(&format!(
            "cleanup window CreateWindowExW failed, err {}",
            win::last_error()
        ));
        return false;
    }

    let field_style = win::WS_CHILD | win::WS_VISIBLE | win::WS_BORDER | win::WS_TABSTOP;
    let label_style = win::WS_CHILD | win::WS_VISIBLE;
    let radio_style = win::WS_CHILD | win::WS_VISIBLE | win::WS_TABSTOP | win::BS_AUTORADIOBUTTON;
    let button_style = win::WS_CHILD | win::WS_VISIBLE | win::WS_TABSTOP | win::BS_PUSHBUTTON;

    let list_style = win::WS_CHILD
        | win::WS_VISIBLE
        | win::WS_BORDER
        | win::WS_VSCROLL
        | win::WS_TABSTOP
        | win::LBS_NOINTEGRALHEIGHT;

    win::create_child_id(
        "STATIC",
        "磁盘占用与同步状态",
        label_style,
        hwnd,
        ID_USAGE_TITLE,
        MARGIN,
        H0_TOP,
        CONTENT_WIDTH,
        HEADER_HEIGHT,
    );
    win::create_child_id(
        "STATIC",
        "",
        label_style,
        hwnd,
        ID_SEP0,
        MARGIN,
        SEP0_Y,
        CONTENT_WIDTH,
        1,
    );
    win::create_child_id(
        "LISTBOX",
        "",
        list_style,
        hwnd,
        ID_USAGE_LIST,
        MARGIN,
        LIST0_Y,
        CONTENT_WIDTH,
        LIST0_HEIGHT,
    );
    win::create_child_id(
        "BUTTON",
        "重新统计",
        button_style,
        hwnd,
        ID_USAGE_RUN,
        MARGIN,
        BTN0_Y,
        BUTTON_WIDTH,
        BUTTON_HEIGHT,
    );

    win::create_child_id(
        "STATIC",
        "清理 .bin 大条目（图片、超长文本）",
        label_style,
        hwnd,
        ID_BINS_TITLE,
        MARGIN,
        H1_TOP,
        CONTENT_WIDTH,
        HEADER_HEIGHT,
    );
    win::create_child_id(
        "STATIC",
        "",
        label_style,
        hwnd,
        ID_SEP1,
        MARGIN,
        SEP1_Y,
        CONTENT_WIDTH,
        1,
    );

    // The two radios are created together so `WS_GROUP` makes them one arrow-key
    // group; the days edit closes the group again so the arrow keys stop there.
    win::create_child_id(
        "BUTTON",
        "按时间",
        radio_style | win::WS_GROUP,
        hwnd,
        ID_BINS_TIME,
        MARGIN,
        R1_Y,
        RADIO_WIDTH,
        ROW_HEIGHT,
    );
    win::create_child_id(
        "BUTTON",
        "按条数",
        radio_style,
        hwnd,
        ID_BINS_COUNT,
        MARGIN,
        R2_Y,
        RADIO_WIDTH,
        ROW_HEIGHT,
    );

    win::create_child_id(
        "EDIT",
        "",
        field_style | win::ES_NUMBER | win::WS_GROUP,
        hwnd,
        ID_BINS_DAYS,
        EDIT_X,
        R1_Y,
        FIELD_WIDTH,
        ROW_HEIGHT,
    );
    win::create_child_id(
        "EDIT",
        "",
        field_style | win::ES_NUMBER,
        hwnd,
        ID_BINS_KEEP,
        EDIT_X,
        R2_Y,
        FIELD_WIDTH,
        ROW_HEIGHT,
    );
    win::create_child_id(
        "STATIC",
        "天以前的（0 = 全部）",
        label_style,
        hwnd,
        SUFFIX_ID_BASE,
        SUFFIX_X,
        R1_Y,
        SUFFIX_WIDTH,
        ROW_HEIGHT,
    );
    win::create_child_id(
        "STATIC",
        "个，其余清理（0 = 全部）",
        label_style,
        hwnd,
        SUFFIX_ID_BASE + 1,
        SUFFIX_X,
        R2_Y,
        SUFFIX_WIDTH,
        ROW_HEIGHT,
    );

    win::create_child_id(
        "STATIC",
        "只删带 .bin 的条目——图片和超长文本，整条删除，短文本和文件列表不受影响。固定的条目永远保留；别机当月的条目删不了，会跳过。",
        label_style,
        hwnd,
        ID_BINS_NOTE,
        MARGIN,
        NOTE1_Y,
        CONTENT_WIDTH,
        NOTE1_HEIGHT,
    );

    win::create_child_id(
        "BUTTON",
        "清理 .bin…",
        button_style,
        hwnd,
        ID_BINS_RUN,
        MARGIN,
        BTN1_Y,
        BUTTON_WIDTH,
        BUTTON_HEIGHT,
    );

    win::create_child_id(
        "STATIC",
        "清理重复文本",
        label_style,
        hwnd,
        ID_DUPES_TITLE,
        MARGIN,
        H2_TOP,
        CONTENT_WIDTH,
        HEADER_HEIGHT,
    );
    win::create_child_id(
        "STATIC",
        "",
        label_style,
        hwnd,
        ID_SEP2,
        MARGIN,
        SEP2_Y,
        CONTENT_WIDTH,
        1,
    );

    win::create_child_id(
        "STATIC",
        "同一段文本存了多份时（两台机器都复制过最常见），每组保留最新一份，固定的副本也保留，其余删除。",
        label_style,
        hwnd,
        ID_DUPES_NOTE,
        MARGIN,
        NOTE2_Y,
        CONTENT_WIDTH,
        NOTE2_HEIGHT,
    );

    win::create_child_id(
        "BUTTON",
        "去重…",
        button_style,
        hwnd,
        ID_DUPES_RUN,
        MARGIN,
        BTN2_Y,
        BUTTON_WIDTH,
        BUTTON_HEIGHT,
    );

    win::create_child_id(
        "STATIC",
        "",
        label_style,
        hwnd,
        ID_STATUS,
        MARGIN,
        STATUS_Y,
        CONTENT_WIDTH,
        STATUS_HEIGHT,
    );

    // Bottom-right, the commit-button corner; the status line it reports into
    // sits directly above.
    win::create_child_id(
        "BUTTON",
        "关闭",
        button_style,
        hwnd,
        ID_CLOSE,
        MARGIN + CONTENT_WIDTH - BUTTON_WIDTH,
        BUTTON_TOP,
        BUTTON_WIDTH,
        BUTTON_HEIGHT,
    );

    if WINDOW.set(hwnd).is_err() {
        log::error("cleanup window already created");
        return false;
    }

    // Dark look, same palette as the popup — see settings_window.
    win::dark_title_bar(hwnd);
    win::dark_theme(hwnd);
    win::dark_theme_children(hwnd);

    put_text(ID_BINS_DAYS, &DEFAULT_DAYS.to_string());
    put_text(ID_BINS_KEEP, &DEFAULT_KEEP.to_string());
    set_checked(ID_BINS_TIME, true);

    log::info(&format!("cleanup window ready (hwnd {hwnd:#x})"));
    true
}

fn put_text(id: usize, text: &str) {
    let hwnd = field(id);
    if hwnd == 0 {
        return;
    }

    let wide = win::wide(text);
    unsafe {
        win::SetWindowTextW(hwnd, wide.as_ptr());
    }
}

fn set_checked(id: usize, checked: bool) {
    let hwnd = field(id);
    if hwnd == 0 {
        return;
    }

    unsafe {
        win::SendMessageW(hwnd, win::BM_SETCHECK, usize::from(checked), 0);
    }
}

fn is_checked(id: usize) -> bool {
    let hwnd = field(id);
    if hwnd == 0 {
        return false;
    }

    unsafe { win::SendMessageW(hwnd, win::BM_GETCHECK, 0, 0) != 0 }
}

/// Places every control for the monitor's scale and hands it the matching font,
/// on each show and again on `WM_DPICHANGED` — the same drill as the settings
/// window, because this one also opens on whichever monitor invited it.
fn layout(hwnd: HWND, scale: f64) {
    let margin = win::scaled(MARGIN, scale);
    let content_width = win::scaled(CONTENT_WIDTH, scale);
    let row_height = win::scaled(ROW_HEIGHT, scale);
    let header_height = win::scaled(HEADER_HEIGHT, scale);
    let radio_width = win::scaled(RADIO_WIDTH, scale);
    let field_width = win::scaled(FIELD_WIDTH, scale);
    let edit_x = margin + radio_width + win::scaled(8, scale);
    let suffix_x = edit_x + field_width + win::scaled(8, scale);
    let suffix_width = margin + content_width - suffix_x;
    let note1_height = win::scaled(NOTE1_HEIGHT, scale);
    let note2_height = win::scaled(NOTE2_HEIGHT, scale);
    let status_height = win::scaled(STATUS_HEIGHT, scale);
    let button_width = win::scaled(BUTTON_WIDTH, scale);
    let button_height = win::scaled(BUTTON_HEIGHT, scale);
    let font = win::ui_font_for_scale(scale);
    let header_font = win::ui_font_bold_for_scale(scale);

    // SWP_NOZORDER: a layout pass moves controls, it does not restack them —
    // the radio group's exclusion walk runs in Z order, and bringing controls
    // to the top one by one would reorder it under the group's feet.
    let place = |id: usize, font: win::HFONT, x: i32, y: i32, width: i32, height: i32| {
        let control = win::child_by_id(hwnd, id);
        if control == 0 {
            return;
        }

        unsafe {
            win::SendMessageW(control, win::WM_SETFONT, font as usize, 1);
            win::SetWindowPos(
                control,
                0,
                x,
                y,
                width,
                height,
                win::SWP_NOACTIVATE | win::SWP_NOZORDER,
            );
        }
    };
    let y = |value: i32| win::scaled(value, scale);

    place(
        ID_USAGE_TITLE,
        header_font,
        margin,
        y(H0_TOP),
        content_width,
        header_height,
    );
    place(ID_SEP0, font, margin, y(SEP0_Y), content_width, y(1));
    place(
        ID_USAGE_LIST,
        font,
        margin,
        y(LIST0_Y),
        content_width,
        win::scaled(LIST0_HEIGHT, scale),
    );
    place(
        ID_USAGE_RUN,
        font,
        margin,
        y(BTN0_Y),
        button_width,
        button_height,
    );

    place(
        ID_BINS_TITLE,
        header_font,
        margin,
        y(H1_TOP),
        content_width,
        header_height,
    );
    place(ID_SEP1, font, margin, y(SEP1_Y), content_width, y(1));
    place(ID_BINS_TIME, font, margin, y(R1_Y), radio_width, row_height);
    place(ID_BINS_COUNT, font, margin, y(R2_Y), radio_width, row_height);
    place(ID_BINS_DAYS, font, edit_x, y(R1_Y), field_width, row_height);
    place(ID_BINS_KEEP, font, edit_x, y(R2_Y), field_width, row_height);
    place(
        SUFFIX_ID_BASE,
        font,
        suffix_x,
        y(R1_Y),
        suffix_width,
        row_height,
    );
    place(
        SUFFIX_ID_BASE + 1,
        font,
        suffix_x,
        y(R2_Y),
        suffix_width,
        row_height,
    );
    place(
        ID_BINS_NOTE,
        font,
        margin,
        y(NOTE1_Y),
        content_width,
        note1_height,
    );
    place(
        ID_BINS_RUN,
        font,
        margin,
        y(BTN1_Y),
        button_width,
        button_height,
    );

    place(
        ID_DUPES_TITLE,
        header_font,
        margin,
        y(H2_TOP),
        content_width,
        header_height,
    );
    place(ID_SEP2, font, margin, y(SEP2_Y), content_width, y(1));
    place(
        ID_DUPES_NOTE,
        font,
        margin,
        y(NOTE2_Y),
        content_width,
        note2_height,
    );
    place(
        ID_DUPES_RUN,
        font,
        margin,
        y(BTN2_Y),
        button_width,
        button_height,
    );

    place(
        ID_STATUS,
        font,
        margin,
        y(STATUS_Y),
        content_width,
        status_height,
    );
    place(
        ID_CLOSE,
        font,
        margin + content_width - button_width,
        y(BUTTON_TOP),
        button_width,
        button_height,
    );
}

pub fn show() {
    let Some(hwnd) = WINDOW.get().copied() else {
        return;
    };

    // A previous operation may have greyed the buttons out and ended while the
    // window was closed; a fresh open starts clean either way.
    set_busy(false);
    set_status("");
    // Every open re-reads the folder: this panel is what tells a quiet sync failure
    // apart from a quiet week, so it must not show last week's answer.
    refresh_usage();

    let cursor = win::cursor_position();
    let area = win::work_area_at(cursor);
    let scale = win::dpi_at(cursor) as f64 / 96.0;
    let (width, height) = frame_size(scale);

    let left = area.left + (area.right - area.left - width) / 2;
    let top = area.top + (area.bottom - area.top - height) / 3;

    layout(hwnd, scale);

    unsafe {
        win::SetWindowPos(hwnd, 0, left, top, width, height, win::SWP_SHOWWINDOW);
        win::set_foreground(hwnd);
    }

    log::info("cleanup window shown");
}

fn hide() {
    if let Some(hwnd) = WINDOW.get().copied() {
        unsafe {
            win::ShowWindow(hwnd, win::SW_HIDE);
        }
    }
}

fn complain(message: &str) {
    win::message_box("ClipPlus 清理", message, win::MB_OK | win::MB_ICONWARNING);
}

fn set_status(text: &str) {
    put_text(ID_STATUS, text);
}

/// Greys both action buttons for the whole scan-confirm-run ride, so a second
/// cleanup cannot start while one is in flight. The numeric fields and radios
/// stay live — they are read again before anything is deleted.
fn set_busy(busy: bool) {
    let Some(hwnd) = WINDOW.get().copied() else {
        return;
    };

    win::enable_window(win::child_by_id(hwnd, ID_BINS_RUN), !busy);
    win::enable_window(win::child_by_id(hwnd, ID_DUPES_RUN), !busy);
    // The usage walk is read-only, so its button answers to two things: a cleanup
    // in flight, and a walk already running.
    let walking = USAGE_IN_FLIGHT.load(Ordering::SeqCst);
    win::enable_window(win::child_by_id(hwnd, ID_USAGE_RUN), !busy && !walking);
}

fn parse_field(id: usize, default: u32) -> Result<u32, String> {
    let hwnd = field(id);
    if hwnd == 0 {
        return Ok(default);
    }

    let text = win::window_text(hwnd);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(default);
    }

    trimmed
        .parse::<u32>()
        .map_err(|_| format!("“{trimmed}” 不是有效的非负整数"))
}

/// Which scope the radios name. Only the active row's number is read.
fn read_scope() -> Result<BinScope, String> {
    if is_checked(ID_BINS_TIME) {
        parse_field(ID_BINS_DAYS, DEFAULT_DAYS).map(BinScope::OlderThanDays)
    } else {
        parse_field(ID_BINS_KEEP, DEFAULT_KEEP).map(BinScope::KeepNewest)
    }
}

/// The scope, said the way the confirm dialog says it.
fn scope_line(scope: BinScope) -> String {
    match scope {
        BinScope::OlderThanDays(0) | BinScope::KeepNewest(0) => "全部 .bin 大条目".to_string(),
        BinScope::OlderThanDays(days) => format!("{days} 天以前的 .bin 大条目"),
        BinScope::KeepNewest(keep) => format!("最新 {keep} 个以外的 .bin 大条目"),
    }
}

fn human_bytes(bytes: u64) -> String {
    let gb = bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    if gb >= 1.0 {
        return format!("{gb:.2} GB");
    }

    let mb = bytes as f64 / (1024.0 * 1024.0);
    if mb >= 1.0 {
        format!("{mb:.1} MB")
    } else {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    }
}

// ------------------------------------------------------------------ usage panel

/// Whether a walk of the history folder is running. Its own flag rather than the
/// cleanup one: the walk only reads, so it may run beside a cleanup, and it starts
/// by itself when the window opens instead of on a button.
static USAGE_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// Replaces the panel's contents. A listbox because the panel is a list of facts —
/// one line per machine, then whatever is going wrong — and the box scrolls when
/// the machines outgrow the fixed height instead of the window growing.
fn put_list_lines(lines: &[String]) {
    let list = field(ID_USAGE_LIST);
    if list == 0 {
        return;
    }

    unsafe {
        win::SendMessageW(list, win::LB_RESETCONTENT, 0, 0);
        for line in lines {
            let wide = win::wide(line);
            win::SendMessageW(list, win::LB_ADDSTRING, 0, wide.as_ptr() as LPARAM);
        }
    }
}

fn list_line_count() -> usize {
    let list = field(ID_USAGE_LIST);
    if list == 0 {
        return 0;
    }

    unsafe { win::SendMessageW(list, win::LB_GETCOUNT, 0, 0) as usize }
}

/// Starts a walk of the history folder on a thread of its own — it stats every blob
/// on disk, and under a sync client even that can turn into a network round trip,
/// so the window thread stays out of it.
///
/// Every open re-reads rather than caching: numbers that are quietly stale are the
/// failure this panel exists to show.
fn refresh_usage() {
    let Some(store) = crate::store() else {
        return;
    };
    let Some(hwnd) = WINDOW.get().copied() else {
        return;
    };
    if USAGE_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        return;
    }

    // Only when there is nothing to look at: a panel that already holds numbers
    // keeps them until the new ones arrive.
    if list_line_count() == 0 {
        put_list_lines(&["正在统计…".to_string()]);
    }
    win::enable_window(field(ID_USAGE_RUN), false);

    std::thread::spawn(move || {
        let scan = store.scan_usage();
        win::post_message(
            hwnd,
            WM_USAGE_SCANNED,
            0,
            Box::into_raw(Box::new(scan)) as LPARAM,
        );
    });
}

/// The panel, one line per fact: the machines first, then everything that looks
/// wrong, then the totals.
fn usage_lines(scan: &UsageScan) -> Vec<String> {
    let now_year = crate::settings::current_year();
    let mut lines: Vec<String> = Vec::new();

    for machine in &scan.machines {
        let name = if machine.local {
            format!("{}（本机）", machine.machine)
        } else {
            machine.machine.clone()
        };

        lines.push(format!(
            "{name} · {} 库 · {}（图片 {} / 长文本 {}）· {} 条 · 最新 {}",
            machine.dbs,
            human_bytes(machine.db_bytes + machine.blob_bytes),
            human_bytes(machine.image_bytes),
            human_bytes(machine.text_bytes),
            machine.rows,
            time_text(machine.newest_clip_ms, now_year),
        ));
    }

    if scan.machines.is_empty() {
        lines.push("这个目录里还没有任何记录。".to_string());
    }

    // What a sync that has stopped looks like from here. Everything below is
    // unusual — a healthy folder prints nothing between the machines and the
    // totals.
    for machine in &scan.machines {
        for sidecar in &machine.sidecars {
            lines.push(format!(
                "⚠ {} 里留着 {}：数据库写到一半，或者同步卡在中间",
                machine.machine, sidecar
            ));
        }

        for reason in &machine.unreadable {
            lines.push(format!(
                "⚠ {}/{} 读不出来，可能还在上传",
                machine.machine, reason
            ));
        }

        if machine.missing_blobs > 0 {
            lines.push(format!(
                "⚠ {} 有 {} 条记录找不到 .bin（网盘没同步下来？）",
                machine.machine, machine.missing_blobs
            ));
        }

        if machine.orphan_blobs > 0 {
            lines.push(format!(
                "· {} 有 {} 个 .bin 没有记录引用，白占 {}",
                machine.machine,
                machine.orphan_blobs,
                human_bytes(machine.orphan_bytes)
            ));
        }

        if machine.tombstones > 0 {
            lines.push(format!(
                "· {} 有 {} 个删除标记，等它自己收走",
                machine.machine, machine.tombstones
            ));
        }
    }

    if scan.local_only {
        lines.push(format!(
            "⚠ 没找到网盘目录，历史只在本机：{}",
            scan.root.display()
        ));
    } else if !scan.root_exists {
        lines.push(format!("⚠ 历史目录还不存在：{}", scan.root.display()));
    }

    lines.push(format!(
        "合计 {}（库 {} + .bin {}）· 统计于 {} · 上次全量重扫 {}",
        human_bytes(scan.db_bytes + scan.blob_bytes),
        human_bytes(scan.db_bytes),
        human_bytes(scan.blob_bytes),
        time_text(Some(crate::settings::now_ms()), now_year),
        time_text(scan.last_scan_ms, now_year),
    ));

    lines
}

/// A timestamp the way the rows spell one; `None` is a dash.
fn time_text(at: Option<i64>, now_year: u16) -> String {
    match at {
        Some(at) => crate::index::format_when(at, now_year),
        None => "—".to_string(),
    }
}

/// Claims the in-flight slot, or reports that somebody holds it. The buttons
/// are usually grey already; this is the guard behind them.
fn claim_in_flight() -> bool {
    !CLEANUP_IN_FLIGHT.swap(true, Ordering::SeqCst)
}

fn release_in_flight() {
    CLEANUP_IN_FLIGHT.store(false, Ordering::SeqCst);
}

fn start_bins() {
    let scope = match read_scope() {
        Ok(scope) => scope,
        Err(reason) => {
            complain(&reason);
            return;
        }
    };

    let Some(store) = crate::store() else {
        return;
    };
    let Some(hwnd) = WINDOW.get().copied() else {
        return;
    };
    if !claim_in_flight() {
        complain("上一次清理还在进行，等它结束再试。");
        return;
    }

    set_busy(true);
    set_status("正在扫描…");

    std::thread::spawn(move || {
        let scan = store.scan_bin_cleanup(scope);
        let preview = BinPreview {
            scan,
            scope_line: scope_line(scope),
        };
        win::post_message(
            hwnd,
            WM_BINS_SCANNED,
            0,
            Box::into_raw(Box::new(preview)) as LPARAM,
        );
    });
}

fn start_dupes() {
    let Some(store) = crate::store() else {
        return;
    };
    let Some(hwnd) = WINDOW.get().copied() else {
        return;
    };
    if !claim_in_flight() {
        complain("上一次清理还在进行，等它结束再试。");
        return;
    }

    set_busy(true);
    set_status("正在扫描…");

    std::thread::spawn(move || {
        let scan = store.scan_duplicates();
        win::post_message(
            hwnd,
            WM_DUPES_SCANNED,
            0,
            Box::into_raw(Box::new(scan)) as LPARAM,
        );
    });
}

fn confirm_bins(preview: BinPreview) {
    let BinPreview { scan, scope_line } = preview;

    if scan.doomed.is_empty() {
        set_busy(false);
        release_in_flight();
        let mut text = "没有可清理的 .bin 大条目。".to_string();
        if scan.skipped_live_month > 0 {
            text.push_str(&format!(
                "\n（另跳过 {} 条别机当月的）",
                scan.skipped_live_month
            ));
        }
        set_status(&text);
        win::message_box("ClipPlus 清理", &text, win::MB_OK | win::MB_ICONINFORMATION);
        return;
    }

    let mut summary = format!(
        "范围：{scope_line}\n\n命中 {} 条（图片 {} · 超长文本 {}），预计释放 {}。",
        scan.doomed.len(),
        scan.images,
        scan.overlong_texts,
        human_bytes(scan.blob_bytes)
    );
    if scan.skipped_live_month > 0 {
        summary.push_str(&format!(
            "\n另跳过 {} 条（别机当月，从这里删不了）。",
            scan.skipped_live_month
        ));
    }

    set_status(&summary);
    let mut confirm = summary.clone();
    confirm.push_str("\n\n整条删除、不可恢复；固定的条目不受影响。确定清理？");

    if win::message_box(
        "ClipPlus 清理",
        &confirm,
        win::MB_YESNO | win::MB_ICONWARNING,
    ) != win::IDYES
    {
        set_busy(false);
        release_in_flight();
        set_status("已取消，没有改动。");
        return;
    }

    let Some(store) = crate::store() else {
        set_busy(false);
        release_in_flight();
        return;
    };
    let Some(hwnd) = WINDOW.get().copied() else {
        return;
    };

    set_status("正在清理…");

    std::thread::spawn(move || {
        let BinScan {
            doomed, blob_bytes, ..
        } = scan;
        let removed = store.run_bin_cleanup(doomed);
        let report = format!(
            "已清理 {removed} 个 .bin 大条目，释放约 {}。",
            human_bytes(blob_bytes)
        );
        win::post_message(
            hwnd,
            WM_BINS_DONE,
            0,
            Box::into_raw(Box::new(report)) as LPARAM,
        );
    });
}

fn confirm_dupes(scan: DupeScan) {
    if scan.doomed.is_empty() {
        set_busy(false);
        release_in_flight();
        set_status("没有发现重复文本。");
        win::message_box(
            "ClipPlus 清理",
            "没有发现重复文本。",
            win::MB_OK | win::MB_ICONINFORMATION,
        );
        return;
    }

    let mut summary = format!(
        "发现 {} 组重复文本，将删除 {} 条：每组保留最新一份",
        scan.groups,
        scan.doomed.len()
    );
    if scan.groups_with_pin > 0 {
        summary.push_str(&format!(
            "，其中 {} 组的固定副本也保留",
            scan.groups_with_pin
        ));
    }
    summary.push('。');

    set_status(&summary);
    let confirm = format!("{summary}\n\n确定清理？");

    if win::message_box(
        "ClipPlus 清理",
        &confirm,
        win::MB_YESNO | win::MB_ICONWARNING,
    ) != win::IDYES
    {
        set_busy(false);
        release_in_flight();
        set_status("已取消，没有改动。");
        return;
    }

    let Some(store) = crate::store() else {
        set_busy(false);
        release_in_flight();
        return;
    };
    let Some(hwnd) = WINDOW.get().copied() else {
        return;
    };

    set_status("正在去重…");

    std::thread::spawn(move || {
        let (deleted, tombstoned) = store.run_duplicate_cleanup(scan.doomed);
        let report = if tombstoned > 0 {
            format!("已删除 {deleted} 条重复文本，另以墓碑提交 {tombstoned} 条（别机当月，由所属机器执行）。")
        } else {
            format!("已删除 {deleted} 条重复文本。")
        };
        win::post_message(
            hwnd,
            WM_DUPES_DONE,
            0,
            Box::into_raw(Box::new(report)) as LPARAM,
        );
    });
}

extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        win::WM_COMMAND => {
            let id = wparam & 0xFFFF;
            let notification = ((wparam >> 16) & 0xFFFF) as u32;

            if notification == win::BN_CLICKED || notification == 0 {
                match id as usize {
                    // BS_AUTORADIOBUTTON is supposed to exclude its group on
                    // its own, but that walk runs in Z order and does not stay
                    // between the two radios — both could end up checked. Two
                    // ids, done here where it is deterministic.
                    ID_BINS_TIME => {
                        set_checked(ID_BINS_TIME, true);
                        set_checked(ID_BINS_COUNT, false);
                    }
                    ID_BINS_COUNT => {
                        set_checked(ID_BINS_COUNT, true);
                        set_checked(ID_BINS_TIME, false);
                    }
                    ID_BINS_RUN => start_bins(),
                    ID_DUPES_RUN => start_dupes(),
                    ID_USAGE_RUN => refresh_usage(),
                    ID_CLOSE => hide(),
                    _ => {}
                }
            }
            0
        }

        WM_BINS_SCANNED => {
            let preview = unsafe { Box::from_raw(lparam as *mut BinPreview) };

            // The window was closed while the scan ran: the numbers are of no
            // use to anybody now, and the next `show` resets the buttons.
            if unsafe { win::IsWindowVisible(hwnd) } == 0 {
                set_busy(false);
                release_in_flight();
                return 0;
            }

            confirm_bins(*preview);
            0
        }

        WM_DUPES_SCANNED => {
            let scan = unsafe { Box::from_raw(lparam as *mut DupeScan) };

            if unsafe { win::IsWindowVisible(hwnd) } == 0 {
                set_busy(false);
                release_in_flight();
                return 0;
            }

            confirm_dupes(*scan);
            0
        }

        WM_USAGE_SCANNED => {
            let scan = unsafe { Box::from_raw(lparam as *mut UsageScan) };

            // The flag and the button are released either way: the walk is done,
            // whether or not the window is still there to show its result.
            USAGE_IN_FLIGHT.store(false, Ordering::SeqCst);
            if !CLEANUP_IN_FLIGHT.load(Ordering::SeqCst) {
                win::enable_window(field(ID_USAGE_RUN), true);
            }

            if unsafe { win::IsWindowVisible(hwnd) } != 0 {
                put_list_lines(&usage_lines(&scan));
            }
            0
        }

        // Both reports are plain text by the time they get here.
        WM_BINS_DONE | WM_DUPES_DONE => {
            let report = unsafe { Box::from_raw(lparam as *mut String) };

            set_busy(false);
            release_in_flight();
            set_status(&report);
            win::message_box(
                "ClipPlus 清理",
                &report,
                win::MB_OK | win::MB_ICONINFORMATION,
            );
            0
        }

        win::WM_CLOSE => {
            hide();
            0
        }

        win::WM_DPICHANGED => {
            let dpi = (wparam & 0xFFFF) as u32;
            let monitor = if dpi == 0 {
                win::dpi_scale_of(hwnd)
            } else {
                dpi as f64 / 96.0
            };
            let scale = monitor;
            let suggested = unsafe { &*(lparam as *const win::RECT) };
            let (width, height) = frame_size(scale);

            unsafe {
                win::SetWindowPos(
                    hwnd,
                    0,
                    suggested.left,
                    suggested.top,
                    width,
                    height,
                    win::SWP_NOZORDER | win::SWP_NOACTIVATE,
                );
            }

            layout(hwnd, scale);
            0
        }

        // Dark palette, shared with settings_window and the popup. The statics
        // answer per control: the separators draw as the one-pixel line brush,
        // the notes and the status line as secondary text.
        win::WM_CTLCOLOREDIT | win::WM_CTLCOLORLISTBOX => {
            win::set_dialog_text(wparam as win::HDC);
            win::dialog_input_brush() as win::LRESULT
        }
        win::WM_CTLCOLORSTATIC => {
            let control = lparam as win::HWND;
            match win::dialog_ctrl_id(control) {
                ID_SEP0 | ID_SEP1 | ID_SEP2 => win::dialog_line_brush() as win::LRESULT,
                _ => {
                    win::dialog_static_text(
                        wparam as win::HDC,
                        control,
                        &[ID_BINS_NOTE, ID_DUPES_NOTE, ID_STATUS],
                    );
                    win::dialog_brush() as win::LRESULT
                }
            }
        }

        _ => win::def_window_proc(hwnd, message, wparam, lparam),
    }
}
