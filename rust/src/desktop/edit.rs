//! The clip editor: one multiline field, Ctrl+Enter saves, Esc cancels.

use cpui::{Key, Ui};

use super::Desktop;
use crate::log;

impl Desktop {
    pub(super) fn edit_ui(&mut self, ui: &mut Ui<'_>) {
        if std::mem::take(&mut self.edit_focus_pending) {
            ui.focus_window();
            super::take_foreground("ClipPlus 编辑");
        }

        let composing = !ui.input().preedit.is_empty();

        if !composing {
            if ui.input().keys.contains(&Key::Escape) {
                self.cancel_edit(ui);
                return;
            }
            if ui.input().command && ui.input().keys.contains(&Key::Enter) {
                self.save_edit(ui);
                if self.edit.is_none() {
                    return;
                }
                ui.request_repaint();
            }
        }

        let theme = ui.theme();
        // A larger system text size makes the fixed eight rows taller than the
        // default window; a few fewer rows keep the buttons on screen, and the
        // field scrolls its own text.
        let rows = if theme.font_size > super::UI_FONT_SIZE * 1.3 {
            5
        } else {
            8
        };
        let mut save = false;
        let mut cancel = false;

        {
            let Some(edit) = self.edit.as_mut() else {
                ui.close_window();
                return;
            };

            ui.column().fill().p(12).gap(8).children(|ui| {
                if let Some(error) = edit.error.as_deref() {
                    ui.text(error).text_color(theme.danger);
                }

                ui.text_input(&mut edit.text)
                    .multiline(rows)
                    .w_fill()
                    .autofocus();

                ui.spacer();
                ui.text("Ctrl+Enter 保存 · Esc 取消").text_sm().muted();

                ui.row().w_fill().justify_end().gap(8).children(|ui| {
                    if ui.button("取消").clicked() {
                        cancel = true;
                    }
                    if ui.button("保存").primary().clicked() {
                        save = true;
                    }
                });
            });
        }

        if cancel {
            self.cancel_edit(ui);
        }
        if save {
            self.save_edit(ui);
            ui.request_repaint();
        }
    }

    fn cancel_edit(&mut self, ui: &mut Ui<'_>) {
        self.edit = None;
        self.modal = false;
        if self.popup_open {
            self.popup_search_focus_pending = true;
        }
        ui.close_window();
    }

    fn save_edit(&mut self, ui: &mut Ui<'_>) {
        let Some(edit) = self.edit.as_ref() else {
            return;
        };
        let stem = edit.stem.clone();
        let text = edit.text.clone();

        match self.store.edit_text(&stem, &text) {
            Ok(()) => {
                log::info(&format!("saved an edit to {stem}"));
                self.edit = None;
                self.modal = false;
                if self.popup_open {
                    self.popup_search_focus_pending = true;
                }
                ui.close_window();

                let caret = self.caret;
                self.refresh(true);
                if let Some(position) = self.items.iter().position(|item| item.stem == stem) {
                    self.select_row(position);
                } else if !self.items.is_empty() {
                    self.select_row(caret.min(self.items.len() - 1));
                }
            }
            Err(reason) => {
                if let Some(edit) = self.edit.as_mut() {
                    edit.error = Some(reason);
                }
            }
        }
    }
}
