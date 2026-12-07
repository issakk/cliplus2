//! Native settings pages and a draft-only typography preview.

use cpui::{FontWeight, IconName, Key, Rect, Ui};

use super::{base_options, cleanup_window, Desktop, SettingsPage};
use crate::log;
use crate::settings::{self, Hotkey};

const PAGE_OPTIONS: [(SettingsPage, &str); 3] = [
    (SettingsPage::General, "常规"),
    (SettingsPage::Capture, "记录与存储"),
    (SettingsPage::Fonts, "字体"),
];

impl Desktop {
    pub(super) fn settings_ui(&mut self, ui: &mut Ui<'_>) {
        super::focus_native_window(ui, &mut self.settings_focus_pending, "ClipPlus 设置");

        // `response.focused()` is per window: it stays true while the window
        // sits in the background. The global hotkey must not stay suspended
        // there, so check who owns the foreground window too.
        let foreground = crate::win::foreground_window();
        let active = crate::win::is_no_activate(foreground)
            || (crate::win::window_process_id(foreground) == std::process::id()
                && crate::win::window_text(foreground) == "ClipPlus 设置");
        if (!active || self.settings_page != SettingsPage::General)
            && (self.recording || self.settings_focus)
        {
            self.recording = false;
            self.settings_focus = false;
            crate::apply_hotkey();
        }

        let mut escape_handled = false;
        if self.recording
            && (ui.input().keys.contains(&Key::Escape)
                || crate::win::key_held(crate::win::VK_ESCAPE))
        {
            self.recording = false;
            crate::apply_hotkey();
            self.settings_focus = false;
            escape_handled = true;
        }

        // A combination pressed anywhere in this window goes into the field, not
        // only after 「录制」. Read from the hardware key state: the window's own
        // key list never reached this code reliably, which is why Ctrl+Alt+W did
        // nothing at all.
        if self.settings_page != SettingsPage::General {
            // Off the page, the probe is not running: re-prime when it returns so
            // keys held meanwhile are not mistaken for a fresh press.
            self.hotkey_probe_ready = false;
        }
        // Only while this window is the one being used: the popup can sit on top
        // of it, and a combination typed there must not become the hotkey.
        if self.settings_page == SettingsPage::General && active && !escape_handled {
            if let Some(typed) = self.poll_hotkey_keys() {
                self.settings.hotkey = typed;
                self.settings.error = None;
                if self.recording {
                    self.recording = false;
                    self.settings_focus = false;
                    crate::apply_hotkey();
                }
            }
        }

        if !self.recording && !escape_handled && ui.key_pressed(Key::Escape) {
            self.settings_focus = false;
            crate::apply_hotkey();
            ui.close_window();
            return;
        }

        let theme = ui.theme();
        // Only a recorder that was already running can be left by a click:
        // the click that starts it lands outside the row it is about to draw.
        let was_recording = self.recording;
        let mut record_rect: Option<Rect> = None;
        let gap = theme.spacing * 1.5;
        let error_limit = (theme.control_height * 3.0).min(ui.window_size().1 * 0.25);
        ui.column()
            .fill()
            .p(theme.spacing * 2.0)
            .gap(gap)
            .children(|ui| {
                ui.scroll()
                    .fill()
                    .p(theme.spacing * 0.5)
                    .gap(gap)
                    .children(|ui| {
                        ui.row().w_fill().gap(theme.spacing).children(|ui| {
                            ui.icon(IconName::Settings).size(theme.font_size_title);
                            ui.title("设置");
                            ui.spacer();
                            ui.text("仅影响本机").text_sm().muted();
                        });
                        let page_changed = ui
                            .scroll()
                            .flex_row()
                            .w_fill()
                            .h(theme.control_height + theme.spacing)
                            .p(theme.spacing * 0.5)
                            .children(|ui| {
                                ui.tabs(&mut self.settings_page, &PAGE_OPTIONS).changed()
                            });
                        if page_changed && (self.recording || self.settings_focus) {
                            // A hidden hotkey field cannot report lost focus.
                            self.recording = false;
                            self.settings_focus = false;
                            crate::apply_hotkey();
                        }
                        let page = self.settings_page;
                        ui.card().p(gap).children(|ui| {
                            ui.column().w_fill().gap(gap).children(|ui| {
                                ui.key(page, |ui| match page {
                                    SettingsPage::General => {
                                        record_rect = self.settings_general_ui(ui, active);
                                    }
                                    SettingsPage::Capture => self.settings_capture_ui(ui),
                                    SettingsPage::Fonts => self.settings_fonts_ui(ui),
                                });
                            });
                        });
                    });

                if let Some(error) = self.settings.error.as_deref() {
                    ui.scroll().w_fill().max_h(error_limit).children(|ui| {
                        ui.alert(error).danger();
                    });
                }

                ui.row().w_fill().gap(theme.spacing).children(|ui| {
                    let compact =
                        ui.available_width() < theme.font_size * 11.0 + theme.spacing * 15.0;
                    if ui
                        .button("清理…")
                        .ghost()
                        .icon(IconName::Trash)
                        .when(compact, |button| button.icon_only())
                        .tooltip("清理历史记录")
                        .clicked()
                    {
                        self.cleanup_seen = true;
                        let (x, y) = super::centered_on_cursor(760.0, 600.0);
                        let options = base_options("ClipPlus 清理")
                            .size(760, 600)
                            .min_size(560, 440)
                            .position(x, y)
                            .resizable(true);
                        // Also raises it when it is already open behind this window.
                        log::info("cleanup window opening");
                        ui.open_window(cleanup_window(), options);
                        self.cleanup_focus_pending = true;
                        self.opened_this_update = true;
                        if !self.cleanup.in_flight {
                            self.cleanup.status.clear();
                        }
                        // Every open re-reads the folder: this panel is what tells
                        // a quiet sync failure from a quiet week, so it must not keep
                        // last week's answer.
                        if !self.cleanup.usage_running {
                            self.start_usage();
                        }
                    }

                    ui.spacer();

                    if ui
                        .button("取消")
                        .outline()
                        .when(compact, |button| button.icon(IconName::Close).icon_only())
                        .tooltip("取消（Esc）")
                        .clicked()
                    {
                        self.settings_focus = false;
                        crate::apply_hotkey();
                        ui.close_window();
                    }
                    if ui
                        .button("保存")
                        .primary()
                        .icon(IconName::Save)
                        .when(compact, |button| button.icon_only())
                        .tooltip("保存设置")
                        .clicked()
                    {
                        self.save_settings(ui);
                        ui.request_repaint();
                    }
                });
            });

        // A click anywhere but the recording row leaves the recorder, the way
        // an EN_KILLFOCUS on the old field did.
        if was_recording && self.recording && ui.input().pressed {
            let inside = record_rect
                .is_some_and(|rect| ui.input().pointer.is_some_and(|(x, y)| rect.contains(x, y)));
            if !inside {
                self.recording = false;
                self.settings_focus = false;
                crate::apply_hotkey();
            }
        }
    }

