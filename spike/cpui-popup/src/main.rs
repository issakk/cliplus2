//! A CPUI popup that exists only to be measured.
//!
//! It copies the shape the real ClipPlus popup needs — borderless, always on
//! top, out of the taskbar, opened by a global hotkey from a background thread,
//! a remembered position, a bottom-anchored virtual list of 20,000 rows and a
//! search box the input method feeds — and prints what a rewrite has to prove:
//! how long a summon takes until its first frame, what filtering every row on
//! every keystroke costs, and whether Chinese input behaves.
//!
//! `Ctrl+Alt+Shift+C` summons it; `Esc` puts it away; clicking elsewhere puts it
//! away too. The numbers are on the window and appended to
//! `%LOCALAPPDATA%\ClipPlus\cpui-spike.log`, one line per summon.

mod win;

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::time::Instant;

use cpui::{App, AppControl, Key, Options, Ui, Window};

/// Rows the list is given. ClipPlus's own index holds as many, and filtering all
/// of them on every keystroke is the thing being measured.
const ROWS: usize = 20_000;
/// Two lines of text per row, as the real popup draws them.
const ROW_HEIGHT: f32 = 44.0;
const WIDTH: f32 = 560.0;
/// The real popup's height, so the list shows the same number of rows.
const HEIGHT: f32 = 458.0;

const SAMPLES: [&str; 6] = [
    "那张截图里的地址是 https://github.com/DEEIX-AI/cpui，记得把 release 页也翻一遍",
    "把 settings.json 里的 PopupPosition 删掉，下次就重新居中在鼠标所在屏幕",
    "发版前先跑 cargo test 再 push，CI 红了就看 check-run annotations",
    "SELECT stem, when_ms, app FROM clips WHERE text LIKE '%网盘%' ORDER BY when_ms DESC",
    "会议纪要：同步目录只由本机写自己的库，跨机器的删除留空 .del 标记",
    "if ui.button(\"Save\").clicked() { self.count += 1; }",
];

fn popup() -> Window {
    Window::named("popup")
}

/// A row of the fake history: the text, plus the source line the real popup
/// draws under it. The lowercased copies are made once, because making them per
/// keystroke would measure `to_lowercase`, not filtering.
struct Row {
    text: String,
    source: String,
    lower_text: String,
    lower_source: String,
}

impl Row {
    fn new(index: usize) -> Row {
        let text = format!(
            "第 {index} 条 · {}",
            SAMPLES[index % SAMPLES.len()]
        );
        let source = format!(
            "文本 · {:02}-{:02} {:02}:{:02} · 本机 · chrome.exe · 收集箱 - Chrome · {index} 个标签页",
            1 + index % 12,
            1 + index % 28,
            index % 24,
            index % 60
        );
        Row {
            lower_text: text.to_lowercase(),
            lower_source: source.to_lowercase(),
            text,
            source,
        }
    }
}

struct Popup {
    rows: Vec<Row>,
    /// Indices into `rows` that match `query`, oldest first: the list grows
    /// upwards, so its row 0 is the oldest one.
    hits: Vec<usize>,
    query: String,
    seen: String,
    refilter: bool,
    selected: usize,
    /// One scroll-to-the-selection request, when the arrow keys moved it.
    scroll_to_selection: bool,
    open: bool,
    /// When the hotkey fired, until the first frame of that summon.
    opened_at: Option<Instant>,
    /// The first frame of the current summon: foreground events older than it
    /// are the summon itself, not the user clicking away.
    first_frame: Option<Instant>,
    /// Every summon's hotkey-to-first-frame time, in milliseconds.
    summons: Vec<f32>,
    filter_ms: f32,
    last_action: String,
    position: Option<(f32, f32)>,
    events: Option<Receiver<win::Event>>,
    log: Option<File>,
}

impl Popup {
    fn new() -> Popup {
        Popup {
            rows: (0..ROWS).map(Row::new).collect(),
            hits: (0..ROWS).collect(),
            query: String::new(),
            seen: String::new(),
            refilter: false,
            selected: ROWS - 1,
            scroll_to_selection: true,
            open: false,
            opened_at: None,
            first_frame: None,
            summons: Vec::new(),
            filter_ms: 0.0,
            last_action: String::from("等热键"),
            position: None,
            events: None,
            log: open_log(),
        }
    }

