# Choose installed fonts and modernize cleanup

## Goal

Two follow-ups on the native UI work: let users pick the interface font family (not only
size and weight), and make the cleanup window read like a native CPUI tool page instead of
three legacy cards stacked in one scroll area. The user is in unattended mode: choose the
recommended option when a decision is needed.

## Font choice

- Add an optional `UiFontFamily` settings key. `None` keeps the current Microsoft YaHei UI /
  Microsoft YaHei / system UI chain, so old configs and machines without the chosen font
  still work. Trim an empty name back to `None`; do not persist junk.
- Populate the picker from CPUI's native `installed_fonts()` API (re-exported renderer crate;
  no Win32 font enumeration and no new dependency). Treat the list's first build as slow:
  collect it off the UI thread once, cache it in app state, and show a native loading state.
  Never block the frame on enumeration. A load failure falls back to system defaults.
- Font-page controls: searchable native combobox (installed family names), a "系统默认"
  option, size and weight controls as they are, and one preview rendered in the draft family.
  The preview must stay accurate: build its `FontKind` from a preview `FontSet` that includes
  the draft family with an explicit normal baseline weight.
- Family and weight are loaded from the startup `FontSet`, so their change needs exiting the
  tray app and restarting. Size still applies after a successful save. Say this precisely.
- Persist only after save succeeds; failed save must not publish the draft. Clamp size and
  weight; an unavailable/manually edited family name falls back through the native chain.
- Keep set/reset semantics: reset restores default family, size 15 and weight 400 in the
  draft.

## Cleanup redesign

- Native single-page tool layout with tabs/pages: `存储概览`, `大条目`, `重复文本`.
  Keep one active page/card rather than three stacked cards, with the footer and status
  outside the scrolling content so actions stay reachable.
- Overview: lead with the total and its database/.bin split from `UsageScan` as prominent
  native figures; machine lines and every existing warning/orphan/tombstone/sync-root/
  last-rescan message stay semantically intact. Use a native table/list or aligned rows,
  warning alerts for sidecars/unreadable/missing/orphan/sync issues, and a refresh action.
- `.bin` cleanup page: scope tabs, native field with unit/description, irreversible-action
  wording, scan action and spinner. Confirmation dialog keeps counts, image/overlong split,
  released bytes, skipped other-machine current-month rows, and danger action.
- Duplicate-text page: explanation, scan action/spinner. Confirmation keeps group/deleted
  counts, pinned-copy note and danger action.
- One in-flight operation at a time; background workers, event handling, cancellation,
  close-while-dialog, and post-cleanup usage refresh behave exactly as today. Escape/dialog
  rules stay. Keep the `ClipPlus 清理` window title and stable status strings.
- Large font sizes: page navigation must scroll horizontally, controls may stack vertically,
  the footer stays reachable and actions gain tooltips when compacted.

## Files

`rust/src/settings.rs`, `rust/src/desktop.rs`, `rust/src/desktop/settings_ui.rs`,
`rust/src/desktop/cleanup.rs`, `rust/src/main.rs`, and focused updates to
`.trellis/spec/frontend/component-guidelines.md`. No storage semantics, capture pipeline,
platform half or CPUI revision changes.

## Validation

- Tests: old config defaults to the system family and keeps other fields; family JSON
  serialize/round-trip; blank family normalized to `None`; size/weight still bounded.
  Preview font options carry draft family and normal-baseline preview kind; family fallback
  chain remains; cleanup layout helpers remain covered if added.
- Local static checks only: `rustfmt --check`, explicit nested-file brace check,
  `git diff --check`, API existence review. Never local cargo build/test or launch.
- Commit and push to `cpui`; both CI workflows must be green and the `cpui-latest` preview
  must point at the new commit.
