//! The history popup: bottom-up list, filters, tabs and the search box.

use std::sync::Arc;

use cpui::{Color, Key, Rect, Ui};

use super::{
    command_key, Action, Desktop, HELP_TEXT, HINT_WHEN_EMPTY, KIND_OPTIONS, LOADING_HINT,
    ROW_HEIGHT, TIME_OPTIONS,
};
use crate::clip::ClipKind;
use crate::log;

impl Desktop {
    pub(super) fn popup_ui(&mut self, ui: &mut Ui<'_>) {
        // Remembered every frame; `begin_close_popup` writes the last pair to
        // settings when the window actually goes away.
        if let Some((x, y)) = ui.window_position() {
            // Saved in physical pixels, as Windows reports them, so the value
            // keeps meaning the same spot across CPUI and the old build; the
            // scale is this monitor's.
            let scale = ui.scale_factor() as f64;
            self.popup_position = Some((
                (x as f64 * scale).round() as i32,
                (y as f64 * scale).round() as i32,
            ));
        }
        let (width, height) = ui.window_size();
        self.popup_size = Some((width.round() as i32, height.round() as i32));

        if self.needs_refresh || self.query != self.seen_query {
            self.refresh(true);
        }

        let help_open = ui.is_dialog_open("help");
        let dialog_open = help_open || ui.is_dialog_open("delete");
        let composing = !ui.input().preedit.is_empty();
        let (shift, command) = (ui.input().shift, ui.input().command);

        let menu_open = self.menu_row.is_some();

        // Keys belong to the search box or the list. A filter control that has
        // taken focus (an open select, a checkbox) keeps its own keys: the raw
        // reads below would otherwise also paste or move the list under it.
        let focus_owned = self.list_focused || self.search_focused;

        let mut action: Option<Action> = None;
        if !dialog_open && !composing {
            if !menu_open && focus_owned {
                let page = (self.visible_rows.saturating_sub(1)).max(1) as isize;
                if raw_key(ui, Key::Up) {
                    self.move_caret(-1, shift);
                }
                if raw_key(ui, Key::Down) {
                    self.move_caret(1, shift);
                }
                if raw_key(ui, Key::PageUp) {
                    self.move_caret(-page, shift);
                }
                if raw_key(ui, Key::PageDown) {
                    self.move_caret(page, shift);
                }

                if raw_key(ui, Key::Delete) && self.list_focused {
                    action = Some(Action::Delete);
                }
                if command_key(ui, 'p') {
                    action = Some(Action::Pin);
                }
                if command_key(ui, 'c') && self.list_focused {
                    action = Some(Action::Copy);
                }
                if command_key(ui, 'e') {
                    action = Some(Action::Edit);
                }
                if command_key(ui, 'a') && self.list_focused {
                    action = Some(Action::SelectAll);
                }
                if command && raw_key(ui, Key::Tab) {
                    // Focus stays where it was: main's tab shortcut never moved
                    // the caret out of the search box.
                    self.cycle_tab(if shift { -1 } else { 1 });
                    ui.request_repaint();
                }

                // The list's IME canvas claims editing keys but has no text of
                // its own; keep Backspace and Space working on the query the
                // way they did when the search box held the keyboard.
                if self.list_focused {
                    if raw_key(ui, Key::Backspace) && self.query.pop().is_some() {
                        self.needs_refresh = true;
                        ui.request_repaint();
                    }
                    if raw_key(ui, Key::Space) && ui.input().text.is_empty() {
                        self.query.push(' ');
                        self.needs_refresh = true;
                        ui.request_repaint();
                    }
                }
            }
        }

        let theme = ui.theme();
        let pad = 10.0;
        let gap = 6.0;
        let band = theme.control_height;
        let available = (height - pad * 2.0 - band * 2.0 - gap * 2.0).max(ROW_HEIGHT);
        // A little over the real row height, so a short list keeps its newest
        // row on the bottom edge instead of clipping the oldest one.
        const ROW_EST: f32 = 48.0;
        let list_height = if self.items.is_empty() {
            available
        } else {
            ((self.items.len() as f32) * ROW_EST).min(available)
        };
        self.visible_rows = ((list_height / ROW_EST).floor() as usize).max(1);

        let (background, accent, muted, warning) =
            (theme.background, theme.accent, theme.muted, theme.warning);

        let tab_options: Vec<(Option<String>, String)> = self
            .tabs
            .iter()
            .map(|tab| (tab.id.clone(), tab.label.clone()))
            .collect();

        let mut hovered = None;
        let mut right_clicked = None;
        let mut double_clicked = None;
        let mut tab_changed = false;
        let mut tab_clicked = false;
        let mut filter_changed = false;
        let mut list_response = None;
        let mut search_response = None;
        let mut other_focus = false;
        let mut menu_alive = false;
        let mut want_list_focus = false;
        let mut list_focus_response = None;
        let mut thumb_requests: Vec<String> = Vec::new();

        let items = &self.items;
        let thumbs = &self.thumbs;
        let selected = &self.selected;
        let menu_row = self.menu_row;
        let loading = self.loading;
        let caret = self.caret;
        let store = Arc::clone(&self.store);

        ui.column()
            .fill()
            .p(pad)
            .gap(gap)
            .justify_end()
            .drag_window()
            .children(|ui| {
                if items.is_empty() {
                    ui.column().h(list_height).justify_center().children(|ui| {
                        ui.text(HINT_WHEN_EMPTY).muted();
                    });
                } else {
                    let list = ui
                        .list(items.len())
                        .row_height(ROW_HEIGHT)
                        .h(list_height)
                        .stick_to_end()
                        .show(|ui, row| {
                            let data = &items[row];
                            let is_selected = selected.contains(&row);
                            let row_background = if is_selected {
                                background.mix(accent, 0.18)
                            } else {
                                background
                            };

                            let (_, response) = ui
                                .row()
                                .fill()
                                .px(8)
                                .gap(8)
                                .items_center()
                                .bg(row_background)
                                .when(!is_selected, |row| row.hover(|style| style.bg(muted)))
                                .children_with_response(|ui| {
                                    if data.kind == ClipKind::Image {
                                        if let Some(bitmap) = thumbs.get(&data.stem) {
                                            ui.image(bitmap).size(34, 34);
                                        } else {
                                            thumb_requests.push(data.stem.clone());
                                            ui.canvas(34, 34).paint(|p| {
                                                p.rounded(
                                                    Rect::new(0.0, 0.0, 34.0, 34.0),
                                                    4.0,
                                                    muted,
                                                );
                                            });
                                        }
                                    }

                                    ui.column().w_fill().gap(1.0).children(|ui| {
                                        if loading && row == caret {
                                            ui.text(LOADING_HINT).text_sm().muted().line_clamp(1);
                                        } else {
                                            text_runs(
                                                ui,
                                                &data.preview,
                                                &data.preview_hits,
                                                false,
                                                data.pinned,
                                                warning,
                                                background,
                                                accent,
                                            );
                                            text_runs(
                                                ui,
                                                &data.meta,
                                                &data.meta_hits,
                                                true,
                                                false,
                                                warning,
                                                background,
                                                accent,
                                            );
                                        }
                                    });
                                });

                            if response.hovered() {
                                hovered = Some(row);
                            }
                            if response.double_clicked() {
                                double_clicked = Some(row);
                            }

                            let right_now = response.secondary_clicked();
                            if right_now {
                                right_clicked = Some(row);
                            }
                            if right_now || menu_row == Some(row) {
                                let editable = store.can_edit(&data.stem);
                                let pinned = data.pinned;
                                let opened = ui
                                    .context_menu(&response)
                                    .children(|ui| {
                                        if ui.menu_item("粘贴  Enter").clicked() {
                                            action = Some(Action::Paste);
                                        }
                                        if ui.menu_item("复制  Ctrl+C").clicked() {
                                            action = Some(Action::Copy);
                                        }
                                        if ui
                                            .menu_item("编辑  Ctrl+E")
                                            .disabled(!editable)
                                            .clicked()
                                        {
                                            action = Some(Action::Edit);
                                        }
                                        if ui
                                            .menu_item(if pinned {
                                                "取消固定  Ctrl+P"
                                            } else {
                                                "固定  Ctrl+P"
                                            })
                                            .clicked()
                                        {
                                            action = Some(Action::Pin);
                                        }
                                        ui.menu_separator();
                                        if ui.menu_item("删除  Del").danger().clicked() {
                                            action = Some(Action::Delete);
                                        }
                                        ui.menu_separator();
                                        if ui.menu_item("全选  Ctrl+A").clicked() {
                                            action = Some(Action::SelectAll);
                                        }
                                    })
                                    .is_some();
                                if opened {
                                    menu_alive = true;
                                }
                            }
                        });
                    list_response = Some(list);
                }

                // The tab strip doubles as a drag handle where it is empty, the
                // way the GDI strip did.
                let (_, tab_row) = ui
                    .row()
                    .w_fill()
                    .drag_window()
                    .children_with_response(|ui| {
                        let tabs = ui.tabs(&mut self.tab, &tab_options).line();
                        if tabs.response().changed() {
                            tab_changed = true;
                        }
                        ui.spacer();
                    });
                // A tab is a button inside the strip, not the strip itself, so a
                // press anywhere over the row is what tells us the tab bar took
                // the keyboard.
                if tab_row.hovered() && ui.input().pressed {
                    tab_clicked = true;
                    other_focus = true;
                }

                ui.row()
                    .w_fill()
                    .h(band)
                    .items_center()
                    .gap(gap)
                    .children(|ui| {
                        // The list's focus target, and its IME host: after a row
                        // click the keyboard belongs to the list, and Chinese
                        // typing starts a composition here before the text lands
                        // in the query below. Zero-sized, so it only gives the
                        // candidate window a place near the search box.
                        list_focus_response = Some(ui.canvas(0, 0).focusable().ime().paint(|_| {}));

                        let response = ui.checkbox(&mut self.chips.in_app, "应用").response();
                        if response.changed() {
                            filter_changed = true;
                        }
                        if response.clicked() {
                            other_focus = true;
                        }

                        let response = ui.checkbox(&mut self.chips.in_title, "标题").response();
                        if response.changed() {
                            filter_changed = true;
                        }
                        if response.clicked() {
                            other_focus = true;
                        }

                        let response = ui
                            .select(&mut self.chips.kind, &KIND_OPTIONS)
                            .small()
                            .w(92)
                            .response();
                        if response.changed() {
                            filter_changed = true;
                        }
                        if response.clicked() {
                            other_focus = true;
                        }

                        let response = ui
                            .select(&mut self.chips.time, &TIME_OPTIONS)
                            .small()
                            .w(96)
                            .response();
                        if response.changed() {
                            filter_changed = true;
                        }
                        if response.clicked() {
                            other_focus = true;
                        }

                        let search = ui
                            .text_input(&mut self.query)
                            .placeholder("搜索内容 · 左侧按钮可筛选")
                            .autofocus();
                        let response = search.response();
                        search_response = Some(response);
                        if response.changed() {
                            filter_changed = true;
                        }

                        if ui.button("?").small().clicked() {
                            // Leave the search as the logical owner: the help
                            // dialog takes real focus while open, and after it
                            // closes the next keystroke should search again.
                            action = Some(Action::Help);
                        }

                        // The zero-sized canvas has no box of its own; give the
                        // candidate window a one-pixel caret at its left edge.
                        if let Some(response) = list_focus_response {
                            if ui.ime_on(&response).is_some() {
                                ui.set_ime_caret(&response, Rect::new(0.0, 0.0, 1.0, band));
                            }
                        }
                    });
            });

        if tab_changed || filter_changed {
            self.needs_refresh = true;
            self.selected.clear();
        }

        // Pointer selection is handled on press so a drag can extend it; the
        // row's `clicked` fires on release, too late to draw the range.
        if action.is_none() {
            let pressed = ui.input().pressed;
            let down = ui.input().down;
            let released = ui.input().released;

            if pressed {
                if let Some(row) = hovered {
                    self.begin_select(row, command, shift);
                    want_list_focus = true;
                }
            }
            if down {
                if let (Some((anchor, keep)), Some(row)) = (self.drag, hovered) {
                    if self.drag_row != Some(row) {
                        self.extend_select(anchor, row, keep);
                    }
                }
            }
            if released {
                self.drag = None;
                self.drag_row = None;
            }
        }

        if let Some(row) = right_clicked {
            if !self.selected.contains(&row) {
                self.selected.clear();
                self.selected.insert(row);
                self.caret = row;
                self.anchor = row;
                self.scroll_to_caret = true;
            }
            self.menu_row = Some(row);
            self.list_focused = true;
        }

        if let Some(row) = double_clicked {
            self.caret = row;
            self.list_focused = true;
            want_list_focus = true;
            action = Some(Action::Paste);
        }

        // The context menu is declared by its row, so it reports whether it is
        // still open. Once it closes by Escape, a choice or an outside press,
        // the row's mark goes too; otherwise it would keep claiming the keys.
        // Focus returns to the list then, not while the menu is still up.
        if menu_row.is_some() && !menu_alive {
            self.menu_row = None;
            if self.list_focused {
                want_list_focus = true;
            }
        }

        // Who owns the keyboard for the next frame: the search box, the list,
        // or a filter control that is still handling its own popup. The raw key
        // reads above consult this before touching the list.
        if let Some(response) = search_response {
            if tab_clicked || filter_changed || tab_changed {
                ui.focus(&response);
                self.search_focused = true;
                self.list_focused = false;
            } else if other_focus {
                self.search_focused = false;
                self.list_focused = false;
            } else if self.list_focused {
                self.search_focused = false;
            } else if response.focused() {
                self.search_focused = true;
            }

            if response.hovered() && ui.input().pressed {
                self.search_focused = true;
                self.list_focused = false;
            }

            // The wheel over the search box scrolls the history, as the Win32
            // popup did; the list is above the pointer, so it never sees this.
            let scroll = ui.input().scroll;
            if response.hovered()
                && scroll != 0.0
                && (self.list_focused || self.search_focused)
                && !dialog_open
                && !menu_open
                && !composing
            {
                let rows = ((scroll.abs() / ROW_HEIGHT).round() as isize).max(1);
                self.move_caret(if scroll > 0.0 { rows } else { -rows }, false);
            }

            if response.submitted() && !composing {
                action = Some(Action::Paste);
            }

            // Enter is read here rather than with the raw keys above: with no
            // text to submit it means paste, but only while the search box or
            // the list owns the keyboard. A select that was tabbed to keeps its
            // own Enter.
            if action.is_none()
                && !dialog_open
                && !composing
                && !menu_open
                && raw_key(ui, Key::Enter)
                && ui.input().text.is_empty()
                && (response.focused() || self.list_focused)
            {
                action = Some(Action::Paste);
            }

            // Typing while the list owns the keyboard: the input is not focused,
            // so no widget has taken the text. Append it here and hand focus
            // back, which is what typing after a row click expects.
            let typed = ui.input().text.clone();
            if !typed.is_empty()
                && !response.focused()
                && (self.list_focused || self.search_focused)
                && !dialog_open
                && !composing
                && !menu_open
            {
                self.query.push_str(&typed);
                self.needs_refresh = true;
                self.list_focused = false;
                self.search_focused = true;
                ui.focus(&response);
                ui.request_repaint();
            }
        }

        // The help dialog's close returned focus to the ? button; put it back
        // in the search box, which is where the Win32 popup always kept it.
        if self.help_was_open && !help_open {
            if let Some(response) = search_response {
                ui.focus(&response);
                self.search_focused = true;
                self.list_focused = false;
            }
        }
        self.help_was_open = help_open;

        // A row click moves the keyboard to the list, where Delete and Ctrl+A
        // mean rows, not characters. Typing in that state appended above and
        // clears `list_focused`, which cancels this.
        if want_list_focus && self.list_focused {
            if let Some(response) = list_focus_response {
                ui.focus(&response);
            }
        }

        if let Some(list) = list_response {
            if self.scroll_to_caret && !self.items.is_empty() {
                ui.scroll_to_row(&list, self.caret.min(self.items.len() - 1));
                self.scroll_to_caret = false;
            }
        }

        self.start_thumb_requests(thumb_requests);

        // Escape is read after everything is declared, so an open menu, select
        // or dialog has already claimed it. Only an unclaimed Escape closes the
        // popup; a context menu that is still open is dismissed on its own.
        if !dialog_open && !composing {
            if ui.key_pressed(Key::Escape) {
                self.close_popup_ui(ui);
                return;
            }
            if menu_open && raw_key(ui, Key::Escape) {
                self.menu_row = None;
            }
        }

        if let Some(action) = action {
            let refocus_list = matches!(action, Action::Pin | Action::SelectAll);
            self.apply_action(action, ui);
            self.menu_row = None;
            if !self.popup_open {
                return;
            }
            if refocus_list && self.list_focused {
                if let Some(response) = list_focus_response {
                    ui.focus(&response);
                }
            }
            ui.request_repaint();
        }

        self.popup_dialogs(ui);
    }

