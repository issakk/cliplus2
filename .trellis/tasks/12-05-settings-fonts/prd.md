# Redesign settings and customize UI fonts

## Goal

The current settings window is a long stack of cards. Make it easier to navigate with
native CPUI sections, and add persisted, genuinely working font size and weight controls.
The user previously chose native dark, authorized direct implementation without subagents,
and entered unattended mode (choose the recommended answer if a decision is needed).

## UX

- Native tabs: General (`常规`), Capture and storage (`记录与存储`), Fonts (`字体`).
- One active content panel, not all cards stacked at once. Use CPUI native fields,
  switches, sliders, number inputs, alerts and key hints. Footer actions stay outside
  the scroll area. Keep the foreground title `ClipPlus 设置` unchanged.
- Settings can be resized, with a sensible minimum. Keep all existing fields, ranges,
  save validation and cleanup access. Changing pages releases hotkey capture/focus.
- Fonts: integer logical-pixel size 10–32 (default 15), weight 100–900 (default 400).
  Native slider plus numeric input; weight slider/steppers may use 50-unit increments,
  but directly entered values such as 650 or 617 must remain valid.
- Provide a same-family Chinese/Latin preview of the draft size and weight; previewing
  does not mutate the application's live configuration. Reset restores only font defaults.
- Size is applied application-wide after a successful save. Weight is applied from the
  saved settings on restart, because pinned CPUI has no public UI-level font-set mutation.
  State `字号保存后立即生效；字重需退出托盘并重新启动` clearly in the font panel.

## Persistence and scope

- Add `UiFontSize` and `UiFontWeight` JSON keys to `rust/src/settings.rs`, following the
  existing PascalCase keys. Keep `#[serde(default)]` compatibility with older configs.
- Normalize numeric out-of-range font preferences when loading, without changing other
  settings, machine identity, paths or clipboard storage.
- Feed saved size into shared CPUI themes and saved weight into native `FontSet.weights`.
  Preserve the existing Microsoft YaHei UI / YaHei / system UI fallback chain.
- Use a preview font stack with explicit normal baseline weight so a draft weight stays
  accurate even if the application started with a different saved weight.
- Files: settings.rs, desktop.rs, desktop/settings_ui.rs, main.rs for font-preview wiring,
  popup.rs and edit.rs only for font/layout compatibility and tests. No dependency,
  CPUI revision, workflow, clipboard capture or storage changes.

## Validation

- Tests: old JSON keeps existing settings and gets font defaults; font prefs serialize
  and round-trip; normalization clamps only font fields; font options carry the saved
  weight while the preview baseline stays normal; layout helpers accommodate custom size
  and accessibility scaling. Author Rust tests for CI only.
- Recheck popup chrome budgets against actual native padding and fix any mismatch that
  would clip the new font sizes. Editor footer stays reachable at supported sizes.
- Local: read/review, rustfmt --check, git diff --check, explicit nested-file brace check.
  Never cargo build/check/test or launch the executable locally.
- Commit and push cpui, then wait for GitHub Actions success and confirm cpui-latest asset.
