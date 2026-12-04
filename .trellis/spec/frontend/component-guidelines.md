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
- Shared look lives in `base_options()` and constants in `rust/src/desktop.rs`
  (`UI_FONT_SIZE`, `POPUP_*`, `ROW_HEIGHT`, option label tables).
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
- **Top-level windows are columns**: heading, then one `ui.scroll().fill()`, then a footer
  row with the actions. Section content goes in `ui.card()`, never a bare `ui.separator()`
  stack.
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
