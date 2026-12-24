//! The CPUI application: one `App` owning every window the old Win32 build had.
//!
//! The platform thread still owns the hotkey, the clipboard listener and the tray;
//! it reaches this thread through a channel plus a `Waker`. Everything that draws
//! lives here now, and every window is a `cpui::Window` of this one app.

mod cleanup;
mod edit;
mod popup;
mod settings_ui;

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cpui::{
    App, AppControl, Appearance, Bitmap, FontKind, FontSet, FontSpec, FontStack, FontWeight,
    FontWeights, GenericFamily, Locale, Options, Theme, Ui, Waker, Window,
};

use crate::clip::ClipPayload;
use crate::index::{ChipFilter, ClipSummary};
use crate::log;
use crate::settings;
use crate::store::{BinPreview, DupeScan, MachineTab, Store, TabId, UsageScan};
use crate::win;

/// Default font size used by layout regression tests.
#[cfg(test)]
const UI_FONT_SIZE: f32 = settings::DEFAULT_UI_FONT_SIZE as f32;

/// The popup's size and minimum, both in logical pixels at 96 DPI.
const POPUP_WIDTH: f32 = 620.0;
const POPUP_HEIGHT: f32 = 480.0;
const POPUP_MIN_WIDTH: f32 = 500.0;
const POPUP_MIN_HEIGHT: f32 = 300.0;

/// One history row: a preview, its source and a little breathing room.
const ROW_HEIGHT: f32 = 52.0;

/// The row cap the old list used; beyond this a search is the way to find a clip.
const MAX_RESULTS: usize = 300;

/// How long a hide may wait for the hotkey's keys to come back up. Hiding while
/// they are down strands their key-ups in whatever window gets the focus, and
/// an IME can turn one into a stray 右Alt that fires the hotkey again.
const HOTKEY_RELEASE_WAIT_MS: i64 = 1000;
const HOTKEY_POLL_MS: u64 = 16;

/// Deactivation inside this window after a show does not hide the popup: the
/// first instants jitter while the foreground changes hands.
const SHOW_GRACE_MS: i64 = 300;

/// Thumbnails decode into this box edge; the row scales the result.
const THUMB_PX: usize = 96;
const THUMB_CACHE_CAP: usize = 160;

const HINT_WHEN_EMPTY: &str = "没有匹配的记录";
const LOADING_HINT: &str = "正在加载完整内容 …";

/// The search syntax, available without leaving the popup.
const HELP_TEXT: &str = "\
默认只搜记录内容（前 512 字），空格分开的每个词都要命中，顺序和距离随便。
中文可以输拼音：hyjl 或 huiyijilu 都能找到「会议记录」（首字母和全拼都认）。

搜索框上方的筛选栏：
  应用 / 标题       点亮后，输入的词也会去搜来源程序（exe 名）和复制那一刻的窗口标题；
                    搜索范围会一直记着，不随弹窗关闭重置
  全部类型          点开筛 文本 / 图片 / 文件
  不限时间          点开筛 今天 / 近7天 / 近30天；类型和时间每次打开弹窗会清空

要打字也可以用字段词缀，和按钮、和普通词都能混用：
  app:chrome        来源程序（只存 exe 名）
  title:报表        当时那个窗口的标题（存 120 字）
  time:02-14        行上显示的时间，也能写 time:2025-02
  machine:本机      机器：本机，或对方的机器 id
  kind:图片         类型：文本/图片/文件，也可写 text/image/files

不认识的词缀不算词缀——文本里写着 12:30 的照样搜得到（全角冒号 ： 也认）。";

// ------------------------------------------------------------------ window ids

pub(super) fn popup_window() -> Window {
    Window::named("popup")
}

pub(super) fn settings_window() -> Window {
    Window::named("settings")
}

pub(super) fn cleanup_window() -> Window {
    Window::named("cleanup")
}

pub(super) fn edit_window() -> Window {
    Window::named("edit")
}

/// One native font set for the app. The preview has a normal baseline so
/// entered weights stay absolute even when the UI itself starts heavier.
fn font_options(
    title: impl Into<String>,
    family: Option<&str>,
    size: u32,
    weight: u32,
) -> (Options, FontKind) {
    let size = size.clamp(settings::MIN_UI_FONT_SIZE, settings::MAX_UI_FONT_SIZE);
    let weight = weight.clamp(settings::MIN_UI_FONT_WEIGHT, settings::MAX_UI_FONT_WEIGHT);
    let mut fonts = FontSet::default();
    // The chosen family first, then the old default chain, so a missing font or a
    // character the chosen family lacks still has the Chinese faces to fall back on.
    let mut ui = Vec::with_capacity(4);
    if let Some(name) = family.map(str::trim).filter(|name| !name.is_empty()) {
        ui.push(FontSpec::Name(name.to_string()));
    }
    ui.push(FontSpec::Name("Microsoft YaHei UI".to_string()));
    ui.push(FontSpec::Name("Microsoft YaHei".to_string()));
    ui.push(FontSpec::Generic(GenericFamily::SystemUi));
    fonts.ui = ui;
    fonts.weights = FontWeights::uniform(FontWeight(weight as u16));
    fonts.cjk_language = Some("zh-cn".to_string());
    let preview_stack = FontStack::proportional(fonts.ui.clone()).weight(FontWeight::NORMAL);
    let preview = fonts.add(preview_stack);
    let options = Options::new(title)
        .theme(Theme::dark().with_font_size(size as f32))
        .appearance(Appearance::Dark)
        .locale(Locale::zh_cn())
        .fonts(fonts);
    (options, preview)
}

fn base_options(title: impl Into<String>) -> Options {
    let current = crate::current_settings().unwrap_or_default();
    font_options(
        title,
        current.ui_font_family.as_deref(),
        current.ui_font_size,
        current.ui_font_weight,
    )
    .0
}

/// Fonts are shared by every renderer, and loaded by CPUI at startup.
pub fn app_options() -> (Options, FontKind) {
    let current = crate::current_settings().unwrap_or_default();
    font_options(
        "ClipPlus",
        current.ui_font_family.as_deref(),
        current.ui_font_size,
        current.ui_font_weight,
    )
}

// --------------------------------------------------------------------- events

pub enum Event {
    Platform(crate::platform::PlatformEvent),
    Thumb(ThumbResult),
    Hydrated(Hydrated),
    /// A hand delete finished off the UI thread. `deleted` counts rows that are
    /// gone, `marked` the ones that got a tombstone because the database belongs
    /// to another instance's month.
    Deleted { deleted: usize, marked: usize },
    Usage(Box<UsageScan>),
    Bins(Box<BinPreview>),
    Dupes(Box<DupeScan>),
    BinsDone(String),
    DupesDone(String),
    /// The installed font families, read off the UI thread because the first
    /// scan of the font files can take a moment.
    Fonts(Vec<String>),
    /// The hotkey's keys are finally up; the number is the popup epoch that
    /// asked, so a stale wait cannot close a later summon.
    KeyReleased(usize),
    /// The history finished reaching the index, which the boot worker built after
    /// the tray was already up.
    Indexed,
}

pub(super) struct ThumbResult {
    stem: String,
    width: usize,
    height: usize,
    rgba: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum HydrateAction {
    Paste,
    Copy,
    Edit,
    Favorite,
}

pub(super) struct Hydrated {
    id: usize,
    action: HydrateAction,
    stems: Vec<String>,
    payload: Option<ClipPayload>,
}

// ---------------------------------------------------------------- popup state

/// The time button's presets. Held as the preset rather than a timestamp, so the
/// cutoff follows the clock: "近7天" picked yesterday means seven days from now.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum TimeChip {
    #[default]
    All,
    Today,
    Seven,
    Thirty,
}

