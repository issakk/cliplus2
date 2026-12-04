//! The history popup: bottom-up list, filters, tabs and the search box.

use std::sync::Arc;

use cpui::{Color, Font, IconName, Key, Rect, Shortcut, Theme, Ui};

use super::{
    command_key, Action, Desktop, HELP_TEXT, HINT_WHEN_EMPTY, KIND_OPTIONS, LOADING_HINT,
    ROW_HEIGHT, TIME_OPTIONS,
};
use crate::clip::ClipKind;
use crate::log;

impl Desktop {
    pub(super) fn popup_ui(&mut self, ui: &mut Ui<'_>) {
        let focus_search = std::mem::take(&mut self.popup_search_focus_pending);
        let mut want_search_focus = focus_search;
        if std::mem::take(&mut self.popup_focus_pending) || focus_search {
            // A hotkey can summon a window into the foreground of another app;
            // winit's create is not dependable about activation there. The same
            // call brings the popup back after its editor closes.
            ui.focus_window();
            super::take_foreground("ClipPlus");
        }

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

        // The Win32 popup wrote the layout when a move or stretch ended, not
        // when a row was clicked. Compare the release layout with the one from
        // the press so only a real move or resize is persisted.
        let layout = match (self.popup_position, self.popup_size) {
            (Some(position), Some(size)) => Some((position, size)),
            _ => None,
        };
        if ui.input().pressed {
            self.popup_press_layout = layout;
        }
        if ui.input().released {
            if let (Some(before), Some(after)) = (self.popup_press_layout.take(), layout) {
                if before != after {
                    crate::remember_popup_layout(after.0, after.1);
                }
            }
        }

        if self.needs_refresh || self.query != self.seen_query {
            self.refresh(true);
        }

        let help_open = ui.is_dialog_open("help");
        let delete_open = ui.is_dialog_open("delete");
        let dialog_open = help_open || delete_open;
        self.popup_dialog_open = dialog_open;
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
                let page = page_rows(self.visible_rows);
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
                // As in the Win32 popup, Ctrl+C means the selected records even
                // while the search box has the caret; Ctrl+A is the one that
                // stays with the text there.
                if command_key(ui, 'c') {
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
                // way the Win32 list forwarded its WM_CHAR. Printable input is
                // appended where the search box is declared.
                if self.list_focused {
                    if raw_key(ui, Key::Backspace) {
                        let _ = self.query.pop();
                        self.needs_refresh = true;
                        want_search_focus = true;
                        ui.request_repaint();
                    }
                    if raw_key(ui, Key::Space) && ui.input().text.is_empty() {
                        self.query.push(' ');
                        self.needs_refresh = true;
                        want_search_focus = true;
                        ui.request_repaint();
                    }
                }
            }
        }

        let theme = ui.theme();
        let pad = theme.spacing * 1.5;
        let gap = theme.spacing * 0.75;
        let control_pad = theme.spacing;
        let preview_font = ui.font_system().metrics(Font::ui(theme.font_size));
        let meta_font = ui.font_system().metrics(Font::ui(theme.font_size_sm));
        let content_height = (preview_font.ascent + preview_font.descent).ceil()
            + (meta_font.ascent + meta_font.descent).ceil()
            + gap * 1.25;
        let (row_height, row_step) = popup_row_heights(&theme, content_height);
        let chrome_height = popup_chrome_height(&theme);
        let available = (height - chrome_height).max(0.0);
        let (list_height, visible_rows) = list_layout(self.items.len(), available, row_step);
        self.visible_rows = visible_rows;
        let thumb = (row_step - gap * 2.0).min(52.0);
        let kind_width = (theme.font_size_sm * 5.0 + theme.spacing * 4.0).max(104.0);
        let time_width = kind_width;

