# Addendum: font family, cleanup pages, three-key hotkeys

Added after the first settings/font pass, at the user's request:

1. **Font family choice.** `UiFontFamily` is optional; the picker lists CPUI's
   `installed_fonts()` (worker thread, cached), keeps the YaHei chain behind the chosen
   family, and states that family/weight need a restart while size is live.
2. **Cleanup redesign.** Three native pages replace the stacked cards; overview leads with
   the total, warnings use `alert().warning()`, destructive flows, dialogs, in-flight rules
   and background workers are untouched.
3. **Three-key hotkeys.** `Ctrl+Alt+W` already round-trips through `parse_hotkey` /
   `Hotkey::text`; the regression is UX, so typing a combination into the focused hotkey
   field now records it too, while `Ctrl/⌘ + A/C/V/X/Z` stay field commands. Tests pin the
   modifier mask reaching `RegisterHotKey` and the recorder mapping.

Verification stays static locally (`rustfmt --check`, brace check, diff review); CI runs the
tests and the release build.
