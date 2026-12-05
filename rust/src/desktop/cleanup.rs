//! The cleanup window: the disk/sync panel and the two one-shot cleanup tools.

use std::sync::Arc;

use cpui::{IconName, TableColumn, Ui};

use super::{human_bytes, wake, BinScopeChip, CleanupPage, Desktop, Event};
use crate::log;
use crate::store::{BinPreview, BinScope, DupeScan};

const PAGE_OPTIONS: [(CleanupPage, &str); 3] = [
    (CleanupPage::Overview, "存储概览"),
    (CleanupPage::Bins, "大条目"),
    (CleanupPage::Dupes, "重复文本"),
];

impl Desktop {
    pub(super) fn start_usage(&mut self) {
        if self.cleanup.usage_running {
            return;
        }
        self.cleanup.usage_running = true;

        let store = Arc::clone(&self.store);
        let tx = self.tx.clone();
        let waker = Arc::clone(&self.waker);
        std::thread::spawn(move || {
            let scan = store.scan_usage();
            let _ = tx.send(Event::Usage(Box::new(scan)));
            wake(&waker);
        });
    }

    pub(super) fn cleanup_ui(&mut self, ui: &mut Ui<'_>) {
        if std::mem::take(&mut self.cleanup_focus_pending) {
            ui.focus_window();
            super::take_foreground("ClipPlus 清理");
        }

        // Whether a question was up when this frame started: Escape that
        // dismisses it must not also close the window behind it.
        let had_dialog = ui.is_dialog_open("bins") || ui.is_dialog_open("dupes");

        if self.cleanup.open_bins {
            self.cleanup.open_bins = false;
            ui.open_dialog("bins");
        }
        if self.cleanup.open_dupes {
            self.cleanup.open_dupes = false;
            ui.open_dialog("dupes");
        }

        // Esc or a click on the scrim closes a dialog without any button in it
        // running. Treat that as a cancel and release the in-flight slot.
        if self.cleanup.bins_pending.is_some() && !ui.is_dialog_open("bins") {
            self.cleanup.bins_pending = None;
            self.cleanup.in_flight = false;
            self.cleanup.status = "已取消，没有改动。".to_string();
        }
        if self.cleanup.dupes_pending.is_some() && !ui.is_dialog_open("dupes") {
            self.cleanup.dupes_pending = None;
            self.cleanup.in_flight = false;
            self.cleanup.status = "已取消，没有改动。".to_string();
        }

        let theme = ui.theme();
        let gap = theme.spacing * 1.5;
        let status_limit = (theme.control_height * 3.0).min(ui.window_size().1 * 0.25);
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
                            ui.icon(IconName::HardDrive).size(theme.font_size_title);
                            ui.title("清理与存储");
                            ui.spacer();
                            if self.cleanup.in_flight || self.cleanup.usage_running {
                                ui.spinner();
                                ui.text("正在处理…").text_sm().muted();
                            }
                        });
                        ui.scroll()
                            .flex_row()
                            .w_fill()
                            .h(theme.control_height + theme.spacing)
                            .p(theme.spacing * 0.5)
                            .children(|ui| {
                                ui.tabs(&mut self.cleanup.page, &PAGE_OPTIONS);
                            });
                        let page = self.cleanup.page;
                        ui.card().p(gap).children(|ui| {
                            ui.column().w_fill().gap(gap).children(|ui| {
                                ui.key(page, |ui| match page {
                                    CleanupPage::Overview => self.cleanup_overview_ui(ui),
                                    CleanupPage::Bins => self.cleanup_bins_ui(ui),
                                    CleanupPage::Dupes => self.cleanup_dupes_ui(ui),
                                });
                            });
                        });
                    });

                if !self.cleanup.status.is_empty() {
                    let warning = status_is_warning(&self.cleanup.status);
                    ui.scroll().w_fill().max_h(status_limit).children(|ui| {
                        ui.alert(&self.cleanup.status)
                            .when(warning, |alert| alert.warning());
                    });
                }
                ui.row().w_fill().gap(theme.spacing).children(|ui| {
                    ui.text("删除不可恢复；固定条目永远保留。")
                        .text_sm()
                        .muted()
                        .truncate();
                    ui.spacer();
                    if ui.button("关闭").outline().clicked() {
                        ui.close_window();
                    }
                });
            });

        self.bins_dialog(ui);
        self.dupes_dialog(ui);

        // An open dialog claimed Escape above; with none open it means leave.
        if !had_dialog
            && !ui.is_dialog_open("bins")
            && !ui.is_dialog_open("dupes")
            && ui.key_pressed(cpui::Key::Escape)
        {
            ui.close_window();
        }
    }

    /// Where the space went, and every warning the scan printed. The headline
    /// figure is the same total the report's last line spells out.
    fn cleanup_overview_ui(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let gap = theme.spacing * 1.5;
        ui.row().w_fill().gap(theme.spacing).children(|ui| {
            ui.column()
                .w_fill()
                .gap(theme.spacing * 0.25)
                .children(|ui| {
                    ui.text("历史总占用").text_sm().muted();
                    ui.title(
                        self.cleanup
                            .usage_total
                            .map(human_bytes)
                            .unwrap_or_else(|| "—".to_string()),
                    );
                });
            ui.spacer();
            if ui
                .button("重新统计")
                .small()
                .outline()
                .icon(IconName::Refresh)
                .disabled(self.cleanup.usage_running || self.cleanup.in_flight)
                .clicked()
            {
                self.start_usage();
                ui.request_repaint();
            }
        });
        ui.separator();
        if self.cleanup.usage_rows.is_empty() && self.cleanup.usage_summary.is_empty() {
            ui.row().gap(theme.spacing).children(|ui| {
                ui.spinner();
                ui.text("正在统计…").muted();
            });
            return;
        }
        if !self.cleanup.usage_rows.is_empty() {
            let cell = theme.font_size * 5.5;
            let columns = [
                TableColumn::new("机器"),
                TableColumn::new("库").w(theme.font_size * 3.0),
                TableColumn::new("占用").w(cell),
                TableColumn::new("图片").w(cell),
                TableColumn::new("长文本").w(cell),
                TableColumn::new("条数").w(theme.font_size * 4.0),
                TableColumn::new("最新").w(theme.font_size * 9.0),
            ];
            ui.table(&columns, self.cleanup.usage_rows.len())
                .show(|row, index| {
                    let item = &self.cleanup.usage_rows[index];
                    row.text(&item.machine);
                    row.text(&item.dbs).muted();
                    row.text(&item.size);
                    row.text(&item.images).muted();
                    row.text(&item.texts).muted();
                    row.text(&item.rows).muted();
                    row.text(&item.newest).muted();
                });
        }
        ui.column().w_fill().gap(gap * 0.5).children(|ui| {
            for line in &self.cleanup.usage_notes {
                if line.starts_with('⚠') {
                    ui.alert(line).warning();
                } else if line.starts_with('·') {
                    ui.text(line).text_sm().muted();
                } else {
                    ui.text(line).text_sm();
                }
            }
            if !self.cleanup.usage_summary.is_empty() {
                ui.text(&self.cleanup.usage_summary).text_sm().muted();
            }
        });
    }

    fn cleanup_bins_ui(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let number_width = (theme.font_size * 7.0 + theme.spacing * 4.0).max(120.0);
        ui.heading("清理 .bin 大条目");
        ui.text(
            "只删带 .bin 的条目——图片和超长文本，整条删除，短文本和文件列表不受影响。固定的条目永远保留；别机当月的条目删不了，会跳过。",
        )
        .text_sm()
        .muted();
        let scope_options = [
            (BinScopeChip::Days, "按时间"),
            (BinScopeChip::Count, "按条数"),
        ];
        ui.row().w_fill().children(|ui| {
            ui.tabs(&mut self.cleanup.bins_scope, &scope_options);
        });
        let stacked = ui.available_width() < number_width + theme.font_size * 14.0;
        let scope = self.cleanup.bins_scope;
        let (value, range) = match scope {
            BinScopeChip::Days => (&mut self.cleanup.bins_days, 0..=36500),
            BinScopeChip::Count => (&mut self.cleanup.bins_keep, 0..=1_000_000),
        };
        ui.row()
            .w_fill()
            .gap(theme.spacing)
            .when(stacked, |row| row.flex_col().items_stretch())
            .children(|ui| {
                ui.number_input(value, range).w(number_width);
                ui.text(match scope {
                    BinScopeChip::Days => "天以前（0 = 全部）",
                    BinScopeChip::Count => "条，其余清理（0 = 全部）",
                });
            });
        ui.row().gap(theme.spacing).children(|ui| {
            if ui
                .button("清理 .bin…")
                .outline()
                .icon(IconName::Trash)
                .disabled(self.cleanup.in_flight)
                .clicked()
            {
                self.start_bins();
                ui.request_repaint();
            }
            if self.cleanup.bins_loading {
                ui.spinner();
                ui.text("正在扫描…").text_sm().muted();
            }
        });
    }

    fn cleanup_dupes_ui(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        ui.heading("清理重复文本");
        ui.text(
            "同一段文本存了多份时（两台机器都复制过最常见），每组保留最新一份，固定的副本也保留，其余删除。",
        )
        .text_sm()
        .muted();
        ui.row().gap(theme.spacing).children(|ui| {
            if ui
                .button("去重…")
                .outline()
                .icon(IconName::Copy)
                .disabled(self.cleanup.in_flight)
                .clicked()
            {
                self.start_dupes();
                ui.request_repaint();
            }
            if self.cleanup.dupes_loading {
                ui.spinner();
                ui.text("正在扫描…").text_sm().muted();
            }
        });
    }

    fn start_bins(&mut self) {
        if self.cleanup.in_flight {
            self.cleanup.status = "上一次清理还在进行，等它结束再试。".to_string();
            return;
        }

        let scope = match self.cleanup.bins_scope {
            BinScopeChip::Days => BinScope::OlderThanDays(self.cleanup.bins_days),
            BinScopeChip::Count => BinScope::KeepNewest(self.cleanup.bins_keep),
        };
        let scope_line = scope_line(scope);

        self.cleanup.in_flight = true;
        self.cleanup.bins_loading = true;
        self.cleanup.status = "正在扫描…".to_string();

        let store = Arc::clone(&self.store);
        let tx = self.tx.clone();
        let waker = Arc::clone(&self.waker);
        std::thread::spawn(move || {
            let scan = store.scan_bin_cleanup(scope);
            let preview = BinPreview { scan, scope_line };
            let _ = tx.send(Event::Bins(Box::new(preview)));
            wake(&waker);
        });
    }

    fn start_dupes(&mut self) {
        if self.cleanup.in_flight {
            self.cleanup.status = "上一次清理还在进行，等它结束再试。".to_string();
            return;
        }

        self.cleanup.in_flight = true;
        self.cleanup.dupes_loading = true;
        self.cleanup.status = "正在扫描…".to_string();

        let store = Arc::clone(&self.store);
        let tx = self.tx.clone();
        let waker = Arc::clone(&self.waker);
        std::thread::spawn(move || {
            let scan = store.scan_duplicates();
            let _ = tx.send(Event::Dupes(Box::new(scan)));
            wake(&waker);
        });
    }

    fn bins_dialog(&mut self, ui: &mut Ui<'_>) {
        if !ui.is_dialog_open("bins") {
            return;
        }

        let summary = {
            let Some(preview) = self.cleanup.bins_pending.as_ref() else {
                ui.close_dialog("bins");
                return;
            };
            let scan = &preview.scan;
            let mut text = format!(
                "范围：{}\n\n命中 {} 条（图片 {} · 超长文本 {}），预计释放 {}。",
                preview.scope_line,
                scan.doomed.len(),
                scan.images,
                scan.overlong_texts,
                human_bytes(scan.blob_bytes)
            );
            if scan.skipped_live_month > 0 {
                text.push_str(&format!(
                    "\n另跳过 {} 条（别机当月，从这里删不了）。",
                    scan.skipped_live_month
                ));
            }
            text.push_str("\n\n整条删除、不可恢复；固定的条目不受影响。确定清理？");
            text
        };

        let mut cancel = false;
        let mut confirm = false;
        ui.dialog("bins").title("ClipPlus 清理").children(|ui| {
            ui.text(&summary);
            ui.row().w_fill().justify_end().gap(8).children(|ui| {
                if ui.button("取消").clicked() {
                    cancel = true;
                }
                if ui.button("清理").danger().clicked() {
                    confirm = true;
                }
            });
        });

        if cancel {
            self.cleanup.bins_pending = None;
            self.cleanup.in_flight = false;
            self.cleanup.status = "已取消，没有改动。".to_string();
            ui.close_dialog("bins");
        }

        if confirm {
            let Some(preview) = self.cleanup.bins_pending.take() else {
                ui.close_dialog("bins");
                return;
            };
            let BinPreview { scan, .. } = *preview;
            let blob_bytes = scan.blob_bytes;
            let doomed = scan.doomed;

            ui.close_dialog("bins");
            self.cleanup.status = "正在清理…".to_string();

            let store = Arc::clone(&self.store);
            let tx = self.tx.clone();
            let waker = Arc::clone(&self.waker);
            std::thread::spawn(move || {
                let removed = store.run_bin_cleanup(doomed);
                let report = format!(
                    "已清理 {removed} 个 .bin 大条目，释放约 {}。",
                    human_bytes(blob_bytes)
                );
                let _ = tx.send(Event::BinsDone(report));
                wake(&waker);
            });
        }
    }

    fn dupes_dialog(&mut self, ui: &mut Ui<'_>) {
        if !ui.is_dialog_open("dupes") {
            return;
        }

        let summary = {
            let Some(scan) = self.cleanup.dupes_pending.as_ref() else {
                ui.close_dialog("dupes");
                return;
            };

            let mut text = format!(
                "发现 {} 组重复文本，将删除 {} 条：每组保留最新一份",
                scan.groups,
                scan.doomed.len()
            );
            if scan.groups_with_pin > 0 {
                text.push_str(&format!(
                    "，其中 {} 组的固定副本也保留",
                    scan.groups_with_pin
                ));
            }
            text.push('。');
            text.push_str("\n\n确定清理？");
            text
        };

        let mut cancel = false;
        let mut confirm = false;
        ui.dialog("dupes").title("ClipPlus 清理").children(|ui| {
            ui.text(&summary);
            ui.row().w_fill().justify_end().gap(8).children(|ui| {
                if ui.button("取消").clicked() {
                    cancel = true;
                }
                if ui.button("去重").danger().clicked() {
                    confirm = true;
                }
            });
        });

        if cancel {
            self.cleanup.dupes_pending = None;
            self.cleanup.in_flight = false;
            self.cleanup.status = "已取消，没有改动。".to_string();
            ui.close_dialog("dupes");
        }

        if confirm {
            let Some(scan) = self.cleanup.dupes_pending.take() else {
                ui.close_dialog("dupes");
                return;
            };
            let DupeScan { doomed, .. } = *scan;

            ui.close_dialog("dupes");
            self.cleanup.status = "正在去重…".to_string();

            let store = Arc::clone(&self.store);
            let tx = self.tx.clone();
            let waker = Arc::clone(&self.waker);
            std::thread::spawn(move || {
                let (deleted, tombstoned) = store.run_duplicate_cleanup(doomed);
                let report = if tombstoned > 0 {
                    format!(
                        "已删除 {deleted} 条重复文本，另以墓碑提交 {tombstoned} 条（别机当月，由所属机器执行）。"
                    )
                } else {
                    format!("已删除 {deleted} 条重复文本。")
                };
                let _ = tx.send(Event::DupesDone(report));
                wake(&waker);
                log::info("duplicate cleanup finished");
            });
        }
    }
}

/// Warnings the scan printed start with the marker; anything else is a plain
/// result, so the status line only turns amber when it has to.
fn status_is_warning(status: &str) -> bool {
    status.starts_with('⚠') || status.contains("失败") || status.starts_with("上一次清理还在进行")
}

fn scope_line(scope: BinScope) -> String {
    match scope {
        BinScope::OlderThanDays(0) => "全部".to_string(),
        BinScope::OlderThanDays(days) => format!("{days} 天以前"),
        BinScope::KeepNewest(0) => "全部".to_string(),
        BinScope::KeepNewest(count) => format!("只保留最新 {count} 条"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_real_problems_turn_the_status_line_amber() {
        assert!(status_is_warning("⚠ 有 3 个 .bin 没找到"));
        assert!(status_is_warning("上一次清理还在进行，等它结束再试。"));
        assert!(status_is_warning("写入 settings.json 失败"));

        assert!(!status_is_warning("没有可清理的 .bin 大条目。"));
        assert!(!status_is_warning("没有发现重复文本。"));
        assert!(!status_is_warning("已取消，没有改动。"));
        assert!(!status_is_warning("已删除 6 条重复文本。"));
    }
}