        // Search has its own row. Only the filter controls set the minimum
        // width; optional key caps must never force a wider popup.
        let wanted_width = (pad * 2.0
            + control_pad * 2.0
            + 2.0
            + 2.0 * (theme.font_size_sm * 2.0 + theme.spacing * 2.5 + 2.0)
            + kind_width
            + time_width
            + 2.0 * (theme.font_size_sm + 2.0 + gap * 0.5)
            + gap * 4.0)
            .max(super::POPUP_MIN_WIDTH);
        let wanted_height = (chrome_height + row_step * 2.0).max(super::POPUP_MIN_HEIGHT);
        if let Some((x, y)) = ui.window_position() {
            let scale = ui.scale_factor() as f64;
            let anchor = crate::win::POINT {
                x: (x as f64 * scale).round() as i32,
                y: (y as f64 * scale).round() as i32,
            };
            let area = crate::win::work_area_at(anchor);
            let max_width = (((area.right - area.left) as f64) / scale).floor() as f32;
            let max_height = (((area.bottom - area.top) as f64) / scale).floor() as f32;
            let target_width = width.max(wanted_width).min(max_width).ceil();
            let target_height = height.max(wanted_height).min(max_height).ceil();
            if (target_width - width).abs() > 2.0 || (target_height - height).abs() > 2.0 {
                ui.set_window_size(target_width, target_height);
                let left = (area.left as f64 / scale) as f32;
                let top = (area.top as f64 / scale) as f32;
                let right = (area.right as f64 / scale) as f32;
                let bottom = (area.bottom as f64 / scale) as f32;
                let nx = x.clamp(left, (right - target_width).max(left));
                let ny = y.clamp(top, (bottom - target_height).max(top));
                if (nx - x).abs() > 2.0 || (ny - y).abs() > 2.0 {
                    ui.set_window_position(nx, ny);
                }
            }
        }

        let (accent, muted, warning) = (theme.accent, theme.muted, theme.warning);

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
        let mut filter_control_changed = false;
        let mut list_response = None;
        let mut search_response = None;
        let mut search_group_hovered = false;
        let mut other_focus = false;
        let mut menu_alive = false;
        let mut want_list_focus = false;
        let mut list_focus_response = None;
        let mut thumb_requests: Vec<String> = Vec::new();

        let items = &self.items;
        let thumbs = &self.thumbs;
        let selected = &self.selected;
        let menu_row = self.menu_row;
        let loading_stems = &self.loading_stems;
        let store = Arc::clone(&self.store);

