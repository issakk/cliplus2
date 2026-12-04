# CPUI API notes for the migration

Pinned revision: `f4a1586cfb76d04543f7b0e1c56543852edfc572` (the tree the spike built
against; 0.1.3 plus borderless resize, `run_in_background`, `window_position`).

## App lifecycle

- `cpui::run_in_background(options, app)` keeps running with no window open. `App::update`
  runs at startup, on every `Waker::wake`, and after a window closes. That is where the
  platform channel is drained and windows are opened/closed.
- `AppControl::{open_window, close_window, quit, waker, windows}`.
- `Window::named("popup")`, `Window::named("settings")`, `Window::named("cleanup")`,
  `Window::named("edit")`; `ui.window()` dispatches.
- `Ui::{open_window, close_window, quit, focus_window, window_position, window_size,
  set_window_position, set_window_size, drag_window}`.
- Window options: `decorations(false)`, `always_on_top(true)`, `skip_taskbar(true)`,
  `resizable`, `min_size`, `size`, `position`, `theme`, `appearance`, `font`.

## Widgets used

- `ui.list(count).row_height(46).h(h).stick_to_end().show(|ui, row| ...)`; rows are
  virtual. `ui.scroll_to_row(&list, row)` after it is shown.
- Row interactivity: `ui.row().w_fill().bg(...).children_with_response(|ui| ...)` returns
  a `Response` with `hovered/pressed/clicked/double_clicked/secondary_clicked`. `ui.input()`
  gives `pressed/down/released/secondary/command(ctrl)/shift/scroll/preedit/shortcuts`.
- `ui.context_menu(&row_response).children(|ui| { ui.menu_item(...).disabled(..) })`.
- `ui.rich_text::<()>(|t| { t.text(..); t.text(hit).bg(mark); })` with
  `Element::line_clamp(1)`; runs support `bg/text_color/muted/text_sm`.
- `ui.image(&bitmap).size(34, 34)`; `Bitmap::from_rgba(w,h,rgba)` is `Clone` (Arc).
- `ui.tabs(&mut Option<String>, &[(Option<String>, String)])`; `ui.select`, `ui.checkbox`,
  `ui.number_input`, `ui.text_input(&mut String).placeholder(..).autofocus()`,
  `.multiline(rows)`, `.submitted()`.
- Dialogs: `ui.open_dialog(key)` + `ui.dialog(key).title(..).children(..)`;
  `ui.close_dialog(key)`; `ui.is_dialog_open(key)`.
- Keyboard: `ui.key_pressed(Key)`, `ui.key_pressed_on(&resp, Key)`,
  `ui.shortcut_pressed(Shortcut)`, `ui.input().shortcuts`.
- Fonts: system fonts plus a platform CJK fallback; the pinned assets include a Noto Sans SC
  subset only for the wasm tests. Windows gets YaHei through the system fallback; we also
  put `FontSpec::Name("Microsoft YaHei UI")` first to match main.
- Dark UI: `Options::theme(Theme::dark()).appearance(Appearance::Dark)`.

## Decisions

1. One CPUI app, four named windows; no temporary Win32 windows. The platform thread stays
   as-is (hotkey, clipboard listener, tray) and talks to the UI through an mpsc channel +
   `Waker`; `win.rs` keeps the platform declarations.
2. Hotkey open = create/destroy the window (spike path), not an off-screen resident window.
3. Focus loss: the platform thread installs `SetWinEventHook(EVENT_SYSTEM_FOREGROUND)` and
   sends the foreground PID; popup closes on a foreign PID after the 300 ms grace.
4. Popup list height is computed from `ui.window_size().1` minus the measured bottom bands,
   so the list is bottom-anchored even when it holds fewer rows than fit.
5. Search filtering runs before the list from last frame's query, so a keystroke lands one
   frame later (the spike measured this; acceptable at 60 Hz).
6. Pinned star, hit blocks, thumbnails and loading hints are drawn with CPUI widgets; no
   GDI/DIB code survives.
7. Cleanup/settings/edit reuse the existing store scan/edit APIs and the existing wording;
   background results come back through the same channel.
8. Hotkey recording reads `ui.input().shortcuts` (+ Win32 `key_held` for the Win key) and
   falls back to a typed combination; the global hotkey is suspended while the field or the
   recorder has focus.