    /// Rebuilds `hits` for the current query, timing itself.
    fn filter(&mut self) {
        let started = Instant::now();
        let needle = self.query.to_lowercase();
        self.hits.clear();
        if needle.is_empty() {
            self.hits.extend(0..self.rows.len());
        } else {
            for (index, row) in self.rows.iter().enumerate() {
                if row.lower_text.contains(&needle) || row.lower_source.contains(&needle) {
                    self.hits.push(index);
                }
            }
        }
        self.filter_ms = started.elapsed().as_secs_f32() * 1000.0;
        self.seen = self.query.clone();
        self.refilter = false;
        // The selection goes back to the newest match, which is the last row.
        self.selected = self.hits.len().saturating_sub(1);
        self.scroll_to_selection = true;
    }

    fn options(&self) -> Options {
        let mut options = Options::new("ClipPlus · CPUI spike")
            .size(WIDTH, HEIGHT)
            .min_size(360.0, 240.0)
            .decorations(false)
            .always_on_top(true)
            .skip_taskbar(true)
            .resizable(true);
        if let Some((x, y)) = self.position {
            options = options.position(x, y);
        }
        options
    }

    fn log_line(&mut self, line: std::fmt::Arguments<'_>) {
        let Some(file) = self.log.as_mut() else {
            return;
        };
        let _ = writeln!(file, "{line}");
        let _ = file.flush();
    }
}

impl App for Popup {
    fn update(&mut self, app: &mut AppControl<'_>) {
        if self.events.is_none() {
            self.events = Some(win::spawn(app.waker()));
        }

        while let Some(event) = self.events.as_ref().and_then(|events| events.try_recv().ok()) {
            match event {
                win::Event::Hotkey(at) => {
                    self.open = !self.open;
                    if self.open {
                        self.opened_at = Some(at);
                        self.first_frame = None;
                        self.query.clear();
                        self.refilter = true;
                    }
                }
                // A click anywhere but on the popup puts it away, which is what
                // the real one does — and the reason this spike watches the
                // foreground window at all: CPUI has no focus-lost callback.
                win::Event::Foreground { at, pid } => {
                    if self.open
                        && pid != std::process::id()
                        && self.first_frame.is_some_and(|first| at > first)
                    {
                        self.open = false;
                    }
                }
                win::Event::Failed(code) => {
                    self.last_action = format!("热键注册失败（Win32 {code}），换个键或先关掉占用的程序");
                }
            }
        }

        let showing = app.windows().contains(&popup());
        if self.open && !showing {
            app.open_window(popup(), self.options());
        } else if !self.open && showing {
            app.close_window(popup());
        }
    }

