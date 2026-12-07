//! Persisted configuration, the machine id, and path resolution.
//!
//! The JSON keys and `machine.id` are never renamed: both are already on disk on
//! any machine that ran an earlier build, and keeping the id means this build
//! keeps writing into the machine shard its history already lives in.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::clip::ClipKind;
use crate::log;
use crate::win;

const SETTINGS_FILE: &str = "settings.json";
const MACHINE_ID_FILE: &str = "machine.id";

pub const DEFAULT_UI_FONT_SIZE: u32 = 15;
pub const MIN_UI_FONT_SIZE: u32 = 10;
pub const MAX_UI_FONT_SIZE: u32 = 32;
pub const DEFAULT_UI_FONT_WEIGHT: u32 = 400;
pub const MIN_UI_FONT_WEIGHT: u32 = 100;
pub const MAX_UI_FONT_WEIGHT: u32 = 900;

/// Longest display name a machine can give itself. Tabs are measured by text
/// and never wrap, so this is what keeps one machine from eating the strip.
pub const MAX_MACHINE_NAME_CHARS: usize = 20;

pub fn app_dir() -> PathBuf {
    let base = env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir);
    base.join("ClipPlus")
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// The local year, which is what a row's timestamp is compared against to decide
/// whether it has to spell the year out.
pub fn current_year() -> u16 {
    win::local_year_month(now_ms()).0
}

/// `<local yyyy-MM>`: local time, because that is how the folders already on disk
pub fn month_bucket(ms: i64) -> String {
    let (year, month) = win::local_year_month(ms);
    format!("{year:04}-{month:02}")
}

static STEM_COUNTER: AtomicU64 = AtomicU64::new(0);

/// File stem for a new clip. Opaque to every reader — `at` inside the JSON
/// carries the timestamp — so the exact shape only has to be unique.
pub fn unique_stem(ms: i64) -> String {
    let counter = STEM_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);

    format!(
        "{ms}-{:032x}",
        (nanos << 32) ^ counter ^ (std::process::id() as u64)
    )
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    #[serde(rename = "Hotkey")]
    pub hotkey: String,

    #[serde(rename = "MaxBlobBytes")]
    pub max_blob_bytes: u64,

    #[serde(rename = "InlineTextLimit")]
    pub inline_text_limit: usize,

    #[serde(rename = "RescanSeconds")]
    pub rescan_seconds: u64,

    /// Logical pixels before Windows accessibility text scaling.
    #[serde(rename = "UiFontSize")]
    pub ui_font_size: u32,

    /// Native font weight, 100–900; 400 is regular.
    #[serde(rename = "UiFontWeight")]
    pub ui_font_weight: u32,

    /// A family name from the system font list. `None` keeps the default Chinese
    /// chain, which is also what a machine without the chosen font falls back to.
    #[serde(rename = "UiFontFamily")]
    pub ui_font_family: Option<String>,

    /// Where the popup was last left, in the physical pixels Windows reports.
    /// `None` until it is dragged somewhere: the first open centres on the
    /// monitor the cursor is on. Written by the popup, not by the settings
    /// window, which only ever saves the fields it shows. A remembered corner
    /// that is now off-screen is clamped back onto its nearest work area.
    #[serde(rename = "PopupPosition")]
    pub popup_position: Option<(i32, i32)>,

    /// How big the popup was last left, in logical pixels at 96 DPI — the units its
    /// own constants are written in, so a monitor with a different scale gets a popup
    /// of the size it would have had rather than the one measured before. `None`
    /// until it is stretched, and the popup's own default size until then. Written by
    /// the popup, not by the settings window.
    #[serde(rename = "PopupSize")]
    pub popup_size: Option<(i32, i32)>,

    #[serde(rename = "CaptureText")]
    pub capture_text: bool,

    #[serde(rename = "CaptureImages")]
    pub capture_images: bool,

    #[serde(rename = "CaptureFiles")]
    pub capture_files: bool,

    /// Whether a clip that needs a `.bin` sibling (text over `InlineTextLimit`,
    /// or an image) is written at all. Off drops it instead, the same as if the
    /// kind were switched off: only the first 512 characters would be searchable
    /// anyway, which is not worth a row.
    #[serde(rename = "WriteBlobs")]
    pub write_blobs: bool,

    #[serde(rename = "RetentionDays")]
    pub retention_days: u32,

    /// Per-kind retention, in days: `None` follows `RetentionDays`, `Some(0)`
    /// means "never", `Some(n)` means n days. Three optional keys rather than
    /// three numbers so a settings file from an earlier build keeps working —
    /// and so "keep text forever but drop images after a week" is expressible.
    #[serde(rename = "RetentionDaysText")]
    pub retention_days_text: Option<u32>,

    #[serde(rename = "RetentionDaysImages")]
    pub retention_days_images: Option<u32>,

    #[serde(rename = "RetentionDaysFiles")]
    pub retention_days_files: Option<u32>,

    #[serde(rename = "SyncRootOverride")]
    pub sync_root_override: Option<String>,

    #[serde(skip)]
    pub app_dir: PathBuf,

    #[serde(skip)]
    pub sync_root: PathBuf,
    /// Whether that root is the local fallback rather than a folder some sync
    /// client owns. Only the fallback says so — a path the user typed is taken as
    /// typed — and it is the one case where the history provably never leaves this
    /// machine, which is what the usage panel warns about.
    #[serde(skip)]
    pub sync_root_local_only: bool,

    #[serde(skip)]
    pub machine_id: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            hotkey: "Win+Alt+V".to_string(),
            max_blob_bytes: 10 * 1024 * 1024,
            inline_text_limit: 8192,
            rescan_seconds: 60,
            ui_font_size: DEFAULT_UI_FONT_SIZE,
            ui_font_weight: DEFAULT_UI_FONT_WEIGHT,
            ui_font_family: None,
            popup_position: None,
            popup_size: None,
            capture_text: true,
            capture_images: true,
            capture_files: true,
            write_blobs: true,
            retention_days: 0,
            retention_days_text: None,
            retention_days_images: None,
            retention_days_files: None,
            sync_root_override: None,
            app_dir: PathBuf::new(),
            sync_root: PathBuf::new(),
            machine_id: String::new(),
            sync_root_local_only: false,
        }
    }
}

