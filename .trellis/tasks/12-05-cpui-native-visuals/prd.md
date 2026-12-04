# Make the CPUI windows look native to CPUI

## Goal

The CPUI port keeps every behaviour from `main`, but the windows still look like the
old Win32 layout moved into a new renderer: filters, search and help are squeezed into
one control-height row, rows are hand-built, and the secondary windows stack controls
with little grouping. Replace that with the widgets and layout the pinned CPUI already
provides, so all four windows read as one native CPUI app.

Chosen direction (user confirmed): **native dark**, CPUI's own dark theme values,
surfaces, spacing, radii and motion. No extra colours, no custom chrome.

## Scope

UI only, on the `cpui` branch. Everything in PRD `12-04-cpui-full-rewrite` stays true:
storage invariants, platform half of `win.rs`, hotkey/tray/paste pipelines, popup
open/close rules, keyboard behaviour, background work and IME handling must not change.

- `rust/src/desktop/popup.rs`
- `rust/src/desktop/settings_ui.rs`
- `rust/src/desktop/cleanup.rs`
- `rust/src/desktop/edit.rs`
- small shared helpers in `rust/src/desktop.rs` when two windows need them

## Popup

- Bottom-up list stays: newest clip next to the search box, `stick_to_end`, virtual rows,
  300-result cap, `[N 行]`/`[多行]` markers, pinned `★`, hit highlighting, thumbnails,
  loading hint.
- The crowded bottom band becomes two native bands:
  - a filter toolbar: scope toggles (`应用`, `标题`) and the kind/time selects with a
    native icon and equal control heights;
  - a search band: `ui.text_input` with `ui.icon(IconName::Search)`, the `?` help button
    as an icon button with a tooltip, and native `ui.kbd` hints for `Enter` / `Esc`.
- Empty history uses `ui.empty(..)` with an icon and description instead of one centred
  line of muted text.
- A `ui.separator()` separates the list from the controls so the list reads as its own
  surface, and the control area carries the theme's muted background.
- Row rendering stays two lines but uses theme tokens (`surface`/`muted`/`accent`,
  `radius_sm`) instead of ad-hoc mixes; selection keeps its accent tint and hover keeps
  its muted fill.
- Tab strip keeps `ui.tabs(..).line()`, stays a drag handle where empty, and keeps
  `Ctrl+Tab` cycling.

## Settings

- Group the form with native `ui.card()` sections: hotkey, storage paths, retention
  limits, capture switches.
- Use `ui.field(..).description(..)` for the explanatory text now sitting under the form,
  and `ui.alert(..).danger()` for a validation error instead of a bare red line.
- Footer keeps `清理… / 取消 / 保存`; only the button styles and spacing change.
- Recording, live hotkey suspend/apply, validation and save behaviour are unchanged.

## Cleanup

- Each tool becomes a `ui.card()` with a native heading, description and its own action
  button: disk usage panel, `.bin` cleanup, duplicate-text cleanup.
- Usage lines keep their wording and stay in a scroll area; the running state uses
  `ui.spinner()` + label instead of plain text where it helps.
- Status line becomes `ui.alert(..)` (neutral or danger by content) instead of a bare
  paragraph, keeping the same strings.
- Dialogs keep their titles, summaries and buttons.

## Editor

- Same behaviour: multiline field autofocused, `Ctrl+Enter` saves, `Esc` cancels, save
  errors keep the window open.
- Native `ui.card()` around the field, `ui.kbd` hints in the footer, `ui.alert(..).danger()`
  for the save error.

## Acceptance

- No behaviour change: keyboard shortcuts, focus hand-off, IME composition, popup
  close rules, store calls, background events and log lines are untouched.
- Every new visual element is a CPUI widget or theme token; no new literal colours.
- Pure layout helpers that change (`list_layout`, width estimate) keep unit tests, updated
  to the new band count.
- Verification is static only: `rustfmt --check`, `python tools/brace_check.py`,
  `git diff`. CI must be green before the work is finished. No local build or run.