impl TimeChip {
    fn since_ms(self, now: i64) -> Option<i64> {
        const DAY_MS: i64 = 24 * 60 * 60 * 1000;

        match self {
            TimeChip::All => None,
            TimeChip::Today => {
                let t = win::local_datetime(now);
                let into_day = i64::from(t.hour) * 3_600_000
                    + i64::from(t.minute) * 60_000
                    + i64::from(t.second) * 1_000
                    + i64::from(t.milliseconds);
                Some(now - into_day)
            }
            TimeChip::Seven => Some(now - 7 * DAY_MS),
            TimeChip::Thirty => Some(now - 30 * DAY_MS),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum KindChip {
    #[default]
    All,
    Text,
    Image,
    Files,
}

impl KindChip {
    fn kind(self) -> Option<crate::clip::ClipKind> {
        match self {
            KindChip::All => None,
            KindChip::Text => Some(crate::clip::ClipKind::Text),
            KindChip::Image => Some(crate::clip::ClipKind::Image),
            KindChip::Files => Some(crate::clip::ClipKind::Files),
        }
    }
}

const KIND_OPTIONS: [(KindChip, &str); 4] = [
    (KindChip::All, "全部类型"),
    (KindChip::Text, "文本"),
    (KindChip::Image, "图片"),
    (KindChip::Files, "文件"),
];

const TIME_OPTIONS: [(TimeChip, &str); 4] = [
    (TimeChip::All, "不限时间"),
    (TimeChip::Today, "今天"),
    (TimeChip::Seven, "近7天"),
    (TimeChip::Thirty, "近30天"),
];

/// What the four filter controls hold. The two boxes are search *scope* and
/// persist across opens; the two menus are filters and reset with the box.
#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct Chips {
    in_app: bool,
    in_title: bool,
    kind: KindChip,
    time: TimeChip,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    Paste,
    Copy,
    Edit,
    Pin,
    Favorite,
    Delete,
    SelectAll,
    Help,
}

// ---------------------------------------------------------------- edit/cleanup

pub(super) struct EditState {
    stem: String,
    text: String,
    error: Option<String>,
}

#[derive(Default)]
pub(super) struct SettingsDraft {
    hotkey: String,
    sync_root: String,
    machine_name: String,
    retention_text: u32,
    retention_images: u32,
    retention_files: u32,
    max_blob_mb: u32,
    inline_limit: u32,
    rescan: u32,
    font_size: u32,
    font_weight: u32,
    font_family: String,
    capture_text: bool,
    capture_images: bool,
    capture_files: bool,
    write_blobs: bool,
    error: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(super) enum SettingsPage {
    #[default]
    General,
    Capture,
    Fonts,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(super) enum CleanupPage {
    #[default]
    Overview,
    Bins,
    Dupes,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum BinScopeChip {
    #[default]
    Days,
    Count,
}

#[derive(Default)]
pub(super) struct CleanupState {
    page: CleanupPage,
    /// One row per machine, as the overview table shows it.
    usage_rows: Vec<UsageRow>,
    /// Sidecars, unreadable databases and the other symptoms, verbatim.
    usage_notes: Vec<String>,
    /// The totals line under the table.
    usage_summary: String,
    usage_running: bool,
    /// Total bytes of the last report, for the overview's headline figure.
    usage_total: Option<u64>,
    bins_scope: BinScopeChip,
    bins_days: u32,
    bins_keep: u32,
    bins_loading: bool,
    bins_pending: Option<Box<BinPreview>>,
    dupes_pending: Option<Box<DupeScan>>,
    dupes_loading: bool,
    in_flight: bool,
    status: String,
    open_bins: bool,
    open_dupes: bool,
}

impl CleanupState {
    fn defaults() -> CleanupState {
        CleanupState {
            bins_days: 30,
            bins_keep: 100,
            ..CleanupState::default()
        }
    }
}

/// A machine as its row in the overview table: already formatted, because the
/// numbers are read from disk rather than computed per frame.
pub(super) struct UsageRow {
    pub(super) machine: String,
    pub(super) dbs: String,
    pub(super) size: String,
    pub(super) images: String,
    pub(super) texts: String,
    pub(super) rows: String,
    pub(super) newest: String,
}

// ------------------------------------------------------------------- the app

pub struct Desktop {
    store: Arc<Store>,
    events: Receiver<Event>,
    tx: Sender<Event>,
    waker: Arc<Mutex<Option<Waker>>>,

    platform_started: bool,
    popup_open: bool,
    /// The popup was just summoned and has not asked the system for the
    /// foreground yet; the first frame does it explicitly, as the Win32
    /// popup had to.
    popup_focus_pending: bool,
    /// The editor closed over an open popup: put the keyboard back in the
    /// search box, as the Win32 editor did.
    popup_search_focus_pending: bool,
    settings_focus_pending: bool,
    cleanup_focus_pending: bool,
    edit_focus_pending: bool,
    /// An open request was queued during this update, so the window list still
    /// predates it. Reconciliation waits for the next update.
    opened_this_update: bool,
    query: String,
    seen_query: String,
    items: Vec<ClipSummary>,
    tabs: Vec<MachineTab>,
    /// The index generation `tabs` was built from. The strip is rebuilt only when
    /// the index moved, not on every keystroke.
    tabs_generation: Option<u64>,
    /// Whether the boot worker was already sent to read the history.
    index_started: bool,
    tab: TabId,
    chips: Chips,
    selected: BTreeSet<usize>,
    caret: usize,
    anchor: usize,
    scroll_to_caret: bool,
    /// Open at the end instead of showing one row. A list that sticks to its end
    /// already belongs there, and `scroll_to_end` needs no viewport to say so,
    /// while `scroll_to_row` falls back to the window's height when the list has
    /// not been laid out yet.
    scroll_to_end: bool,
    needs_refresh: bool,
    visible_rows: usize,
    /// Frames left to mark the popup's client area as needing a full repaint, so
    /// CPUI copies its whole buffer to the window instead of only the rectangles
    /// this frame painted. A window starts out holding what the screen had where
    /// it appeared, and a partial copy left the rest showing.
    popup_full_frames: u8,
    /// Two-step size nudge for the first popup a process shows: 1 asks for a window
    /// one pixel taller, 2 and 3 put the size back. Only a real resize makes CPUI
    /// draw a frame whole rather than the damage alone.
    popup_nudge: u8,
    /// The size to go back to after the nudge, as the frame that nudged saw it.
    popup_nudge_restore: Option<(f32, f32)>,
    /// Whether this process has opened the popup before. The first one is the one
    /// that comes up partly drawn, so it is the only one nudged.
    popup_shown_before: bool,
    /// Whether the next frame should log the list it laid out. One line per open,
    /// so a report of "only a few rows" arrives with the numbers that tell it apart
    /// from the index having lost rows.
    popup_report_frame: bool,
    /// Which half of the popup the last keystroke belongs to. Clicking a row
    /// puts it in the list; typing puts it back in the search box.
    list_focused: bool,
    search_focused: bool,
    /// The row a press started on, and whether the press was merging into an
    /// existing selection (Ctrl held).
    drag: Option<(usize, bool)>,
    drag_row: Option<usize>,
    menu_row: Option<usize>,
    delete_stems: Vec<String>,
    target: isize,
    shown_at: i64,
    /// When a click on another app closed the popup. The same tray click can
    /// arrive just after that foreground change; it must not reopen it.
    last_foreground_close: i64,
    /// Changes whenever the popup is summoned or dismissed; a hotkey-release
    /// wait from an older summon must not close a newer one.
    popup_epoch: usize,
    /// Guards hydration results: any close, open or newer request invalidates
    /// the ones still in flight.
    generation: usize,

    popup_position: Option<(i32, i32)>,
    popup_size: Option<(i32, i32)>,
    /// Layout at the primary press, to tell a drag or stretch (which is worth
    /// persisting on release) from a click on a row (which is not).
    popup_press_layout: Option<((i32, i32), (i32, i32))>,
    /// Stems whose payload lives in a `.bin` and is being read off the UI
    /// thread; their rows show the loading hint.
    loading_stems: HashSet<String>,
    /// A paste action that must run only once the popup has actually left the
    /// screen, so the injected keys land in the target, not in a topmost window.
    pending_paste: Option<ClipPayload>,

    thumbs: HashMap<String, Bitmap>,
    thumb_order: VecDeque<String>,
    thumb_pending: HashSet<String>,
    thumb_tx: Option<Sender<String>>,

    modal: bool,
    edit: Option<EditState>,

    settings: SettingsDraft,
    settings_page: SettingsPage,
    font_preview: FontKind,
    settings_focus: bool,
    settings_seen: bool,
    recording: bool,
    /// The help dialog was open last frame, so its close can return the focus
    /// to the search box the way the Win32 popup's always-focused edit did.
    help_was_open: bool,
    delete_was_open: bool,
    /// A CPUI dialog (help or delete) is up inside the popup. A click on
    /// another app must not take the question down with the popup, the way
    /// the Win32 message boxes held it.
    popup_dialog_open: bool,

    cleanup: CleanupState,
    cleanup_seen: bool,
    /// Installed families for the settings font picker, filled once.
    font_families: Option<Vec<String>>,
    fonts_loading: bool,
    /// Keys found down by the recorder's hardware poll, and whether that poll has
    /// been primed. CPUI's per-frame key list did not reach this window reliably.
    hotkey_probe: HashSet<u32>,
    hotkey_probe_ready: bool,
}

impl Desktop {
    pub fn new(
        store: Arc<Store>,
        events: Receiver<Event>,
        tx: Sender<Event>,
        font_preview: FontKind,
    ) -> Desktop {
        let waker: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));
        // One worker, serially reading payloads and decoding thumbnails. The
        // reads can be OneDrive placeholders, so they must never happen on the
        // frame thread.
        let (thumb_tx, thumb_rx) = std::sync::mpsc::channel::<String>();
        {
            let store = Arc::clone(&store);
            let tx = tx.clone();
            let waker = Arc::clone(&waker);
            if let Err(err) = std::thread::Builder::new()
                .name("clipplus-thumbs".into())
                .spawn(move || {
                    for stem in thumb_rx {
                        let Some(ClipPayload::Image(png)) = store.read_payload(&stem) else {
                            continue;
                        };
                        let Some((width, height, rgba)) = crate::thumb::decode_png_rgba(&png)
                        else {
                            continue;
                        };
                        let (width, height, rgba) =
                            crate::thumb::downscale_rgba(&rgba, width, height, THUMB_PX);
                        let _ = tx.send(Event::Thumb(ThumbResult {
                            stem,
                            width,
                            height,
                            rgba,
                        }));
                        wake(&waker);
                    }
                })
            {
                log::warn(&format!(
                    "thumbnail worker could not be spawned: {err}; image rows keep their placeholder"
                ));
            }
        }

        Desktop {
            store,
            events,
            tx,
            waker,
            platform_started: false,
            popup_open: false,
            popup_focus_pending: false,
            popup_search_focus_pending: false,
            settings_focus_pending: false,
            cleanup_focus_pending: false,
            edit_focus_pending: false,
            opened_this_update: false,
            query: String::new(),
            seen_query: String::new(),
            items: Vec::new(),
            tabs: Vec::new(),
            tabs_generation: None,
            index_started: false,
            tab: TabId::All,
            chips: Chips::default(),
            selected: BTreeSet::new(),
            caret: 0,
            anchor: 0,
            scroll_to_caret: false,
            scroll_to_end: false,
            needs_refresh: false,
            visible_rows: 8,
            popup_full_frames: 0,
            popup_report_frame: false,
            popup_nudge: 0,
            popup_nudge_restore: None,
            popup_shown_before: false,
            list_focused: false,
            search_focused: false,
            drag: None,
            drag_row: None,
            menu_row: None,
            delete_stems: Vec::new(),
            target: 0,
            shown_at: 0,
            last_foreground_close: 0,
            popup_epoch: 0,
            generation: 0,
            popup_position: None,
            popup_size: None,
            popup_press_layout: None,
            loading_stems: HashSet::new(),
            pending_paste: None,
            thumbs: HashMap::new(),
            thumb_order: VecDeque::new(),
            thumb_pending: HashSet::new(),
            thumb_tx: Some(thumb_tx),
            modal: false,
            edit: None,
            settings: SettingsDraft::default(),
            settings_page: SettingsPage::General,
            font_preview,
            settings_focus: false,
            settings_seen: false,
            recording: false,
            help_was_open: false,
            delete_was_open: false,
            popup_dialog_open: false,
            cleanup: CleanupState::defaults(),
            cleanup_seen: false,
            font_families: None,
            fonts_loading: false,
            hotkey_probe: HashSet::new(),
            hotkey_probe_ready: false,
        }
    }

    /// The platform thread is started from the first update rather than `main`:
    /// the CPUI event loop creates it and sets per-monitor DPI awareness before
    /// any Win32 window (the tray, the message-only window) exists.
    fn start_platform(&mut self) {
        if self.platform_started {
            return;
        }
        self.platform_started = true;

        let tx = Mutex::new(self.tx.clone());
        let waker = Arc::clone(&self.waker);
        crate::platform::start(Box::new(move |event| {
            if let Ok(tx) = tx.lock() {
                let _ = tx.send(Event::Platform(event));
            }
            if let Ok(slot) = waker.lock() {
                if let Some(waker) = slot.as_ref() {
                    waker.wake();
                }
            }
        }));
    }

    /// Reads the history on a worker, so the tray does not wait for it.
    ///
    /// `Store::new_pending` starts empty on purpose: the first frame would
    /// otherwise be behind a walk of every database in the sync folder. The writer
    /// waits for `mark_ready`, so a clip copied in the first moments is queued
    /// rather than stored without the hash set that stops a re-copy from being
    /// stored twice.
    fn start_indexing(&mut self) {
        if self.index_started {
            return;
        }
        self.index_started = true;

        let store = Arc::clone(&self.store);
        let tx = self.tx.clone();
        let waker = Arc::clone(&self.waker);
        let spawned = std::thread::Builder::new()
            .name("clipplus-index".into())
            .spawn(move || {
                store.rescan();
                store.mark_ready();
                let _ = tx.send(Event::Indexed);
                wake(&waker);
            });

        if let Err(err) = spawned {
            // An empty index is bad; a writer that waits forever for one is worse.
            log::error(&format!(
                "index worker could not be spawned: {err}; keeping the empty index"
            ));
            self.store.mark_ready();
            self.needs_refresh = true;
        }
    }

    // ------------------------------------------------------------ window setup

    fn popup_options(&self) -> Options {
        let size = self
            .popup_size
            .unwrap_or((POPUP_WIDTH as i32, POPUP_HEIGHT as i32));

        // Neither smaller than the three-row minimum nor larger than the work
        // area it is about to open on: a size remembered from a bigger monitor
        // must not open hanging off this one.
        let anchor = self
            .popup_position
            .map(|(x, y)| win::POINT { x, y })
            .unwrap_or_else(win::cursor_position);
        let area = win::work_area_at(anchor);
        let scale = monitor_scale(anchor.x, anchor.y);
        let max_width = (((area.right - area.left) as f64 / scale).round() as i32)
            .max(POPUP_MIN_WIDTH as i32) as f32;
        let max_height = (((area.bottom - area.top) as f64 / scale).round() as i32)
            .max(POPUP_MIN_HEIGHT as i32) as f32;
        let width = (size.0 as f32).clamp(POPUP_MIN_WIDTH, max_width);
        let height = (size.1 as f32).clamp(POPUP_MIN_HEIGHT, max_height);

        let mut options = base_options("ClipPlus")
            .size(width, height)
            .min_size(POPUP_MIN_WIDTH, POPUP_MIN_HEIGHT)
            .decorations(false)
            .always_on_top(true)
            .skip_taskbar(true)
            .resizable(true);

        if let Some((x, y)) = self.popup_position {
            // Remembered in physical pixels, the units Win32 reports; CPUI
            // places windows in logical ones, so the clamped point is converted
            // with the scale of the monitor it lands on.
            let (x, y) = clamp_position((x, y), (width as i32, height as i32));
            let scale = monitor_scale(x, y);
            options = options.position(
                (x as f64 / scale).round() as i32,
                (y as f64 / scale).round() as i32,
            );
        } else {
            let (x, y) = centered_on_cursor(width, height);
            options = options.position(x, y);
        }

        options
    }

    fn open_popup(&mut self, app: &mut AppControl<'_>) {
        self.query.clear();
        self.seen_query.clear();
        self.chips.kind = KindChip::All;
        self.chips.time = TimeChip::All;
        self.menu_row = None;
        self.drag = None;
        self.drag_row = None;
        self.delete_stems.clear();
        self.loading_stems.clear();
        self.popup_search_focus_pending = false;
        self.popup_press_layout = None;
        self.pending_paste = None;
        self.list_focused = false;
        self.search_focused = true;
        self.help_was_open = false;
        self.delete_was_open = false;
        self.popup_dialog_open = false;
        self.popup_full_frames = 3;
        self.popup_report_frame = true;
        self.popup_nudge = if self.popup_shown_before { 0 } else { 1 };
        self.popup_nudge_restore = None;
        self.popup_shown_before = true;
        self.refresh(true);
        self.scroll_to_end = true;
        self.scroll_to_caret = false;

        let current = crate::current_settings();
        self.popup_size = current
            .as_ref()
            .and_then(|settings| settings.popup_size)
            .or(Some((POPUP_WIDTH as i32, POPUP_HEIGHT as i32)));
        self.popup_position = current
            .as_ref()
            .and_then(|settings| settings.popup_position);

        // Captured BEFORE this window takes focus, otherwise it is already too
        // late. The launcher-palette rule lives in `paste.rs`.
        self.target = crate::paste::capture_paste_target();
        self.shown_at = settings::now_ms();
        self.last_foreground_close = 0;
        self.popup_epoch = self.popup_epoch.wrapping_add(1);
        self.generation = self.generation.wrapping_add(1);
        self.popup_open = true;
        self.popup_focus_pending = true;
        self.opened_this_update = true;
        self.modal = self.edit.is_some();

        log::info(&format!(
            "popup opening: {} row(s), size {:?}, position {:?}",
            self.items.len(),
            self.popup_size,
            self.popup_position
        ));
        let options = self.popup_options();
        app.open_window(popup_window(), options);
    }

    /// State that must change whether the popup is closed by our UI or by the
    /// system (Alt+F4): save the layout and invalidate any hydration in flight.
    fn begin_close_popup(&mut self) {
        self.save_layout();
        self.popup_open = false;
        self.popup_focus_pending = false;
        self.popup_search_focus_pending = false;
        self.popup_press_layout = None;
        self.loading_stems.clear();
        self.popup_epoch = self.popup_epoch.wrapping_add(1);
        self.generation = self.generation.wrapping_add(1);
        self.drag = None;
        self.drag_row = None;
        self.menu_row = None;
        self.list_focused = false;
        self.search_focused = false;
        self.help_was_open = false;
        self.delete_was_open = false;
        self.popup_dialog_open = false;
        self.delete_stems.clear();
        self.modal = self.edit.is_some();
    }

    fn close_popup(&mut self, app: &mut AppControl<'_>) {
        self.begin_close_popup();
        app.close_window(popup_window());
    }

    fn save_layout(&mut self) {
        let (Some(position), Some(size)) = (self.popup_position, self.popup_size) else {
            return;
        };
        crate::remember_popup_layout(position, size);
    }

    /// Reads the installed families once, on a worker: the first call scans
    /// font files, which is too slow to do inside a frame.
    fn start_font_list(&mut self) {
        if self.fonts_loading || self.font_families.is_some() {
            return;
        }
        self.fonts_loading = true;
        let tx = self.tx.clone();
        let waker = Arc::clone(&self.waker);
        std::thread::spawn(move || {
            let names = cpui_render::installed_fonts()
                .iter()
                .map(|family| family.name.clone())
                .collect();
            let _ = tx.send(Event::Fonts(names));
            wake(&waker);
        });
    }

    /// Reads the hardware keyboard for a combination, the same state the tray
    /// hotkey is registered from. CPUI's per-frame key list never reached this
    /// window reliably, and a recorder that silently never fires is worse than
    /// polling four dozen keys once a frame.
    fn poll_hotkey_keys(&mut self) -> Option<String> {
        let mut down = HashSet::new();
        for vk in hotkey_probe_keys() {
            if win::key_held(vk as i32) {
                down.insert(vk);
            }
        }
        let previous = std::mem::replace(&mut self.hotkey_probe, down);
        if !self.hotkey_probe_ready {
            self.hotkey_probe_ready = true;
            return None;
        }

        let modifiers = win::held_modifiers();
        let fresh: Vec<u32> = self.hotkey_probe.difference(&previous).copied().collect();
        for vk in fresh {
            if !hotkey_key_counts(modifiers, vk) {
                continue;
            }
            if let Some(hotkey) = settings::Hotkey::new(modifiers, vk) {
                return Some(hotkey.text());
            }
        }
        None
    }

    fn open_settings(&mut self, app: &mut AppControl<'_>) {
        if !app.windows().contains(&settings_window()) {
            self.fill_settings();
        }
        self.settings_seen = true;
        self.settings_focus_pending = true;
        self.opened_this_update = true;
        log::info("settings window opening");
        let (x, y) = centered_on_cursor(740.0, 620.0);
        let options = base_options("ClipPlus 设置")
            .size(740, 620)
            .min_size(600, 480)
            .position(x, y)
            .resizable(true);
        app.open_window(settings_window(), options);
    }

    fn fill_settings(&mut self) {
        let Some(current) = crate::current_settings() else {
            return;
        };

        self.settings = SettingsDraft {
            hotkey: current.hotkey.clone(),
            sync_root: current.sync_root_override.clone().unwrap_or_default(),
            machine_name: settings::read_machine_name(&current.sync_root, &current.machine_id)
                .unwrap_or_default(),
            retention_text: current.retention_days_for(crate::clip::ClipKind::Text),
            retention_images: current.retention_days_for(crate::clip::ClipKind::Image),
            retention_files: current.retention_days_for(crate::clip::ClipKind::Files),
            max_blob_mb: (current.max_blob_bytes / (1024 * 1024)) as u32,
            inline_limit: current.inline_text_limit as u32,
            rescan: current.rescan_seconds as u32,
            font_size: current.ui_font_size,
            font_weight: current.ui_font_weight,
            font_family: current.ui_font_family.clone().unwrap_or_default(),
            capture_text: current.capture_text,
            capture_images: current.capture_images,
            capture_files: current.capture_files,
            write_blobs: current.write_blobs,
            error: None,
        };
        self.settings_page = SettingsPage::General;
        // The click that opens the window is still down: let the recorder learn
        // which keys are already held before it starts reporting new ones.
        self.hotkey_probe_ready = false;
        self.hotkey_probe.clear();
        self.settings_focus = false;
        self.recording = false;
    }

    /// The settings window is gone, however it went: put the global hotkey back.
    fn settings_closed(&mut self) {
        self.recording = false;
        self.settings_focus_pending = false;
        if self.settings_focus {
            self.settings_focus = false;
        }
        crate::apply_hotkey();
    }

    fn cleanup_closed(&mut self) {
        self.cleanup_focus_pending = false;
        if self.settings_seen && self.edit.is_none() && !self.popup_open {
            // The cleanup window was opened from settings; closing it hands
            // the foreground back there, as the Win32 pair did.
            self.settings_focus_pending = true;
        }
        self.cleanup.open_bins = false;
        self.cleanup.open_dupes = false;

        // A closed window drops a confirm dialog, which is the only path that
        // held the in-flight slot without a background thread behind it. A scan
        // or a run still owns the slot and releases it on its own result.
        let bins = self.cleanup.bins_pending.take().is_some();
        let dupes = self.cleanup.dupes_pending.take().is_some();
        if bins || dupes {
            self.cleanup.in_flight = false;
        }
    }

    fn edit_options() -> Options {
        let (x, y) = centered_on_cursor(560.0, 400.0);
        base_options("ClipPlus 编辑")
            .size(560, 400)
            .min_size(380, 340)
            .position(x, y)
            .resizable(true)
            .always_on_top(true)
    }

    fn open_editor(&mut self, app: &mut AppControl<'_>, stem: &str, text: String) {
        self.edit = Some(EditState {
            stem: stem.to_string(),
            text,
            error: None,
        });
        self.edit_focus_pending = true;
        self.opened_this_update = true;
        self.modal = true;
        log::info(&format!("editor opening for {stem}"));
        app.open_window(edit_window(), Self::edit_options());
    }

    fn edit_closed(&mut self) {
        self.edit_focus_pending = false;
        self.edit = None;
        self.modal = false;
        if self.popup_open {
            self.popup_search_focus_pending = true;
        }
    }

    // --------------------------------------------------------------- data load

    fn refresh(&mut self, reset_selection: bool) {
        // The strip only moves when the index does. Asking for it on every keystroke
        // meant a walk of the whole history beside the query the same keystroke ran.
        if let Some((generation, tabs)) = self.store.machines_since(self.tabs_generation) {
            self.tabs = tabs;
            self.tabs_generation = Some(generation);
        }
        if !self.tabs.iter().any(|tab| tab.id == self.tab) {
            self.tab = TabId::All;
        }

        let chips = ChipFilter {
            in_app: self.chips.in_app,
            in_title: self.chips.in_title,
            kind: self.chips.kind.kind(),
            since_ms: self.chips.time.since_ms(settings::now_ms()),
        };

        // Bottom-up: the newest clip is the last row, the one next to the search
        // box, so this is the reverse of the ranking order the index hands out.
        let mut items = match &self.tab {
            TabId::Favorites => self
                .store
                .query_favorites(&self.query, &chips, MAX_RESULTS),
            TabId::All => self
                .store
                .query(None, &self.query, &chips, MAX_RESULTS),
            TabId::Machine(machine) => self
                .store
                .query(Some(machine.as_str()), &self.query, &chips, MAX_RESULTS),
        };
        items.reverse();
        self.items = items;
        self.seen_query = self.query.clone();
        self.needs_refresh = false;

        if reset_selection || self.selected.iter().any(|index| *index >= self.items.len()) {
            self.selected.clear();
            self.caret = self.items.len().saturating_sub(1);
            if !self.items.is_empty() {
                self.selected.insert(self.caret);
            }
            self.anchor = self.caret;
            self.scroll_to_caret = true;
        }
    }

    fn start_thumb_requests(&mut self, stems: Vec<String>) {
        let Some(tx) = self.thumb_tx.as_ref() else {
            return;
        };

        for stem in stems {
            if self.thumbs.contains_key(&stem) {
                continue;
            }
            if self.thumb_pending.insert(stem.clone()) {
                let _ = tx.send(stem);
            }
        }
    }

    fn hydrate(&mut self, action: HydrateAction, stems: Vec<String>) {
        if stems.is_empty() {
            return;
        }

        let id = self.generation.wrapping_add(1);
        self.generation = id;
        self.loading_stems = stems.iter().cloned().collect();

        let store = Arc::clone(&self.store);
        let tx = self.tx.clone();
        let waker = Arc::clone(&self.waker);

        std::thread::spawn(move || {
            let payload = match action {
                HydrateAction::Paste | HydrateAction::Edit | HydrateAction::Favorite => {
                    store.read_payload(&stems[0])
                }
                HydrateAction::Copy => joined_payload(&store, &stems),
            };

            let _ = tx.send(Event::Hydrated(Hydrated {
                id,
                action,
                stems,
                payload,
            }));
            wake(&waker);
        });
    }

    // ------------------------------------------------------------------ events

    fn handle_event(&mut self, event: Event, app: &mut AppControl<'_>) {
        match event {
            Event::Platform(crate::platform::PlatformEvent::Hotkey) => {
                // While the editor is up the popup is deliberately held below it;
                // toggling it would leave the editor orphaned.
                if self.edit.is_some() {
                    return;
                }
                if self.popup_open {
                    if hotkey_keys_held() {
                        self.begin_hotkey_hide();
                    } else {
                        self.close_popup(app);
                    }
                } else {
                    self.open_popup(app);
                }
            }
            Event::Platform(crate::platform::PlatformEvent::TrayToggle) => {
                if self.edit.is_some() {
                    return;
                }
                if self.popup_open {
                    self.close_popup(app);
                } else if settings::now_ms() - self.last_foreground_close >= SHOW_GRACE_MS {
                    self.open_popup(app);
                }
            }
            Event::Platform(crate::platform::PlatformEvent::TraySettings) => {
                // The editor is modal to the popup; a settings window raised
                // above it would leave two unrelated modals on screen.
                if self.edit.is_some() {
                    return;
                }
                if self.popup_open {
                    self.close_popup(app);
                }
                self.open_settings(app);
            }
            Event::Platform(crate::platform::PlatformEvent::Quit) => {
                self.begin_close_popup();
                app.close_window(settings_window());
                app.close_window(cleanup_window());
                app.close_window(edit_window());
                crate::platform::request_quit();
                app.quit();
            }
            Event::Platform(crate::platform::PlatformEvent::Foreground { pid, window }) => {
                // The Win32 settings window re-registered the hotkey on the
                // field's EN_KILLFOCUS, including when the whole window lost the
                // foreground. CPUI only reports widget focus on a frame, so the
                // foreground hook is what sees this case while the window sits
                // in the background.
                let own = pid == std::process::id();
                // Only our own windows need the title; reading another app's
                // caption is neither needed nor worth the round trip.
                let title = if own {
                    win::window_text(window)
                } else {
                    String::new()
                };
                // An IME candidate or tooltip can become foreground without
                // taking activation; the popup is still the window being used.
                let foreground_takes_no_activation = !own && win::is_no_activate(window);
                let settings_foreground = own && title == "ClipPlus 设置";
                if self.settings_seen
                    && (self.settings_focus || self.recording)
                    && !settings_foreground
                {
                    self.settings_focus = false;
                    self.recording = false;
                    crate::apply_hotkey();
                }

                // Another app, or another ClipPlus window that is not the
                // editor's modal hold, takes the popup down. The title is what
                // lets one process tell its own windows apart; the popup and
                // the editor are the two that keep it up.
                let popup_foreground = own && title == "ClipPlus";
                let editor_foreground = own && title == "ClipPlus 编辑";
                // A foreground change to a no-activate window (an IME candidate
                // is the common one) is not the user leaving the popup: the
                // popup is still this thread's active window.
                let popup_still_active = self.popup_open && {
                    let popup = win::find_own_visible_window("ClipPlus");
                    popup != 0 && win::active_window() == popup
                };
                if self.popup_open
                    && !self.modal
                    && !self.popup_dialog_open
                    && !popup_foreground
                    && !editor_foreground
                    && !popup_still_active
                    && !foreground_takes_no_activation
                    && settings::now_ms() - self.shown_at >= SHOW_GRACE_MS
                {
                    self.last_foreground_close = settings::now_ms();
                    self.close_popup(app);
                }
            }
            Event::KeyReleased(epoch) => {
                if self.popup_open && epoch == self.popup_epoch {
                    self.close_popup(app);
                }
            }
            Event::Indexed => {
                // The history reached the index after the tray was up. A popup that
                // was opened in the meantime had nothing to list; it takes the rows
                // now rather than on the next keystroke.
                log::info("index ready; refreshing the list");
                self.needs_refresh = true;
                if self.popup_open {
                    self.refresh(true);
                }
            }
            Event::Thumb(result) => self.finish_thumb(result),
            Event::Hydrated(done) => self.finish_hydrated(done, app),
            Event::Deleted { deleted, marked } => self.finish_deleted(deleted, marked),
            Event::Usage(scan) => {
                // Not gated on the window: the scan is started by the settings
                // button in the same frame that asks for the window, so it can
                // finish before CPUI has created it.
                self.cleanup.usage_running = false;
                self.cleanup.usage_total = Some(scan.db_bytes + scan.blob_bytes);
                self.cleanup.usage_rows = usage_rows(&scan);
                self.cleanup.usage_notes = usage_notes(&scan);
                self.cleanup.usage_summary = usage_summary(&scan);
            }
            Event::Fonts(names) => {
                self.fonts_loading = false;
                self.font_families = Some(names);
            }
            Event::Bins(preview) => {
                self.cleanup.bins_loading = false;
                if !app.windows().contains(&cleanup_window()) {
                    self.cleanup.in_flight = false;
                    return;
                }
                if preview.scan.doomed.is_empty() {
                    self.cleanup.in_flight = false;
                    let mut text = "没有可清理的 .bin 大条目。".to_string();
                    if preview.scan.skipped_live_month > 0 {
                        text.push_str(&format!(
                            "\n（另跳过 {} 条别机当月的）",
                            preview.scan.skipped_live_month
                        ));
                    }
                    self.cleanup.status = text;
                } else {
                    self.cleanup.bins_pending = Some(preview);
                    self.cleanup.open_bins = true;
                }
            }
            Event::BinsDone(report) => {
                self.cleanup.in_flight = false;
                self.cleanup.bins_loading = false;
                self.cleanup.status = report;
                if app.windows().contains(&cleanup_window()) {
                    self.start_usage();
                }
            }
            Event::Dupes(scan) => {
                self.cleanup.dupes_loading = false;
                if !app.windows().contains(&cleanup_window()) {
                    self.cleanup.in_flight = false;
                    return;
                }
                if scan.doomed.is_empty() {
                    self.cleanup.in_flight = false;
                    self.cleanup.status = "没有发现重复内容。".to_string();
                } else {
                    self.cleanup.dupes_pending = Some(scan);
                    self.cleanup.open_dupes = true;
                }
            }
            Event::DupesDone(report) => {
                self.cleanup.in_flight = false;
                self.cleanup.dupes_loading = false;
                self.cleanup.status = report;
                if app.windows().contains(&cleanup_window()) {
                    self.start_usage();
                }
            }
        }
    }

    /// A hotkey that means "put the popup away" usually has its own keys still
    /// down. Wait for the release, then let `Event::KeyReleased` close it.
    fn begin_hotkey_hide(&mut self) {
        let tx = self.tx.clone();
        let waker = Arc::clone(&self.waker);
        let epoch = self.popup_epoch;
        std::thread::spawn(move || {
            let deadline = settings::now_ms() + HOTKEY_RELEASE_WAIT_MS;
            while settings::now_ms() < deadline && hotkey_keys_held() {
                std::thread::sleep(Duration::from_millis(HOTKEY_POLL_MS));
            }
            let _ = tx.send(Event::KeyReleased(epoch));
            wake(&waker);
        });
    }

    fn finish_thumb(&mut self, result: ThumbResult) {
        let Some(bitmap) =
            Bitmap::from_rgba(result.width as u32, result.height as u32, result.rgba)
        else {
            // Keep the pending mark: every retry would fail the same way, and
            // the row stays on its placeholder instead of re-asking each frame.
            log::warn(&format!("thumbnail bitmap for {} failed", result.stem));
            return;
        };

        self.thumb_pending.remove(&result.stem);
        self.thumb_order.retain(|stem| stem != &result.stem);
        self.thumbs.insert(result.stem.clone(), bitmap);
        self.thumb_order.push_back(result.stem);

        while self.thumb_order.len() > THUMB_CACHE_CAP {
            let Some(oldest) = self.thumb_order.pop_front() else {
                break;
            };
            self.thumbs.remove(&oldest);
        }
    }

    fn finish_hydrated(&mut self, done: Hydrated, app: &mut AppControl<'_>) {
        if done.id != self.generation {
            log::info("a superseded hydration finished; dropped");
            return;
        }
        self.loading_stems.clear();

        match done.action {
            HydrateAction::Paste => match done.payload {
                Some(payload) => {
                    self.pending_paste = Some(payload);
                    self.close_popup(app);
                    // CPUI closes after update; wake once more to deliver the paste.
                    wake(&self.waker);
                }
                None => log::warn(&format!(
                    "nothing pasteable for {}; keeping the popup open",
                    done.stems.join(", ")
                )),
            },
            HydrateAction::Copy => match done.payload {
                Some(payload) => {
                    if crate::clipboard::write(&payload) {
                        log::info(&format!(
                            "copied {} clip(s) from the history list",
                            done.stems.len()
                        ));
                        self.close_popup(app);
                    } else {
                        log::warn("clipboard write failed; keeping the popup open");
                    }
                }
                None => log::warn(&format!("nothing copyable for {}", done.stems.join(", "))),
            },
            HydrateAction::Edit => match done.payload {
                Some(ClipPayload::Text(text)) => {
                    let stem = done.stems[0].clone();
                    self.open_editor(app, &stem, text);
                }
                Some(_) => log::warn("edit is text-only; refusing a non-text payload"),
                None => log::warn(&format!("nothing editable for {}", done.stems.join(", "))),
            },
            HydrateAction::Favorite => match done.payload {
                Some(payload) => {
                    let source = done.stems.first().cloned().unwrap_or_default();
                    match self.store.add_favorite(&source, &payload) {
                        Ok(()) => {
                            log::info(&format!("favorite added for {source}"));
                            if self.popup_open {
                                self.needs_refresh = true;
                            }
                        }
                        Err(reason) => log::warn(&format!("favorite failed: {reason}")),
                    }
                }
                None => log::warn(&format!(
                    "nothing favoritable for {}",
                    done.stems.join(", ")
                )),
            },
        }
    }

    // ---------------------------------------------------------------- selection

    fn move_caret(&mut self, delta: isize, extend: bool) {
        let count = self.items.len();
        if count == 0 {
            return;
        }

        let next = (self.caret as isize + delta).clamp(0, count as isize - 1) as usize;
        if extend {
            let first = self.anchor.min(next);
            let last = self.anchor.max(next);
            self.selected.clear();
            self.selected.extend(first..=last);
        } else {
            self.selected.clear();
            self.selected.insert(next);
            self.anchor = next;
        }

        self.caret = next;
        self.scroll_to_caret = true;
        self.list_focused = true;
    }

    fn select_all(&mut self) {
        if self.items.is_empty() {
            return;
        }
        self.selected.clear();
        self.selected.extend(0..self.items.len());
        self.list_focused = true;
    }

    fn select_row(&mut self, row: usize) {
        if self.items.is_empty() {
            return;
        }
        let row = row.min(self.items.len() - 1);
        self.selected.clear();
        self.selected.insert(row);
        self.caret = row;
        self.anchor = row;
        self.scroll_to_caret = true;
    }

    fn toggle_pin(&mut self) {
        let Some(summary) = self.items.get(self.caret) else {
            return;
        };
        let stem = summary.stem.clone();
        let pinned = summary.pinned;

        if !self.store.set_pinned(&stem, !pinned) {
            return;
        }

        self.refresh(false);
        if let Some(position) = self.items.iter().position(|item| item.stem == stem) {
            self.select_row(position);
        }
    }

    /// The star in a row: in history it snapshots the clip into the favorites
    /// store (or removes the snapshot when it is already lit); in the favorites
    /// tab it removes the favorite. A blob is hydrated off the UI thread first,
    /// the same route paste and edit take.
    fn toggle_favorite_row(&mut self, row: usize) {
        let Some(summary) = self.items.get(row).cloned() else {
            return;
        };
        let in_favorites = self.tab == TabId::Favorites;

        if in_favorites || summary.favorited {
            let removed = if in_favorites {
                self.store.remove_favorites(std::slice::from_ref(&summary.stem))
            } else {
                self.store.unfavorite_history(&summary.stem)
            };
            if removed == 0 {
                return;
            }
            self.refresh(false);
            if self.items.is_empty() {
                self.selected.clear();
                self.caret = 0;
                self.anchor = 0;
            } else {
                let next = row.min(self.items.len() - 1);
                self.selected.clear();
                self.selected.insert(next);
                self.caret = next;
                self.anchor = next;
                self.scroll_to_caret = true;
            }
            return;
        }

        if summary.has_blob {
            self.hydrate(HydrateAction::Favorite, vec![summary.stem]);
            return;
        }

        let Some(payload) = self.store.read_payload(&summary.stem) else {
            log::warn(&format!("nothing favoritable for {}", summary.stem));
            return;
        };
        match self.store.add_favorite(&summary.stem, &payload) {
            Ok(()) => {
                log::info(&format!("favorite added for {}", summary.stem));
                self.refresh(false);
            }
            Err(reason) => log::warn(&format!("favorite failed: {reason}")),
        }
    }

    fn selected_stems(&self) -> Vec<String> {
        // `selected` is a `BTreeSet`, so this is list order; a multi-copy joins
        // the clips oldest to newest, as the Win32 list did.
        self.selected
            .iter()
            .filter_map(|index| self.items.get(*index))
            .map(|item| item.stem.clone())
            .collect()
    }

    fn ask_delete(&mut self, ui: &mut Ui<'_>) {
        if self.tab == TabId::Favorites {
            self.remove_selected_favorites();
            return;
        }

        let mut stems = self.selected_stems();
        if stems.is_empty() {
            if let Some(item) = self.items.get(self.caret) {
                stems.push(item.stem.clone());
            }
        }
        if stems.is_empty() {
            return;
        }
        self.delete_stems = stems;
        ui.open_dialog("delete");
    }

    /// Removes the selected favorites at once. Unstarring is reversible from
    /// history while the original is still there, and the star itself toggles
    /// immediately, so this needs no confirmation dialog.
    fn remove_selected_favorites(&mut self) {
        let mut stems = self.selected_stems();
        if stems.is_empty() {
            if let Some(item) = self.items.get(self.caret) {
                stems.push(item.stem.clone());
            }
        }
        if stems.is_empty() {
            return;
        }

        let row = self.caret;
        if self.store.remove_favorites(&stems) == 0 {
            return;
        }
        self.refresh(false);
        if self.items.is_empty() {
            self.selected.clear();
            self.caret = 0;
            self.anchor = 0;
        } else {
            let next = row.min(self.items.len() - 1);
            self.selected.clear();
            self.selected.insert(next);
            self.caret = next;
            self.anchor = next;
            self.scroll_to_caret = true;
        }
    }

    fn apply_action(&mut self, action: Action, ui: &mut Ui<'_>) {
        match action {
            Action::Paste => {
                let Some(summary) = self.items.get(self.caret).cloned() else {
                    return;
                };
                if summary.has_blob {
                    self.hydrate(HydrateAction::Paste, vec![summary.stem]);
                } else if let Some(payload) = self.store.read_payload(&summary.stem) {
                    self.paste_now(ui, &payload);
                } else {
                    log::warn(&format!("nothing pasteable for {}", summary.stem));
                }
            }
            Action::Copy => {
                let stems = {
                    let selected = self.selected_stems();
                    if selected.is_empty() {
                        self.items
                            .get(self.caret)
                            .map(|item| vec![item.stem.clone()])
                            .unwrap_or_default()
                    } else {
                        selected
                    }
                };
                if stems.is_empty() {
                    return;
                }

                let any_blob = stems.iter().any(|stem| {
                    self.items
                        .iter()
                        .find(|item| &item.stem == stem)
                        .is_some_and(|item| item.has_blob)
                });

                if any_blob {
                    self.hydrate(HydrateAction::Copy, stems);
                    return;
                }

                if let Some(payload) = joined_payload(&self.store, &stems) {
                    if crate::clipboard::write(&payload) {
                        log::info(&format!(
                            "copied {} clip(s) from the history list",
                            stems.len()
                        ));
                        self.close_popup_ui(ui);
                    } else {
                        log::warn("clipboard write failed; keeping the popup open");
                    }
                }
            }
            Action::Edit => {
                let row = self.menu_row.unwrap_or(self.caret);
                let Some(summary) = self.items.get(row).cloned() else {
                    return;
                };
                if !self.store.can_edit(&summary.stem) {
                    return;
                }
                if summary.has_blob {
                    self.hydrate(HydrateAction::Edit, vec![summary.stem]);
                } else if let Some(payload) = self.store.read_payload(&summary.stem) {
                    if let ClipPayload::Text(text) = payload {
                        let stem = summary.stem.clone();
                        self.open_editor_ui(ui, &stem, text);
                    }
                } else {
                    log::warn(&format!("nothing editable for {}", summary.stem));
                }
            }
            Action::Pin => self.toggle_pin(),
            Action::Favorite => {
                let row = self.menu_row.unwrap_or(self.caret);
                self.toggle_favorite_row(row);
            }
            Action::Delete => self.ask_delete(ui),
            Action::SelectAll => self.select_all(),
            Action::Help => ui.open_dialog("help"),
        }
    }

    fn paste_now(&mut self, ui: &mut Ui<'_>, payload: &ClipPayload) {
        self.pending_paste = Some(payload.clone());
        self.close_popup_ui(ui);
    }

    fn close_popup_ui(&mut self, ui: &mut Ui<'_>) {
        self.begin_close_popup();
        ui.close_window();
    }

    fn open_editor_ui(&mut self, ui: &mut Ui<'_>, stem: &str, text: String) {
        self.edit = Some(EditState {
            stem: stem.to_string(),
            text,
            error: None,
        });
        self.edit_focus_pending = true;
        self.opened_this_update = true;
        self.modal = true;
        log::info(&format!("editor opening for {stem}"));
        ui.open_window(edit_window(), Self::edit_options());
    }
}

impl App for Desktop {
    fn update(&mut self, app: &mut AppControl<'_>) {
        *self.waker.lock().unwrap_or_else(|p| p.into_inner()) = Some(app.waker());
        self.start_platform();
        self.start_indexing();

        while let Ok(event) = self.events.try_recv() {
            self.handle_event(event, app);
        }

        // A paste waits until the popup is really gone: CPUI closes a window at
        // the end of the frame, and injecting while it is still topmost can put
        // the keystroke back into the popup itself.
        if !self.popup_open && !app.windows().contains(&popup_window()) {
            if let Some(payload) = self.pending_paste.take() {
                crate::paste::paste_back(self.target, &payload);
            }
        }

        // Windows can close behind our back (Alt+F4, an OS shutdown). Reconcile
        // the state the app tracks against what CPUI actually has open. A window
        // opened during this update is still only a request in the control list,
        // so this pass waits for the next update rather than closing what it
        // just opened.
        if !std::mem::take(&mut self.opened_this_update) {
            if self.popup_open && !app.windows().contains(&popup_window()) {
                self.begin_close_popup();
            }
            if self.settings_seen && !app.windows().contains(&settings_window()) {
                self.settings_seen = false;
                self.settings_closed();
            }
            if self.cleanup_seen && !app.windows().contains(&cleanup_window()) {
                self.cleanup_seen = false;
                self.cleanup_closed();
            }
            if self.edit.is_some() && !app.windows().contains(&edit_window()) {
                self.edit_closed();
            }
        }
    }

    fn close_requested(&mut self, window: Window) -> bool {
        if window == popup_window() {
            self.begin_close_popup();
        } else if window == settings_window() {
            self.settings_seen = false;
            self.settings_closed();
        } else if window == cleanup_window() {
            self.cleanup_seen = false;
            self.cleanup_closed();
        } else if window == edit_window() {
            self.edit_closed();
        }
        true
    }

    fn ui(&mut self, ui: &mut Ui<'_>) {
        let window = ui.window();
        if window == popup_window() {
            self.popup_ui(ui);
        } else if window == settings_window() {
            self.settings_ui(ui);
        } else if window == cleanup_window() {
            self.cleanup_ui(ui);
        } else if window == edit_window() {
            self.edit_ui(ui);
        }
    }
}

// -------------------------------------------------------------------- helpers

fn wake(slot: &Arc<Mutex<Option<Waker>>>) {
    if let Some(waker) = slot.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
        waker.wake();
    }
}

fn hotkey_keys_held() -> bool {
    let Some(hotkey) =
        crate::current_settings().and_then(|settings| settings::parse_hotkey(&settings.hotkey))
    else {
        return false;
    };

    let mut keys: Vec<i32> = Vec::new();
    if hotkey.modifiers & win::MOD_ALT != 0 {
        keys.push(win::VK_MENU);
    }
    if hotkey.modifiers & win::MOD_CONTROL != 0 {
        keys.push(win::VK_CONTROL as i32);
    }
    if hotkey.modifiers & win::MOD_SHIFT != 0 {
        keys.push(win::VK_SHIFT);
    }
    if hotkey.modifiers & win::MOD_WIN != 0 {
        keys.push(win::VK_LWIN);
        keys.push(win::VK_RWIN);
    }

    keys.iter().any(|vk| win::key_held(*vk)) || win::key_held(hotkey.vk as i32)
}

fn joined_payload(store: &Store, stems: &[String]) -> Option<ClipPayload> {
    let mut payloads = Vec::with_capacity(stems.len());
    for stem in stems {
        match store.read_payload(stem) {
            Some(payload) => payloads.push(payload),
            None => log::warn(&format!("nothing copyable for {stem}")),
        }
    }

    let images = payloads
        .iter()
        .filter(|payload| matches!(payload, ClipPayload::Image(_)))
        .count();

    if images > 0 && payloads.len() > 1 {
        log::warn(&format!("{images} image(s) left out of a multi-clip copy"));
    }

    let joined = crate::clip::join_payloads(payloads);
    if joined.is_none() {
        log::warn("nothing copyable in that selection");
    }
    joined
}

/// Back CPUI's foreground request with Win32's thread-attachment fallback.
/// Returns false until CPUI has shown the window after its first frame.
pub(super) fn take_foreground(title: &str) -> bool {
    let hwnd = win::find_own_visible_window(title);
    if hwnd == 0 {
        log::warn(&format!(
            "no visible {title} window to bring to the foreground"
        ));
        return false;
    }

    // CPUI leaves the window icon to the platform; the Win32 windows had the
    // app's icon on the title bar and taskbar.
    win::set_window_icons(hwnd);
    if !win::force_foreground(hwnd) {
        log::warn(&format!("could not bring {title} to the foreground"));
    }
    true
}

/// Keep the icon/foreground request armed while CPUI's new window is hidden.
pub(super) fn focus_native_window(ui: &mut Ui<'_>, pending: &mut bool, title: &str) {
    if !std::mem::take(pending) {
        return;
    }

    ui.focus_window();
    if !take_foreground(title) {
        *pending = true;
        ui.request_repaint();
    }
}

/// Pixels per logical pixel at `point`, with the old build's sanity floor.
fn monitor_scale(x: i32, y: i32) -> f64 {
    let scale = win::dpi_at(win::POINT { x, y }) as f64 / 96.0;
    if scale > 0.5 {
        scale
    } else {
        1.0
    }
}

/// Pulls a remembered physical position back onto the work area it belongs to,
/// using the logical size the popup is about to open at.
fn clamp_position(position: (i32, i32), size: (i32, i32)) -> (i32, i32) {
    let scale = monitor_scale(position.0, position.1);
    let anchor = win::POINT {
        x: position.0,
        y: position.1,
    };
    let area = win::work_area_at(anchor);
    clamp_to_area(position, size, area, scale)
}

/// Pulls a physical position back into `area`, given the popup's logical size
/// and that monitor's scale. Kept pure so a monitor change can be tested
/// without one.
fn clamp_to_area(
    position: (i32, i32),
    size: (i32, i32),
    area: win::RECT,
    scale: f64,
) -> (i32, i32) {
    let width = (size.0 as f64 * scale).round() as i32;
    let height = (size.1 as f64 * scale).round() as i32;

    (
        position
            .0
            .clamp(area.left, (area.right - width).max(area.left)),
        position
            .1
            .clamp(area.top, (area.bottom - height).max(area.top)),
    )
}

/// Where a window opens: centred on the monitor the cursor is on, the way the
/// Win32 popup and its dialogs did.
fn centered_on_cursor(width: f32, height: f32) -> (i32, i32) {
    let cursor = win::cursor_position();
    let area = win::work_area_at(cursor);
    let scale = monitor_scale(cursor.x, cursor.y);
    centered_in_area(area, width, height, scale)
}

/// Centres a logical-size window in a physical work area. Pure for the same
/// reason as `clamp_to_area`.
fn centered_in_area(area: win::RECT, width: f32, height: f32, scale: f64) -> (i32, i32) {
    let width = (width as f64 * scale).round() as i32;
    let height = (height as f64 * scale).round() as i32;

    let x = area.left + ((area.right - area.left - width) / 2).max(0);
    let y = area.top + ((area.bottom - area.top - height) / 2).max(0);
    (
        (x as f64 / scale).round() as i32,
        (y as f64 / scale).round() as i32,
    )
}

/// One row per machine: the numbers the overview table shows.
pub(super) fn usage_rows(scan: &UsageScan) -> Vec<UsageRow> {
    let now_year = settings::current_year();

    scan.machines
        .iter()
        .map(|machine| UsageRow {
            machine: if machine.local {
                format!("{}（本机）", machine.machine)
            } else {
                machine.machine.clone()
            },
            dbs: machine.dbs.to_string(),
            size: human_bytes(machine.db_bytes + machine.blob_bytes),
            images: human_bytes(machine.image_bytes),
            texts: human_bytes(machine.text_bytes),
            rows: machine.rows.to_string(),
            newest: time_text(machine.newest_clip_ms, now_year),
        })
        .collect()
}

/// Everything that looks wrong or worth knowing, one line per fact, kept
/// verbatim from the Win32 cleanup window. `⚠` lines are warnings.
pub(super) fn usage_notes(scan: &UsageScan) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();

    if scan.machines.is_empty() {
        lines.push("这个目录里还没有任何记录。".to_string());
    }

    for machine in &scan.machines {
        for sidecar in &machine.sidecars {
            lines.push(format!(
                "⚠ {} 里留着 {}：数据库写到一半，或者同步卡在中间",
                machine.machine, sidecar
            ));
        }

        for reason in &machine.unreadable {
            lines.push(format!(
                "⚠ {}/{} 读不出来，可能还在上传",
                machine.machine, reason
            ));
        }

        if machine.missing_blobs > 0 {
            lines.push(format!(
                "⚠ {} 有 {} 条记录找不到 .bin（网盘没同步下来？）",
                machine.machine, machine.missing_blobs
            ));
        }

        if machine.orphan_blobs > 0 {
            lines.push(format!(
                "· {} 有 {} 个 .bin 没有记录引用，白占 {}",
                machine.machine,
                machine.orphan_blobs,
                human_bytes(machine.orphan_bytes)
            ));
        }

        if machine.tombstones > 0 {
            lines.push(format!(
                "· {} 有 {} 个删除标记，等它自己收走",
                machine.machine, machine.tombstones
            ));
        }
    }

    if scan.local_only {
        lines.push(format!(
            "⚠ 没找到网盘目录，历史只在本机：{}",
            scan.root.display()
        ));
    } else if !scan.root_exists {
        lines.push(format!("⚠ 历史目录还不存在：{}", scan.root.display()));
    }

    lines
}

/// The totals under the table: what the whole folder takes and when it was last
/// walked end to end.
pub(super) fn usage_summary(scan: &UsageScan) -> String {
    format!(
        "合计 {}（库 {} + .bin {}）· 上次全量重扫 {}",
        human_bytes(scan.db_bytes + scan.blob_bytes),
        human_bytes(scan.db_bytes),
        human_bytes(scan.blob_bytes),
        time_text(scan.last_scan_ms, settings::current_year()),
    )
}

fn time_text(at: Option<i64>, now_year: u16) -> String {
    match at {
        Some(at) => crate::index::format_when(at, now_year),
        None => "—".to_string(),
    }
}

pub(super) fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// The keys a hotkey may name: A–Z, 0–9 and F1–F24, the range `key_name` accepts.
fn hotkey_probe_keys() -> impl Iterator<Item = u32> {
    (u32::from(b'A')..=u32::from(b'Z'))
        .chain(u32::from(b'0')..=u32::from(b'9'))
        .chain(0x70..=0x87)
}

/// Ctrl/⌘ plus a text-editing letter has to stay a field command: recording it
/// would replace the hotkey while the user is trying to edit the field.
fn is_edit_combo(modifiers: u32, vk: u32) -> bool {
    modifiers & win::MOD_ALT == 0
        && modifiers & (win::MOD_CONTROL | win::MOD_WIN) != 0
        && matches!(vk, 0x41 | 0x43 | 0x56 | 0x58 | 0x5A) // A C V X Z
}

/// Whether a key that just went down should be taken as the hotkey's key.
/// Ctrl/Alt/Win type nothing, so those combinations would otherwise do nothing;
/// Shift alone types a capital letter and must keep doing that. Function keys
/// type nothing at all and are always taken, as `Hotkey::new` allows.
fn hotkey_key_counts(modifiers: u32, vk: u32) -> bool {
    if is_edit_combo(modifiers, vk) {
        return false;
    }
    let function_key = (0x70..=0x87).contains(&vk);
    function_key || modifiers & (win::MOD_CONTROL | win::MOD_ALT | win::MOD_WIN) != 0
}

/// Whether an installed family matches a saved name. Font menus and the font
/// files disagree on case often enough that an exact match would report a font
/// the user can plainly see as missing.
fn family_available(saved: &str, installed: &[String]) -> bool {
    let wanted = saved.trim().to_lowercase();
    !wanted.is_empty()
        && installed
            .iter()
            .any(|name| name.trim().to_lowercase() == wanted)
}
/// True for Ctrl/Cmd plus `key`, read from the raw shortcut list rather than
/// `shortcut_pressed`: a focused text input would otherwise claim Ctrl+A and
/// Ctrl+C before the list sees them.
///
/// The modifier is read from the hardware as well. CPUI learns that Ctrl is held
/// from a modifier-change event on the window; a window that was created, or
/// forced to the foreground, while the key was already down never sees that
/// event, and then reports "no command" for every key that follows — which is
/// exactly "Ctrl+C does nothing while the context menu still copies". The
/// hardware state is the one answer that does not depend on who has the focus or
/// on which window saw the press, the same reason `hotkey_key_counts` reads it.
pub(super) fn command_key(ui: &Ui<'_>, key: char) -> bool {
    command_pressed(
        ui.input(),
        key,
        win::key_held(win::VK_CONTROL as i32),
        win::key_held(win::VK_MENU),
    )
}

/// The rule itself, with the hardware state passed in, so a test can assert the
/// case CPUI gets wrong: the press is there, but no modifier came with it.
fn command_pressed(input: &cpui::Input, key: char, ctrl_held: bool, alt_held: bool) -> bool {
    input.shortcuts.iter().any(|shortcut| {
        matches!(shortcut.key, cpui::KeyCode::Char(found) if found == key)
            && (shortcut.mods.ctrl || input.command || ctrl_held)
            && !shortcut.mods.alt
            && !alt_held
    })
}
#[cfg(test)]
mod tests {
    use super::*;

