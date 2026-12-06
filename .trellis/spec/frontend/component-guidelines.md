# Component Guidelines

> How the CPUI windows are built in this project.

---

## Overview

The whole UI is one CPUI `App` (`rust/src/desktop.rs`) with four named windows:
`popup`, `settings`, `cleanup`, `edit`. `App::ui` dispatches on `ui.window()`. The
platform half (hotkey, clipboard listener, tray, paste, DPI, IME caret) stays hand-declared
Win32 in `win.rs` and talks to the UI thread through `mpsc` + `Waker`.

CPUI is pinned by revision in `rust/Cargo.toml`. Read the API from that checkout
(`crates/cpui/src/ui/*.rs`) before using a widget; do not guess method names.

---

## Component Structure

- One module per window: `rust/src/desktop/{popup,settings_ui,cleanup,edit}.rs`, each an
  `impl Desktop` with a single `*_ui(&mut self, ui: &mut Ui<'_>)` entry point.
- Shared look lives in `font_options()` / `base_options()` in `rust/src/desktop.rs`;
  typography defaults and ranges live in `rust/src/settings.rs`. `UI_FONT_SIZE` is only
  a regression-test default, not a runtime font constant.
- Window state that survives frames is a field on `Desktop` (`chips`, `selected`,
  `cleanup`, `settings`, `edit`). Local widget state uses `ui.local_mut`.

## Styling Patterns

- **Native dark theme only.** `base_options` sets `Theme::dark()`, `Appearance::Dark` and
  the font fallback chain. Do not force another appearance per window.
- **Theme tokens, not literals.** Take `let t = ui.theme();` before a style chain and use
  `t.background/surface/muted/border/accent/warning/danger`, `t.spacing`, `t.radius*`,
  `t.control_height`. Blends use `Color::mix`; a hard-coded hex colour is a review defect.
- **Prefer a framework widget over a hand-built one**: `ui.card()`, `ui.field()`,
  `ui.toggle()`, `ui.alert()`, `ui.empty()`, `ui.spinner()`, `ui.kbd()`, `ui.separator()`,
  `ui.tabs()`, `ui.icon()`. Reach for `ui.canvas` only where the framework has no widget
  (row hit highlighting, thumbnails, the zero-sized IME focus target).
- **Top-level windows are columns**: one scrollable content area and a footer with
  actions outside it. Headings may scroll with settings content to keep the footer
  reachable at large configured text sizes. Use one active settings page/card rather
  than stacking every page's controls; separate sections inside it with a separator.
- **Labels carry only the name; units and defaults go in `field.description(..)`**, so the
  form's label column stays narrow.
- **Errors are `ui.alert(msg).danger()`**, not a bare red text line.
- **Running work is `ui.spinner()` plus a label**; keep the label wording stable because
  it is also written to the log.

## Popup conventions

- Bottom-up list: newest at the end, `.stick_to_end()`, virtual rows, `MAX_RESULTS` cap.
- Two control bands under the list, each preceded by `ui.separator()`: filters, then the
  search band. The search box is last because the caret lives there.
- Focus ownership (`list_focused` / `search_focused`) must be decided every frame from the
  search box `Response`; don't infer it from `hovered`.
- The IME target is a zero-sized `ui.canvas(0, 0).focusable().ime()` declared before the
  search input, with `ui.set_ime_caret` giving the candidate window a one-pixel caret.

## Window lifecycle

- CPUI creates every window hidden and calls `set_visible(true)` only after its first frame.
  Work that needs the native HWND — the window icon, `find_own_visible_window`, and the
  attach-to-foreground fallback for a hotkey summon — finds nothing on that frame, so its
  request must stay armed and be retried: `focus_native_window` in `desktop.rs` does it for
  all four windows. Never `take` a focus flag and drop it when the window is not there yet.
- A close requested through `AppControl` (from `App::update`) is carried out **after**
  `update` returns, and CPUI runs no second `update` for it. Anything that waits on the
  window actually being gone (`pending_paste`) needs an explicit `wake` after that close;
  otherwise it waits for an unrelated event and then acts on whatever has focus by then.
