# Pinned CPUI native UI notes

CPUI revision: `f4a1586cfb76d04543f7b0e1c56543852edfc572`.
Read-only checkout: `C:/Users/issak/.cargo/git/checkouts/cpui-40a5fc79a1e6445b/f4a1586`.

## Direction

The user confirmed native dark. Keep `base_options`' dark theme and Chinese font
fallbacks. Use existing theme roles, spacing, radii and widgets; no new dependency,
custom colour palette or custom window chrome. Keep history bottom-up: **newest at the
bottom**, immediately above the bottom controls. Do not describe it as newest-on-top.

## Verified APIs

- `ui.card()` is a column with native surface, border, radius, spacing and shadow.
- `ui.field(label).description(text).children(..)` uses native labels and helpers;
  inside `ui.form()` labels become a right-aligned column.
- `ui.switch(&mut bool, label)` is appropriate for settings; `ui.toggle(&mut bool,
  label).small().outline()` is appropriate for active search scopes.
- `ui.text_input(..).icon(IconName::Search).autofocus().response()` supports a leading icon.
- **`ui.select` does not have `.icon(..)`**. Add an adjacent `ui.icon` when useful;
  use the select's native chevron instead of manually appending an arrow to its label.
- `ui.button(label).icon(icon).icon_only().tooltip(text)` supports icon-only buttons;
  the label stays in the accessibility tree and a tooltip is required.
- `ui.empty(title).icon(icon).description(text)` fills its parent; give its parent a
  definite height. Keep the empty hint short at the popup's minimum height.
- `ui.alert(text).danger()` / default neutral, `ui.spinner()`, `ui.kbd(text)` are native.
- `ui.menu_item(label).icon(icon).shortcut(Shortcut::new(Key::Enter))`,
  `.shortcut(Shortcut::command('c'))` render shortcuts in their own native column;
  they do not require replacing the application's existing raw shortcut handlers.
- `ui.tabs(..)` is the raised native segmented style; `.line()` is also native.
- Bind `let theme = ui.theme()` before chains that borrow `ui`.

## Layout / behaviour risks

- Lengths such as `h`, `p` and icon size do not automatically follow accessibility
  text size. Theme control heights do; list `row_height` adds font growth internally.
  Verify the pinned `ui/list.rs` before adjusting popup row-height arithmetic, so
  accessibility growth is not counted twice.
- Reserve the real height of the tab strip, both new control bands, all separators,
  internal padding and outer gaps before allocating the history height. An empty
  state still needs positive space in a 500 x 300 popup.
- Never allow a row to overflow at long unbroken text or large system text size.
- Keep the zero-sized focusable IME canvas by the search box and preserve candidate
  caret coordinates when moving the controls.
- A filter reached by Tab owns its Space/Enter/arrows; raw list key reads must not
  also paste a record. Re-check focus ownership after replacing checkboxes with toggles.
- Keep keyboard shortcuts, selection, context-menu lifetime, hotkey release/grace,
  background hydration and scan results, storage calls and foreground window titles.

## Validation

No local build, check, test or exe launch. Use `rustfmt --edition 2021 --check` on
changed Rust files, `git diff --check`, and pass **the changed nested desktop files
explicitly** to `python tools/brace_check.py` (its default glob only covers `rust/src/*.rs`).
Tests are authored for CI; GitHub Actions runs `cargo test` and release compilation.