    /// Ctrl+Alt+W must survive the parse → register round trip unchanged.
    #[test]
    fn three_key_combinations_reach_register_hot_key_intact() {
        let registered = settings::parse_hotkey("Ctrl+Alt+W").unwrap();
        assert_eq!(
            registered.modifiers,
            win::MOD_CONTROL | win::MOD_ALT,
            "both modifiers must reach RegisterHotKey"
        );
        assert_eq!(registered.vk, u32::from(b'W'));
        assert_eq!(registered.text(), "Ctrl+Alt+W");

        let more = settings::parse_hotkey("Ctrl+Alt+Shift+W").unwrap();
        assert_eq!(more.text(), "Ctrl+Alt+Shift+W");
    }

    /// The recorder reads the hardware key state, so these decide exactly which
    /// presses may replace the hotkey text.
    #[test]
    fn hardware_keys_become_hotkeys_only_when_they_cannot_be_typing() {
        let (ctrl_alt, ctrl, shift) = (
            win::MOD_CONTROL | win::MOD_ALT,
            win::MOD_CONTROL,
            win::MOD_SHIFT,
        );
        let w = u32::from(b'W');
        let a = u32::from(b'A');
        let f5 = 0x74;

        // The combination the user asked for, and other typing-free presses.
        assert!(hotkey_key_counts(ctrl_alt, w));
        assert!(hotkey_key_counts(ctrl, w));
        assert!(hotkey_key_counts(win::MOD_WIN, w));
        assert!(hotkey_key_counts(win::MOD_ALT, w));

        // Plain and Shift-only letters type text, so they must stay text.
        assert!(!hotkey_key_counts(0, w));
        assert!(!hotkey_key_counts(shift, w));

        // Field editing commands stay commands.
        assert!(!hotkey_key_counts(ctrl, a));
        assert!(!hotkey_key_counts(win::MOD_WIN, u32::from(b'V')));
        assert!(hotkey_key_counts(ctrl_alt, a));

        // Function keys type nothing and are always allowed.
        assert!(hotkey_key_counts(0, f5));
        assert!(hotkey_key_counts(shift, f5));
    }