    fn settings_general_ui(&mut self, ui: &mut Ui<'_>, active: bool) -> Option<Rect> {
        let theme = ui.theme();
        let mut record_rect = None;
        ui.heading("快捷键与同步");
        ui.column()
            .w_fill()
            .gap(theme.spacing * 1.5)
            .children(|ui| {
                ui.field("热键")
                    .description("点录制按下组合键，或直接输入；保存后立即生效")
                    .children(|ui| {
                        if self.recording {
                            let (_, row) = ui
                                .row()
                                .w_fill()
                                .gap(theme.spacing)
                                .children_with_response(|ui| {
                                    ui.text("按下组合键…（Esc 取消）").muted().truncate();
                                    if ui.button("取消").small().clicked() {
                                        self.recording = false;
                                        self.settings_focus = false;
                                        crate::apply_hotkey();
                                    }
                                });
                            record_rect = Some(row.rect());
                        } else {
                            let stacked = ui.available_width() < theme.font_size * 16.0;
                            ui.row()
                                .w_fill()
                                .gap(theme.spacing)
                                .when(stacked, |row| row.flex_col().items_stretch())
                                .children(|ui| {
                                    let response = ui
                                        .text_input(&mut self.settings.hotkey)
                                        .icon(IconName::Keyboard)
                                        .response();
                                    if active && response.focused() && !self.settings_focus {
                                        crate::suspend_hotkey();
                                        self.settings_focus = true;
                                    }
                                    if (!active || !response.focused()) && self.settings_focus {
                                        crate::apply_hotkey();
                                        self.settings_focus = false;
                                    }
                                    if ui.button("录制").outline().clicked() {
                                        self.recording = true;
                                        if !self.settings_focus {
                                            crate::suspend_hotkey();
                                            self.settings_focus = true;
                                        }
                                        self.settings.error = None;
                                    }
                                });
                        }
                    });
                ui.field("机器名称")
                    .description("显示在每台机器的 tab 上，随同步目录传播；留空 = 机器 id")
                    .children(|ui| {
                        ui.text_input(&mut self.settings.machine_name)
                            .placeholder("例如 台式机");
                    });
                ui.field("同步目录")
                    .description("留空 = 自动查找；更改后需重启")
                    .children(|ui| {
                        ui.text_input(&mut self.settings.sync_root)
                            .icon(IconName::Folder)
                            .placeholder("自动查找同步目录");
                    });
            });
        record_rect
    }

