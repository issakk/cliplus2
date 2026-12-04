# Replace the ClipPlus UI with CPUI

## Goal

Move the whole user interface of `rust/` from Win32/GDI to CPUI while keeping every
feature, every storage rule and every platform pipeline that `main` has. After this
task the production binary has no hand-drawn Win32 controls left; `win.rs` keeps only
the platform half (hotkey, clipboard listener, tray, paste, DPI, time, one message box).

## Scope

Same app, same data, same behaviour. UI only.

- `rust/src/popup.rs`, `settings_window.rs`, `cleanup_window.rs`, `edit_window.rs` are
  replaced by CPUI windows.
- `rust/src/desktop.rs` owns the CPUI `App`: one popup window, settings, cleanup and
  edit windows, all sharing one app and one store.
- Keep untouched: `clip.rs`, `clipboard.rs`, `index.rs`, `paste.rs`, `settings.rs`,
  `store.rs`, `thumb.rs`, `tray.rs`, `autostart.rs`, `log.rs`, and the platform half of
  `win.rs`.
- Storage invariants stay: one writer per machine folder, `.pin`/`.del` sidecars,
  no rewrite of synced clip content.

## Popup requirements

- Global hotkey and tray toggle open/close it; `Esc` closes; losing the foreground
  closes it after the 300 ms show grace; closing waits for the hotkey keys to be
  physically released (1 s cap), as before.
- Borderless, always on top, out of the taskbar, remembers position and logical size
  in `settings.json`.
- Bottom-up list: newest clip nearest the search box, virtual list, `stick_to_end`,
  300-result cap.
- Row: two lines (preview + source), search-hit highlight blocks, pinned `★`,
  `[N 行]`/`[多行]` markers from `index.rs`, image thumbnails decoded off the UI thread.
- Multi-select by click, Ctrl+click, Shift+click, drag across rows, `Shift+↑↓`, `Ctrl+A`;
  `Enter` pastes the caret row; `Ctrl+C` copies the selection; `Ctrl+P` pins;
  `Ctrl+E` edits; `Del` deletes after confirmation; `Ctrl+Tab` / `Ctrl+Shift+Tab` cycles
  instance tabs.
- Right-click menu on a row: 粘贴 / 复制 / 编辑 / 固定 / 删除 / 全选, with shortcuts and
  disabled items where the store refuses.
- Bottom band: four filter controls (应用, 标题, 类型, 时间), search box, `?` help; tab
  strip above them. The two scope boxes persist across opens; kind/time reset.
- Inline payloads act immediately; blob payloads are read on a worker thread with a
  loading hint and generation check.
- Faults keep the popup open and log, as before.

## Secondary windows

- **Settings**: hotkey (record or type), sync root, retention days, max blob MB, inline
  limit, rescan seconds, four capture switches, note, 保存 / 取消 / 清理…; same
  validation, same live apply of hotkey and capture switches, hotkey suspended while
  the hotkey field is focused.
- **Cleanup**: usage panel (read-only disk/sync report), `.bin` cleanup by days or count,
  duplicate-text cleanup, background scan → confirm dialog → background run → report,
  one in-flight operation at a time.
- **Edit**: text-only, multiline, `Ctrl+Enter` saves, `Esc` cancels, save error keeps the
  window open; popup stays underneath and refreshes after a save.

## Verification

- No local build/test/run. Static checks only: `rustfmt --check`, brace check, `git diff`.
- CI (`cargo test` + `cargo build --release`) must be green before the task is done.
- Human check (cannot be automated here): Chinese IME composition and candidate window in
  the search box, borderless resize edges, popup open/close feel.