    #[test]
    fn ctrl_c_copies_even_when_the_window_never_saw_the_modifier() {
        // What CPUI holds when the popup window was created or forced to the
        // foreground with Ctrl already down: the press is there, but neither the
        // shortcut's ctrl nor the frame-wide command flag was ever set.
        let mut input = cpui::Input::default();
        input.shortcuts.push(cpui::Shortcut {
            mods: cpui::Mods::default(),
            key: cpui::KeyCode::Char('c'),
        });
        assert!(command_pressed(&input, 'c', true, false));

        // Without the hardware saying Ctrl, a plain c is typing and must stay so.
        assert!(!command_pressed(&input, 'c', false, false));
        // Alt makes it another command, and another letter is another command too.
        assert!(!command_pressed(&input, 'c', true, true));
        assert!(!command_pressed(&input, 'x', true, false));

        // The framework's own two signals still count on their own.
        input.command = true;
        assert!(command_pressed(&input, 'c', false, false));
    }

    #[test]
    fn a_saved_family_is_matched_ignoring_case_and_padding() {
        let installed = vec!["Cascadia Mono".to_string(), "微软雅黑".to_string()];
        assert!(family_available("cascadia mono", &installed));
        assert!(family_available("  微软雅黑 ", &installed));
        assert!(!family_available("Cascadia Code", &installed));
        assert!(!family_available("", &installed));
    }