    fn settings_capture_ui(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let gap = theme.spacing * 1.5;
        ui.heading("记录内容");
        ui.grid(theme.font_size * 14.0)
            .gap(theme.spacing)
            .children(|ui| {
                ui.switch(&mut self.settings.capture_text, "记录文本");
                ui.switch(&mut self.settings.capture_images, "记录图片");
                ui.switch(&mut self.settings.capture_files, "记录文件");
                ui.switch(&mut self.settings.write_blobs, "超限写 .bin");
            });
        ui.text("记录开关保存后立即生效；关闭「超限写 .bin」会直接丢弃超长文本和图片。")
            .text_sm()
            .muted();
        ui.separator();
        ui.heading("存储策略");
        ui.grid(theme.font_size * 14.0).gap(gap).children(|ui| {
            ui.field("保留 · 文本")
                .description("天；0 = 不清理")
                .children(|ui| {
                    ui.number_input(&mut self.settings.retention_text, 0..=36500);
                });
            ui.field("保留 · 图片")
                .description("天；0 = 不清理")
                .children(|ui| {
                    ui.number_input(&mut self.settings.retention_images, 0..=36500);
                });
            ui.field("保留 · 文件")
                .description("天；0 = 不清理")
                .children(|ui| {
                    ui.number_input(&mut self.settings.retention_files, 0..=36500);
                });
            ui.field("单条上限").description("MB").children(|ui| {
                ui.number_input(&mut self.settings.max_blob_mb, 1..=10240);
            });
            ui.field("内联文本上限").description("字符").children(|ui| {
                ui.number_input(&mut self.settings.inline_limit, 0..=1_000_000);
            });
            ui.field("重扫间隔").description("秒").children(|ui| {
                ui.number_input(&mut self.settings.rescan, 10..=86_400);
            });
        });
        ui.text("以上存储设置在重启后生效").text_sm().muted();
    }