impl Settings {
    pub fn load() -> Settings {
        let dir = app_dir();
        let _ = fs::create_dir_all(&dir);
        let path = dir.join(SETTINGS_FILE);

        let mut settings = match fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<Settings>(&text) {
                Ok(parsed) => parsed,
                Err(err) => {
                    // Keep the text exactly as the user left it. The defaults are
                    // written over this file at the end of the function, so a stray
                    // comma in a hand edit would otherwise take the hotkey, the sync
                    // root and the font size with it and leave nothing to diagnose.
                    let kept = path.with_extension("json.bad");
                    match fs::rename(&path, &kept) {
                        Ok(()) => log::error(&format!(
                            "settings.json unreadable ({err}), using defaults; the file was kept as {}",
                            kept.display()
                        )),
                        Err(keep) => log::error(&format!(
                            "settings.json unreadable ({err}), using defaults (no copy kept: {keep})"
                        )),
                    }
                    Settings::default()
                }
            },
            Err(_) => Settings::default(),
        };

        settings.normalize_font_preferences();
        settings.app_dir = dir;
        settings.machine_id = load_machine_id(&settings.app_dir);
        let (root, local_only) =
            resolve_sync_root(&settings.app_dir, settings.sync_root_override.as_deref());
        settings.sync_root = root;
        settings.sync_root_local_only = local_only;

        // Rewritten every start so a first run leaves an editable file behind.
        if let Err(err) = settings.save() {
            log::error(&format!("settings.json write failed: {err}"));
        }