    #[test]
    fn configured_fonts_keep_preview_weights_independent() {
        let (options, preview) = font_options("ClipPlus", Some("Cascadia Mono"), 22, 650);
        assert_eq!(options.themes.0.font_size, 22.0);
        assert_eq!(options.themes.1.font_size, 22.0);
        assert_eq!(options.fonts.weights.ui, FontWeight(650));
        assert_eq!(options.fonts.weights.mono, FontWeight(650));
        assert_eq!(
            options.fonts.ui.first(),
            Some(&FontSpec::Name("Cascadia Mono".to_string()))
        );
        let FontKind::Custom(index) = preview else {
            panic!("preview must have its own font stack");
        };
        let stack = &options.fonts.stacks[usize::from(index)];
        assert_eq!(stack.weight, Some(FontWeight::NORMAL));
        assert_eq!(stack.fonts, options.fonts.ui);
    }

    /// A blank family is "system default": the old chain, unchanged, and no
    /// empty family name put in front of it.
    #[test]
    fn without_a_family_the_default_chain_is_kept() {
        for family in [None, Some(""), Some("   ")] {
            let (options, _) = font_options("ClipPlus", family, 15, 400);
            assert_eq!(
                options.fonts.ui,
                vec![
                    FontSpec::Name("Microsoft YaHei UI".to_string()),
                    FontSpec::Name("Microsoft YaHei".to_string()),
                    FontSpec::Generic(GenericFamily::SystemUi),
                ]
            );
        }
    }