- Keyboard ownership is real focus, not a bool. Moving the list selection with ↑↓/PageUp/
  PageDown must also move CPUI's focus to the list target (`want_list_focus`), or the still
  focused search box handles Backspace and Delete a second time on top of the list
  handlers. `Ctrl+Tab` re-arms `popup_search_focus_pending`, because CPUI moves focus for
  every Tab it sees regardless of the modifier.
- Test layout by rendering it, not by re-deriving its arithmetic: a `cfg(test)` harness that
  frames `popup_ui` into `Context::new(Theme::dark())` + `Offscreen` of the real popup size,
  then asserts the newest rows exist in the accessibility tree inside the window. Helper-only
  tests that recompute the implementation's own formula cannot catch a blank or clipped
  first frame.

## Typography and settings pages

- `UiFontSize` (10–32, default 15), `UiFontWeight` (100–900, default 400) and the
  optional `UiFontFamily` are local `settings.json` preferences. Keep the PascalCase keys
  and serde defaults for old files. A blank family normalizes to `None` = system default.
- The family picker lists CPUI's own `cpui_render::installed_fonts()` (direct dependency,
  same pinned revision). Read it on a worker once and cache it: the first call scans font
  files. Show a spinner, and keep the system-default option usable if the list fails.
- Put the chosen family first in `FontSet.ui` and keep YaHei UI / YaHei / system UI after
  it: a missing font or an uncovered character still has the Chinese chain.
- Size changes publish via `ui.set_theme` only after settings save succeeds. The pinned
  CPUI runner shares a startup `FontSet` between windows; it has no public UI-level
  font-set setter, so family and weight changes require exiting the tray app and
  restarting. The preview keeps showing the currently loaded family; say so instead of
  pretending the draft family is live.
- Preview draft typography with `ui.with_theme(theme.with_font_size(draft_size), ..)`;
  this preserves system text scaling. Use the real `FontKind` returned by `FontSet::add`
  for an explicit `FontWeight::NORMAL` preview stack: text weight is a distance from
  its font stack's regular weight, not an absolute override of the global font set.
- Hotkey recording reads the **hardware** key state (`win::key_held` /
  `win::held_modifiers`), not CPUI's per-frame `input().shortcuts`: that list never
  reached this window reliably, so a recorder built on it silently never fired.
  `poll_hotkey_keys` primes itself on the first frame (the click that opened the
  window is still down), then reports a key that just went down while Ctrl, Alt or
  Win is held, or any function key. Plain and Shift-only letters stay typing, and
  Ctrl/⌘ + `A/C/V/X/Z` stay field commands (`is_edit_combo`, `hotkey_key_counts`).
  Probe only while the settings window is active, so keys typed in a popup on top of
  it cannot become the hotkey. Multi-modifier combinations such as `Ctrl+Alt+W`
  must reach `RegisterHotKey` unchanged.

## Tool windows

- Cleanup is a native tool page, not a stack of cards: `存储概览 / 大条目 / 重复文本`
  tabs, one active card keyed by page, status and footer outside the scroll area.
  Overview leads with the total from `UsageScan` and shows the machines as a native
  `ui.table` (机器/库/占用/图片/长文本/条数/最新), with the warning lines below it as
  `ui.alert(..).warning()` and the totals line as muted text; destructive tools keep their
  confirmations, one in-flight operation and background workers unchanged. Only warn when
  a result really is one (`status_is_warning`), not for every status string.
- Both secondary windows are resizable with a minimum size, so a large configured font
  has room; large fonts stack field rows vertically and keep actions reachable.

## Accessibility

- Every icon-only control needs a `.tooltip(..)` and a text label for the accessibility
  tree (CPUI's `icon_only()` keeps the passed text as the label).
- Do not remove keyboard reachability: controls keep their default Tab order, and the
  popup's raw-key handling must not double-handle a key a focused widget already claimed
  (`ui.key_pressed` excludes claimed keys; `ui.input().keys` does not).

## Common Mistakes

- Hard-coding pixel padding per call site instead of `t.spacing` multiples.
- Adding a `.overflow_hidden()` around controls: it clips focus rings.
- Reading `ui.theme()` after starting a chain: the chain borrows `ui`; bind the theme first.
- Using `ui.input().keys` for a key a widget may own — it ignores the claimed-key check.
- Replacing stable Chinese UI strings "for polish"; they are also matched by the platform
  half (`window_text` compares titles like `ClipPlus 设置`).
