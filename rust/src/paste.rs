//! 回贴:写剪贴板 → 等焦点回落到目标 → UIPI 检查 → 注入粘贴键。
//!
//! 从 popup.rs 原样提取,弹窗和这里共用同一份时序,谁也不要再各写一遍。
//! 调用方负责把"藏窗口"这一步排在前面:先 `ShowWindow(SW_HIDE)`,焦点同步
//! 落回目标,下面这个等待循环才等得到焦点换手。这里的每一步都是纯平台
//! 操作,在哪条线程上都一样。

use std::time::{Duration, Instant};

use crate::clip::ClipPayload;
use crate::clipboard;
use crate::log;
use crate::win;

/// The window that had focus before the popup opened: the paste target.
///
/// A launcher palette holding the caret without owning the foreground wins over
/// the window behind it — the focus is where a keystroke lands. Must be called
/// BEFORE the popup takes focus, otherwise it is already too late.
pub fn capture_paste_target() -> isize {
    // Own windows never take a paste: a popup reopened over itself, or the
    // settings window happening to be in front, would otherwise become the
    // target of the next Enter.
    let previous = unsafe { win::GetForegroundWindow() };
    let mut target = if previous != 0 && !win::is_own_process_window(previous) {
        previous
    } else {
        0
    };

    // The keyboard focus of the foreground thread's queue is where a keystroke
    // would land, and a launcher palette (Listary, Quicker, …) holds that focus
    // without ever owning the foreground. When the two disagree, the window the
    // user was typing in is the paste target, not the one behind it.
    if target != 0 {
        let focus = win::foreign_input_owner();
        if focus != 0 {
            let root = win::root_window(focus);
            if root != 0 && root != target {
                target = root;
            }
        }
    }

    target
}