    #[test]
    fn font_options_bound_untrusted_values_before_native_conversion() {
        let (small, _) = font_options("ClipPlus", None, 0, 0);
        assert_eq!(small.themes.0.font_size, settings::MIN_UI_FONT_SIZE as f32);
        assert_eq!(
            small.fonts.weights.ui,
            FontWeight(settings::MIN_UI_FONT_WEIGHT as u16)
        );
        let (large, _) = font_options("ClipPlus", None, u32::MAX, u32::MAX);
        assert_eq!(large.themes.0.font_size, settings::MAX_UI_FONT_SIZE as f32);
        assert_eq!(
            large.fonts.weights.ui,
            FontWeight(settings::MAX_UI_FONT_WEIGHT as u16)
        );
    }

    fn work_area() -> win::RECT {
        win::RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        }
    }

    #[test]
    fn remembered_position_wins_unless_it_is_off_screen() {
        let area = work_area();
        let size = (600, 400);

        // Remembered: exactly where it was left, including against the right edge.
        assert_eq!(clamp_to_area((1300, 500), size, area, 1.0), (1300, 500));

        // From a monitor that is gone now: pulled back into this one.
        assert_eq!(clamp_to_area((2500, -300), size, area, 1.0), (1320, 0));

        // Wider than the screen it has to fit on: the top-left corner is the best
        // that can be done, and this is the case that panics without the `max`.
        assert_eq!(clamp_to_area((-500, -500), (2000, 1200), area, 1.0), (0, 0));
    }