    fn ui(&mut self, ui: &mut Ui<'_>) {
        if ui.window() != popup() {
            return;
        }

        // The first `ui` call of a summon: everything before it is window
        // creation and the first layout, which is the cost being measured.
        if let Some(at) = self.opened_at.take() {
            let ms = at.elapsed().as_secs_f32() * 1000.0;
            self.summons.push(ms);
            self.first_frame = Some(Instant::now());
            let count = self.summons.len();
            self.log_line(format_args!("summon {count}: {ms:.1} ms (hotkey -> first frame)"));
        }

        // Remembered so the next summon opens where this one was left.
        if let Some(position) = ui.window_position() {
            self.position = Some(position);
        }

        if ui.key_pressed(Key::Escape) {
            self.open = false;
            ui.close_window();
            return;
        }

        if self.refilter || self.query != self.seen {
            self.filter();
        }

        let last = self.hits.len().saturating_sub(1);
        let mut selected = self.selected.min(last);
        let mut moved = false;
        if last > 0 {
            if ui.key_pressed(Key::Up) {
                selected = selected.saturating_sub(1);
                moved = true;
            }
            if ui.key_pressed(Key::Down) {
                selected = (selected + 1).min(last);
                moved = true;
            }
            if ui.key_pressed(Key::PageUp) {
                selected = selected.saturating_sub(9);
                moved = true;
            }
            if ui.key_pressed(Key::PageDown) {
                selected = (selected + 9).min(last);
                moved = true;
            }
        }
        self.selected = selected;
        if moved {
            self.scroll_to_selection = true;
        }

        if ui.key_pressed(Key::Enter) && !self.hits.is_empty() {
            let item = self.hits[self.selected];
            self.last_action = format!("粘贴第 {item} 条（真应用在这里回贴到前台窗口）");
            self.log_line(format_args!("paste: row {item}"));
            self.open = false;
            ui.close_window();
            return;
        }

        let theme = ui.theme();
        let (background, accent) = (theme.background, theme.accent);
        let (low, high) = percentiles(&self.summons);
        ui.text(format_args!(
            "CPUI spike · {} / {} 条 · 过滤 {:.1} ms · 唤起 {} 次 · p50 {:.0} ms · p95 {:.0} ms · {}",
            self.hits.len(),
            self.rows.len(),
            self.filter_ms,
            self.summons.len(),
            low,
            high,
            self.last_action
        ))
        .muted();

        let rows = &self.rows;
        let hits = &self.hits;
        let selected = self.selected;
        let needle = self.query.to_lowercase();
        let list = ui
            .list(hits.len())
            .row_height(ROW_HEIGHT)
            .fill()
            .show(|ui, row| {
                let item = hits[row];
                let data = &rows[item];
                let row_background = if row == selected {
                    background.mix(accent, 0.18)
                } else {
                    background
                };
                ui.row().fill().px(8).bg(row_background).children(|ui| {
                    ui.column().fill().gap(1).children(|ui| {
                        match split(&data.text, &needle) {
                            Some((before, hit, after)) => {
                                let mark = background.mix(accent, 0.35);
                                ui.rich_text::<()>(|text| {
                                    text.text(before);
                                    text.text(hit).bg(mark);
                                    text.text(after);
                                });
                            }
                            None => {
                                ui.text(&data.text);
                            }
                        }
                        ui.text(&data.source).muted();
                    });
                });
            });

        if self.scroll_to_selection {
            if !self.hits.is_empty() {
                ui.scroll_to_row(&list, self.selected);
            }
            self.scroll_to_selection = false;
        }

        // The search box sits below the list, as it does in the real popup, so
        // it is drawn last — and the filter above runs on the next frame's
        // query, one frame behind the keystroke.
        ui.text_input(&mut self.query)
            .placeholder("搜索剪贴板（输入法随便打几个字再选词）")
            .autofocus();
    }
}

/// The text split around the first match of `needle`, when there is one and the
/// offsets line up in the original string.
fn split<'a>(text: &'a str, needle: &str) -> Option<(&'a str, &'a str, &'a str)> {
    if needle.is_empty() {
        return None;
    }
    let lowered = text.to_lowercase();
    // Folding can change a string's length; the byte offsets below are only
    // valid when it did not.
    if lowered.len() != text.len() {
        return None;
    }
    let start = lowered.find(needle)?;
    let end = start + needle.len();
    if !text.is_char_boundary(start) || !text.is_char_boundary(end) {
        return None;
    }
    Some((&text[..start], &text[start..end], &text[end..]))
}

fn percentiles(values: &[f32]) -> (f32, f32) {
    if values.is_empty() {
        return (0.0, 0.0);
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f32::total_cmp);
    let at = |fraction: f32| {
        let index = ((sorted.len() - 1) as f32 * fraction).round() as usize;
        sorted[index.min(sorted.len() - 1)]
    };
    (at(0.5), at(0.95))
}

/// `%LOCALAPPDATA%\ClipPlus\cpui-spike.log`, appended to across runs.
fn open_log() -> Option<File> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    let directory = PathBuf::from(base).join("ClipPlus");
    std::fs::create_dir_all(&directory).ok()?;
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(directory.join("cpui-spike.log"))
        .ok()
}

fn main() -> Result<(), cpui::Error> {
    cpui::run_in_background(Options::new("ClipPlus · CPUI spike"), Popup::new())
}
