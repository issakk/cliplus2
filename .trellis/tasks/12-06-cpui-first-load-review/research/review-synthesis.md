# Parallel review synthesis (6 reviewers, read-only)

Baseline `f5655827` (merge base with main) → `e06cfab0` (`cpui`), plus the uncommitted
follow-up fixes listed at the end. All reviewers were told to verify against the pinned CPUI
checkout `f4a1586` instead of guessing, and none could compile or launch the app.

## What was refuted (do not "fix" these again)

- First-pass window size is real: `Options::size` is logical and applied at creation, and
  `ui.window_size()` reads the created client area. No first-frame 620×480 surprise.
- `stick_to_end` + `scroll_to_row` converge inside CPUI's four passes; CPUI's own
  `store_to_end` test asserts the last row is visible after one frame.
- Height accounting round-trips: `popup_row_heights` returns the declared height that
  `Theme::taller` grows back to the painted step, and `Style::h` is border-box.
- Saved layout units are consistent (position physical, size logical, both converted with
  the destination monitor's scale); `centered_on_cursor` already returns logical pixels.
- The default 620×480 popup holds ~6 rows; the user's remembered 892×607 holds ~8. The
  reported intermittent "few rows" could not be reproduced from the code, and the app log
  shows no bad size/position at open. No speculative runtime change was made for it.
- The list not picking up clips captured while the popup is open is inherited from the
  Win32 popup (it only refreshed on open/filter changes), not a rewrite regression.

## Accepted and fixed

| # | Finding | Fix |
|---|---|---|
| 1 | `releases/latest` served `cpui-latest`, so the documented stable download was the preview (verified with `gh api`) | previews publish with `--prerelease --latest=false`; main publishes with `--latest`; existing tags repointed |
| 2 | A paste whose payload is read off the UI thread closes the popup from `App::update`; CPUI applies that close *after* `update` and never runs a second one, so `pending_paste` waited for an unrelated wake and then pasted into whatever had focus | `wake(&self.waker)` right after that close |
| 3 | The native foreground fallback and window icon ran on the frame an open is drawn, but CPUI shows a window only after that frame, so `find_own_visible_window` never found it and the fallback never ran (the log's `no visible … window` line on every open is this) | `focus_native_window` keeps the request armed and retries on the next frame |
| 4 | Arrowing in the list left `list_focused` true while the search box still held CPUI's focus, so Backspace deleted two characters and Delete could open history deletion from the search box | arrow/PageUp/PageDown take the keyboard with them (`want_list_focus`) |
| 5 | Ctrl+Tab cycled tabs but CPUI moves focus for every Tab it sees, so the popup was left without a keyboard owner | re-arms `popup_search_focus_pending` |
| 6 | No test rendered the popup, so a blank/clipped first frame was CI-green | `#[cfg(test)]` harness frames `popup_ui` into `Offscreen(620×480)` and asserts the newest rows are painted inside the window |

## Skipped, with reasons

- `UiFontSize/Weight/Family` are not documented in the README and it claimed only hotkey and
  capture switches apply immediately — fixed in the README (docs-only), not as code.
- "正在使用" on the font page shows the saved family/weight, which are only loaded at
  startup. The page already says family and weight need a restart; tracking the loaded set
  would add startup state for a wording nit. Left as is.
- The `.bin` threshold number input has no `ui.field` label (screen-reader name). The
  adjacent text does describe it; wrapping it changes layout on a page that cannot be
  visually verified here. Left for a real-window pass.
- A restored `PopupSize` below `chrome + 2 rows` (a 300 px window plus a large font) opens
  short for one frame and jumps on the next; and when the work area caps the window below
  the chrome, the search card is clipped. Both need a real-window layout decision (pin the
  card, or make the column scroll) rather than a blind edit.
- `clamp_position` divides a clamped point by the scale of the monitor it landed on, so a
  monitor unplugged at 100%/150% can put the popup off by the scale ratio. Needs a
  multi-monitor run to confirm.

## Still needs eyes on a real machine

- Whether the popup gets the keyboard on the first summon from another app (the retry now
  makes the fallback reachable, but Windows' foreground lock still decides).
- The intermittent "list shows only a few rows" report: not reproduced. The new frame test
  pins the layout, so a real regression now fails CI instead of only being visible.