        ui.column()
            .fill()
            .p(pad)
            .gap(gap)
            .justify_end()
            .drag_window()
            .children(|ui| {
                if items.is_empty() {
                    ui.column().w_fill().h(list_height).children(|ui| {
                        let empty = ui
                            .empty(HINT_WHEN_EMPTY)
                            .description("换个关键词，或复制一些内容");
                        if list_height
                            >= theme.spacing * 10.0
                                + 40.0
                                + theme.font_size_heading
                                + theme.font_size_sm
                        {
                            drop(empty.icon(IconName::Search));
                        }
                    });
                } else {
                    let list = ui
                        .list(items.len())
                        .row_height(row_height)
                        .h(list_height)
                        .stick_to_end()
                        .show(|ui, row| {
                            let data = &items[row];
                            let is_selected = selected.contains(&row);
                            let row_background = if is_selected {
                                theme.surface.mix(accent, 0.18)
                            } else {
                                theme.surface
                            };

                            let (_, response) = ui
                                .row()
                                .fill()
                                .px(theme.spacing)
                                .py(gap * 0.5)
                                .gap(theme.spacing)
                                .items_center()
                                .bg(row_background)
                                .rounded_md()
                                .when(!is_selected, |row| row.hover(|style| style.bg(muted)))
                                .children_with_response(|ui| {
                                    let bitmap = if data.kind == ClipKind::Image {
                                        thumbs.get(&data.stem)
                                    } else {
                                        None
                                    };
                                    if let Some(bitmap) = bitmap {
                                        ui.image(bitmap).size(thumb, thumb);
                                    } else {
                                        if data.kind == ClipKind::Image {
                                            thumb_requests.push(data.stem.clone());
                                        }
                                        ui.row()
                                            .size(thumb, thumb)
                                            .bg_muted()
                                            .rounded_md()
                                            .center()
                                            .children(|ui| {
                                                let icon = match data.kind {
                                                    ClipKind::Text => IconName::Text,
                                                    ClipKind::Image => IconName::Image,
                                                    ClipKind::Files => IconName::Files,
                                                };
                                                ui.icon(icon).text_color(theme.muted_foreground);
                                            });
                                    }

                                    ui.column().w_fill().gap(gap * 0.25).children(|ui| {
                                        if loading_stems.contains(&data.stem) {
                                            ui.row().w_fill().gap(gap).children(|ui| {
                                                ui.spinner();
                                                ui.text(LOADING_HINT).muted().truncate();
                                            });
                                        } else {
                                            text_runs(
                                                ui,
                                                &data.preview,
                                                &data.preview_hits,
                                                false,
                                                data.pinned,
                                                warning,
                                                theme.warning_foreground,
                                                accent,
                                            );
                                        }
                                        text_runs(
                                            ui,
                                            &data.meta,
                                            &data.meta_hits,
                                            true,
                                            false,
                                            warning,
                                            theme.warning_foreground,
                                            accent,
                                        );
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
                                        if ui
                                            .menu_item("粘贴")
                                            .icon(IconName::Clipboard)
                                            .shortcut(Shortcut::new(Key::Enter))
                                            .clicked()
                                        {
                                            action = Some(Action::Paste);
                                        }
                                        if ui
                                            .menu_item("复制")
                                            .icon(IconName::Copy)
                                            .shortcut(Shortcut::command('c'))
                                            .clicked()
                                        {
                                            action = Some(Action::Copy);
                                        }
                                        if ui
                                            .menu_item("编辑")
                                            .icon(IconName::Edit)
                                            .shortcut(Shortcut::command('e'))
                                            .disabled(!editable)
                                            .clicked()
                                        {
                                            action = Some(Action::Edit);
                                        }
                                        if ui
                                            .menu_item(if pinned {
                                                "取消固定"
                                            } else {
                                                "固定"
                                            })
                                            .icon(IconName::Pin)
                                            .shortcut(Shortcut::command('p'))
                                            .clicked()
                                        {
                                            action = Some(Action::Pin);
                                        }
                                        ui.menu_separator();
                                        if ui
                                            .menu_item("删除")
                                            .icon(IconName::Trash)
                                            .shortcut(Shortcut::new(Key::Delete))
                                            .danger()
                                            .clicked()
                                        {
                                            action = Some(Action::Delete);
                                        }
                                        ui.menu_separator();
                                        if ui
                                            .menu_item("全选")
                                            .icon(IconName::List)
                                            .shortcut(Shortcut::command('a'))
                                            .clicked()
                                        {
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

                ui.separator();
                // Empty space beside the native tabs remains a drag handle.
                let (_, tab_row) = ui
                    .row()
                    .w_fill()
                    .drag_window()
                    .children_with_response(|ui| {
                        let response = ui.tabs(&mut self.tab, &tab_options).response();
                        tab_changed |= response.changed();
                        other_focus |= response.focused();
                        ui.spacer();
                    });
                // A tab is a button inside the strip, not the strip itself, so a
                // press anywhere over the row is what tells us the tab bar took
                // the keyboard.
                if tab_row.hovered() && ui.input().pressed {
                    tab_clicked = true;
                    other_focus = true;
                }

                ui.card().p(control_pad).gap(gap).children(|ui| {
                    ui.row()
                        .w_fill()
                        .h(theme.control_height_sm)
                        .gap(gap)
                        .children(|ui| {
                            let response = ui
                                .toggle(&mut self.chips.in_app, "应用")
                                .small()
                                .outline()
                                .tooltip("同时搜索来源程序；下次打开仍保留")
                                .response();
                            filter_control_changed |= response.changed();
                            other_focus |= response.focused();

                            let response = ui
                                .toggle(&mut self.chips.in_title, "标题")
                                .small()
                                .outline()
                                .tooltip("同时搜索复制时的窗口标题；下次打开仍保留")
                                .response();
                            filter_control_changed |= response.changed();
                            other_focus |= response.focused();
                            ui.spacer();

                            ui.row().gap(gap * 0.5).children(|ui| {
                                ui.icon(IconName::Filter)
                                    .size(theme.font_size_sm + 2.0)
                                    .text_color(theme.muted_foreground)
                                    .tooltip("记录类型");
                                let response = ui
                                    .select(&mut self.chips.kind, &KIND_OPTIONS)
                                    .small()
                                    .w(kind_width)
                                    .response();
                                filter_control_changed |= response.changed();
                                other_focus |= response.focused() || response.clicked();
                            });
                            ui.row().gap(gap * 0.5).children(|ui| {
                                ui.icon(IconName::Clock)
                                    .size(theme.font_size_sm + 2.0)
                                    .text_color(theme.muted_foreground)
                                    .tooltip("记录时间");
                                let response = ui
                                    .select(&mut self.chips.time, &TIME_OPTIONS)
                                    .small()
                                    .w(time_width)
                                    .response();
                                filter_control_changed |= response.changed();
                                other_focus |= response.focused() || response.clicked();
                            });
                        });

                    ui.row()
                        .w_fill()
                        .h(theme.control_height)
                        .gap(gap)
                        .children(|ui| {
                            let show_hints = ui.available_width()
                                >= theme.font_size * 26.0 + theme.spacing * 10.0;
                            let (_, search_field) = ui
                                .row()
                                .w_fill()
                                .h(theme.control_height)
                                .children_with_response(|ui| {
                                    // Keep the list's IME host immediately beside search.
                                    list_focus_response =
                                        Some(ui.canvas(0, 0).focusable().ime().paint(|_| {}));
                                    let response = ui
                                        .text_input(&mut self.query)
                                        .placeholder("搜索内容")
                                        .icon(IconName::Search)
                                        .clearable()
                                        .autofocus()
                                        .response();
                                    search_response = Some(response);
                                    filter_changed |= response.changed();
                                });
                            // Icons and the clear button are separate widgets;
                            // wheel and press over any of them belong to search.
                            search_group_hovered = search_field.hovered();

                            if ui
                                .button("搜索帮助")
                                .icon(IconName::Help)
                                .icon_only()
                                .ghost()
                                .tooltip("搜索语法与筛选说明")
                                .clicked()
                            {
                                action = Some(Action::Help);
                            }
                            if show_hints {
                                ui.row().gap(gap * 0.5).text_sm().muted().children(|ui| {
                                    ui.kbd("Enter");
                                    ui.text("粘贴");
                                    ui.kbd("Esc");
                                    ui.text("关闭");
                                });
                            }
                            if let Some(response) = list_focus_response {
                                if ui.ime_on(&response).is_some() {
                                    ui.set_ime_caret(
                                        &response,
                                        Rect::new(0.0, 0.0, 1.0, theme.control_height),
                                    );
                                }
                            }
                        });
                });
            });

        filter_changed |= filter_control_changed;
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
            // A control picked with the pointer hands the keyboard back to the
            // search box. Reached with Tab, it keeps the keyboard so Space and
            // the arrow keys keep working on it.
            // Native toggles and menu choices activate on release, not press.
            let pointer_choice = (filter_control_changed || tab_changed) && ui.input().released;
            if tab_clicked || pointer_choice {
                ui.focus(&response);
                self.search_focused = true;
                self.list_focused = false;
            } else if other_focus {
                self.search_focused = false;
                self.list_focused = false;
            } else if self.list_focused {
                self.search_focused = false;
            } else {
                self.search_focused = response.focused();
            }

            if search_group_hovered && ui.input().pressed {
                self.search_focused = true;
                self.list_focused = false;
            }

            // The wheel over the search box scrolls the history, as the Win32
            // popup did; the list is above the pointer, so it never sees this.
            let scroll = ui.input().scroll;
            if search_group_hovered
                && scroll != 0.0
                && (self.list_focused || self.search_focused)
                && !dialog_open
                && !menu_open
                && !composing
            {
                let rows = ((scroll.abs() / row_step).round() as isize).max(1);
                self.move_caret(if scroll > 0.0 { rows } else { -rows }, false);
                ui.request_repaint();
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
            // The question could have been answered while another app held
            // the foreground; take it back with the keyboard.
            ui.focus_window();
            super::take_foreground("ClipPlus");
            if let Some(response) = search_response {
                ui.focus(&response);
                self.search_focused = true;
                self.list_focused = false;
            }
        }
        self.help_was_open = help_open;

        // A delete confirmation returns the keyboard to the search box too,
        // as the message box it replaced did.
        if self.delete_was_open && !delete_open {
            // Esc or a scrim click dismissed the question; that is a cancel,
            // and the stems it was about must not linger for the next one.
            self.delete_stems.clear();
            ui.focus_window();
            super::take_foreground("ClipPlus");
            want_search_focus = true;
        }
        self.delete_was_open = delete_open;

        // Typing in the list's half belongs in the query; Backspace and Space
        // hand the keyboard back the way the Win32 list forwarded its WM_CHAR.
        if want_search_focus {
            if let Some(response) = search_response {
                ui.focus(&response);
                self.search_focused = true;
                self.list_focused = false;
            }
        }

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
            if menu_open {
                // Escape belongs to the open row menu first; the popup stays
                // under it, as it did when Win32 tracked the menu itself.
                if raw_key(ui, Key::Escape) {
                    self.menu_row = None;
                }
            } else if ui.key_pressed(Key::Escape) {
                self.close_popup_ui(ui);
                return;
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
        // A dialog lives inside the popup, which can be at its three-row
        // minimum, so its scroll boxes take the window's height, not a fixed one.
        let window_height = ui.window_size().1;
        let text_height = (window_height - 150.0).clamp(100.0, 360.0);
        // The delete question is a few lines; a scroll as tall as the help
        // box would leave a hole under it.
        let question_height = text_height.min(200.0);

        if ui.is_dialog_open("help") {
            let mut close = false;
            ui.dialog("help").title("ClipPlus 搜索").children(|ui| {
                ui.scroll().w_fill().h(text_height).children(|ui| {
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
                ui.scroll().w_fill().h(question_height).children(|ui| {
                    ui.text(format!(
                        "删除选中的 {count} 条记录？\n\n\
                         同步目录里的记录会一起删掉，其他机器同步之后也会跟着消失，删了找不回来。\n\n\
                         别的机器当月那份只能先记个「已删」的空标记（一样马上看不见），由那台机器自己清。"
                    ));
                });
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

/// `List` grows one text line itself; reserve the second line and actual
/// glyph extents here. Even heights preserve its native rounding.
fn popup_row_heights(theme: &Theme, content_height: f32) -> (f32, f32) {
    let base = theme.with_text_scale(1.0);
    let row_height = ((ROW_HEIGHT + theme.font_size_sm - base.font_size_sm) / 2.0).ceil() * 2.0;
    let native_growth = theme.row_height - base.row_height;
    let painted = ((row_height + native_growth).max(content_height) / 2.0).ceil() * 2.0;
    (painted - native_growth, painted)
}

/// List / separator / tabs / card: three outer gaps, and two controls plus
/// one gap inside the card. Match its explicit one-spacing padding and border.
fn popup_chrome_height(theme: &Theme) -> f32 {
    let gap = theme.spacing * 0.75;
    let outer_pad = theme.spacing * 1.5;
    let card_height =
        theme.spacing * 2.0 + 2.0 + theme.control_height_sm + gap + theme.control_height;
    outer_pad * 2.0 + gap * 3.0 + 1.0 + theme.control_height + card_height
}

/// The list is as tall as the rows it holds, up to the space between the tab
/// strip and the top padding. An empty list keeps the whole space so the hint
/// does not sit under the search box.
fn list_layout(items: usize, available: f32, row_step: f32) -> (f32, usize) {
    let height = if items == 0 {
        available
    } else {
        ((items as f32) * row_step).min(available)
    };
    (height, ((height / row_step).floor() as usize).max(1))
}

/// A page keeps one row of overlap, so a jump never lands blind.
fn page_rows(visible: usize) -> isize {
    visible.saturating_sub(1).max(1) as isize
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
    paragraph.truncate();
}

fn raw_key(ui: &Ui<'_>, key: Key) -> bool {
    ui.input().keys.contains(&key)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings;

    #[test]
    fn native_controls_leave_history_room_at_the_original_minimum() {
        let theme = Theme::dark().with_font_size(super::super::UI_FONT_SIZE);
        let (_, row_step) = popup_row_heights(&theme, 45.0);
        assert_eq!(row_step, ROW_HEIGHT);
        let available = super::super::POPUP_MIN_HEIGHT - popup_chrome_height(&theme);
        assert!(available >= row_step * 2.0);
        assert!(list_layout(300, available, row_step).1 >= 2);
    }

    #[test]
    fn two_line_rows_and_short_lists_follow_accessibility_text_size() {
        let base = Theme::dark().with_font_size(super::super::UI_FONT_SIZE);
        for scale in [1.0, 1.25, 1.5, 2.0, 3.0] {
            let theme = base.with_text_scale(scale);
            let content_height = (theme.font_size * 4.0 / 3.0).ceil()
                + (theme.font_size_sm * 4.0 / 3.0).ceil()
                + theme.spacing * 0.75 * 1.25;
            let (row_height, row_step) = popup_row_heights(&theme, content_height);
            assert!(row_step >= content_height);
            assert_eq!(row_height % 2.0, 0.0);
            assert_eq!(row_step - row_height, theme.row_height - base.row_height);
            assert!(
                row_step
                    >= ROW_HEIGHT + theme.font_size - base.font_size + theme.font_size_sm
                        - base.font_size_sm
            );
            let chrome = popup_chrome_height(&theme);
            let window_height = (chrome + row_step * 2.0).max(super::super::POPUP_MIN_HEIGHT);
            let (height, rows) = list_layout(2, window_height - chrome, row_step);
            assert_eq!(height, row_step * 2.0);
            assert_eq!(rows, 2);
            assert!(height + chrome <= window_height);
        }
    }

    #[test]
    fn custom_font_sizes_keep_both_lines_and_the_dock_in_budget() {
        for size in [
            settings::MIN_UI_FONT_SIZE,
            15,
            22,
            settings::MAX_UI_FONT_SIZE,
        ] {
            let base = Theme::dark().with_font_size(size as f32);
            for scale in [1.0, 1.5, 2.0, 3.0] {
                let theme = base.with_text_scale(scale);
                let content = (theme.font_size * 4.0 / 3.0).ceil()
                    + (theme.font_size_sm * 4.0 / 3.0).ceil()
                    + theme.spacing * 0.75 * 1.25;
                let (declared, painted) = popup_row_heights(&theme, content);
                assert!(painted >= content);
                assert_eq!(painted - declared, theme.row_height - base.row_height);
                let chrome = popup_chrome_height(&theme);
                let window = (chrome + painted * 2.0).max(super::super::POPUP_MIN_HEIGHT);
                let (list, rows) = list_layout(2, window - chrome, painted);
                assert_eq!(rows, 2);
                assert!(list + chrome <= window);
            }
        }
    }

    #[test]
    fn the_list_is_as_tall_as_the_rows_it_holds() {
        // Three rows of space, five clips: three rows shown.
        assert_eq!(list_layout(5, 138.0, 46.0), (138.0, 3));
        // Two clips in the same space: the list shrinks to them, so the newest one
        // is still the row next to the search box.
        assert_eq!(list_layout(2, 138.0, 46.0), (92.0, 2));
        // Nothing matched: the area stays, an empty list is not a broken one.
        assert_eq!(list_layout(0, 138.0, 46.0), (138.0, 3));
        // Squeezed to nothing: one row is still placed rather than zero.
        assert_eq!(list_layout(4, 0.0, 46.0), (0.0, 1));
    }

    #[test]
    fn a_page_is_one_row_short_of_what_fits() {
        assert_eq!(page_rows(8), 7);
        assert_eq!(page_rows(3), 2);
        // The minimum window still has somewhere to go.
        assert_eq!(page_rows(1), 1);
    }
}