        settings
    }

    pub fn save(&self) -> std::io::Result<()> {
        let text = serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string());
        // Write-then-rename in the same directory: the rename is atomic, so a
        // crash mid-write leaves the previous settings intact instead of a
        // half JSON that loads as defaults. The storage layer runs on the same
        // rule — bytes first, pointer second.
        write_atomic(&self.app_dir.join(SETTINGS_FILE), text.as_bytes())
    }

    fn normalize_font_preferences(&mut self) {
        self.ui_font_size = self.ui_font_size.clamp(MIN_UI_FONT_SIZE, MAX_UI_FONT_SIZE);
        self.ui_font_weight = self
            .ui_font_weight
            .clamp(MIN_UI_FONT_WEIGHT, MAX_UI_FONT_WEIGHT);
        self.ui_font_family = self
            .ui_font_family
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string);
    }

    /// This machine's private sub-tree. Only this process ever writes here.
    pub fn history_root(&self) -> PathBuf {
        self.sync_root.join(&self.machine_id)
    }

    /// How long this kind of clip is kept, in days; 0 means "never delete".
    pub fn retention_days_for(&self, kind: ClipKind) -> u32 {
        match kind {
            ClipKind::Text => self.retention_days_text,
            ClipKind::Image => self.retention_days_images,
            ClipKind::Files => self.retention_days_files,
        }
        .unwrap_or(self.retention_days)
    }
}

/// The sidecar's file name, so the file watcher can tell a rename from a clip
/// database change without knowing the path shape.
pub const MACHINE_NAME_FILE: &str = "name.txt";

/// `<sync root>/<machine id>/name.txt`: the name a machine gave itself.
///
/// A sidecar in the machine's own folder, for the same reason `.pin` is one:
/// only the machine that owns the folder writes it, so the name travels with
/// the sync folder without a second writer (or a conflict) ever existing.
pub fn machine_name_path(sync_root: &Path, machine_id: &str) -> PathBuf {
    sync_root.join(machine_id).join(MACHINE_NAME_FILE)
}

pub fn read_machine_name(sync_root: &Path, machine_id: &str) -> Option<String> {
    fs::read_to_string(machine_name_path(sync_root, machine_id))
        .ok()
        .and_then(|text| sanitize_machine_name(&text))
}

/// Trims, drops control characters, and caps the length so one name cannot eat
/// the instance strip. `None` for a name that is empty after that.
pub fn sanitize_machine_name(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(MAX_MACHINE_NAME_CHARS)
        .collect();
    let cleaned = cleaned.trim().to_string();
    (!cleaned.is_empty()).then_some(cleaned)
}

/// Writes (or removes, for an empty name) this machine's `name.txt`.
///
/// The parent is created because a name can be set before the first clip has
/// ever landed, which is exactly when a fresh install wants to be identified.
pub fn write_machine_name(sync_root: &Path, machine_id: &str, raw: &str) -> std::io::Result<()> {
    let path = machine_name_path(sync_root, machine_id);

    match sanitize_machine_name(raw) {
        Some(name) => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            write_atomic(&path, name.as_bytes())
        }
        None => match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        },
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Hotkey {
    pub modifiers: u32,
    pub vk: u32,
}

impl Hotkey {
    /// Rejects a combination that must not be registered, so neither a
    /// hand-edited settings.json nor the settings window's capture field can
    /// produce one.
    pub fn new(modifiers: u32, vk: u32) -> Option<Hotkey> {
        key_name(vk)?;

        // A bare key would swallow every press of it system-wide, so anything
        // without a modifier has to be a function key.
        if modifiers == 0 && !is_function_key(vk) {
            return None;
        }

        Some(Hotkey { modifiers, vk })
    }

    /// The canonical spelling: the inverse of `parse_hotkey`, in the modifier
    /// order the README documents.
    pub fn text(self) -> String {
        let mut out = String::new();

        // Win first: that is how the shipped default (`Win+Alt+V`) reads, and
        // how the README spells it.
        for (flag, name) in [
            (win::MOD_WIN, "Win"),
            (win::MOD_CONTROL, "Ctrl"),
            (win::MOD_ALT, "Alt"),
            (win::MOD_SHIFT, "Shift"),
        ] {
            if self.modifiers & flag != 0 {
                out.push_str(name);
                out.push('+');
            }
        }

        out.push_str(&key_name(self.vk).unwrap_or_default());
        out
    }
}