    fn begin_select(&mut self, row: usize, command: bool, shift: bool) {
        self.list_focused = true;

        if shift {
            let first = self.anchor.min(row);
            let last = self.anchor.max(row);
            self.selected.clear();
            self.selected.extend(first..=last);
            self.caret = row;
            self.drag = Some((self.anchor, false));
        } else if command {
            if !self.selected.remove(&row) {
                self.selected.insert(row);
            }
            self.anchor = row;
            self.caret = row;
            self.drag = Some((row, true));
        } else {
            self.selected.clear();
            self.selected.insert(row);
            self.anchor = row;
            self.caret = row;
            self.drag = Some((row, false));
        }

        self.drag_row = Some(row);
        self.scroll_to_caret = true;
    }

    fn extend_select(&mut self, anchor: usize, row: usize, keep: bool) {
        if !keep {
            self.selected.clear();
        }
        let first = anchor.min(row);
        let last = anchor.max(row);
        self.selected.extend(first..=last);
        self.caret = row;
        self.drag_row = Some(row);
        self.scroll_to_caret = true;
        self.list_focused = true;
    }

    fn cycle_tab(&mut self, delta: isize) {
        if self.tabs.len() < 2 {
            return;
        }

        let position = self
            .tabs
            .iter()
            .position(|tab| tab.id == self.tab)
            .unwrap_or(0) as isize;
        let next = (position + delta).rem_euclid(self.tabs.len() as isize) as usize;
        self.tab = self.tabs[next].id.clone();
        self.needs_refresh = true;
        self.selected.clear();
    }