    fn settings_fonts_ui(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let number_width = (theme.font_size * 5.0 + theme.spacing * 4.0).max(110.0);
        self.start_font_list();
        let mut families: Vec<(String, String)> = vec![(String::new(), "系统默认".to_string())];
        for name in self.font_families.as_deref().unwrap_or_default().iter() {
            if !name.is_empty() && name != &self.settings.font_family {
                families.push((name.clone(), name.clone()));
            }
        }
        // Keep a hand-edited name visible instead of reporting "no selection".
        if !self.settings.font_family.trim().is_empty() {
            let current = self.settings.font_family.trim().to_string();
            families.insert(1, (current.clone(), current));
        }
        ui.heading("字体");
        ui.column()
            .w_fill()
            .gap(theme.spacing * 1.5)
            .children(|ui| {
                ui.field("字体系列")
                    .description("本机已安装的字体；「系统默认」为微软雅黑系列")
                    .children(|ui| {
                        if ui
                            .combobox(&mut self.settings.font_family, &families)
                            .placeholder("输入或选择字体")
                            .changed()
                        {
                            ui.request_repaint();
                        }
                        if self.fonts_loading {
                            ui.row().gap(theme.spacing * 0.5).children(|ui| {
                                ui.spinner();
                                ui.text("正在读取本机字体…").text_sm().muted();
                            });
                        } else if self.font_families.is_none() {
                            ui.text("读不到字体列表，仍可用系统默认。")
                                .text_sm()
                                .muted();
                        } else {
                            let chosen = self.settings.font_family.trim().to_string();
                            let installed = self.font_families.as_deref().unwrap_or_default();
                            if !chosen.is_empty() && !super::family_available(&chosen, installed) {
                                ui.alert(format!(
                                    "本机没有找到「{chosen}」，会回退到微软雅黑。从列表里选一个已安装的字体。"
                                ))
                                .warning();
                            }
                        }
                    });
                ui.field("字号")
                    .description("10—32 逻辑像素；Windows 文字放大仍会叠加")
                    .children(|ui| {
                        let stacked =
                            ui.available_width() < number_width + theme.control_height * 3.0;
                        ui.row()
                            .w_fill()
                            .gap(theme.spacing)
                            .when(stacked, |row| row.flex_col().items_stretch())
                            .children(|ui| {
                                if ui
                                    .slider(
                                        &mut self.settings.font_size,
                                        settings::MIN_UI_FONT_SIZE..=settings::MAX_UI_FONT_SIZE,
                                    )
                                    .step(1)
                                    .changed()
                                {
                                    ui.request_repaint();
                                }
                                if ui
                                    .number_input(
                                        &mut self.settings.font_size,
                                        settings::MIN_UI_FONT_SIZE..=settings::MAX_UI_FONT_SIZE,
                                    )
                                    .w(number_width)
                                    .when(stacked, |input| input.w_fill())
                                    .changed()
                                {
                                    ui.request_repaint();
                                }
                            });
                    });
                ui.field("字重")
                    .description("100—900；400 为常规，700 为加粗")
                    .children(|ui| {
                        let stacked =
                            ui.available_width() < number_width + theme.control_height * 3.0;
                        ui.row()
                            .w_fill()
                            .gap(theme.spacing)
                            .when(stacked, |row| row.flex_col().items_stretch())
                            .children(|ui| {
                                if ui
                                    .slider(
                                        &mut self.settings.font_weight,
                                        settings::MIN_UI_FONT_WEIGHT..=settings::MAX_UI_FONT_WEIGHT,
                                    )
                                    .step(50)
                                    .changed()
                                {
                                    ui.request_repaint();
                                }
                                if ui
                                    .number_input(
                                        &mut self.settings.font_weight,
                                        settings::MIN_UI_FONT_WEIGHT..=settings::MAX_UI_FONT_WEIGHT,
                                    )
                                    .step(50)
                                    .w(number_width)
                                    .when(stacked, |input| input.w_fill())
                                    .changed()
                                {
                                    ui.request_repaint();
                                }
                            });
                    });
            });
        let stacked = ui.available_width() < theme.font_size * 15.0;
        ui.row()
            .w_fill()
            .gap(theme.spacing)
            .when(stacked, |row| row.flex_col().items_start())
            .children(|ui| {
                ui.heading("字体预览");
                if !stacked {
                    ui.spacer();
                }
                if ui
                    .button("恢复默认")
                    .small()
                    .outline()
                    .icon(IconName::RotateCcw)
                    .clicked()
                {
                    self.settings.font_size = settings::DEFAULT_UI_FONT_SIZE;
                    self.settings.font_weight = settings::DEFAULT_UI_FONT_WEIGHT;
                    self.settings.font_family.clear();
                    ui.request_repaint();
                }
            });
        let size = self
            .settings
            .font_size
            .clamp(settings::MIN_UI_FONT_SIZE, settings::MAX_UI_FONT_SIZE);
        let weight = self
            .settings
            .font_weight
            .clamp(settings::MIN_UI_FONT_WEIGHT, settings::MAX_UI_FONT_WEIGHT);
        let preview_font = self.font_preview;
        let saved = crate::current_settings().unwrap_or_default();
        let live_family = saved
            .ui_font_family
            .clone()
            .unwrap_or_else(|| "系统默认".to_string());
        ui.text(format!(
            "正在使用：{live_family} · {} px · 字重 {}",
            saved.ui_font_size, saved.ui_font_weight
        ))
        .text_sm()
        .muted();
        ui.text(format!(
            "预览：{} px · 字重 {weight}（未保存的字体系列不参与预览）",
            size
        ))
        .text_sm()
        .muted();
        ui.with_theme(theme.with_font_size(size as f32), |ui| {
            ui.scroll()
                .w_fill()
                .max_h(theme.control_height * 4.0)
                .children(|ui| {
                    ui.column()
                        .w_fill()
                        .p(theme.spacing * 1.5)
                        .gap(theme.spacing)
                        .bg_muted()
                        .rounded_md()
                        .children(|ui| {
                            ui.text("ClipPlus  Aa  0123456789")
                                .font(preview_font)
                                .font_weight(FontWeight(weight as u16));
                            ui.text("剪贴板记录与来源信息")
                                .font(preview_font)
                                .font_weight(FontWeight(weight as u16));
                        });
                });
        });
        ui.text("字号保存后立即生效；字体与字重需从托盘退出并重新启动后生效，预览仍显示当前字体。")
            .text_sm()
            .muted();
    }