    #[test]
    fn first_open_is_centred_on_the_work_area() {
        assert_eq!(centered_in_area(work_area(), 600.0, 400.0, 1.0), (660, 320));

        // On a 150% monitor the same physical work area is smaller in logical
        // pixels, so the same logical window sits closer to its corner.
        assert_eq!(centered_in_area(work_area(), 600.0, 400.0, 1.5), (340, 147));
    }

    #[test]
    fn time_chips_answer_with_absolute_bounds() {
        let now = crate::settings::now_ms();

        assert_eq!(TimeChip::All.since_ms(now), None);

        // Midnight is the instant minus the time of day, which is the whole trick.
        let t = win::local_datetime(now);
        let into_day = i64::from(t.hour) * 3_600_000
            + i64::from(t.minute) * 60_000
            + i64::from(t.second) * 1_000
            + i64::from(t.milliseconds);
        assert_eq!(TimeChip::Today.since_ms(now), Some(now - into_day));
        // The bound is inclusive: a clip captured at exactly midnight is "today".
        assert!(TimeChip::Today
            .since_ms(now)
            .is_some_and(|since| since <= now));

        assert_eq!(TimeChip::Seven.since_ms(now), Some(now - 7 * 86_400_000));
        assert_eq!(TimeChip::Thirty.since_ms(now), Some(now - 30 * 86_400_000));
    }
}
