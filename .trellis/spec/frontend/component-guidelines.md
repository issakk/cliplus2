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
- Hotkey recording: 「录制」 records the next combination, and so does pressing one
  while the General page is shown (`records_typed_hotkey`: Ctrl or Alt must be held, and
  `Ctrl/⌘` + `A/C/V/X/Z` stay field commands). Capture is frame-level in `settings_ui`,
  not read off the field's `Response`: the field can lose focus between frames, and a
  recorder that depends on it silently never fires. `hotkey_text` preserves every
  modifier, and the Windows key comes from `key_held` because CPUI omits it from `Mods`.
  Multi-modifier combinations such as `Ctrl+Alt+W` are valid and must reach
  `RegisterHotKey` unchanged.
- Key settings content by `SettingsPage`; widgets on different pages must not reuse
  each other's cursor or focus IDs. A disappearing hotkey field must explicitly release
  recording/focus suspension because it cannot report lost focus after it is removed.
- Large fonts need vertical field layouts, scrolling tabs and tooltip-labelled compact
  actions. Popup chrome metrics must match its explicit native card padding. Editor
  height budgets include an input row, footer and at least one row of error feedback.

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