    fn popup_dialogs(&mut self, ui: &mut Ui<'_>) {
        if ui.is_dialog_open("help") {
            let mut close = false;
            ui.dialog("help").title("ClipPlus 搜索").children(|ui| {
                ui.scroll().w_fill().h(360).children(|ui| {
                    ui.text(HELP_TEXT).text_sm();
                });
                ui.row().justify_end().children(|ui| {
                    if ui.button("关闭").primary().clicked() {
                        close = true;
                    }
                });
            });
            if close {
                ui.close_dialog("help");
            }
        }

        if ui.is_dialog_open("delete") {
            let stems = self.delete_stems.clone();
            let count = stems.len();
            let mut cancel = false;
            let mut confirm = false;

            ui.dialog("delete").title("ClipPlus 删除").children(|ui| {
                ui.text(format!(
                    "删除选中的 {count} 条记录？\n\n\
                     同步目录里的记录会一起删掉，其他机器同步之后也会跟着消失，删了找不回来。\n\n\
                     别的机器当月那份只能先记个「已删」的空标记（一样马上看不见），由那台机器自己清。"
                ));
                ui.row().w_fill().justify_end().gap(8).children(|ui| {
                    if ui.button("取消").clicked() {
                        cancel = true;
                    }
                    if ui.button("删除").danger().clicked() {
                        confirm = true;
                    }
                });
            });

            if cancel {
                ui.close_dialog("delete");
                self.delete_stems.clear();
            }
            if confirm {
                ui.close_dialog("delete");
                let (deleted, marked) = self.store.delete_selected(&stems);
                log::info(&format!(
                    "{deleted} clip(s) deleted by hand, {marked} tombstoned"
                ));
                self.delete_stems.clear();
                self.menu_row = None;

                let caret = self.caret;
                self.refresh(true);
                if !self.items.is_empty() {
                    self.select_row(caret.min(self.items.len() - 1));
                }
                ui.request_repaint();
            }
        }
    }
}