/// The spelling `virtual_key` accepts for this code, or `None` for a key with
/// no name — the settings window ignores those rather than letting the field
/// hold something that would not survive a round trip.
pub fn key_name(vk: u32) -> Option<String> {
    if (0x41..=0x5A).contains(&vk) || (0x30..=0x39).contains(&vk) {
        return Some(((vk as u8) as char).to_string());
    }

    if (0x70..=0x87).contains(&vk) {
        return Some(format!("F{}", vk - 0x6F));
    }

    None
}

fn is_function_key(vk: u32) -> bool {
    (0x70..=0x87).contains(&vk)
}

/// Returns `None` when the string is unusable, so the caller can report it
/// rather than silently running without a hotkey.
pub fn parse_hotkey(text: &str) -> Option<Hotkey> {
    let mut modifiers = 0u32;
    let mut vk = 0u32;

    for part in text.split('+').map(str::trim).filter(|p| !p.is_empty()) {
        match part.to_ascii_lowercase().as_str() {
            "win" | "windows" | "super" => modifiers |= win::MOD_WIN,
            "ctrl" | "control" => modifiers |= win::MOD_CONTROL,
            "alt" => modifiers |= win::MOD_ALT,
            "shift" => modifiers |= win::MOD_SHIFT,
            other => {
                if vk != 0 {
                    return None; // two non-modifier keys
                }
                vk = virtual_key(other)?;
            }
        }
    }

    Hotkey::new(modifiers, vk)
}

fn virtual_key(name: &str) -> Option<u32> {
    let upper = name.to_ascii_uppercase();
    let bytes = upper.as_bytes();

    if bytes.len() == 1 {
        let c = bytes[0];
        return if c.is_ascii_uppercase() || c.is_ascii_digit() {
            Some(c as u32)
        } else {
            None
        };
    }

    if let Some(digits) = upper.strip_prefix('F') {
        if let Ok(n) = digits.parse::<u32>() {
            if (1..=24).contains(&n) {
                return Some(0x70 + n - 1); // VK_F1 .. VK_F24
            }
        }
    }

    None
}

/// The history folder, and whether it is the local fallback: no sync client found
/// it, so nothing is leaving this machine.
fn resolve_sync_root(app_dir: &Path, over: Option<&str>) -> (PathBuf, bool) {
    if let Some(value) = over {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            if path.is_absolute() {
                // Taken as typed. The user may be pointing at a provider this code
                // has never heard of, and guessing "that does not look like a cloud
                // folder" from the path would be wrong more often than it is right.
                return (path, false);
            }

            // A relative path resolves against the working directory, which for the
            // startup task is `System32`: every capture then fails to create its
            // folder and the history silently stops growing. Refusing it here puts
            // the fallback in place with one line in the log instead of leaving the
            // user to wonder where their clips went.
            log::error(&format!(
                "SyncRootOverride is not an absolute path ({trimmed}); ignored"
            ));
        }
    }

    for variable in ["OneDriveCommercial", "OneDriveConsumer", "OneDrive"] {
        if let Some(value) = env::var_os(variable) {
            let path = PathBuf::from(value);
            if !path.as_os_str().is_empty() {
                return (path.join("ClipPlus"), false);
            }
        }
    }

    // No known sync provider: everything still works, just single-machine.
    (app_dir.join("sync"), true)
}

/// Writes `bytes` to `path` through a temp file in the same directory.
///
/// The rename is what makes the swap atomic; `sync_all` is what makes the bytes
/// real before the name moves, so a power cut cannot leave the new name over data
/// the disk never got. The temp name carries the process id: a second instance can
/// be writing its own copy at the same moment, and two processes sharing one temp
/// file is a half-written file that one of them then renames into place.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no file name")
        })?;
    let temp = path.with_file_name(format!("{name}.{}.tmp", std::process::id()));

    let written = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&temp)?;
        std::io::Write::write_all(&mut file, bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)
    })();

    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }

    written
}

