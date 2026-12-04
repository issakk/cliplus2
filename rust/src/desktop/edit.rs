//! The clip editor: one multiline field, Ctrl+Enter saves, Esc cancels.

use cpui::{Key, Ui};

use super::Desktop;
use crate::log;

impl Desktop {
    pub(super) fn edit_ui(&mut self, ui: &mut Ui<'_>) {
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
                    .multiline(10)
                    .w_fill()
                    .autofocus();

                ui.row().w_fill().gap(8).children(|ui| {
                    ui.text("Ctrl+Enter 保存 · Esc 取消").text_sm().muted();
                    ui.spacer();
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
