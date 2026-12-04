//! The clip editor: one multiline field, Ctrl+Enter saves, Esc cancels.

use cpui::{Font, IconName, Key, Theme, Ui};

use super::Desktop;
use crate::{log, win};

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
        let body = ui.font_system().metrics(Font::ui(theme.font_size));
        let heading = ui.font_system().metrics(Font::ui(theme.font_size_heading));
        let line_height = (body.ascent + body.descent).ceil();
        let heading_height = (heading.ascent + heading.descent).ceil();
        let window_height = ui.window_size().1;
        let has_error = self.edit.as_ref().is_some_and(|edit| edit.error.is_some());
        grow_editor_for_fonts(
            ui,
            theme.font_size * 5.0 + theme.spacing * 14.0,
            editor_minimum_height(&theme, line_height, heading_height, has_error),
        );
        let mut save = false;
        let mut cancel = false;

        {
            let Some(edit) = self.edit.as_mut() else {
                ui.close_window();
                return;
            };
            let (rows, error_height) = editor_layout(
                window_height,
                &theme,
                line_height,
                heading_height,
                edit.error.is_some(),
            );

            ui.column()
                .fill()
                .p(theme.spacing * 2.0)
                .gap(theme.spacing)
                .children(|ui| {
                    ui.row().gap(theme.spacing).children(|ui| {
                        ui.icon(IconName::Edit).text_color(theme.muted_foreground);
                        ui.heading("编辑记录");
                    });
                    ui.card().fill().p(theme.spacing * 1.5).children(|ui| {
                        ui.text_input(&mut edit.text)
                            .multiline(rows)
                            .w_fill()
                            .autofocus();
                    });
                    if let Some(error) = edit.error.as_deref() {
                        ui.scroll().w_fill().h(error_height).children(|ui| {
                            ui.alert(error).danger();
                        });
                    }
                    ui.row()
                        .w_fill()
                        .h(theme.control_height)
                        .gap(theme.spacing)
                        .children(|ui| {
                            if ui.available_width() >= theme.font_size * 26.0 + theme.spacing * 6.0
                            {
                                ui.row()
                                    .gap(theme.spacing * 0.5)
                                    .text_sm()
                                    .muted()
                                    .children(|ui| {
                                        ui.kbd("Ctrl+Enter");
                                        ui.text("保存");
                                        ui.kbd("Esc");
                                        ui.text("取消");
                                    });
                            }
                            ui.spacer();
                            if ui.button("取消").outline().tooltip("Esc 取消").clicked() {
                                cancel = true;
                            }
                            if ui
                                .button("保存")
                                .primary()
                                .icon(IconName::Save)
                                .tooltip("Ctrl+Enter 保存")
                                .clicked()
                            {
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

/// Enlarge only when the configured font needs it, keeping the whole decorated
/// window on its monitor. The platform bounds already include the title bar.
fn grow_editor_for_fonts(ui: &mut Ui<'_>, minimum_width: f32, minimum_height: f32) {
    let (width, height) = ui.window_size();
    if minimum_width <= width + 2.0 && minimum_height <= height + 2.0 {
        return;
    }
    let Some((x, y)) = ui.window_position() else {
        return;
    };
    let scale = ui.scale_factor() as f64;
    let anchor = win::POINT {
        x: (x as f64 * scale).round() as i32,
        y: (y as f64 * scale).round() as i32,
    };
    let area = win::work_area_at(anchor);
    let hwnd = win::find_own_visible_window("ClipPlus 编辑");
    let mut outer = win::RECT::default();
    let frame = if hwnd != 0 && unsafe { win::GetWindowRect(hwnd, &mut outer) } != 0 {
        win::client_size(hwnd)
            .map(|(w, h)| {
                (
                    (outer.right - outer.left - w).max(0),
                    (outer.bottom - outer.top - h).max(0),
                )
            })
            .unwrap_or_default()
    } else {
        (0, 0)
    };
    let frame_width = (frame.0 as f64 / scale) as f32;
    let frame_height = (frame.1 as f64 / scale) as f32;
    let max_width = ((area.right - area.left) as f64 / scale) as f32 - frame_width;
    let max_height = ((area.bottom - area.top) as f64 / scale) as f32 - frame_height;
    // Never ask the OS to shrink past its existing minimum size.
    let target_width = minimum_width.min(max_width.floor()).max(width).ceil();
    let target_height = minimum_height.min(max_height.floor()).max(height).ceil();
    if target_width > width + 2.0 || target_height > height + 2.0 {
        ui.set_window_size(target_width, target_height);
        let left = (area.left as f64 / scale) as f32;
        let top = (area.top as f64 / scale) as f32;
        let right = (area.right as f64 / scale) as f32;
        let bottom = (area.bottom as f64 / scale) as f32;
        let nx = x.clamp(left, (right - target_width - frame_width).max(left));
        let ny = y.clamp(top, (bottom - target_height - frame_height).max(top));
        if (nx - x).abs() > 2.0 || (ny - y).abs() > 2.0 {
            ui.set_window_position(nx, ny);
        }
    }
}

fn editor_minimum_height(theme: &Theme, line: f32, heading: f32, has_error: bool) -> f32 {
    let chrome = theme.spacing * 9.0 + heading + theme.control_height + 2.0;
    let first_row = line + 2.0 * ((theme.control_height - line) / 2.0).max(2.0);
    chrome
        + first_row
        + if has_error {
            theme.spacing + theme.control_height
        } else {
            0.0
        }
}

/// Match CPUI's multiline height: first glyph line plus native padding,
/// then 1.5-em baseline advances. A bounded error scroll never hides Save.
fn editor_layout(
    height: f32,
    theme: &Theme,
    line: f32,
    heading: f32,
    has_error: bool,
) -> (u32, f32) {
    let gap = theme.spacing;
    let chrome = gap * 4.0 + heading + theme.control_height + gap * 2.0 + gap * 3.0 + 2.0;
    let first_row = line + 2.0 * ((theme.control_height - line) / 2.0).max(2.0);
    let advance = (theme.font_size * 1.5).max(line).round().max(1.0);
    let error_height = if has_error {
        (height - chrome - gap - first_row).clamp(0.0, theme.control_height * 2.0)
    } else {
        0.0
    };
    let available = height - chrome - error_height - if has_error { gap } else { 0.0 };
    let rows = 1 + ((available - first_row) / advance).floor().max(0.0) as u32;
    (rows, error_height)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_uses_the_window_height_instead_of_fixed_eight_rows() {
        let theme = Theme::dark().with_font_size(super::super::UI_FONT_SIZE);
        assert_eq!(editor_layout(400.0, &theme, 20.0, 26.0, false), (11, 0.0));
        assert!(editor_layout(700.0, &theme, 20.0, 26.0, false).0 > 11);
        assert_eq!(editor_layout(340.0, &theme, 20.0, 26.0, true), (5, 68.0));
    }

    #[test]
    fn custom_fonts_grow_the_editor_before_hiding_save_or_the_error() {
        for size in [10, 15, 22, 32] {
            let base = Theme::dark().with_font_size(size as f32);
            for scale in [1.0, 1.5, 2.0, 3.0] {
                let theme = base.with_text_scale(scale);
                let line = (theme.font_size * 4.0 / 3.0).ceil();
                let heading = (theme.font_size_heading * 4.0 / 3.0).ceil();
                for has_error in [false, true] {
                    let height = editor_minimum_height(&theme, line, heading, has_error).max(340.0);
                    let (rows, error_height) =
                        editor_layout(height, &theme, line, heading, has_error);
                    assert!(rows >= 1);
                    if has_error {
                        assert!(error_height >= theme.control_height);
                    }
                    let first = line + 2.0 * ((theme.control_height - line) / 2.0).max(2.0);
                    let advance = (theme.font_size * 1.5).max(line).round();
                    let used = theme.spacing * 9.0
                        + heading
                        + theme.control_height
                        + 2.0
                        + first
                        + advance * (rows - 1) as f32
                        + error_height
                        + if has_error { theme.spacing } else { 0.0 };
                    assert!(used <= height);
                }
            }
        }
    }

    #[test]
    fn large_text_and_errors_keep_a_text_row_and_footer_visible() {
        let base = Theme::dark().with_font_size(super::super::UI_FONT_SIZE);
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let theme = base.with_text_scale(scale);
            let line = (theme.font_size * 4.0 / 3.0).ceil();
            let heading = (theme.font_size_heading * 4.0 / 3.0).ceil();
            for has_error in [false, true] {
                let (rows, error_height) = editor_layout(340.0, &theme, line, heading, has_error);
                assert!(rows >= 1);
                assert!(error_height <= theme.control_height * 2.0);
                let first = line + 2.0 * ((theme.control_height - line) / 2.0).max(2.0);
                let advance = (theme.font_size * 1.5).max(line).round();
                let chrome = theme.spacing * 9.0 + heading + theme.control_height + 2.0;
                let used = chrome
                    + first
                    + advance * (rows - 1) as f32
                    + error_height
                    + if has_error { theme.spacing } else { 0.0 };
                assert!(used <= 340.0, "scale {scale}, error {has_error}: {used}");
                assert!(used + advance > 340.0);
            }
        }
    }
}