/// Writes `payload` to the clipboard and pastes it into `target` — the window
/// the popup took focus from.
///
/// Runs on the window thread: the keystroke has to land while the target is in
/// front, and everything after the clipboard write is a few hundred
/// milliseconds at the most.
pub fn paste_back(target: isize, payload: &ClipPayload) {
    if !clipboard::write(payload) {
        log::warn("clipboard write failed; not injecting a keystroke");
        return;
    }

    // Give the input a moment to settle after the popup hides, and take
    // whichever window ends up holding it. A foreign window that owns the
    // keyboard focus receives the keystroke as-is, so it is left exactly where
    // it is: re-activating the recorded target in front of a launcher palette
    // that still holds the caret dismisses the palette and sends the paste into
    // the window behind it. Only when nothing owns the input does the recorded
    // target have to be brought back to the front by hand.
    let started = Instant::now();
    let deadline = started + Duration::from_millis(300);
    let mut receiver = 0;
    while Instant::now() < deadline {
        let focus = win::foreign_input_owner();
        if focus != 0 {
            receiver = focus;
            break;
        }
        if target != 0 && unsafe { win::GetForegroundWindow() } == target {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    if receiver == 0 && target != 0 {
        // A fresh deadline: the wait above usually spends its whole budget on a
        // target that never came forward, and reusing it would make this second
        // wait a no-op that always falls through to `receiver = target`.
        let raised = win::focus_window(target);
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline {
            if unsafe { win::GetForegroundWindow() } == target {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        // Believe the window manager, not the request. `SetForegroundWindow` is
        // refused whenever Windows decides this process has not earned the
        // foreground, and something else may have taken it in the meantime;
        // injecting a keystroke on the assumption that it worked pastes the clip
        // into whichever window actually is in front — the one case the popup is
        // supposed to keep it out of.
        //
        // Compared by top-level window in both directions: the focus owner is
        // usually a child of the target, and taking it as the receiver would stop
        // a console being recognised as one.
        let landed = win::foreign_input_owner();
        let landed_root = win::root_window(landed);
        let target_root = win::root_window(target);
        let front = unsafe { win::GetForegroundWindow() };
        let front_root = win::root_window(front);

        let landed_is_target = landed_root != 0 && landed_root == target_root;
        let front_is_target = target_root != 0 && front_root == target_root;

        if !landed_is_target && !front_is_target {
            log::warn(&format!(
                "paste abandoned: raising {} {} and it never came forward (front {}); \
                 not injecting into a window the user did not pick",
                describe_window(target),
                if raised { "was accepted" } else { "was refused" },
                describe_window(front),
            ));
            return;
        }

        // A palette that took the input while the target was being raised is where
        // the keystroke lands, which is what the wait above trusts too.
        receiver = if landed != 0 && !landed_is_target {
            landed
        } else {
            target
        };
    }

    // How long the focus took to come back: the part of a paste the user waits
    // on, and the number that says whether the window was enough.
    let settled = started.elapsed();

    // A floor: the foreground switch landing does not mean the target's focused
    // control is ready to receive the keystroke yet.
    std::thread::sleep(Duration::from_millis(10));

    // UIPI lets a process inject input only into windows of its own elevation
    // or lower: at an elevated target the strokes are dropped, or land wherever
    // the system puts them instead. Say so rather than firing blanks. The
    // window to check is the one the stroke will land in — the receiver that
    // surfaced, or, when none did (the popup was opened with no captured
    // target and focus never settled), whatever holds the input now.
    let checked = if receiver != 0 {
        receiver
    } else {
        unsafe { win::GetForegroundWindow() }
    };
    if checked != 0 {
        let root = win::root_window(checked);
        if paste_blocked_by_uipi(win::own_process_is_elevated(), win::process_is_elevated(root)) {
            log::warn(
                "paste target runs as administrator while ClipPlus does not; \
                 start ClipPlus as administrator to paste there",
            );
            return;
        }
    }

    let shift_insert = receiver != 0 && is_console_window(receiver);
    win::send_paste_keystroke(shift_insert);

    // Which window the paste actually landed in, and which chord carried it, is
    // the one thing no other line records — and the first thing an "it pasted
    // twice" report needs: the process and class on the receiving end say
    // whether the app's own paste handling is at fault, and the chord says which
    // of the two paths into it was taken. The recorded target rides along,
    // because a paste that landed somewhere else entirely is what a missed
    // capture looks like.
    log::info(&format!(
        "paste-back took {} ms: {} into {} (target {}, waited {} ms)",
        started.elapsed().as_millis(),
        if shift_insert { "Shift+Insert" } else { "Ctrl+V" },
        describe_window(checked),
        describe_window(target),
        settled.as_millis(),
    ));
}

/// Whether `own_elevated` may inject a paste keystroke at `target_elevated`.
///
/// UIPI allows input only at equal or lower elevation, so a plain ClipPlus is
/// blocked exactly by the elevated targets. An unreadable elevation — protected
/// processes refuse even the limited query — counts as not blocked: refusing
/// every paste at such a window would cost more than the rare silent drop.
fn paste_blocked_by_uipi(own_elevated: bool, target_elevated: Option<bool>) -> bool {
    !own_elevated && target_elevated == Some(true)
}

/// Window classes that are terminal hosts, which take Shift+Insert for a paste.
///
/// PuTTY's class carries a per-session suffix, so it is matched by prefix.
fn is_console_class(class: &str) -> bool {
    class == "ConsoleWindowClass"
        || class == "CASCADIA_HOSTING_WINDOW_CLASS"
        || class.starts_with("PuTTY")
        || class == "mintty"
}

/// Whether the window a paste is about to land in is a terminal host.
///
/// The target can be the control that holds the focus inside a terminal rather
/// than the terminal window itself, so the whole parent chain is inspected.
/// Bounded, because window ownership is shallow in practice and a cycle here
/// would hang every paste.
fn is_console_window(hwnd: win::HWND) -> bool {
    let mut current = hwnd;
    for _ in 0..8 {
        if current == 0 {
            break;
        }
        if is_console_class(&win::window_class_name(current)) {
            return true;
        }
        current = unsafe { win::GetParent(current) };
    }
    false
}

/// One window named the way a paste log wants it: the executable, its class and
/// the handle.
///
/// The handle is what makes two lines comparable — one app can have several
/// windows, and a paste that landed in a different one is exactly what is being
/// looked for. Zero is a real answer here (the popup was opened with nothing
/// captured), so it is spelled out rather than left blank.
fn describe_window(hwnd: win::HWND) -> String {
    if hwnd == 0 {
        return "no window".to_string();
    }

    let name = win::process_name_of(hwnd);
    let class = win::window_class_name(hwnd);
    let name = if name.is_empty() { "?" } else { name.as_str() };
    let class = if class.is_empty() { "?" } else { class.as_str() };

    format!("{name} [{class}] 0x{:x}", hwnd as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The terminal list is policy, and a wrong entry either takes Shift+Insert
    /// away from a terminal or hands it to a window that never wanted it.
    #[test]
    fn terminal_classes_are_the_ones_that_predate_ctrl_v() {
        assert!(is_console_class("ConsoleWindowClass"));
        assert!(is_console_class("CASCADIA_HOSTING_WINDOW_CLASS"));
        // PuTTY's class carries a per-session suffix.
        assert!(is_console_class("PuTTY"));
        assert!(is_console_class("PuTTY-Configuration"));
        assert!(is_console_class("mintty"));

        assert!(!is_console_class(""));
        assert!(!is_console_class("Notepad"));
        assert!(!is_console_class("Chrome_WidgetWin_1"));
        // Prefix matching must not bleed into unrelated names.
        assert!(!is_console_class("PuttyNote"));
        assert!(!is_console_class("Minttyrus"));
    }

    /// Zero is not a failure here: a paste is legitimately logged with no
    /// recorded target, and the line has to say so instead of naming nothing.
    #[test]
    fn an_unnamed_window_reads_as_one() {
        assert_eq!(describe_window(0), "no window");
    }

    /// UIPI allows input only at equal or lower elevation, and an unreadable
    /// elevation must not turn into a refusal of every paste.
    #[test]
    fn uipi_blocks_only_an_elevated_target_seen_from_below() {
        // The everyday case: a plain process pasting at a plain window.
        assert!(!paste_blocked_by_uipi(false, Some(false)));
        // The blocked one: the strokes would be dropped, or land elsewhere.
        assert!(paste_blocked_by_uipi(false, Some(true)));
        // UIPI never applies upward.
        assert!(!paste_blocked_by_uipi(true, Some(true)));
        assert!(!paste_blocked_by_uipi(true, Some(false)));
        // Unknown — protected processes refuse even the limited query.
        assert!(!paste_blocked_by_uipi(false, None));
        assert!(!paste_blocked_by_uipi(true, None));
    }
}