/// One text line of a row, with the search hits marked in place. `meta` is the
/// smaller second line; `pinned` prefixes the star the GDI row drew in its own
/// column.
#[allow(clippy::too_many_arguments)]
fn text_runs(
    ui: &mut Ui<'_>,
    text: &str,
    hits: &[(usize, usize)],
    meta: bool,
    pinned: bool,
    mark: Color,
    on_mark: Color,
    accent: Color,
) {
    let paragraph = ui.rich_text::<()>(|t| {
        if pinned {
            t.text("★ ").text_color(accent);
        }

        let mut last = 0;
        for &(start, end) in hits {
            if start < last
                || end > text.len()
                || start >= end
                || !text.is_char_boundary(start)
                || !text.is_char_boundary(end)
            {
                continue;
            }

            let before = &text[last..start];
            if !before.is_empty() {
                if meta {
                    t.text(before).muted();
                } else {
                    t.text(before);
                }
            }
            t.text(&text[start..end]).bg(mark).text_color(on_mark);
            last = end;
        }

        let rest = &text[last..];
        if !rest.is_empty() {
            if meta {
                t.text(rest).muted();
            } else {
                t.text(rest);
            }
        }
    });

    let paragraph = if meta { paragraph.text_sm() } else { paragraph };
    paragraph.line_clamp(1);
}

fn raw_key(ui: &Ui<'_>, key: Key) -> bool {
    ui.input().keys.contains(&key)
}