fn load_machine_id(dir: &Path) -> String {
    let path = dir.join(MACHINE_ID_FILE);

    if let Ok(text) = fs::read_to_string(&path) {
        let existing = text.trim();
        if !existing.is_empty() {
            return existing.to_string();
        }

        // A blank file is not a first run — a sync client or an antivirus emptied
        // it. This machine's history lives under the old id, so keep the file that
        // is there and say so, rather than quietly starting a second shard that
        // nothing will ever read the first one back from.
        let kept = dir.join(format!("{MACHINE_ID_FILE}.empty"));
        let _ = fs::rename(&path, &kept);
        log::warn("machine.id was empty; generating a new id (the old file is machine.id.empty)");
    }

    let id = fresh_machine_id();
    if let Err(err) = write_atomic(&path, id.as_bytes()) {
        log::error(&format!("machine.id write failed: {err}"));
    }
    id
}

/// Eight lowercase hex characters, the shape an existing `machine.id` already
/// has, so this machine keeps writing into the shard it has always used.
fn fresh_machine_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mixed = nanos ^ ((std::process::id() as u64) << 48);
    format!("{:08x}", (mixed ^ (mixed >> 32)) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_settings_keep_their_values_and_get_font_defaults() {
        let settings: Settings = serde_json::from_value(serde_json::json!({
            "Hotkey": "Ctrl+Shift+F9",
            "MaxBlobBytes": 1048576,
            "CaptureFiles": false,
            "PopupSize": [610, 440]
        }))
        .unwrap();
        assert_eq!(settings.hotkey, "Ctrl+Shift+F9");
        assert_eq!(settings.max_blob_bytes, 1048576);
        assert!(!settings.capture_files);
        assert_eq!(settings.popup_size, Some((610, 440)));
        assert_eq!(settings.ui_font_size, DEFAULT_UI_FONT_SIZE);
        assert_eq!(settings.ui_font_weight, DEFAULT_UI_FONT_WEIGHT);
        assert_eq!(settings.ui_font_family, None);
    }

    #[test]
    fn font_family_is_optional_normalized_and_round_trips() {
        let mut settings = Settings {
            ui_font_family: Some("  Cascadia Mono ".to_string()),
            ..Settings::default()
        };
        settings.normalize_font_preferences();
        assert_eq!(settings.ui_font_family.as_deref(), Some("Cascadia Mono"));

        let json = serde_json::to_value(&settings).unwrap();
        assert_eq!(json["UiFontFamily"].as_str(), Some("Cascadia Mono"));
        let restored: Settings = serde_json::from_value(json).unwrap();
        assert_eq!(restored.ui_font_family.as_deref(), Some("Cascadia Mono"));

        // A blank entry means "system default", not a font named "".
        settings.ui_font_family = Some("   ".to_string());
        settings.normalize_font_preferences();
        assert_eq!(settings.ui_font_family, None);
    }

    #[test]
    fn font_preferences_use_stable_json_keys_and_round_trip_custom_weights() {
        for weight in [100, 400, 617, 650, 900] {
            let settings = Settings {
                ui_font_size: 22,
                ui_font_weight: weight,
                ..Settings::default()
            };
            let json = serde_json::to_value(&settings).unwrap();
            assert_eq!(json["UiFontSize"].as_u64(), Some(22));
            assert_eq!(json["UiFontWeight"].as_u64(), Some(u64::from(weight)));
            let restored: Settings = serde_json::from_value(json).unwrap();
            assert_eq!(
                (restored.ui_font_size, restored.ui_font_weight),
                (22, weight)
            );
        }
    }

    #[test]
    fn invalid_font_values_are_clamped_without_resetting_other_settings() {
        let mut settings = Settings {
            hotkey: "Ctrl+F9".to_string(),
            ui_font_size: 0,
            ui_font_weight: 50,
            retention_days: 17,
            ..Settings::default()
        };
        settings.normalize_font_preferences();
        assert_eq!(
            (settings.ui_font_size, settings.ui_font_weight),
            (MIN_UI_FONT_SIZE, MIN_UI_FONT_WEIGHT)
        );
        settings.ui_font_size = 50000;
        settings.ui_font_weight = 70000;
        settings.normalize_font_preferences();
        assert_eq!(
            (settings.ui_font_size, settings.ui_font_weight),
            (MAX_UI_FONT_SIZE, MAX_UI_FONT_WEIGHT)
        );
        assert_eq!(settings.hotkey, "Ctrl+F9");
        assert_eq!(settings.retention_days, 17);
    }

    /// The three per-kind keys override the shared one, and `Some(0)` is a real
    /// value (“keep forever”) rather than “follow the shared value”. An older
    /// settings file has neither key and keeps working through `RetentionDays`.
    #[test]
    fn per_kind_retention_falls_back_to_the_shared_value() {
        let mut settings = Settings {
            retention_days: 30,
            ..Settings::default()
        };
        assert_eq!(settings.retention_days_for(ClipKind::Text), 30);
        assert_eq!(settings.retention_days_for(ClipKind::Image), 30);

        settings.retention_days_images = Some(7);
        assert_eq!(settings.retention_days_for(ClipKind::Image), 7);
        assert_eq!(settings.retention_days_for(ClipKind::Text), 30);

        settings.retention_days_text = Some(0);
        assert_eq!(settings.retention_days_for(ClipKind::Text), 0);

        let old: Settings = serde_json::from_value(serde_json::json!({
            "RetentionDays": 14
        }))
        .unwrap();
        assert_eq!(old.retention_days_text, None);
        assert_eq!(old.retention_days_for(ClipKind::Files), 14);
    }

    #[test]
    fn machine_names_are_trimmed_bounded_and_never_empty() {
        assert_eq!(sanitize_machine_name("  台式机  ").as_deref(), Some("台式机"));
        assert_eq!(sanitize_machine_name("   "), None);
        // Control characters would break the strip's single line of text.
        assert_eq!(sanitize_machine_name("a\tb"), Some("ab".to_string()));

        let long = "机".repeat(MAX_MACHINE_NAME_CHARS + 5);
        assert_eq!(
            sanitize_machine_name(&long).unwrap().chars().count(),
            MAX_MACHINE_NAME_CHARS
        );
    }

    /// The settings window writes what `text` produces and the save path reads
    /// it back through `parse_hotkey`, so the two have to agree — and the
    /// bare-key rule is what stops a hotkey from eating a whole key.
    #[test]
    fn hotkey_text_round_trips() {
        for spelling in ["Win+Alt+V", "Ctrl+Alt+W", "Ctrl+Shift+F9", "F5", "Ctrl+0"] {
            let parsed = parse_hotkey(spelling).unwrap_or_else(|| panic!("{spelling}"));
            assert_eq!(parsed.text(), spelling);
            assert_eq!(
                parse_hotkey(&parsed.text()).map(Hotkey::text),
                Some(parsed.text())
            );
        }

        assert_eq!(
            parse_hotkey("ctrl+alt+v").map(Hotkey::text),
            Some("Ctrl+Alt+V".to_string())
        );

        let requested = parse_hotkey(" ctrl + alt + w ").unwrap();
        assert_eq!(requested.text(), "Ctrl+Alt+W");
        assert_eq!(requested.modifiers, win::MOD_CONTROL | win::MOD_ALT);
        assert_eq!(requested.vk, u32::from(b'W'));

        // A bare letter, digit or punctuation key would be registered against
        // the whole system, so those are rejected rather than accepted.
        assert!(parse_hotkey("V").is_none());
        assert!(parse_hotkey("7").is_none());
        assert!(parse_hotkey("Ctrl+Shift").is_none());
        assert!(parse_hotkey("Ctrl+Shift+Q+W").is_none());
        assert!(parse_hotkey("Ctrl+F25").is_none());
    }
}