    fn save_settings(&mut self, ui: &mut Ui<'_>) {
        let Some(mut updated) = crate::current_settings() else {
            self.settings.error = Some("读不到当前设置，未保存。".to_string());
            return;
        };
        if !(settings::MIN_UI_FONT_SIZE..=settings::MAX_UI_FONT_SIZE)
            .contains(&self.settings.font_size)
            || !(settings::MIN_UI_FONT_WEIGHT..=settings::MAX_UI_FONT_WEIGHT)
                .contains(&self.settings.font_weight)
        {
            self.settings_page = SettingsPage::Fonts;
            self.settings.error = Some("字号须为 10—32，字重须为 100—900，未保存。".to_string());
            return;
        }

        let previous = updated.clone();
        let typed = self.settings.hotkey.trim().to_string();
        let Some(hotkey) = settings::parse_hotkey(&typed) else {
            self.settings_page = SettingsPage::General;
            self.settings.error = Some(format!(
                "热键 “{typed}” 不能用。点「录制」再按组合键，或直接在框里输入；需要至少一个修饰键（Ctrl/Alt/Shift/Win），只有 F1-F24 能单独使用。"
            ));
            return;
        };

        let unchanged =
            settings::parse_hotkey(&previous.hotkey).map(Hotkey::text) == Some(hotkey.text());
        if !unchanged && !combination_is_free(hotkey) {
            self.settings_page = SettingsPage::General;
            self.settings.error = Some(format!(
                "“{}” 已经被别的程序占用了，换一个组合。",
                hotkey.text()
            ));
            return;
        }

        updated.hotkey = hotkey.text();
        updated.sync_root_override = {
            let value = self.settings.sync_root.trim();
            if value.is_empty() {
                None
            } else {
                Some(value.to_string())
            }
        };
        updated.retention_days_text = Some(self.settings.retention_text);
        updated.retention_days_images = Some(self.settings.retention_images);
        updated.retention_days_files = Some(self.settings.retention_files);
        updated.max_blob_bytes = self.settings.max_blob_mb as u64 * 1024 * 1024;
        updated.inline_text_limit = self.settings.inline_limit as usize;
        updated.rescan_seconds = self.settings.rescan as u64;
        updated.ui_font_size = self.settings.font_size;
        updated.ui_font_weight = self.settings.font_weight;
        updated.ui_font_family = {
            let value = self.settings.font_family.trim();
            if value.is_empty() {
                None
            } else {
                Some(value.to_string())
            }
        };
        updated.capture_text = self.settings.capture_text;
        updated.capture_images = self.settings.capture_images;
        updated.capture_files = self.settings.capture_files;
        updated.write_blobs = self.settings.write_blobs;

        if let Err(err) = settings::write_machine_name(
            &updated.sync_root,
            &updated.machine_id,
            &self.settings.machine_name,
        ) {
            self.settings_page = SettingsPage::General;
            self.settings.error = Some(format!("写入机器名称失败：{err}"));
            return;
        }
        // The instance strip is what shows the name; the next refresh rebuilds it.
        self.tabs_generation = None;

        if let Err(err) = updated.save() {
            self.settings.error = Some(format!("写入 settings.json 失败：{err}"));
            return;
        }

        let font_size = updated.ui_font_size;
        let family = updated
            .ui_font_family
            .clone()
            .unwrap_or_else(|| "系统默认".to_string());
        let weight = updated.ui_font_weight;
        crate::set_settings(updated);
        // Live: body size only. Take the window's own theme, so the system's text
        // scale survives; a fresh `Theme::dark()` would silently reset it.
        let live = ui.theme().with_font_size(font_size as f32);
        ui.set_theme(live);
        log::info(&format!(
            "fonts saved: family={family} size={font_size} weight={weight} (size live, family/weight after restart)"
        ));
        self.settings_focus = false;
        self.recording = false;
        crate::apply_hotkey();

        log::info("settings saved");
        ui.close_window();
    }
}

/// Registers the combination for a moment to find out whether anything else
/// already owns it. Done before saving so the failure is reported here, not
/// afterwards by `apply_hotkey`.
fn combination_is_free(hotkey: Hotkey) -> bool {
    // A null window registers against this thread. Our own registration is
    // dropped while the field has focus, so this cannot collide with itself.
    if !crate::win::register_hotkey(0, 0, hotkey.modifiers | crate::win::MOD_NOREPEAT, hotkey.vk) {
        return false;
    }

    crate::win::unregister_hotkey(0, 0);
    true
}
