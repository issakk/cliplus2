//! Storage: capture queue, disk layout, index, favorites and retention.
//!
//! * One database per machine per month: `<machine>/<yyyy-MM>/clips.db`, written
//!   only by the machine it is named after. A sync client resolves the same file
//!   changed twice as last-writer-wins, so one writer per file makes a conflict
//!   physically impossible — no lock, no protocol, no server.
//! * Only the month in progress is ever written. Once a month rolls over its
//!   database is frozen and already uploaded, so the price of a capture is
//!   bounded by one month of history rather than by all of it.
//! * Heavy payloads stay out of the database, as `<stem>.bin` siblings. A sync
//!   client moves whole files: an image stored in a row would re-upload every
//!   image of the month on every capture.
//! * There is no pin any more: keeping a clip is the favorites snapshot below,
//!   one concept instead of two. A `<stem>.pin` marker an older build left
//!   beside a clip is migration input only — the rescan turns it into a
//!   favorite and deletes it (see `migrate_legacy_pins`); nothing here creates
//!   one.
//! * Favorites are independent snapshots in `<machine>/favorites/`: one
//!   `favorites.db` per machine (same schema as a clip database) with `<stem>.bin`
//!   siblings, so history deletion or cleanup cannot take them with it. Other
//!   instances only read that folder; cross-machine removal leaves an empty
//!   `<stem>.del` marker, exactly like the clip tombstones.
//! * Re-copying what is already stored never writes a second row: the copy
//!   already stored is re-dated to now, which is what puts it back at the top
//!   of the list. A copy inside another instance's live month cannot be
//!   re-dated, so a re-copy of it falls back to a row of this machine's own.
//! * The `INSERT` is the commit point: a reader sees the previous or the new
//!   state, never half a clip. Blobs are written before the row that points
//!   at them, so a crash leaves an unreferenced blob rather than a broken entry.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

// `watch` lives on the Watcher trait, not on the concrete watcher type.
use notify::Watcher as _;
use rusqlite::{params, Connection, OpenFlags};
use sha2::{Digest, Sha256};

use crate::clip::{ClipContext, ClipKind, ClipPayload, ClipRecord};
use crate::index::{ChipFilter, ClipItem, ClipSummary, Index};
use crate::log;
use crate::settings::{self, Settings};

/// The marker the removed pin feature left beside a clip. Read only by the
/// migration in `migrate_legacy_pins`, which deletes it once the clip is in
/// favorites; no code path creates one any more.
const LEGACY_PIN_SUFFIX: &str = ".pin";
const BIN_SUFFIX: &str = ".bin";
/// The tombstone another instance leaves when it wants a clip gone but may not
/// write the database that holds it. Empty, so that the same file created on
/// two machines is the same file.
pub const HIDDEN_SUFFIX: &str = ".del";

/// Matched exactly rather than by extension, so an unrelated `.db` that happens
/// to sit in the synced folder is never opened as a clip store.
const DB_NAME: &str = "clips.db";

/// Favorites live in their own folder inside each machine's shard, with their own
/// database so the clip walk never mistakes them for a month bucket.
const FAVORITES_DIR: &str = "favorites";
const FAVORITES_DB_NAME: &str = "favorites.db";

const DB_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS clips (
    stem    TEXT PRIMARY KEY,
    at      INTEGER NOT NULL,
    machine TEXT NOT NULL,
    kind    TEXT NOT NULL,
    hash    TEXT NOT NULL,
    text    TEXT,
    length  INTEGER NOT NULL,
    blob    TEXT,
    app     TEXT,
    title   TEXT
)";

/// `OR IGNORE`: the stem is the primary key, so a capture that is already stored
/// is a no-op instead of an error.
const INSERT_ROW: &str = "
INSERT OR IGNORE INTO clips (stem, at, machine, kind, hash, text, length, blob, app, title)
VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)";

const SELECT_ROWS: &str = "
SELECT stem, at, machine, kind, hash, text, length, blob, app, title FROM clips";

/// How much of an over-long text is kept inline for searching. The tail exists
/// only in the `.bin` sibling, which a search never opens.
const RETAINED_CHARS: usize = 512;

/// A read can end up behind this machine's own writer thread. A remote file the
/// sync client is halfway through uploading fails differently — it does not open
/// at all — and is handled by keeping the previous snapshot.
const BUSY_TIMEOUT_MS: u64 = 3_000;

/// Captures allowed to wait for the writer. Bigger than any real burst of copies
/// and small enough that a stuck writer cannot fill memory with images.
const QUEUE_MAX: usize = 32;

/// A query that takes longer than this gets a line in the log. The popup asks
/// once per keystroke, so only the slow ones are worth a line — and without a
/// number in the log, "it feels slow" cannot be answered.
const SLOW_QUERY_MS: u128 = 5;

/// Which view a tab of the strip opens: all history, the favorites collection,
/// or one machine's history.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum TabId {
    All,
    Favorites,
    Machine(String),
}

/// One tab of the instance strip: which view the list shows, and what to call it.
#[derive(Clone, PartialEq, Eq)]
pub struct MachineTab {
    pub id: TabId,
    pub label: String,
}

/// Which heavy clips the `.bin` cleanup targets. "Heavy" means the payload has a
/// `.bin` sibling — every image and every text over the inline limit — which is
/// where the disk space actually goes. Short text and file lists never have
/// one, so a cleanup can never touch them.
///
/// Both scopes treat `0` as "everything".
#[derive(Clone, Copy, Debug)]
pub enum BinScope {
    /// Heavy clips captured before the last N days.
    OlderThanDays(u32),
    /// The N newest heavy clips stay; everything older goes.
    KeepNewest(u32),
}

/// What a `.bin` scan found. `doomed` holds only rows this machine may delete,
/// newest first; the skipped ones are counted, not listed.
pub struct BinScan {
    pub doomed: Vec<ClipItem>,
    /// In range, but sitting in another instance's live month. A bulk cleanup
    /// does not reach into a folder another machine is writing, so these are
    /// left for their owner.
    pub skipped_live_month: usize,
    pub images: usize,
    pub overlong_texts: usize,
    /// The `.bin` bytes still on disk that deleting `doomed` would free.
    pub blob_bytes: u64,
}

/// What a duplicate scan found. Only the copies that would go are listed; the
/// kept ones are counted.
pub struct DupeScan {
    /// Older copies of texts that exist more than once, newest first.
    pub doomed: Vec<ClipItem>,
    /// Distinct texts that had more than one copy.
    pub groups: usize,
}

/// A `.bin` scan together with the words its scope was asked under, so the
/// confirm dialog repeats what the user chose even if the radios moved while
/// the background scan ran.
pub struct BinPreview {
    pub scan: BinScan,
    pub scope_line: String,
}

/// One instance's folder as the disk has it, joined with what the index knows
/// about the clips in it. Read-only, like everything else in a usage scan.
pub struct MachineUsage {
    /// The folder name, which is the id of the machine that writes it.
    pub machine: String,
    pub local: bool,
    pub dbs: usize,
    pub db_bytes: u64,
    pub blob_bytes: u64,
    /// The blob bytes the index accounts for, split the way the cleanup tools are:
    /// images are what grows without bound, over-long texts are the rest.
    pub image_bytes: u64,
    pub text_bytes: u64,
    /// Tombstones waiting for their owner: another instance asked for these rows
    /// to go, and only the machine that owns the folder may carry that out.
    pub tombstones: usize,
    /// `clips.db-journal` / `-wal` / `-shm` still sitting beside a database, as
    /// `<month>/<name>`.
    pub sidecars: Vec<String>,
    /// Clips the index holds for this instance, tombstones excluded.
    pub rows: usize,
    pub newest_clip_ms: Option<i64>,
    /// Blob files here that no row points at any more.
    pub orphan_blobs: usize,
    pub orphan_bytes: u64,
    /// Rows that point at a blob this folder does not have.
    pub missing_blobs: usize,
    /// Databases the last read could not open, as `<month>：<error>`.
    pub unreadable: Vec<String>,
}

impl MachineUsage {
    fn new(machine: &str, local: bool) -> MachineUsage {
        MachineUsage {
            machine: machine.to_string(),
            local,
            dbs: 0,
            db_bytes: 0,
            blob_bytes: 0,
            image_bytes: 0,
            text_bytes: 0,
            tombstones: 0,
            sidecars: Vec::new(),
            rows: 0,
            newest_clip_ms: None,
            orphan_blobs: 0,
            orphan_bytes: 0,
            missing_blobs: 0,
            unreadable: Vec::new(),
        }
    }
}

/// A read-only view of the whole history folder: what every instance takes up,
/// and the symptoms of a sync that has quietly stopped working.
pub struct UsageScan {
    pub root: PathBuf,
    /// No sync folder was found, so the history sits in the local fallback and
    /// nothing in it ever leaves this machine.
    pub local_only: bool,
    pub root_exists: bool,
    /// This machine first, then whoever wrote most recently, then by id.
    pub machines: Vec<MachineUsage>,
    pub db_bytes: u64,
    pub blob_bytes: u64,
    /// The last time the folder was walked end to end.
    pub last_scan_ms: Option<i64>,
}

pub struct Store {
    settings: Settings,
    index: Mutex<Index>,
    /// Snapshot copies of favorites, merged from every machine's `favorites.db`.
    /// Kept apart from `index` so history queries, cleanup and retention never
    /// see them and favorites survive whatever happens to the original clip.
    favorites: Mutex<Index>,
    /// `(len, mtime)` of each favorites database already read — the same stamp
    /// idea as `loaded`, for the separate index.
    favorites_loaded: Mutex<HashMap<PathBuf, (u64, i64)>>,
    queue: Mutex<Vec<(ClipPayload, ClipContext)>>,
    signal: Condvar,
    /// Set by `shutdown`: the writer stops at the top of its loop instead of
    /// draining again, and the caller writes what is left.
    stopping: AtomicBool,
    /// The writer's handle, so `shutdown` waits for the item in flight instead of
    /// guessing at how long it takes.
    writer: Mutex<Option<thread::JoinHandle<()>>>,
    /// `(len, mtime)` of every database already read, so the periodic rescan
    /// re-reads what changed instead of every row of every month every minute.
    loaded: Mutex<HashMap<PathBuf, (u64, i64)>>,
    /// Databases the last read could not open, with the error. A sync client
    /// halfway through uploading a file is the usual reason, and it is the
    /// symptom the usage panel has to show — a file that is there but cannot be
    /// read looks exactly like a working history from the outside.
    unreadable: Mutex<HashMap<PathBuf, String>>,
    /// When the folder was last walked end to end (0 = never).
    last_scan: AtomicI64,
    /// Whether the index has been built. The writer waits for it, so a capture
    /// taken while the history is still being read cannot be stored twice.
    ready: Mutex<bool>,
    ready_signal: Condvar,
    /// Serializes full walks: the boot worker builds the index while the
    /// periodic rescan can come due.
    scan_lock: Mutex<()>,
    /// This machine's own folder, lowercased and with a trailing separator.
    own_root: String,
}

impl Store {
    /// A store whose index is already built.
    ///
    /// Synchronous, deliberately: the index it builds is what stops a restart
    /// from re-writing clips that are already stored. The running app uses
    /// `new_pending` instead, which puts the tray on screen first and hands the
    /// reading to a worker.
    pub fn new(settings: Settings) -> Store {
        let store = Store::new_pending(settings);
        store.rescan();
        store.mark_ready();
        store
    }

    /// An empty store, with the index still to be built.
    ///
    /// Everything that reads the index answers from what is loaded, so the
    /// windows can come up before the history has been read. `mark_ready` is
    /// what lets the writer start, and captures wait in the queue until then.
    pub fn new_pending(settings: Settings) -> Store {
        let own_root = format!(
            "{}{}",
            settings.history_root().to_string_lossy().to_lowercase(),
            std::path::MAIN_SEPARATOR
        );

        Store {
            settings,
            index: Mutex::new(Index::default()),
            favorites: Mutex::new(Index::default()),
            favorites_loaded: Mutex::new(HashMap::new()),
            queue: Mutex::new(Vec::new()),
            signal: Condvar::new(),
            stopping: AtomicBool::new(false),
            writer: Mutex::new(None),
            loaded: Mutex::new(HashMap::new()),
            unreadable: Mutex::new(HashMap::new()),
            last_scan: AtomicI64::new(0),
            ready: Mutex::new(false),
            ready_signal: Condvar::new(),
            scan_lock: Mutex::new(()),
            own_root,
        }
    }

    /// The index is built. Nothing reads the index as if it were complete, so this
    /// only unblocks the writer — see `wait_ready`.
    pub fn mark_ready(&self) {
        let mut ready = self.ready.lock().unwrap_or_else(|p| p.into_inner());
        if !*ready {
            *ready = true;
            self.ready_signal.notify_all();
        }
    }

    /// Holds the capture path until the index says what is already stored.
    ///
    /// Bounded: a build that failed must not strand the writer forever. The worst
    /// case then is a re-copied clip stored a second time, which the duplicate
    /// cleanup already knows how to take out.
    fn wait_ready(&self) {
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut ready = self.ready.lock().unwrap_or_else(|p| p.into_inner());

        while !*ready {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                log::warn("index still not ready after 60s; the writer goes ahead without it");
                return;
            }

            let (guard, _) = self
                .ready_signal
                .wait_timeout(ready, left)
                .unwrap_or_else(|p| p.into_inner());
            ready = guard;
        }
    }

    // ------------------------------------------------------------------ capture

    /// Hands a captured payload to the writer thread. Called from the window
    /// thread, so it does no hashing and no disk I/O. The context is read at
    /// capture time and travels with the payload, because the window it describes
    /// is gone by the time this is written.
    pub fn enqueue(&self, payload: ClipPayload, context: ClipContext) {
        if payload.is_empty() {
            return;
        }

        let mut over = false;

        {
            let mut queue = self.queue.lock().unwrap_or_else(|p| p.into_inner());
            queue.push((payload, context));
            // Bounded: a script copying images faster than the disk takes them
            // would otherwise hold every one of them in memory, and the newest are
            // the ones worth keeping. The writer takes the whole queue at once, so
            // this only ever holds what has not been picked up yet.
            if queue.len() > QUEUE_MAX {
                queue.remove(0);
                over = true;
            }
        }

        if over {
            log::warn(&format!(
                "capture queue over {QUEUE_MAX} items; the oldest was dropped"
            ));
        }

        self.signal.notify_one();
    }

    fn drain(&self, wait: Duration) -> Vec<(ClipPayload, ClipContext)> {
        let mut queue = self.queue.lock().unwrap_or_else(|p| p.into_inner());

        if queue.is_empty() {
            let (guard, _) = self
                .signal
                .wait_timeout(queue, wait)
                .unwrap_or_else(|p| p.into_inner());
            queue = guard;
        }

        std::mem::take(&mut *queue)
    }

    pub fn run_writer(&self) {
        // Nothing is written before the index answers "already stored": the hash
        // set is what turns a re-copy into a re-date instead of a second row.
        self.wait_ready();

        // Runs until `shutdown` asks it to stop. It finishes what it has already
        // taken before it leaves, so the queue only ever holds work no thread is
        // in the middle of, and `shutdown` writes exactly that remainder.
        while !self.stopping.load(Ordering::SeqCst) {
            for (payload, context) in self.drain(Duration::from_millis(500)) {
                if let Err(err) = self.persist(payload, &context) {
                    log::error(&format!("clip persist failed: {err}"));
                }
            }
        }
    }

    /// Keeps the writer thread's handle, so `shutdown` can join it.
    ///
    /// The spawn stays at the call site because the thread needs its own `Arc`
    /// and only this side keeps the join handshake.
    pub fn set_writer(&self, handle: thread::JoinHandle<()>) {
        let mut slot = self.writer.lock().unwrap_or_else(|p| p.into_inner());
        *slot = Some(handle);
    }

    /// Stops the writer and writes whatever it had not taken yet.
    ///
    /// Without this, quitting right after a copy drops it: the writer is the only
    /// thread on the capture path and it never ends, so the queue's contents die
    /// with the process. The loss window was one `persist` — seconds, for an image.
    pub fn shutdown(&self) {
        // Before the writer is joined: it may still be waiting for an index that
        // never finished, and a quit must not hang on that.
        self.mark_ready();
        self.stopping.store(true, Ordering::SeqCst);
        self.signal.notify_all();

        // Taken and released before the join: the writer never touches this slot,
        // but holding a lock across a blocking call is how a shutdown path turns
        // into a hang the day someone adds a second writer.
        let writer = {
            let mut slot = self.writer.lock().unwrap_or_else(|p| p.into_inner());
            slot.take()
        };
        if let Some(handle) = writer {
            if handle.join().is_err() {
                // The panic message itself is already in the log: `main` installs
                // a hook for exactly that.
                log::error("writer thread panicked; its clip may not be on disk");
            }
        }

        let pending = {
            let mut queue = self.queue.lock().unwrap_or_else(|p| p.into_inner());
            std::mem::take(&mut *queue)
        };

        if pending.is_empty() {
            return;
        }

        log::info(&format!(
            "shutdown: writing {} queued clip(s)",
            pending.len()
        ));
        for (payload, context) in pending {
            if let Err(err) = self.persist(payload, &context) {
                log::error(&format!("shutdown: clip persist failed: {err}"));
            }
        }
    }

    fn persist(&self, payload: ClipPayload, context: &ClipContext) -> Result<(), String> {
        let body = payload.body();
        if body.len() as u64 > self.settings.max_blob_bytes {
            log::warn(&format!(
                "dropped {} clip of {} bytes (MaxBlobBytes={})",
                payload.kind().name(),
                body.len(),
                self.settings.max_blob_bytes
            ));
            return Ok(());
        }

        let hash = hash_of(payload.kind(), &body);
        let now = settings::now_ms();

        let stored = {
            let index = self.index.lock().unwrap_or_else(|p| p.into_inner());
            // The set answers "already stored?" in one lookup, which is what
            // every fresh capture asks; only a re-copy goes on to pay the scan
            // for the row it should surface. The two answers ride the same
            // visibility rule, so they can never disagree.
            if index.has_hash(&hash) {
                index.newest_by_hash(&hash)
            } else {
                None
            }
        };

        // Already stored: re-copied from history, pasted back out, or captured
        // here after another machine's copy synced in. One content stays one
        // row — but the copy just made has to surface, so the stored row is
        // re-dated to now instead of a second one being written. Only a row
        // this machine may write moves (`resurface` draws the line the delete
        // path draws); one inside another instance's live month cannot, and
        // the honest way to the top is then a copy of our own — the insert
        // below, the duplicate the duplicate cleanup knows how to collapse.
        if let Some(item) = stored {
            if item.at >= now || self.resurface(&item, now, context) {
                log::info("clip already stored, surfaced the stored row");
                return Ok(());
            }
            log::info("clip already stored in a live month of another machine; storing our own");
        }

        let stem = settings::unique_stem(now);
        let directory = self
            .settings
            .history_root()
            .join(settings::month_bucket(now));
        fs::create_dir_all(&directory)
            .map_err(|err| format!("create_dir_all {}: {err}", directory.display()))?;

        let (inline, blob_name) = plan_payload(&payload, &stem, &self.settings);

        // The blob goes first: a reader that sees a blob without a row ignores
        // it, whereas a row pointing at a missing blob is a broken entry.
        if let Some(name) = &blob_name {
            let path = directory.join(name);
            write_blob(&path, &body)?;
        }

        let record = ClipRecord {
            id: stem.clone(),
            at: now,
            machine: self.settings.machine_id.clone(),
            kind: payload.kind().name().to_string(),
            hash,
            text: inline,
            length: body.len() as i64,
            blob: blob_name,
            app: context.app.clone(),
            title: context.title.clone(),
        };

        let db_path = directory.join(DB_NAME);
        insert_row(&db_path, &record)?;
        self.remember_db(&db_path);

        let item = ClipItem::from_record(
            &record,
            db_path,
            stem,
            &self.settings.machine_id,
            crate::settings::current_year(),
        );

        self.index
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(item);

        Ok(())
    }

    /// Puts an already-stored clip back at the top of the list: the row is
    /// re-dated to `now` and given the source window of the copy just made.
    /// The content columns do not move — the clip says what it always said,
    /// and the hash keeps answering for it.
    ///
    /// Only rows this machine may write are re-dated, the same line the delete
    /// path draws (`deletable`): our own rows wherever they sit, and any row in
    /// a month that is over. Another instance's live month stays theirs, and
    /// the caller stores a copy of its own instead.
    ///
    /// Returns whether the stored row was surfaced; `false` sends the capture
    /// down the insert path — either because the row is not ours to write, or
    /// because it went away between the snapshot and this write.
    fn resurface(&self, item: &ClipItem, now: i64, context: &ClipContext) -> bool {
        let month = settings::month_bucket(now);
        if !deletable(item, &self.settings.machine_id, &month) {
            return false;
        }

        if let Err(err) = bump_row(&item.db_path, &item.stem, now, &context.app, &context.title) {
            log::warn(&format!("resurface {}: {err}", item.stem));
            return false;
        }

        // The month re-reads into the index the way an edit does: the row comes
        // back at its new place, and the fresh stamp keeps the watcher and the
        // rescan from reading it again for nothing.
        self.refresh_db(&item.db_path, false);

        log::info(&format!("resurfaced {}: re-dated to now", item.stem));
        true
    }

    // ------------------------------------------------------------------- reading

    /// One instance's clips, or every instance's when `machine` is `None`.
    /// `filter` is the search box, lowercased here and split into `field:value` terms in
    /// the index; every term is then matched with an allocation-free case-insensitive
    /// substring search against the one field it names. `chips` is what the three
    /// filter buttons beside the box hold, and it ANDs with the terms.
    pub fn query(
        &self,
        machine: Option<&str>,
        filter: &str,
        chips: &ChipFilter,
        limit: usize,
    ) -> Vec<ClipSummary> {
        let started = Instant::now();
        let needle = filter.trim().to_ascii_lowercase();
        // Read the favorite hashes first and release that lock before taking the
        // history index: no caller ever holds both locks at once.
        let favorite_hashes = {
            let favorites = self.favorites.lock().unwrap_or_else(|p| p.into_inner());
            favorites.visible_hashes()
        };
        let index = self.index.lock().unwrap_or_else(|p| p.into_inner());

        let rows = if needle.is_empty() {
            index.query_with_favorites(machine, None, chips, limit, &favorite_hashes)
        } else {
            index.query_with_favorites(machine, Some(&needle), chips, limit, &favorite_hashes)
        };

        // This runs on the window thread once per keystroke, so only the slow ones
        // are worth a line. The elapsed includes waiting for the lock, which is part
        // of what a keystroke waits for.
        let elapsed = started.elapsed();
        if elapsed.as_millis() >= SLOW_QUERY_MS {
            log::info(&format!(
                "query '{needle}' -> {} row(s) in {}ms",
                rows.len(),
                elapsed.as_millis()
            ));
        }

        rows
    }

    /// One favorites-tab query: every machine's snapshots, newest saved first.
    /// The same search terms and kind/time filters as history apply, while the
    /// machine tabs do not (the favorites tab is its own view across machines).
    pub fn query_favorites(
        &self,
        filter: &str,
        chips: &ChipFilter,
        limit: usize,
    ) -> Vec<ClipSummary> {
        let started = Instant::now();
        let needle = filter.trim().to_ascii_lowercase();
        let index = self.favorites.lock().unwrap_or_else(|p| p.into_inner());
        let mut rows = if needle.is_empty() {
            index.query(None, None, chips, limit)
        } else {
            index.query(None, Some(&needle), chips, limit)
        };
        // Every row in this view is a favorite; the star button starts lit.
        for row in &mut rows {
            row.favorited = true;
        }

        let elapsed = started.elapsed();
        if elapsed.as_millis() >= SLOW_QUERY_MS {
            log::info(&format!(
                "favorites query '{needle}' -> {} row(s) in {}ms",
                rows.len(),
                elapsed.as_millis()
            ));
        }

        rows
    }

    /// The instance strip: everything, then this machine, then the others in the
    /// order they last captured something.
    ///
    /// Answers `None` when the index has not moved since `seen`, so the popup can
    /// keep the strip it has. The strip only changes when a clip arrives, a
    /// database is loaded, or a tombstone lands, and rebuilding it walked
    /// the whole index — a second pass beside the query the same keystroke ran.
    pub fn machines_since(&self, seen: Option<u64>) -> Option<(u64, Vec<MachineTab>)> {
        let (generation, ids) = {
            let index = self.index.lock().unwrap_or_else(|p| p.into_inner());
            let generation = index.generation();
            if seen == Some(generation) {
                return None;
            }
            (generation, index.machines())
        };

        Some((generation, self.tabs_of(ids)))
    }

    fn tabs_of(&self, ids: Vec<(String, i64)>) -> Vec<MachineTab> {
        let mut tabs = Vec::with_capacity(ids.len() + 2);
        tabs.push(MachineTab {
            id: TabId::All,
            label: "全部".to_string(),
        });
        tabs.push(MachineTab {
            id: TabId::Favorites,
            label: "收藏".to_string(),
        });

        for (id, _) in ids {
            // The name is the machine's own `name.txt`, so it travels with the
            // sync folder and no machine ever writes another's. Read here rather
            // than cached: the strip is rebuilt only when the index moves (or a
            // name is saved), not on every keystroke.
            let name = settings::read_machine_name(&self.settings.sync_root, &id);
            let label = if id == self.settings.machine_id {
                match name {
                    Some(name) => format!("本机 · {name}"),
                    None => "本机".to_string(),
                }
            } else {
                name.unwrap_or_else(|| id.clone())
            };

            tabs.push(MachineTab {
                id: TabId::Machine(id),
                label,
            });
        }

        tabs
    }

    /// Hydrates a clip for paste-back. Touches disk only when it has a blob.
    /// Looks in history first, then favorites, because both tabs' rows route
    /// through this one payload reader and the stems are globally unique.
    pub fn read_payload(&self, stem: &str) -> Option<ClipPayload> {
        let source = {
            let index = self.index.lock().unwrap_or_else(|p| p.into_inner());
            index.find(stem).map(|item| {
                (
                    item.kind,
                    item.text.clone(),
                    item.has_blob,
                    item.blob_path.clone(),
                )
            })
        }
        .or_else(|| {
            let index = self.favorites.lock().unwrap_or_else(|p| p.into_inner());
            index.find(stem).map(|item| {
                (
                    item.kind,
                    item.text.clone(),
                    item.has_blob,
                    item.blob_path.clone(),
                )
            })
        })?;
        let (kind, text, has_blob, blob_path) = source;

        match kind {
            ClipKind::Image => {
                if !has_blob {
                    return None;
                }
                fs::read(&blob_path).ok().map(ClipPayload::Image)
            }

            ClipKind::Text => {
                if has_blob {
                    fs::read_to_string(&blob_path).ok().map(ClipPayload::Text)
                } else {
                    Some(ClipPayload::Text(text))
                }
            }

            ClipKind::Files => Some(ClipPayload::Files(
                text.lines()
                    .filter(|line| !line.is_empty())
                    .map(|line| line.to_string())
                    .collect(),
            )),
        }
    }

    // ---------------------------------------------------------------- indexing

    /// Full folder walk: every database under the sync root, plus the tombstone
    /// markers beside them (and any legacy `.pin` markers, which the walk
    /// collects for migration into favorites). Databases are stamped, so one that has
    /// not changed costs a `stat`. Databases the walk no longer sees leave the
    /// index — the backstop for a removal the watcher missed.
    pub fn rescan(&self) {
        // Two walks at once — the boot worker and the periodic one — would each
        // re-read the same databases, and each could take out what the other just
        // put in, so they queue up here instead.
        let _scanning = self.scan_lock.lock().unwrap_or_else(|p| p.into_inner());
        let started = Instant::now();
        let root = self.settings.sync_root.clone();

        // An unreadable root is not an empty one: a signed-out sync client or
        // an asleep network drive must leave the previous snapshot in place,
        // the same contract `load_db` keeps for one unreadable database.
        match fs::read_dir(&root) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                log::info(&format!(
                    "sync root {} does not exist yet; nothing to index",
                    root.display()
                ));
                return;
            }
            Err(err) => {
                log::warn(&format!(
                    "sync root {} unreadable ({err}); keeping the previous index",
                    root.display()
                ));
                return;
            }
            Ok(_) => {}
        }

        let mut legacy_pins: Vec<PathBuf> = Vec::new();
        let mut hidden = HashSet::new();
        let mut live: HashSet<PathBuf> = HashSet::new();
        let mut fav_hidden = HashSet::new();
        let mut fav_live: HashSet<PathBuf> = HashSet::new();
        self.walk(
            &root,
            &mut legacy_pins,
            &mut hidden,
            &mut live,
            &mut fav_hidden,
            &mut fav_live,
        );

        let (clips, hidden_count, dropped) = {
            let mut index = self.index.lock().unwrap_or_else(|p| p.into_inner());
            index.apply_hidden_state(&hidden);
            // The walk just answered what exists; a database the index still
            // holds that is not in that answer has left the folder.
            let dropped = index.retain_dbs(&live);
            (index.len(), hidden.len(), dropped)
        };

        let (fav_hidden_count, fav_dropped) = {
            let mut index = self.favorites.lock().unwrap_or_else(|p| p.into_inner());
            index.apply_hidden_state(&fav_hidden);
            let dropped = index.retain_dbs(&fav_live);
            (fav_hidden.len(), dropped)
        };

        // Legacy pins migrate only now, with both indexes settled: whether a
        // pinned clip is already a favorite is a question for the favorites
        // index, and its payload is read through the history index. This runs
        // on the rescan beat (boot worker, then the periodic loop), never on
        // the window thread, so hydrating an image blob here costs the popup
        // nothing.
        let (migrated, pins_left) = self.migrate_legacy_pins(&legacy_pins);
        // Recounted after migration, so the log line below says how many
        // favorites there are now rather than before the pins landed in it.
        let favorites = self
            .favorites
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len();

        // Stamps for the databases that went ride along, so a folder that
        // comes back is read fresh instead of matching a stale stamp.
        self.loaded
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|path, _| live.contains(path));
        self.favorites_loaded
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|path, _| fav_live.contains(path));
        self.unreadable
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|path, _| live.contains(path));
        self.last_scan.store(crate::settings::now_ms(), Ordering::SeqCst);
        log::info(&format!(
            "rescan: {clips} clip(s) indexed, {favorites} favorite(s), \
             {hidden_count}+{fav_hidden_count} hidden, {dropped}+{fav_dropped} dropped, \
             {migrated} legacy pin(s) migrated, {pins_left} left in {}ms",
            started.elapsed().as_millis()
        ));
    }

    fn walk(
        &self,
        directory: &Path,
        legacy_pins: &mut Vec<PathBuf>,
        hidden: &mut HashSet<String>,
        live: &mut HashSet<PathBuf>,
        fav_hidden: &mut HashSet<String>,
        fav_live: &mut HashSet<PathBuf>,
    ) {
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };

        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };

            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };

            if file_type.is_dir() {
                if name == FAVORITES_DIR {
                    self.walk_favorites(&path, fav_hidden, fav_live);
                } else {
                    self.walk(&path, legacy_pins, hidden, live, fav_hidden, fav_live);
                }
                continue;
            }

            if name == DB_NAME {
                live.insert(path.clone());
                self.refresh_db(&path, false);
            } else if name.ends_with(LEGACY_PIN_SUFFIX) {
                // Not state any more, just a path to migrate once the walk is
                // done — the marker's folder is where it has to be deleted
                // from, so the path itself is what is collected.
                if !stem_of(&path, LEGACY_PIN_SUFFIX).is_empty() {
                    legacy_pins.push(path.clone());
                }
            } else if name.ends_with(HIDDEN_SUFFIX) {
                let stem = stem_of(&path, HIDDEN_SUFFIX);
                if !stem.is_empty() {
                    hidden.insert(stem);
                }
            }
        }
    }

    /// One favorites folder: its database is loaded, and the same `.del` markers
    /// used for clips hide favorites other machines have tombstoned.
    fn walk_favorites(
        &self,
        directory: &Path,
        hidden: &mut HashSet<String>,
        live: &mut HashSet<PathBuf>,
    ) {
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };

        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                continue;
            }

            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };

            if name == FAVORITES_DB_NAME {
                live.insert(path.clone());
                self.refresh_favorites_db(&path);
            } else if name.ends_with(HIDDEN_SUFFIX) {
                let stem = stem_of(&path, HIDDEN_SUFFIX);
                if !stem.is_empty() {
                    hidden.insert(stem);
                }
            }
        }
    }

    /// Reads one database, then swaps its rows into the index.
    ///
    /// Read first, forget second: a database that cannot be read — halfway
    /// uploaded by a sync client, or replaced while we read it — leaves the
    /// previous snapshot in place instead of emptying part of the history.
    fn load_db(&self, path: &Path) -> Result<usize, String> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|err| err.to_string())?;
        let _ = conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS));

        let mut statement = conn.prepare(SELECT_ROWS).map_err(|err| err.to_string())?;
        let rows = statement
            .query_map([], Row::read)
            .map_err(|err| err.to_string())?;

        let mut items = Vec::new();

        // Once for the whole database rather than once per row: every row's
        // timestamp is formatted against it.
        let now_year = crate::settings::current_year();
        for row in rows {
            let row = row.map_err(|err| err.to_string())?;

            let record = ClipRecord {
                id: row.stem.clone(),
                at: row.at,
                machine: row.machine,
                kind: row.kind,
                hash: row.hash,
                text: row.text,
                length: row.length,
                blob: row.blob,
                app: row.app.unwrap_or_default(),
                title: row.title.unwrap_or_default(),
            };

            items.push(ClipItem::from_record(
                &record,
                path.to_path_buf(),
                row.stem,
                &self.settings.machine_id,
                now_year,
            ));
        }

        drop(statement);

        let count = items.len();
        let mut index = self.index.lock().unwrap_or_else(|p| p.into_inner());
        index.forget_db(path);
        // One merge rather than one insert per row: this runs again for every change
        // to a database, and each insert shifts the whole index.
        index.insert_many(items);

        Ok(count)
    }

    /// Re-reads a database whose file changed.
    ///
    /// `skip_own` is for the watcher: this machine's own database changes on
    /// every capture and its rows are already in the index, so a reload there
    /// would be a full read of the month for nothing.
    fn refresh_db(&self, path: &Path, skip_own: bool) {
        if skip_own && self.is_own_db(path) {
            return;
        }

        let Some(stamp) = stamp_of(path) else {
            return;
        };

        {
            let loaded = self.loaded.lock().unwrap_or_else(|p| p.into_inner());
            if loaded.get(path) == Some(&stamp) {
                return;
            }
        }

        let started = Instant::now();

        match self.load_db(path) {
            Ok(count) => {
                self.loaded
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(path.to_path_buf(), stamp);
                self.remember_read(path, None);

                log::info(&format!(
                    "{}: {count} clip(s) in {}ms",
                    path.display(),
                    started.elapsed().as_millis()
                ));
            }
            Err(err) => {
                self.remember_read(path, Some(&err));
                log::warn(&format!(
                    "{} unreadable, keeping the previous snapshot: {err}",
                    path.display()
                ));
            }
        }
    }

    /// Reads one machine's favorites database into the favorites index. Same
    /// schema and same read-first-forget-second order as `load_db`.
    fn load_favorites_db(&self, path: &Path) -> Result<usize, String> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|err| err.to_string())?;
        let _ = conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS));

        let mut statement = conn.prepare(SELECT_ROWS).map_err(|err| err.to_string())?;
        let rows = statement
            .query_map([], Row::read)
            .map_err(|err| err.to_string())?;

        let now_year = crate::settings::current_year();
        let mut items = Vec::new();
        for row in rows {
            let row = row.map_err(|err| err.to_string())?;
            let record = ClipRecord {
                id: row.stem.clone(),
                at: row.at,
                machine: row.machine,
                kind: row.kind,
                hash: row.hash,
                text: row.text,
                length: row.length,
                blob: row.blob,
                app: row.app.unwrap_or_default(),
                title: row.title.unwrap_or_default(),
            };

            items.push(ClipItem::from_record(
                &record,
                path.to_path_buf(),
                row.stem,
                &self.settings.machine_id,
                now_year,
            ));
        }

        drop(statement);

        let count = items.len();
        let mut index = self.favorites.lock().unwrap_or_else(|p| p.into_inner());
        index.forget_db(path);
        index.insert_many(items);
        Ok(count)
    }

    /// Re-reads one favorites database when its file moved.
    fn refresh_favorites_db(&self, path: &Path) {
        let Some(stamp) = stamp_of(path) else {
            return;
        };

        {
            let loaded = self
                .favorites_loaded
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if loaded.get(path) == Some(&stamp) {
                return;
            }
        }

        let started = Instant::now();
        match self.load_favorites_db(path) {
            Ok(count) => {
                self.favorites_loaded
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(path.to_path_buf(), stamp);
                log::info(&format!(
                    "{}: {count} favorite(s) in {}ms",
                    path.display(),
                    started.elapsed().as_millis()
                ));
            }
            Err(err) => {
                log::warn(&format!(
                    "{} unreadable, keeping the previous favorites: {err}",
                    path.display()
                ));
            }
        }
    }

    /// Records how a database read went. A read that works clears the entry, so
    /// what the map holds is exactly the set of databases that are on disk and
    /// cannot be opened right now — the state a sync client leaves a file in
    /// while it is still uploading it.
    fn remember_read(&self, path: &Path, error: Option<&str>) {
        let mut unreadable = self.unreadable.lock().unwrap_or_else(|p| p.into_inner());
        match error {
            Some(err) => {
                unreadable.insert(path.to_path_buf(), err.to_string());
            }
            None => {
                unreadable.remove(path);
            }
        }
    }

    /// A string compare rather than `Path::starts_with`, which is case-sensitive
    /// and would miss the folder as OneDrive spells it. Getting this wrong only
    /// costs a redundant reload, never correctness.
    fn is_own_db(&self, path: &Path) -> bool {
        path.to_string_lossy()
            .to_lowercase()
            .starts_with(&self.own_root)
    }

    /// Records a database as seen, so the rescan does not read this machine's
    /// own month again: it changes on every capture and its rows are already in
    /// the index.
    fn remember_db(&self, path: &Path) {
        if let Some(stamp) = stamp_of(path) {
            self.loaded
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(path.to_path_buf(), stamp);
        }
    }

    // ------------------------------------------------- legacy pin migration

    /// Turns the `.pin` markers an older build left behind into favorites,
    /// then deletes the markers. Pinning and favoriting were two answers to
    /// "keep this one"; favorites won, and a clip somebody pinned must not
    /// quietly become deletable just because the feature went away — so the
    /// promise a pin made is re-made as a snapshot, which cleanup and
    /// retention never touch.
    ///
    /// A marker is deleted only once its content is in favorites: already
    /// there (matched by hash, the same link the star uses), or saved by
    /// `add_favorite` just now. When the payload cannot be read yet — the
    /// `.bin` has not synced down, or the row's database has not — the marker
    /// stays and the next rescan tries again; deleting it then would be the
    /// data loss this migration exists to prevent. An orphan marker whose
    /// row is gone for good therefore stays too: from here "not synced yet"
    /// and "gone" look the same, and keeping the marker is the safe side.
    ///
    /// Two machines migrating the same pin at once each save a snapshot in
    /// their own favorites shard. That duplicate is acceptable: the star is
    /// judged by content hash, and unstarring removes every copy of the hash
    /// (`remove_favorites`), so it collapses on first use.
    ///
    /// Reports `(migrated, left)` for the rescan log line.
    fn migrate_legacy_pins(&self, pin_paths: &[PathBuf]) -> (usize, usize) {
        let mut migrated = 0;
        let mut left = 0;

        for pin_path in pin_paths {
            let stem = stem_of(pin_path, LEGACY_PIN_SUFFIX);

            // The hash first, without touching the payload: a clip already in
            // favorites needs no blob read to retire its marker, and a blob
            // that has not synced yet must not block that.
            let hash = {
                let index = self.index.lock().unwrap_or_else(|p| p.into_inner());
                index.find(&stem).map(|item| item.hash.clone())
            };
            let Some(hash) = hash else {
                // The row is not in the index: its database may not have
                // synced in yet. Keep the marker for the next rescan.
                left += 1;
                continue;
            };

            let already_favorite = {
                let favorites = self.favorites.lock().unwrap_or_else(|p| p.into_inner());
                favorites.visible_has_hash(&hash)
            };

            if !already_favorite {
                let Some(payload) = self.read_payload(&stem) else {
                    // The bytes are not here yet (an unsynced `.bin` is the
                    // usual reason). Keep the marker; a later rescan retries.
                    left += 1;
                    continue;
                };
                if let Err(err) = self.add_favorite(&stem, &payload) {
                    log::warn(&format!(
                        "legacy pin {stem} not migrated yet: {err}; keeping {}",
                        pin_path.display()
                    ));
                    left += 1;
                    continue;
                }
            }

            remove_file(pin_path);
            migrated += 1;
            log::info(&format!("legacy pin {stem} migrated to favorites"));
        }

        (migrated, left)
    }

    // ---------------------------------------------------------------- favorites

    /// Saves an independent snapshot of `source_stem`'s content into this
    /// machine's favorites shard. The copy gets its own stem and saved time, an
    /// own `.bin` when it is an image or over-long text, and keeps the source's
    /// hash/app/title. Deleting, editing or cleaning the history row afterwards
    /// cannot touch it.
    pub fn add_favorite(&self, source_stem: &str, payload: &ClipPayload) -> Result<(), String> {
        let (hash, app, title) = {
            let index = self.index.lock().unwrap_or_else(|p| p.into_inner());
            let item = index.find(source_stem).ok_or_else(|| {
                format!("source clip {source_stem} is no longer in history")
            })?;
            (item.hash.clone(), item.source_app().to_string(), item.source_title().to_string())
        };

        {
            let favorites = self.favorites.lock().unwrap_or_else(|p| p.into_inner());
            if favorites.visible_has_hash(&hash) {
                log::info(&format!("{source_stem} is already in favorites"));
                return Ok(());
            }
        }

        let now = settings::now_ms();
        let stem = format!("f{}", settings::unique_stem(now));
        let folder = self.settings.history_root().join(FAVORITES_DIR);
        fs::create_dir_all(&folder)
            .map_err(|err| format!("create_dir_all {}: {err}", folder.display()))?;

        let body = payload.body();
        let (inline, blob_name) = plan_payload(payload, &stem, &self.settings);
        if let Some(name) = &blob_name {
            write_blob(&folder.join(name), &body)?;
        }

        let record = ClipRecord {
            id: stem.clone(),
            at: now,
            machine: self.settings.machine_id.clone(),
            kind: payload.kind().name().to_string(),
            hash,
            text: inline,
            length: body.len() as i64,
            blob: blob_name,
            app,
            title,
        };
        let db_path = folder.join(FAVORITES_DB_NAME);
        insert_row(&db_path, &record)?;

        let item = ClipItem::from_record(
            &record,
            db_path.clone(),
            stem.clone(),
            &self.settings.machine_id,
            settings::current_year(),
        );
        self.favorites
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(item);
        if let Some(stamp) = stamp_of(&db_path) {
            self.favorites_loaded
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(db_path, stamp);
        }

        log::info(&format!("favorited {source_stem} as {stem}"));
        Ok(())
    }

    /// Removes favorites by their own stems (the favorites tab's star/delete).
    /// Every visible favorite sharing the content hash goes too, so duplicates
    /// saved on two machines collapse on one unstar.
    pub fn remove_favorites(&self, stems: &[String]) -> usize {
        let items = {
            let favorites = self.favorites.lock().unwrap_or_else(|p| p.into_inner());
            let mut hashes = HashSet::new();
            for stem in stems {
                if favorites.is_hidden(stem) {
                    continue;
                }
                if let Some(item) = favorites.find(stem) {
                    hashes.insert(item.hash.clone());
                }
            }
            if hashes.is_empty() {
                return 0;
            }
            favorites
                .visible_items()
                .into_iter()
                .filter(|item| hashes.contains(&item.hash))
                .collect::<Vec<_>>()
        };
        self.remove_favorite_items(items)
    }

    /// Removes favorites matching a history row's content hash; the star in a
    /// history tab calls this when the row is already favorited. History and
    /// favorite rows have different stems, so the hash is the link between them.
    pub fn unfavorite_history(&self, history_stem: &str) -> usize {
        let hash = {
            let index = self.index.lock().unwrap_or_else(|p| p.into_inner());
            match index.find(history_stem) {
                Some(item) => item.hash.clone(),
                None => return 0,
            }
        };

        let items = {
            let favorites = self.favorites.lock().unwrap_or_else(|p| p.into_inner());
            favorites
                .visible_items()
                .into_iter()
                .filter(|item| item.hash == hash)
                .collect::<Vec<_>>()
        };
        self.remove_favorite_items(items)
    }

    /// Owned favorites are deleted at once; another machine's favorites only get
    /// an empty `<stem>.del` tombstone in their folder, exactly like clips. That
    /// machine reaps the row on its next rescan, and every machine hides it as
    /// soon as the marker is there.
    fn remove_favorite_items(&self, items: Vec<ClipItem>) -> usize {
        if items.is_empty() {
            return 0;
        }

        let (local, remote): (Vec<ClipItem>, Vec<ClipItem>) = items
            .into_iter()
            .partition(|item| item.machine == self.settings.machine_id);

        let removed_local = if local.is_empty() {
            Vec::new()
        } else {
            let removed = delete_clips(&local);
            let stems: HashSet<String> = removed.iter().map(|item| item.stem.clone()).collect();
            if !stems.is_empty() {
                self.favorites
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .forget_many(&stems);
            }
            removed
        };

        let mut hidden = HashSet::new();
        for item in &remote {
            if write_marker(item) {
                hidden.insert(item.stem.clone());
            }
        }
        if !hidden.is_empty() {
            self.favorites
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .hide_many(&hidden);
        }

        let removed = removed_local.len() + hidden.len();
        log::info(&format!("removed {removed} favorite(s)"));
        removed
    }

    /// Carries out favorite tombstones another machine left in our own favorites
    /// folder, the same duty `reap_hidden` does for history clips.
    pub fn reap_hidden_favorites(&self) {
        let doomed = {
            let favorites = self.favorites.lock().unwrap_or_else(|p| p.into_inner());
            favorites.hidden_clips(&self.settings.machine_id)
        };
        if doomed.is_empty() {
            return;
        }

        let removed = delete_clips(&doomed);
        let stems: HashSet<String> = removed.iter().map(|item| item.stem.clone()).collect();
        if !stems.is_empty() {
            self.favorites
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .forget_many(&stems);
        }

        log::info(&format!(
            "reaped {} tombstoned favorite(s) of our own",
            removed.len()
        ));
    }

    // ----------------------------------------------------------------- retention

    /// Deletes this machine's own clips once they are past the retention their
    /// kind gets (`Settings::retention_days_for`; 0 = keep forever).
    ///
    /// Deliberately confined to this machine's directory: single-writer-per-
    /// directory is what makes the folder conflict free, and it is worth more
    /// than reclaiming a retired machine's disk. Favorites are snapshots in
    /// their own database, so retention never reaches them — that, not a
    /// marker on the history row, is what "keep this one" means now.
    pub fn prune_old(&self) {
        let now = settings::now_ms();
        let days = |kind: ClipKind| self.settings.retention_days_for(kind);

        if days(ClipKind::Text) == 0 && days(ClipKind::Image) == 0 && days(ClipKind::Files) == 0 {
            return;
        }

        let cutoff = |kind: ClipKind| {
            let days = days(kind);
            (days > 0).then(|| now - i64::from(days) * 86_400_000)
        };

        let doomed = {
            let index = self.index.lock().unwrap_or_else(|p| p.into_inner());
            index.stale_clips(&self.settings.machine_id, cutoff)
        };

        if doomed.is_empty() {
            return;
        }

        let removed = delete_clips(&doomed);
        self.forget_deleted(&removed);

        log::info(&format!(
            "retention removed {} clip(s) (text {}d, images {}d, files {}d)",
            removed.len(),
            days(ClipKind::Text),
            days(ClipKind::Image),
            days(ClipKind::Files)
        ));
    }

    // ------------------------------------------------------------------- deletion

    /// Deletes the clips the user picked in the list, and reports `(deleted, marked)`.
    ///
    /// This machine's own rows are its own to delete, and so is any row in a month
    /// that is over: nothing ever writes a past bucket, so a stray deletion there
    /// costs nothing — two machines deleting from one frozen month can lose a deletion
    /// to the sync client's last-writer-wins, never a clip.
    ///
    /// Another instance's live month is the one thing that cannot be written: it has
    /// a writer, and it is not us. A second writer working from a snapshot that may be
    /// an hour old would not undo a rival deletion, it would drop every clip that
    /// machine captured since that snapshot was taken. So those rows are *marked*
    /// instead — an empty `<stem>.del` beside the clip, which every machine reads as
    /// "this one is gone" and which the machine that owns the row acts on in
    /// `reap_hidden`. Hidden here at once, and really gone there within a minute of
    /// that machine looking.
    pub fn delete_selected(&self, stems: &[String]) -> (usize, usize) {
        let month = settings::month_bucket(settings::now_ms());

        let (doomed, marked) = {
            let index = self.index.lock().unwrap_or_else(|p| p.into_inner());
            let mut doomed: Vec<ClipItem> = Vec::new();
            let mut marked: Vec<ClipItem> = Vec::new();

            for stem in stems {
                match index.find(stem) {
                    Some(item) if deletable(item, &self.settings.machine_id, &month) => {
                        doomed.push(item.clone());
                    }
                    // Another instance's live month: a tombstone is all we may write.
                    Some(item) => marked.push(item.clone()),
                    // Already gone: the file was reloaded since the popup was drawn.
                    None => {}
                }
            }

            (doomed, marked)
        };

        let (deleted, hidden) = self.remove_clips(doomed, marked);

        log::info(&format!(
            "deleted {} clip(s) by hand, tombstoned {}",
            deleted, hidden
        ));

        (deleted, hidden)
    }

    /// The second half of every deletion, once the rows are resolved: rows this
    /// machine may write go out at once, the rest get a tombstone — which every
    /// machine reads as gone and the owner carries out on its next rescan.
    /// Reports `(deleted, marked)`.
    fn remove_clips(&self, doomed: Vec<ClipItem>, marked: Vec<ClipItem>) -> (usize, usize) {
        // Only rows that really went leave the index: a row the database
        // refused to drop stays visible, with its bytes intact.
        let removed = if doomed.is_empty() {
            Vec::new()
        } else {
            let removed = delete_clips(&doomed);
            self.forget_deleted(&removed);
            removed
        };

        // Only the ones whose marker actually landed: a row left on this list with no
        // tombstone behind it is a delete that did not happen, and staying visible is
        // the honest report of that. `write_marker` logged why it failed.
        let mut hidden: HashSet<String> = HashSet::new();
        for item in &marked {
            if write_marker(item) {
                hidden.insert(item.stem.clone());
            }
        }

        if !hidden.is_empty() {
            let mut index = self.index.lock().unwrap_or_else(|p| p.into_inner());
            index.hide_many(&hidden);
        }

        (removed.len(), hidden.len())
    }

    /// Drops a batch from the index after `delete_clips` took the rows out. The
    /// hash set is maintained by `forget_many`, so the same content copied again
    /// is stored again instead of vanishing into an "already stored" no-op.
    fn forget_deleted(&self, items: &[ClipItem]) {
        let stems: HashSet<String> = items.iter().map(|item| item.stem.clone()).collect();
        self.index
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .forget_many(&stems);
    }

    /// Carries out the tombstones another instance left in our folders.
    ///
    /// A tombstone is a request, and this is the only machine that can grant it: the
    /// row belongs to us and the folder it lives in is ours to write. The row, its
    /// blob and the tombstone itself all go, so the clip is gone for real
    /// rather than hidden.
    ///
    /// Deliberately not on the capture path or the window thread: it runs on the
    /// rescan beat, so a deletion that arrives with a sync becomes real within a
    /// minute — and it was already invisible everywhere the marker had landed.
    pub fn reap_hidden(&self) {
        let doomed = {
            let index = self.index.lock().unwrap_or_else(|p| p.into_inner());
            index.hidden_clips(&self.settings.machine_id)
        };

        if doomed.is_empty() {
            return;
        }

        let removed = delete_clips(&doomed);
        self.forget_deleted(&removed);

        log::info(&format!(
            "reaped {} tombstoned clip(s) of our own",
            removed.len()
        ));
    }

    // -------------------------------------------------------------- cleanup tools

    /// Counts up a `.bin` cleanup without deleting anything. Index order is
    /// already newest first, so "keep the newest N" is a skip on the same walk
    /// rather than a sort.
    ///
    /// The snapshot is taken under the lock and every stat afterwards runs
    /// without it: this scans while the capture path keeps capturing.
    pub fn scan_bin_cleanup(&self, scope: BinScope) -> BinScan {
        let now = settings::now_ms();
        let month = settings::month_bucket(now);

        let heavy: Vec<ClipItem> = {
            let index = self.index.lock().unwrap_or_else(|p| p.into_inner());
            index
                .visible_items()
                .into_iter()
                .filter(|item| item.has_blob)
                .collect()
        };

        let in_range: Vec<ClipItem> = match scope {
            BinScope::OlderThanDays(days) => {
                if days == 0 {
                    heavy
                } else {
                    let cutoff = now - (days as i64) * 86_400_000;
                    heavy.into_iter().filter(|item| item.at < cutoff).collect()
                }
            }
            BinScope::KeepNewest(keep) => heavy.into_iter().skip(keep as usize).collect(),
        };

        let mut doomed = Vec::new();
        let mut skipped_live_month = 0;
        for item in in_range {
            if deletable(&item, &self.settings.machine_id, &month) {
                doomed.push(item);
            } else {
                skipped_live_month += 1;
            }
        }

        let mut images = 0;
        let mut overlong_texts = 0;
        let mut blob_bytes = 0;
        for item in &doomed {
            match item.kind {
                ClipKind::Image => images += 1,
                _ => overlong_texts += 1,
            }
            // The size of what is actually there; a blob the sync lost still
            // counts as a cleanup (it takes the broken row with it) but frees
            // nothing.
            if let Ok(meta) = fs::metadata(&item.blob_path) {
                blob_bytes += meta.len();
            }
        }

        BinScan {
            doomed,
            skipped_live_month,
            images,
            overlong_texts,
            blob_bytes,
        }
    }

    /// Carries out a `.bin` scan. Whole clips go — row, blob, markers — not just
    /// the file: an entry whose bytes are gone cannot paste anything (images) or
    /// would paste a silent truncation (long text), and a history of entries
    /// that look alive but are not is worse than a shorter honest one. Copying
    /// the same content again afterwards stores it again, like any other
    /// deleted clip.
    pub fn run_bin_cleanup(&self, doomed: Vec<ClipItem>) -> usize {
        if doomed.is_empty() {
            return 0;
        }

        let removed = delete_clips(&doomed);
        self.forget_deleted(&removed);

        log::info(&format!(
            "bin cleanup removed {} heavy clip(s)",
            removed.len()
        ));
        removed.len()
    }

    /// Groups the visible clips by content hash and lists every copy except
    /// the one each group keeps: the newest. A favorites snapshot of the same
    /// content is a different database and is never listed here.
    ///
    /// Duplicates mostly come from two machines having captured the same content
    /// before sync could tell either one — and from a re-copy of a clip whose
    /// only copy sat in another instance's live month, which falls back to a row
    /// of this machine's own. Within one machine the capture path's hash set
    /// keeps them rare. Text and images: both are hashed over the bytes they
    /// carry, so an equal hash really is the same content. File lists are left
    /// out — two lists that differ by one path are not the same clip, and a
    /// cleanup that collapsed them would lose a path.
    pub fn scan_duplicates(&self) -> DupeScan {
        let visible = {
            let index = self.index.lock().unwrap_or_else(|p| p.into_inner());
            index.visible_items()
        };

        // Index order is newest first, so the first copy seen is the one kept.
        let mut groups: HashMap<String, Vec<ClipItem>> = HashMap::new();
        for item in visible {
            if matches!(item.kind, ClipKind::Text | ClipKind::Image) && !item.hash.is_empty() {
                groups.entry(item.hash.clone()).or_default().push(item);
            }
        }

        let mut scan = DupeScan {
            doomed: Vec::new(),
            groups: 0,
        };

        for members in groups.into_values() {
            if members.len() < 2 {
                continue;
            }

            scan.groups += 1;
            // Members arrive newest first, so the first one is the keeper
            // and every later copy is a duplicate.
            scan.doomed.extend(members.into_iter().skip(1));
        }

        scan
    }

    /// Carries out a duplicate scan. The split is the one a hand-delete follows:
    /// rows this machine may write go out at once, rows in another instance's
    /// live month are tombstoned and that machine does the taking out. Reports
    /// `(deleted, marked)`.
    pub fn run_duplicate_cleanup(&self, doomed: Vec<ClipItem>) -> (usize, usize) {
        if doomed.is_empty() {
            return (0, 0);
        }

        let month = settings::month_bucket(settings::now_ms());
        let mut direct = Vec::new();
        let mut marked = Vec::new();
        for item in doomed {
            if deletable(&item, &self.settings.machine_id, &month) {
                direct.push(item);
            } else {
                marked.push(item);
            }
        }

        let (deleted, tombstoned) = self.remove_clips(direct, marked);

        log::info(&format!(
            "duplicate cleanup: {} row(s) deleted, {} tombstoned",
            deleted, tombstoned
        ));

        (deleted, tombstoned)
    }

    // --------------------------------------------------------------------- usage

    /// Walks the history folder and joins it with the index: what each instance
    /// takes up, and which of the symptoms a broken sync shows are present.
    ///
    /// The only slow part is the walk, so the caller runs this on a thread of its
    /// own. Nothing here writes, nothing opens a database, and no blob is read —
    /// file sizes come from the directory listing, so a file the sync has not
    /// downloaded is measured and never pulled down.
    pub fn scan_usage(&self) -> UsageScan {
        let root = self.settings.sync_root.clone();
        let root_exists = root.is_dir();

        let mut machines: BTreeMap<String, MachineUsage> = BTreeMap::new();
        // Blob path -> (instance, bytes). The index takes the ones it has a row
        // for; whatever is left in here afterwards is data nothing points at.
        let mut blobs: HashMap<PathBuf, (String, u64)> = HashMap::new();

        if root_exists {
            self.walk_usage(&root, "", &mut machines, &mut blobs);
        }

        {
            let index = self.index.lock().unwrap_or_else(|p| p.into_inner());
            index.for_each_item(|item| {
                let Some(machine) = machine_of(&root, &item.db_path) else {
                    return;
                };

                let local = machine == self.settings.machine_id;
                let usage = machines
                    .entry(machine.clone())
                    .or_insert_with(|| MachineUsage::new(&machine, local));

                let hidden = index.is_hidden(&item.stem);

                // Taking the blob off the map is what makes the leftovers orphans:
                // a row that points at one accounts for it, tombstoned or not —
                // those bytes are on their way out, not waste nobody asked for.
                if item.has_blob && !hidden {
                    match blobs.remove(&item.blob_path) {
                        Some((_, size)) => match item.kind {
                            ClipKind::Image => usage.image_bytes += size,
                            _ => usage.text_bytes += size,
                        },
                        // The row is there and its bytes are not: the sync did not
                        // bring them, or a cleanup took them and not the row.
                        None => usage.missing_blobs += 1,
                    }
                } else {
                    blobs.remove(&item.blob_path);
                }

                if hidden {
                    return;
                }

                usage.rows += 1;
                usage.newest_clip_ms = Some(match usage.newest_clip_ms {
                    Some(old) => old.max(item.at),
                    None => item.at,
                });
            });
        }

        for (_, (machine, size)) in &blobs {
            if let Some(usage) = machines.get_mut(machine) {
                usage.orphan_blobs += 1;
                usage.orphan_bytes += *size;
            }
        }

        let unreadable = self.unreadable.lock().unwrap_or_else(|p| p.into_inner());

        for (path, error) in unreadable.iter() {
            let Some(machine) = machine_of(&root, path) else {
                continue;
            };

            let month = path
                .parent()
                .and_then(|dir| dir.file_name())
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let local = machine == self.settings.machine_id;
            let usage = machines
                .entry(machine.clone())
                .or_insert_with(|| MachineUsage::new(&machine, local));
            usage.unreadable.push(format!("{month}：{error}"));
        }

        drop(unreadable);

        let mut machines: Vec<MachineUsage> = machines.into_values().collect();
        // This machine first — it is the one whose numbers can be acted on — then
        // whoever wrote most recently, then by id so the order never wobbles.
        machines.sort_by(|a, b| {
            b.local
                .cmp(&a.local)
                .then(
                    b.newest_clip_ms
                        .unwrap_or(0)
                        .cmp(&a.newest_clip_ms.unwrap_or(0)),
                )
                .then(a.machine.cmp(&b.machine))
        });

        let last_scan = self.last_scan.load(Ordering::SeqCst);

        UsageScan {
            root,
            local_only: self.settings.sync_root_local_only,
            root_exists,
            db_bytes: machines.iter().map(|m| m.db_bytes).sum(),
            blob_bytes: machines.iter().map(|m| m.blob_bytes).sum(),
            last_scan_ms: (last_scan > 0).then_some(last_scan),
            machines,
        }
    }

    /// Tally one folder of the history per instance. `machine` is the top-level
    /// folder under the root the walk is inside of, empty until it descends into
    /// one: only that first folder names an instance, the month folders below it
    /// just belong to it.
    fn walk_usage(
        &self,
        directory: &Path,
        machine: &str,
        machines: &mut BTreeMap<String, MachineUsage>,
        blobs: &mut HashMap<PathBuf, (String, u64)>,
    ) {
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };

        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };

            if file_type.is_dir() {
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                // Favorites live in their own database/blob layout and the
                // overview's orphan check is about clip blobs; leave the folder
                // out of the history tally rather than reporting its `.bin`s as
                // orphans.
                if !machine.is_empty() && name == FAVORITES_DIR {
                    continue;
                }
                let nested = if machine.is_empty() {
                    name.to_string()
                } else {
                    machine.to_string()
                };
                self.walk_usage(&path, &nested, machines, blobs);
                continue;
            }

            // A stray file at the root belongs to no instance.
            if machine.is_empty() {
                continue;
            }

            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };

            // Size and write time out of the directory listing rather than a fresh
            // stat per file: the walk has to stay cheap on a folder with a hundred
            // thousand blobs.
            let meta = entry.metadata().ok();
            let size = meta.as_ref().map_or(0, |meta| meta.len());
            let local = machine == self.settings.machine_id;
            let usage = machines
                .entry(machine.to_string())
                .or_insert_with(|| MachineUsage::new(machine, local));

            if name == DB_NAME {
                usage.dbs += 1;
                usage.db_bytes += size;
            } else if name.starts_with(DB_NAME) {
                // The rollback journal is only there mid-transaction; the WAL and
                // its shared-memory file exist only if something turned WAL on,
                // and nothing here ever does.
                let month = path
                    .parent()
                    .and_then(|dir| dir.file_name())
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                usage.sidecars.push(format!("{month}/{name}"));
            } else if let Some(stem) = name.strip_suffix(BIN_SUFFIX) {
                if !stem.is_empty() {
                    usage.blob_bytes += size;
                    blobs.insert(path, (machine.to_string(), size));
                }
            } else if name.ends_with(HIDDEN_SUFFIX) {
                usage.tombstones += 1;
            }
        }
    }

    // ------------------------------------------------------------------- editing

    /// Whether the row menu may offer 编辑 for this clip: text only — an image
    /// has nothing to type into, and a file list would mean rewriting paths —
    /// and only where this machine may write, which is the same line the delete
    /// path draws (`deletable`): our own rows, or any row in a month that is
    /// over. Another instance's live month stays theirs.
    pub fn can_edit(&self, stem: &str) -> bool {
        let month = settings::month_bucket(settings::now_ms());
        let index = self.index.lock().unwrap_or_else(|p| p.into_inner());
        match index.find(stem) {
            Some(item) => {
                item.kind == ClipKind::Text
                    && deletable(item, &self.settings.machine_id, &month)
            }
            None => false,
        }
    }

    /// Replaces one text clip's content in place: same stem, same timestamp,
    /// same row — the entry keeps its place in the list.
    ///
    /// The hash is recomputed over the new content. That set is the capture
    /// path's "already stored" answer and has to stay truthful in both
    /// directions: copying the edited text again must dedupe to this row, and
    /// copying the original text again must be free to come back as a new clip.
    ///
    /// The inline/blob split is the capture's own (`plan_payload`): a short
    /// edit goes fully inline and takes the old `.bin` away, a long one keeps
    /// its first 512 characters searchable and rewrites the `.bin`. Sync picks
    /// the database and the sibling up like any other capture.
    ///
    /// Deliberately on the caller's thread: the editor calls this on save, and
    /// the list is supposed to show the new text the moment that save lands.
    /// The write is bounded by `max_blob_bytes` — what the editor could hold —
    /// and the database rewrite is one month's rows, the read `refresh_db`
    /// already does once a minute on a background thread.
    pub fn edit_text(&self, stem: &str, new_text: &str) -> Result<(), String> {
        let month = settings::month_bucket(settings::now_ms());
        let (db_path, old_hash, old_blob_path) = {
            let index = self.index.lock().unwrap_or_else(|p| p.into_inner());
            let Some(item) = index.find(stem) else {
                return Err("这条记录已经不在历史里了".to_string());
            };
            if item.kind != ClipKind::Text {
                return Err("只能编辑文本记录".to_string());
            }
            if !deletable(item, &self.settings.machine_id, &month) {
                return Err(
                    "这条记录属于另一个实例的当前月份，那个库由那台机器独自写；\
                     要改它请回到那台机器上改"
                        .to_string(),
                );
            }
            let old_blob = if item.has_blob {
                item.blob_path.clone()
            } else {
                PathBuf::new()
            };
            (item.db_path.clone(), item.hash.clone(), old_blob)
        };

        if new_text.is_empty() {
            return Err("内容是空的，存不下一条空记录；不想要这条就用删除".to_string());
        }

        let payload = ClipPayload::Text(new_text.to_string());
        let body = payload.body();
        if body.len() as u64 > self.settings.max_blob_bytes {
            return Err(format!(
                "内容有 {} 字节，超过单条上限 {} MB，存不下来",
                body.len(),
                self.settings.max_blob_bytes / (1024 * 1024)
            ));
        }

        let hash = hash_of(ClipKind::Text, &body);
        if hash == old_hash {
            log::info("edit: text unchanged, nothing written");
            return Ok(());
        }

        let (inline, blob_name) = plan_payload(&payload, stem, &self.settings);
        // Read before the move into `update_row`: whether the row still names
        // a blob decides the cleanup below.
        let blob_kept = blob_name.is_some();

        // The blob first, the row second — the capture path's order, and for
        // the same reason: a crash between the two leaves the previous row
        // with new bytes rather than a row pointing at bytes that never
        // landed. A crash mid-edit can always tear the pair apart, two files
        // cannot be committed as one; this order keeps the bytes ahead of the
        // pointer, which is the invariant the rest of the folder runs on.
        if let Some(name) = &blob_name {
            let path = db_path.with_file_name(name);
            write_blob(&path, &body)?;
        }

        update_row(&db_path, stem, &hash, inline, blob_name, body.len() as i64)?;

        // An edit that fits inline again leaves the old `.bin` behind: disk the
        // row no longer points at. The row is already updated, so this is the
        // same safe order a delete uses.
        if !blob_kept && !old_blob_path.as_os_str().is_empty() {
            remove_file(&old_blob_path);
        }

        // Re-read that one database into the index: the rows come back with the
        // new hash and text, the hash set follows (`forget_db` keeps the hashes
        // other clips still hold), and the fresh stamp is recorded so neither
        // the watcher — which skips our own databases anyway — nor the rescan
        // reads the month again for nothing.
        self.refresh_db(&db_path, false);

        log::info(&format!("edited {stem}, now {} byte(s)", body.len()));
        Ok(())
    }

    // -------------------------------------------------------------------- watch

    /// One file changed under the sync root. A legacy `.pin` landing here is
    /// deliberately not handled: migration needs both indexes settled, which
    /// is the rescan's shape, and the periodic rescan is at most a minute
    /// behind the watcher.
    pub fn on_path_changed(&self, path: &Path) {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");

        if in_favorites_folder(path) {
            if name == FAVORITES_DB_NAME {
                self.refresh_favorites_db(path);
            } else if name.ends_with(HIDDEN_SUFFIX) {
                let stem = stem_of(path, HIDDEN_SUFFIX);
                let exists = path.exists();
                self.favorites
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .set_hidden(&stem, exists);
            }
            return;
        }

        if name == DB_NAME {
            self.refresh_db(path, true);
        } else if name == settings::MACHINE_NAME_FILE {
            // The name is not in the index, but the tab strip is built from it.
            self.index
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .touch();
        } else if name.ends_with(HIDDEN_SUFFIX) {
            let stem = stem_of(path, HIDDEN_SUFFIX);
            let exists = path.exists();
            self.index
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .set_hidden(&stem, exists);
        }
    }

    pub fn on_path_removed(&self, path: &Path) {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");

        if in_favorites_folder(path) {
            if name == FAVORITES_DB_NAME {
                self.favorites
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .forget_db(path);
                self.favorites_loaded
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(path);
                log::info(&format!("favorites database removed: {}", path.display()));
            } else if name.ends_with(HIDDEN_SUFFIX) {
                let stem = stem_of(path, HIDDEN_SUFFIX);
                self.favorites
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .set_hidden(&stem, false);
            }
            return;
        }

        if name == DB_NAME {
            self.index
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .forget_db(path);
            self.loaded
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(path);

            log::info(&format!("clip database removed: {}", path.display()));
        } else if name == settings::MACHINE_NAME_FILE {
            self.index
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .touch();
        } else if name.ends_with(HIDDEN_SUFFIX) {
            let stem = stem_of(path, HIDDEN_SUFFIX);
            self.index
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .set_hidden(&stem, false);
        }
    }

    /// The returned watcher must be kept alive for the process lifetime;
    /// dropping it silently stops all events.
    pub fn start_watcher(self: &Arc<Self>) -> Option<notify::RecommendedWatcher> {
        let store = Arc::clone(self);

        let callback = move |result: Result<notify::Event, notify::Error>| {
            let Ok(event) = result else {
                return;
            };

            match event.kind {
                notify::EventKind::Create(_) | notify::EventKind::Modify(_) => {
                    for path in &event.paths {
                        store.on_path_changed(path);
                    }
                }
                notify::EventKind::Remove(_) => {
                    for path in &event.paths {
                        store.on_path_removed(path);
                    }
                }
                _ => {}
            }
        };

        let mut watcher = match notify::recommended_watcher(callback) {
            Ok(watcher) => watcher,
            Err(err) => {
                log::warn(&format!(
                    "watcher unavailable, relying on the periodic rescan: {err}"
                ));
                return None;
            }
        };

        match watcher.watch(&self.settings.sync_root, notify::RecursiveMode::Recursive) {
            Ok(()) => log::info(&format!("watching {}", self.settings.sync_root.display())),
            Err(err) => log::warn(&format!(
                "watcher cannot watch {}: {err}",
                self.settings.sync_root.display()
            )),
        }

        Some(watcher)
    }

    // -------------------------------------------------------------------- loops

    pub fn run_rescan_loop(&self) {
        let period = Duration::from_secs(self.settings.rescan_seconds.max(10));
        loop {
            thread::sleep(period);
            self.rescan();
            // The same beat as the rescan that read the markers: a tombstone sitting
            // in one of our own folders is ours to carry out, and the walk above has
            // just brought the set up to date.
            self.reap_hidden();
            self.reap_hidden_favorites();
        }
    }

    pub fn run_retention_loop(&self) {
        // Let the first scan settle before deleting anything.
        thread::sleep(Duration::from_secs(60));
        loop {
            self.prune_old();
            thread::sleep(Duration::from_secs(6 * 3600));
        }
    }
}

/// One row, straight out of the database.
struct Row {
    stem: String,
    at: i64,
    machine: String,
    kind: String,
    hash: String,
    text: Option<String>,
    length: i64,
    blob: Option<String>,
    /// The source window. `Option` so a row that leaves them NULL reads as empty
    /// rather than failing the whole database; empty is what "could not be read"
    /// looks like downstream.
    app: Option<String>,
    title: Option<String>,
}

impl Row {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
        Ok(Row {
            stem: row.get(0)?,
            at: row.get(1)?,
            machine: row.get(2)?,
            kind: row.get(3)?,
            hash: row.get(4)?,
            text: row.get(5)?,
            length: row.get(6)?,
            blob: row.get(7)?,
            app: row.get(8)?,
            title: row.get(9)?,
        })
    }
}

/// Writes one clip into the database for its month, creating both on first use
/// so the layout stays a pure function of the timestamp.
///
/// The journal mode is left at SQLite's default (DELETE) rather than WAL: write
/// ahead logging puts the new data in `-wal`/`-shm` siblings, which a sync client
/// would have to move as a set, and `-shm` is specific to the machine that wrote
/// it — a copy of just the `.db` would not be readable anywhere else.
fn insert_row(db_path: &Path, record: &ClipRecord) -> Result<(), String> {
    let conn = open_rw(db_path)?;

    conn.execute_batch(DB_SCHEMA)
        .map_err(|err| format!("schema {}: {err}", db_path.display()))?;

    conn.execute(
        INSERT_ROW,
        params![
            &record.id,
            record.at,
            &record.machine,
            &record.kind,
            &record.hash,
            &record.text,
            record.length,
            &record.blob,
            &record.app,
            &record.title,
        ],
    )
    .map_err(|err| format!("insert into {}: {err}", db_path.display()))?;

    Ok(())
}

/// Rewrites the content columns of one row: the hash, the inline text, the
/// length and the blob name. The stem, timestamp, machine and source window
/// are the clip's identity and stay — an edit changes what a clip says, not
/// which clip it is.
const UPDATE_ROW: &str = "
UPDATE clips SET hash = ?1, text = ?2, length = ?3, blob = ?4 WHERE stem = ?5";

fn update_row(
    db_path: &Path,
    stem: &str,
    hash: &str,
    inline: Option<String>,
    blob: Option<String>,
    length: i64,
) -> Result<(), String> {
    // Never create the month: an edit that arrives after the row's database was
    // deleted must not leave litter in a synced folder.
    let conn = open_existing_rw(db_path)?;

    let changed = conn
        .execute(
            UPDATE_ROW,
            params![hash, &inline, length, &blob, stem],
        )
        .map_err(|err| format!("update {}: {err}", db_path.display()))?;

    if changed == 0 {
        return Err(format!("{} 里已经没有 {stem} 这一行了", db_path.display()));
    }

    Ok(())
}

/// Re-dates one row to now and records where the re-copied content came from.
/// The content columns are untouched: the clip says what it always said, and
/// re-dating is only the row's way of moving to the top of the list.
const BUMP_ROW: &str = "
UPDATE clips SET at = ?1, app = ?2, title = ?3 WHERE stem = ?4";

fn bump_row(db_path: &Path, stem: &str, at: i64, app: &str, title: &str) -> Result<(), String> {
    // Never create a month that does not exist, so a bump racing a deleted month
    // litters nothing.
    let conn = open_existing_rw(db_path)?;

    let changed = conn
        .execute(BUMP_ROW, params![at, app, title, stem])
        .map_err(|err| format!("update {}: {err}", db_path.display()))?;

    if changed == 0 {
        return Err(format!("{} 里已经没有 {stem} 这一行了", db_path.display()));
    }

    Ok(())
}

/// Leaves the tombstone for one clip: an empty `<stem>.del` beside it, in the folder
/// of the database that holds the row.
///
/// The file `hidden_path_for` names, and the failure handling that goes with
/// it: a marker that cannot be written is logged and the clip
/// stays visible, because a delete nobody can see the record of is worse than one
/// that did not happen.
fn write_marker(item: &ClipItem) -> bool {
    let path = item.hidden_path();
    if path.as_os_str().is_empty() {
        return false;
    }

    match fs::write(&path, []) {
        Ok(()) => true,
        Err(err) => {
            log::error(&format!("tombstone {}: {err}", path.display()));
            false
        }
    }
}

/// Deletes a batch of clips and returns the ones that really went: the rows of
/// every database involved in one transaction each, then the blob and the
/// tombstone beside each row that went.
///
/// A batch rather than one call per clip because retention empties in bursts — one
/// transaction per database instead of a commit per row, and one file open instead
/// of one per clip.
///
/// A row the database refuses to drop keeps its files and its index entry: row
/// and blob are pointer and bytes, and deleting the bytes under a living row is
/// the one broken shape — an entry that lists but cannot paste — that this
/// module's bytes-before-pointer rule exists to prevent. Callers forget only
/// what comes back here, so such a row stays visible and pasteable.
fn delete_clips(items: &[ClipItem]) -> Vec<ClipItem> {
    let mut stems_by_db: HashMap<&Path, Vec<&str>> = HashMap::new();

    for item in items {
        stems_by_db
            .entry(item.db_path.as_path())
            .or_default()
            .push(item.stem.as_str());
    }

    let mut failed: HashSet<String> = HashSet::new();
    for (db_path, stems) in &stems_by_db {
        failed.extend(delete_rows(db_path, stems));
    }

    let mut removed = Vec::new();
    for item in items {
        if failed.contains(&item.stem) {
            continue;
        }

        if item.has_blob && !item.blob_path.as_os_str().is_empty() {
            remove_file(&item.blob_path);
        }

        // A legacy pin marker beside a row being deleted goes with it: the
        // clip is being removed on purpose, and a marker left behind would
        // only wait forever for a row that is never coming back. (A pin that
        // was never migrated because its payload had not synced yet is the
        // one loss this accepts — migration runs on every rescan, so it had
        // its chances before a delete could be asked for.)
        remove_file(&legacy_pin_path(&item.db_path, &item.stem));
        // The tombstone has done its job the moment the row is gone, so it goes with
        // it — whether it was ours or another instance's request that this happen.
        remove_file(&item.hidden_path());
        removed.push(item.clone());
    }

    removed
}

/// Deletes rows from one database in a single transaction, returning the stems
/// that are still there. The transaction is all-or-nothing — the whole point is
/// one journal write and one fsync instead of one per row — so a failure marks
/// the whole batch.
fn delete_rows(db_path: &Path, stems: &[&str]) -> Vec<String> {
    let result = open_existing_rw(db_path).and_then(|mut conn| {
        let transaction = conn.transaction().map_err(|err| err.to_string())?;

        {
            let mut statement = transaction
                .prepare("DELETE FROM clips WHERE stem = ?1")
                .map_err(|err| err.to_string())?;

            for stem in stems {
                statement
                    .execute(params![stem])
                    .map_err(|err| err.to_string())?;
            }
        }

        transaction.commit().map_err(|err| err.to_string())
    });

    match result {
        Ok(()) => Vec::new(),
        Err(err) => {
            log::error(&format!(
                "delete {} clip(s) from {}: {err}",
                stems.len(),
                db_path.display()
            ));
            stems.iter().map(|stem| (*stem).to_string()).collect()
        }
    }
}

/// Whether a row is ours to delete: this machine's own, or one sitting in a month
/// that is over. Buckets are named `yyyy-MM`, so comparing two of them as strings is
/// comparing them as dates — and a month that has not started yet belongs to that
/// other machine just as much as the current one does.
///
/// A row whose database has no month folder to read is left alone rather than
/// guessed at; the layout does not produce one.
fn deletable(item: &ClipItem, local_machine: &str, current_month: &str) -> bool {
    if item.machine == local_machine {
        return true;
    }

    month_of(&item.db_path).is_some_and(|month| month.as_str() < current_month)
}

fn month_of(db_path: &Path) -> Option<String> {
    db_path
        .parent()?
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string)
}

/// Writes a blob so a reader never sees it half-written.
///
/// `fs::write` truncates first and then fills the file, and a sync client can pick
/// it up in between: the far side then holds half a PNG while the row naming it is
/// already there. A temp file in the same folder and a rename afterwards is the
/// order `settings::save` already keeps — bytes first, then the name — and on NTFS
/// the replace is atomic. The sync is there because the rename only orders the
/// *name*: without it a power cut can leave the new name over bytes the disk never
/// got.
///
/// The temp name ends in `.tmp`, so the folder scan steps over a leftover from a
/// crash instead of taking it for a blob.
fn write_blob(path: &Path, body: &[u8]) -> Result<(), String> {
    let temp = path.with_extension("bin.tmp");

    let written = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&temp)?;
        std::io::Write::write_all(&mut file, body)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)
    })();

    if let Err(err) = written {
        let _ = fs::remove_file(&temp);
        return Err(format!("write {}: {err}", path.display()));
    }

    Ok(())
}

/// Opens a database for writing, creating it (and its month) when it is not there.
///
/// Only the insert path wants this. Everything that rewrites an existing row goes
/// through `open_existing_rw`.
fn open_rw(path: &Path) -> Result<Connection, String> {
    let conn = Connection::open(path).map_err(|err| format!("open {}: {err}", path.display()))?;
    let _ = conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS));
    Ok(conn)
}

/// Read-write without the create flag.
///
/// `Connection::open` would happily make a fresh empty database here, and that is
/// the one thing a synced folder cannot absorb: a zero-byte `clips.db` left behind
/// by a delete or an edit that arrived after the month was removed is unreadable
/// forever, and every later scan reports it as a broken month the user can see and
/// cannot heal.
fn open_existing_rw(path: &Path) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|err| format!("open {}: {err}", path.display()))?;
    let _ = conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS));
    Ok(conn)
}

/// `(len, mtime in ms)`. A sync client that rewrites a file without changing its
/// length still moves the mtime, so the pair is enough to skip an unchanged one.
fn stamp_of(path: &Path) -> Option<(u64, i64)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.len(), modified_ms(&meta).unwrap_or(0)))
}

/// A file's write time in epoch milliseconds, which is how every timestamp in the
/// app is held internally. `None` when the platform cannot say.
fn modified_ms(meta: &fs::Metadata) -> Option<i64> {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|since| since.as_millis() as i64)
}

/// The instance a path inside the history folder belongs to: the first folder
/// under the root. `None` for the root itself and for anything outside it.
fn machine_of(root: &Path, path: &Path) -> Option<String> {
    let rest = path.strip_prefix(root).ok()?;
    let first = rest.components().next()?;
    Some(first.as_os_str().to_string_lossy().into_owned())
}


/// Whether this payload would need a `.bin` sibling, which is the same question
/// as whether `WriteBlobs` off means dropping it. A path list never does.
pub fn needs_blob(payload: &ClipPayload, settings: &Settings) -> bool {
    match payload {
        ClipPayload::Text(text) => text.chars().count() > settings.inline_text_limit,
        ClipPayload::Image(_) => true,
        ClipPayload::Files(_) => false,
    }
}

/// Decides what stays inline and whether a `.bin` sibling is needed.
/// Inline text is what a search can see, so the split trades coverage against size.
fn plan_payload(
    payload: &ClipPayload,
    stem: &str,
    settings: &Settings,
) -> (Option<String>, Option<String>) {
    let blob_name = format!("{stem}{BIN_SUFFIX}");

    match payload {
        ClipPayload::Text(text) => {
            if needs_blob(payload, settings) {
                let retained: String = text.chars().take(RETAINED_CHARS).collect();
                (Some(retained), Some(blob_name))
            } else {
                (Some(text.clone()), None)
            }
        }

        // Images always go to a blob, so listing the history never has to touch
        // a multi-megabyte file.
        ClipPayload::Image(_) => (None, Some(blob_name)),

        // A path list is short by construction, so it always stays inline.
        ClipPayload::Files(paths) => (Some(paths.join("\n")), None),
    }
}

/// SHA-256 over a 4-byte kind prefix plus the payload.
///
/// The kind is mixed in so identical bytes stored as text and as an image are
/// different clips. Uppercase hex, and frozen: a hash already in a database has
/// to keep matching.
fn hash_of(kind: ClipKind, body: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update((kind as i32).to_le_bytes());
    hasher.update(body);
    let digest = hasher.finalize();

    let mut out = String::with_capacity(digest.len() * 2);
    for &byte in digest.as_slice() {
        let _ = write!(out, "{byte:02X}");
    }
    out
}

/// Where a legacy `.pin` marker for this row would sit: beside its database,
/// named by stem, the shape the removed pin feature wrote. Only the migration
/// and the delete path name this file, and both only ever delete it.
fn legacy_pin_path(db_path: &Path, stem: &str) -> PathBuf {
    let folder = db_path.parent().unwrap_or(Path::new(""));
    folder.join(format!("{stem}{LEGACY_PIN_SUFFIX}"))
}

fn stem_of(path: &Path, suffix: &str) -> String {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    match name.strip_suffix(suffix) {
        Some(stem) => stem.to_string(),
        None => String::new(),
    }
}

/// Whether a path sits directly in one machine's favorites folder (`<machine>/favorites/`).
fn in_favorites_folder(path: &Path) -> bool {
    path.parent()
        .and_then(|parent| parent.file_name())
        .and_then(|name| name.to_str())
        == Some(FAVORITES_DIR)
}

fn remove_file(path: &Path) {
    if path.as_os_str().is_empty() {
        return;
    }

    match fs::remove_file(path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => log::error(&format!("delete {}: {err}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("clipplus-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn record(stem: &str, text: Option<&str>, blob: Option<&str>) -> ClipRecord {
        ClipRecord {
            id: stem.to_string(),
            at: 1_769_000_000_000,
            machine: "3f9a2c81".to_string(),
            kind: if blob.is_some() { "image" } else { "text" }.to_string(),
            hash: "AB".repeat(32),
            text: text.map(str::to_string),
            length: 5,
            blob: blob.map(str::to_string),
            // Empty by default: the capture side is what fills these in, and a
            // clip from a window that could not be read is the common case.
            app: String::new(),
            title: String::new(),
        }
    }

    /// Turning `WriteBlobs` off drops exactly what this says needs a blob, so the
    /// boundary is worth pinning: text of exactly the limit still stays inline.
    #[test]
    fn needs_blob_follows_the_inline_split() {
        let settings = Settings {
            inline_text_limit: 4,
            ..Settings::default()
        };

        let text = |chars: usize| ClipPayload::Text("x".repeat(chars));
        assert!(!needs_blob(&text(4), &settings));
        assert!(needs_blob(&text(5), &settings));
        assert!(needs_blob(&ClipPayload::Image(vec![1]), &settings));
        assert!(!needs_blob(
            &ClipPayload::Files(vec!["a".to_string()]),
            &settings
        ));
    }

    /// A clip now lives only in the database, so the two things that would
    /// silently lose history get a test: the round trip, and the insert of a
    /// stem that is already there (a retried capture must not kill the writer
    /// thread), plus the delete retention leans on.
    #[test]
    fn rows_round_trip_and_delete() {
        let dir = scratch("db");
        let path = dir.join(DB_NAME);

        insert_row(&path, &record("stem-1", Some("hello"), None)).unwrap();
        insert_row(&path, &record("stem-2", None, Some("stem-2.bin"))).unwrap();
        insert_row(&path, &record("stem-1", Some("hello"), None)).unwrap();

        let rows = read_all(&path);
        assert_eq!(rows.len(), 2);

        let first = rows.iter().find(|row| row.stem == "stem-1").unwrap();
        assert_eq!(first.text.as_deref(), Some("hello"));
        assert_eq!(first.blob, None);
        assert_eq!(first.at, 1_769_000_000_000);
        assert_eq!(first.machine, "3f9a2c81");

        let second = rows.iter().find(|row| row.stem == "stem-2").unwrap();
        assert_eq!(second.text, None);
        assert_eq!(second.blob.as_deref(), Some("stem-2.bin"));

        assert!(delete_rows(&path, &["stem-1"]).is_empty());
        let left = read_all(&path);
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].stem, "stem-2");

        let _ = fs::remove_dir_all(&dir);
    }

    /// Deleting by hand is the second thing in the app that destroys history, and it
    /// has to respect the line retention already respects — with one exception
    /// retention does not have: another instance's *finished* months are dead files
    /// nobody writes, so those are ours to clean up.
    #[test]
    fn only_a_finished_month_from_another_instance_is_deletable() {
        let item = |machine: &str, path: &str| {
            let mut row = record("stem-1", Some("hello"), None);
            row.machine = machine.to_string();

            ClipItem::from_record(
                &row,
                PathBuf::from(path),
                "stem-1".to_string(),
                "local",
                crate::settings::current_year(),
            )
        };

        // Ours, whenever it is: we are the only writer of our own folders.
        let mine = item("local", "C:/sync/local/2026-02/clips.db");
        assert!(deletable(&mine, "local", "2026-02"));

        // Another instance's month is over: dead on every machine, fair game.
        let old = item("other", "C:/sync/other/2025-12/clips.db");
        assert!(deletable(&old, "local", "2026-02"));

        // Theirs is still open, and one that has not started yet is the same file a
        // moment from now.
        let open = item("other", "C:/sync/other/2026-02/clips.db");
        assert!(!deletable(&open, "local", "2026-02"));
        let next = item("other", "C:/sync/other/2026-03/clips.db");
        assert!(!deletable(&next, "local", "2026-02"));

        // No month folder to read: left alone rather than assumed deletable.
        let flat = item("other", DB_NAME);
        assert!(!deletable(&flat, "local", "2026-02"));
    }

    /// A delete that arrives after the row's month was removed has to fail, not
    /// leave an empty database behind: zero-byte `clips.db` is unreadable forever,
    /// so every later scan reports a broken month the user can see and cannot heal.
    #[test]
    fn deleting_from_a_missing_month_creates_no_database() {
        let dir = scratch("deletemissing");
        let path = dir.join("2026-02").join(DB_NAME);

        let failed = delete_rows(&path, &["gone"]);

        assert_eq!(failed, vec!["gone".to_string()]);
        assert!(!path.exists());
    }

    /// Quitting right after a copy must not drop it: once `shutdown` returns the
    /// writer is gone, and whatever it had not taken has been written.
    #[test]
    fn shutdown_writes_clips_that_were_still_queued() {
        let (store, dir) = cleanup_store("shutdown");

        store.enqueue(
            ClipPayload::Text("the last copy before quit".to_string()),
            ClipContext::default(),
        );
        store.shutdown();

        // Which month folder it lands in is `persist`'s business: find the one
        // database it wrote rather than recompute the bucket and race a midnight.
        let mut databases = Vec::new();
        let mut pending = vec![dir.join("sync")];
        while let Some(next) = pending.pop() {
            let Ok(entries) = fs::read_dir(&next) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    pending.push(path);
                } else if path.file_name().and_then(|name| name.to_str()) == Some(DB_NAME) {
                    databases.push(path);
                }
            }
        }

        assert_eq!(databases.len(), 1, "one database, in this machine's folder");
        let rows = read_all(&databases[0]);

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].text.as_deref(), Some("the last copy before quit"));
        assert_eq!(rows[0].machine, "mach1");
    }

    fn read_all(path: &Path) -> Vec<Row> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .unwrap();
        let mut statement = conn.prepare(SELECT_ROWS).unwrap();
        let rows = statement
            .query_map([], Row::read)
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        rows
    }

    /// The source window is two columns on the row itself, so the round trip is
    /// where a mix-up would show: written when it is known, empty when it is not.
    #[test]
    fn source_window_round_trips() {
        let dir = scratch("source");
        let path = dir.join(DB_NAME);

        let mut sourced = record("stem-1", Some("hello"), None);
        sourced.app = "chrome.exe".to_string();
        sourced.title = "GitHub".to_string();

        insert_row(&path, &sourced).unwrap();
        insert_row(&path, &record("stem-2", Some("plain"), None)).unwrap();

        let rows = read_all(&path);
        let sourced = rows.iter().find(|row| row.stem == "stem-1").unwrap();
        assert_eq!(sourced.app.as_deref(), Some("chrome.exe"));
        assert_eq!(sourced.title.as_deref(), Some("GitHub"));

        // A clip out of a window that could not be read stores empty strings,
        // which is what the meta line treats as "no source".
        let plain = rows.iter().find(|row| row.stem == "stem-2").unwrap();
        assert_eq!(plain.app.as_deref(), Some(""));
        assert_eq!(plain.title.as_deref(), Some(""));

        assert!(delete_rows(&path, &["stem-1"]).is_empty());
        assert_eq!(read_all(&path).len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    /// Retention is the only thing in the app that destroys data, and it is
    /// off by default, so its two halves get a test: the row goes, and what it
    /// left beside the database goes with it — blob, tombstone, and a legacy
    /// `.pin` marker an older build may have left there.
    #[test]
    fn retention_deletes_the_row_not_the_database() {
        let dir = scratch("retention");
        let path = dir.join(DB_NAME);

        insert_row(&path, &record("stem-1", None, Some("stem-1.bin"))).unwrap();
        insert_row(&path, &record("stem-2", Some("bye"), None)).unwrap();
        fs::write(dir.join("stem-1.bin"), b"blob").unwrap();
        fs::write(dir.join("stem-1.pin"), []).unwrap();
        fs::write(dir.join("stem-1.del"), []).unwrap();

        let row = record("stem-1", None, Some("stem-1.bin"));
        let item = ClipItem::from_record(
            &row,
            path.clone(),
            "stem-1".to_string(),
            "3f9a2c81",
            crate::settings::current_year(),
        );
        let removed = delete_clips(&[item]);
        assert_eq!(removed.len(), 1);

        assert!(path.exists(), "the database must outlive its own row");
        assert_eq!(read_all(&path).len(), 1);
        assert!(!dir.join("stem-1.bin").exists());
        assert!(!dir.join("stem-1.pin").exists());
        assert!(!dir.join("stem-1.del").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    /// A row the database refuses to drop keeps its files: deleting the bytes
    /// under a living row would leave an entry that lists but cannot paste,
    /// the one broken shape the bytes-before-pointer rule exists to prevent.
    /// The failure is provoked by putting a directory where the database
    /// should be — the open fails at once, no three-second busy wait.
    #[test]
    fn a_failed_row_delete_leaves_its_files_alone() {
        let dir = scratch("delete-failure");
        let db = dir.join(DB_NAME);
        fs::create_dir(&db).unwrap();

        let row = record("stem-1", Some("hello"), Some("stem-1.bin"));
        let item = ClipItem::from_record(
            &row,
            db.clone(),
            "stem-1".to_string(),
            "mach1",
            crate::settings::current_year(),
        );
        fs::write(dir.join("stem-1.bin"), b"blob").unwrap();

        let removed = delete_clips(&[item]);
        assert!(removed.is_empty(), "the row did not go, so nothing did");
        assert!(dir.join("stem-1.bin").exists(), "the blob must survive");

        let _ = fs::remove_dir_all(&dir);
    }

    /// A database that left the folder without the watcher noticing must not
    /// keep haunting the list: the rescan's walk answers what exists, and the
    /// rest of the index goes. An unreadable root is the boundary — that must
    /// read as "cannot see", not "nothing there".
    #[test]
    fn rescan_drops_databases_that_left_the_folder() {
        let (store, dir) = cleanup_store("rescan-prune");
        plant(
            &dir,
            "mach1",
            &clip_row("s1", settings::now_ms() - DAY, "mach1", "text", "h1", None),
        );
        store.rescan();
        assert_eq!(store.query(None, "", &ChipFilter::default(), 10).len(), 1);

        // The root itself gone — sync client signed out, drive asleep: the
        // walk saw nothing, and wiping the index then would read "cannot
        // see" as "history deleted". The previous snapshot stays.
        let _ = fs::remove_dir_all(dir.join("sync"));
        store.rescan();
        assert_eq!(store.query(None, "", &ChipFilter::default(), 10).len(), 1);

        // The root is back but the month folder is not: the walk's answer is
        // authoritative, and the row its database held goes.
        fs::create_dir_all(dir.join("sync").join("mach1")).unwrap();
        store.rescan();
        assert!(store.query(None, "", &ChipFilter::default(), 10).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    /// A row built to order: the tests below need control over the timestamp,
    /// the machine, the kind and the hash, which the `record` helper above
    /// fixes to fixed values.
    fn clip_row(
        stem: &str,
        at: i64,
        machine: &str,
        kind: &str,
        hash: &str,
        blob: Option<&str>,
    ) -> ClipRecord {
        ClipRecord {
            id: stem.to_string(),
            at,
            machine: machine.to_string(),
            kind: kind.to_string(),
            hash: hash.to_string(),
            text: if kind == "image" {
                None
            } else {
                Some(format!("clip {stem}"))
            },
            length: 5,
            blob: blob.map(str::to_string),
            app: String::new(),
            title: String::new(),
        }
    }

    /// A store over an empty sync root; rows are written into it afterwards the
    /// way a real month folder looks, and a rescan brings them in.
    fn cleanup_store(name: &str) -> (Store, PathBuf) {
        let dir = scratch(name);
        let mut settings = Settings::default();
        settings.sync_root = dir.join("sync");
        settings.machine_id = "mach1".to_string();

        let store = Store::new(settings);
        (store, dir)
    }

    /// Writes a row (and its `.bin`, if any) where the layout would put it:
    /// `<root>/<machine>/<month>/clips.db`.
    fn plant(store_dir: &Path, machine: &str, row: &ClipRecord) -> PathBuf {
        let folder = store_dir
            .join("sync")
            .join(machine)
            .join(settings::month_bucket(row.at));
        fs::create_dir_all(&folder).unwrap();

        if let Some(name) = &row.blob {
            fs::write(folder.join(name), b"blob-bytes").unwrap();
        }

        let path = folder.join(DB_NAME);
        insert_row(&path, row).unwrap();
        path
    }

    const DAY: i64 = 24 * 60 * 60 * 1000;

    /// The `.bin` scan has to find exactly the heavy clips in range, leave
    /// short text alone, size up what deleting would free, and
    /// skip another instance's live month; the run then has to take the row
    /// and the file both. The two scopes get one check each.
    #[test]
    fn bin_cleanup_scans_and_deletes_whole_heavy_clips() {
        let now = settings::now_ms();
        let (store, dir) = cleanup_store("binscan");

        // Inline text: no blob, so no scope ever reaches it.
        plant(
            &dir,
            "mach1",
            &clip_row("s1", now - 2 * DAY, "mach1", "text", "h1", None),
        );
        // The oldest heavy clip of the three in range.
        plant(
            &dir,
            "mach1",
            &clip_row(
                "s3",
                now - 40 * DAY - 3_600_000,
                "mach1",
                "image",
                "h3",
                Some("s3.bin"),
            ),
        );
        let old_text = plant(
            &dir,
            "mach1",
            &clip_row("s2", now - 40 * DAY, "mach1", "text", "h2", Some("s2.bin")),
        );
        let old_image = plant(
            &dir,
            "mach1",
            &clip_row(
                "s5",
                now - 40 * DAY - 2 * 3_600_000,
                "mach1",
                "image",
                "h5",
                Some("s5.bin"),
            ),
        );
        // A fresh heavy clip: too young for the time scope, in the kept half of the count one.
        plant(
            &dir,
            "mach1",
            &clip_row("s4", now - DAY, "mach1", "image", "h4", Some("s4.bin")),
        );
        // Another instance's live month: in range for "everything", but not ours
        // to write. The folder is named by hand so the test cannot flip over at
        // a month boundary the way an at-derived one would in the month's first
        // hours.
        let other_live = dir
            .join("sync")
            .join("other")
            .join(settings::month_bucket(now));
        fs::create_dir_all(&other_live).unwrap();
        insert_row(
            &other_live.join(DB_NAME),
            &clip_row(
                "o1",
                now - 2 * 3_600_000,
                "other",
                "image",
                "h6",
                Some("o1.bin"),
            ),
        )
        .unwrap();
        fs::write(other_live.join("o1.bin"), b"blob-bytes").unwrap();

        store.rescan();

        let by_time = store.scan_bin_cleanup(BinScope::OlderThanDays(30));
        assert_eq!(
            by_time
                .doomed
                .iter()
                .map(|item| item.stem.as_str())
                .collect::<Vec<_>>(),
            vec!["s2", "s3", "s5"]
        );
        assert_eq!((by_time.images, by_time.overlong_texts), (2, 1));
        assert_eq!(by_time.blob_bytes, 30); // three planted .bin files, 10 bytes each
        assert_eq!(by_time.skipped_live_month, 0);

        let by_count = store.scan_bin_cleanup(BinScope::KeepNewest(0));
        // Everything, so the other instance's live month shows up as a skip.
        assert_eq!(by_count.skipped_live_month, 1);
        assert_eq!(by_count.doomed.len(), 4);

        let keep_two = store.scan_bin_cleanup(BinScope::KeepNewest(2));
        // Newest first across machines: o1 and s4 fill the two kept slots, so
        // the older three go — even though o1 itself cannot be deleted from here.
        assert_eq!(
            keep_two
                .doomed
                .iter()
                .map(|item| item.stem.as_str())
                .collect::<Vec<_>>(),
            vec!["s2", "s3", "s5"]
        );

        let removed = store.run_bin_cleanup(by_time.doomed);
        assert_eq!(removed, 3);

        // The doomed rows are physically gone from their month databases —
        // three 40-day-old clips can land in one month or straddle two, so
        // the row count is whatever it is; what must hold is that the doomed
        // stems are out.
        let left_of_text: Vec<String> = read_all(&old_text)
            .into_iter()
            .map(|row| row.stem)
            .collect();
        assert!(!left_of_text.contains(&"s2".to_string()));
        let left_of_image: Vec<String> = read_all(&old_image)
            .into_iter()
            .map(|row| row.stem)
            .collect();
        assert!(!left_of_image.contains(&"s5".to_string()));
        assert!(!old_text.with_file_name("s2.bin").exists());
        assert!(!old_image.with_file_name("s5.bin").exists());
        // Everything out of scope is still listed, newest first — the list
        // has no other order than time.
        let listed: Vec<String> = store
            .query(None, "", &ChipFilter::default(), 100)
            .into_iter()
            .map(|row| row.stem)
            .collect();
        assert_eq!(listed, vec!["o1", "s4", "s1"]);

        let _ = fs::remove_dir_all(&dir);
    }

    /// Duplicates keep only the newest copy of each text, and a copy in
    /// another instance's live month goes out as a tombstone rather than a
    /// deletion.
    #[test]
    fn duplicate_cleanup_keeps_only_the_newest() {
        let now = settings::now_ms();
        let (store, dir) = cleanup_store("dupscan");

        // Folders are named by hand rather than derived from the timestamps, so
        // the test does not flip over at a month boundary: every row sits in
        // its machine's current month, and the timestamps only decide the order.
        let this_month = settings::month_bucket(now);
        let plant_text = |machine: &str, stem: &str, at: i64| {
            let row = clip_row(stem, at, machine, "text", "DUP", None);
            let folder = dir.join("sync").join(machine).join(&this_month);
            fs::create_dir_all(&folder).unwrap();
            let path = folder.join(DB_NAME);
            insert_row(&path, &row).unwrap();
            path
        };

        // Five copies of one text. Index order (newest first) decides the kept
        // one: t4. The rest go — t0 and t2 live in another instance's current
        // month, so only a tombstone may name them; t3 and t1 are ours.
        let own_db = plant_text("mach1", "t1", now - 3 * DAY);
        plant_text("other", "t2", now - 2 * DAY);
        plant_text("mach1", "t3", now - DAY);
        let live_other = plant_text("other", "t0", now - 2 * 3_600_000);
        plant_text("other", "t4", now - 3_600_000);

        store.rescan();

        let scan = store.scan_duplicates();
        assert_eq!(scan.groups, 1);
        assert_eq!(
            scan.doomed
                .iter()
                .map(|item| item.stem.as_str())
                .collect::<Vec<_>>(),
            vec!["t0", "t3", "t2", "t1"]
        );

        let (deleted, tombstoned) = store.run_duplicate_cleanup(scan.doomed);
        assert_eq!((deleted, tombstoned), (2, 2));

        // The own rows are gone for real, the live-month rows are marked only.
        assert_eq!(read_all(&own_db).len(), 0);
        assert_eq!(read_all(&live_other).len(), 3);
        assert!(live_other.with_file_name("t0.del").exists());
        assert!(live_other.with_file_name("t2.del").exists());

        // The list shows the one kept copy; the tombstoned ones are hidden.
        let listed: Vec<String> = store
            .query(None, "", &ChipFilter::default(), 100)
            .into_iter()
            .map(|row| row.stem)
            .collect();
        assert_eq!(listed, vec!["t4"]);

        let _ = fs::remove_dir_all(&dir);
    }

    /// The usage panel answers with two things that have to line up: the files on
    /// disk and the rows in the index. What it must not get wrong is a blob with a
    /// row (accounted for, by kind), a blob without one (waste), a row without its
    /// blob (a broken entry), and a tombstoned row (neither: its bytes are on their
    /// way out, and it is off every count).
    #[test]
    fn the_usage_scan_joins_the_folder_with_the_index() {
        let now = settings::now_ms();
        let (store, dir) = cleanup_store("usage");

        // Ours: an image and an over-long text, each with its blob.
        let mine = plant(
            &dir,
            "mach1",
            &clip_row("t1", now - DAY, "mach1", "image", "h1", Some("t1.bin")),
        );
        let folder = mine.parent().unwrap().to_path_buf();
        plant(
            &dir,
            "mach1",
            &clip_row("t2", now - 2 * DAY, "mach1", "text", "h2", Some("t2.bin")),
        );
        // A blob nothing points at any more.
        fs::write(folder.join("orphan.bin"), b"orphan-bytes").unwrap();

        // Another instance, three different months: one row in good shape, one whose
        // blob never arrived, one tombstoned by us and waiting for its owner.
        plant(
            &dir,
            "mach2",
            &clip_row("u1", now - 40 * DAY, "mach2", "image", "h3", Some("u1.bin")),
        );
        let missing = plant(
            &dir,
            "mach2",
            &clip_row("u2", now - 70 * DAY, "mach2", "image", "h4", Some("u2.bin")),
        );
        let doomed = plant(
            &dir,
            "mach2",
            &clip_row("u3", now - 100 * DAY, "mach2", "image", "h5", Some("u3.bin")),
        );
        fs::remove_file(missing.with_file_name("u2.bin")).unwrap();
        fs::write(doomed.with_file_name("u3.del"), []).unwrap();

        store.rescan();
        let scan = store.scan_usage();

        assert!(scan.root_exists);
        assert!(!scan.local_only);
        assert_eq!(scan.machines.len(), 2);
        // Ours first: the numbers that can be acted on are the ones that come first.
        assert!(scan.machines[0].local);
        assert!(scan.db_bytes > 0);

        let mine = &scan.machines[0];
        assert_eq!(mine.machine, "mach1");
        assert_eq!(mine.rows, 2);
        assert_eq!(mine.newest_clip_ms, Some(now - DAY));
        // Every `.bin` on disk counts towards the folder, the orphan included; only
        // the two the index has rows for are split by kind.
        assert_eq!(mine.blob_bytes, 10 + 10 + 12);
        assert_eq!((mine.image_bytes, mine.text_bytes), (10, 10));
        assert_eq!((mine.orphan_blobs, mine.orphan_bytes), (1, 12));
        assert_eq!(mine.missing_blobs, 0);

        let theirs = &scan.machines[1];
        assert_eq!(theirs.machine, "mach2");
        // The tombstoned row is off the list and out of the counts, and its blob is
        // not waste: a row points at it, so the reaper will take it. The row whose
        // blob never arrived is still a row — it is the file that is missing.
        assert_eq!(theirs.rows, 2);
        assert_eq!(theirs.blob_bytes, 10 + 10);
        assert_eq!(theirs.image_bytes, 10);
        assert_eq!(theirs.missing_blobs, 1);
        assert_eq!(theirs.orphan_blobs, 0);
        assert_eq!(theirs.tombstones, 1);

        assert_eq!(scan.blob_bytes, 10 + 10 + 12 + 10 + 10);

        // Unreadable is the state a sync client leaves a database in mid-upload, and
        // it has to survive the round trip into the panel: the row is on disk and
        // says nothing.
        fs::write(folder.join(DB_NAME), b"not a database").unwrap();
        store.rescan();
        let scan = store.scan_usage();
        let mine = &scan.machines[0];
        assert_eq!(mine.unreadable.len(), 1);
        // The previous snapshot stays, so the numbers do not collapse.
        assert_eq!(mine.rows, 2);

        let _ = fs::remove_dir_all(&dir);
    }

    /// Re-copying what is already stored must not be a silent no-op: the list
    /// has to show it at the newest place. It still shows up as one row — the
    /// stored one, re-dated to this capture, with the source window following —
    /// which is the dedupe promise kept and the visibility fixed in one move.
    #[test]
    fn recopying_our_own_row_resurfaces_it() {
        let now = settings::now_ms();
        let (store, dir) = cleanup_store("resurface");

        let text = "surface me";
        let payload = ClipPayload::Text(text.to_string());
        let hash = hash_of(ClipKind::Text, &payload.body());
        plant(
            &dir,
            "mach1",
            &ClipRecord {
                id: "old".to_string(),
                at: now - DAY,
                machine: "mach1".to_string(),
                kind: "text".to_string(),
                hash,
                text: Some(text.to_string()),
                length: text.len() as i64,
                blob: None,
                app: "old.exe".to_string(),
                title: "Old".to_string(),
            },
        );
        store.rescan();

        store.persist(
            payload,
            &ClipContext {
                app: "new.exe".to_string(),
                title: "New".to_string(),
            },
        )
        .unwrap();

        // Still one row, still the stored one: no second copy was written.
        let db = dir
            .join("sync")
            .join("mach1")
            .join(settings::month_bucket(now - DAY))
            .join(DB_NAME);
        let rows = read_all(&db);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].stem, "old");

        // Re-dated to this capture (the planted row said exactly now - DAY),
        // and the source window is the one the re-copy came through.
        assert!(rows[0].at > now - DAY);
        assert_eq!(rows[0].app.as_deref(), Some("new.exe"));
        assert_eq!(rows[0].title.as_deref(), Some("New"));

        // And the list answers with it at the newest place.
        let list = store.query(None, "", &ChipFilter::default(), 10);
        assert_eq!(list[0].stem, "old");

        let _ = fs::remove_dir_all(&dir);
    }

    /// Another instance's live month is the one thing a re-copy cannot re-date:
    /// that database has a writer, and it is not us. The capture then falls
    /// back to a row of this machine's own — the only way the content reaches
    /// the top of the list — while the foreign row keeps every byte it had.
    #[test]
    fn recopying_another_machines_live_month_stores_our_own() {
        let now = settings::now_ms();
        let (store, dir) = cleanup_store("resurface-live");

        let text = "theirs";
        let payload = ClipPayload::Text(text.to_string());
        let hash = hash_of(ClipKind::Text, &payload.body());

        // Planted in this month's folder by hand rather than derived from the
        // timestamp: what makes the row untouchable is the *folder* it sits in,
        // and a test running in the first second of a month would otherwise
        // plant it in a finished one. The timestamp only dates the row.
        let folder = dir
            .join("sync")
            .join("mach2")
            .join(settings::month_bucket(now));
        fs::create_dir_all(&folder).unwrap();
        let theirs_db = folder.join(DB_NAME);
        insert_row(
            &theirs_db,
            &ClipRecord {
                id: "theirs".to_string(),
                at: now - 1_000,
                machine: "mach2".to_string(),
                kind: "text".to_string(),
                hash,
                text: Some(text.to_string()),
                length: text.len() as i64,
                blob: None,
                app: "a.exe".to_string(),
                title: "A".to_string(),
            },
        )
        .unwrap();
        store.rescan();

        store.persist(
            payload,
            &ClipContext {
                app: "b.exe".to_string(),
                title: "B".to_string(),
            },
        )
        .unwrap();

        // Their row is untouched: same time, same source, nothing rewritten.
        let rows = read_all(&theirs_db);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].at, now - 1_000);
        assert_eq!(rows[0].app.as_deref(), Some("a.exe"));
        assert_eq!(rows[0].title.as_deref(), Some("A"));

        // Our own copy is a fresh row of this machine's, at the top of the list.
        let mine_db = dir
            .join("sync")
            .join("mach1")
            .join(settings::month_bucket(now))
            .join(DB_NAME);
        let mine = read_all(&mine_db);
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].machine, "mach1");
        assert_eq!(mine[0].text.as_deref(), Some(text));
        assert!(mine[0].at >= now);

        let list = store.query(None, "", &ChipFilter::default(), 10);
        assert_eq!(list[0].stem, mine[0].stem);

        let _ = fs::remove_dir_all(&dir);
    }

    /// An edit keeps the clip's identity — stem, timestamp, machine — and
    /// rewrites everything the content decides: hash, inline text, length,
    /// blob. The blob split follows the same limit a capture does, so an edit
    /// across it takes the `.bin` with it in both directions.
    #[test]
    fn edit_rewrites_content_and_follows_the_blob_split() {
        let now = settings::now_ms();
        let (store, dir) = cleanup_store("edit-split");
        let db = plant(
            &dir,
            "mach1",
            &clip_row("e1", now - DAY, "mach1", "text", "OLD", None),
        );
        store.rescan();

        assert!(store.can_edit("e1"));

        // A short edit stays fully inline, exactly like a short capture.
        store.edit_text("e1", "改过的短文本").unwrap();
        let row = &read_all(&db)[0];
        assert_eq!(row.text.as_deref(), Some("改过的短文本"));
        assert_eq!(row.blob, None);
        assert_eq!(row.length, "改过的短文本".len() as i64);
        let short_hash = row.hash.clone();
        assert_eq!(short_hash, hash_of(ClipKind::Text, "改过的短文本".as_bytes()));
        assert_ne!(short_hash, "OLD");

        // The capture path must now treat the edited text as stored: the hash
        // set is what a re-copy consults before writing anything.
        assert!(store
            .index
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .has_hash(&short_hash));

        // An edit past the inline limit grows a `.bin` and keeps a 512-char
        // prefix searchable inline, with the length of the whole body.
        let long = "长".repeat(9000);
        store.edit_text("e1", &long).unwrap();
        let row = &read_all(&db)[0];
        let body = long.as_bytes();
        assert_eq!(row.hash, hash_of(ClipKind::Text, body));
        assert_eq!(row.blob.as_deref(), Some("e1.bin"));
        assert_eq!(row.length, body.len() as i64);
        let retained: String = long.chars().take(RETAINED_CHARS).collect();
        assert_eq!(row.text.as_deref(), Some(retained.as_str()));
        let blob = db.with_file_name("e1.bin");
        assert!(blob.exists());
        assert_eq!(fs::read(&blob).unwrap(), body);

        // And back: the short edit takes the `.bin` away again.
        store.edit_text("e1", "又短了").unwrap();
        let row = &read_all(&db)[0];
        assert_eq!(row.blob, None);
        assert!(!blob.exists());

        // The row never moved: same stem, same timestamp, same machine.
        assert_eq!(row.stem, "e1");
        assert_eq!(row.at, now - DAY);
        assert_eq!(row.machine, "mach1");

        let _ = fs::remove_dir_all(&dir);
    }

    /// The refusals: another instance's live month stays theirs, a clip that
    /// is not text has nothing to type into, and an empty edit is a delete's
    /// job. `can_edit` is the menu's quick answer and has to agree with what
    /// `edit_text` would do.
    #[test]
    fn edit_refuses_what_it_may_not_touch() {
        let now = settings::now_ms();
        let (store, dir) = cleanup_store("edit-refuse");

        // Another instance's live month: not ours to write.
        let this_month = settings::month_bucket(now);
        let live = dir.join("sync").join("other").join(&this_month);
        fs::create_dir_all(&live).unwrap();
        insert_row(
            &live.join(DB_NAME),
            &clip_row("o1", now - 3_600_000, "other", "text", "h1", None),
        )
        .unwrap();
        // A files row of our own: text-only is the whole idea of the feature.
        plant(
            &dir,
            "mach1",
            &clip_row("f1", now - DAY, "mach1", "files", "h2", None),
        );

        store.rescan();

        assert!(!store.can_edit("o1"));
        assert!(store.edit_text("o1", "x").is_err());

        assert!(!store.can_edit("f1"));
        assert!(store.edit_text("f1", "x").is_err());

        // A text row of our own passes both checks; the empty-content refusal
        // is edit_text's own, one layer below. f1 and t1 share the month
        // database — same timestamp bucket — so the check names the row rather
        // than counting them.
        let ours = plant(
            &dir,
            "mach1",
            &clip_row("t1", now - DAY, "mach1", "text", "h3", None),
        );
        store.rescan();
        assert!(store.can_edit("t1"));
        assert!(store.edit_text("t1", "").is_err());
        let untouched = read_all(&ours).into_iter().find(|row| row.stem == "t1");
        assert_eq!(untouched.map(|row| row.text), Some(Some("clip t1".to_string())));

        let _ = fs::remove_dir_all(&dir);
    }

    /// Saving without changing anything must not touch the row: the hash is
    /// the cheap "is this the same bytes" answer, and a no-op save that
    /// rewrote the database anyway would churn every sync client for nothing.
    #[test]
    fn an_unchanged_edit_writes_nothing() {
        let now = settings::now_ms();
        let (store, dir) = cleanup_store("edit-noop");
        let db = plant(
            &dir,
            "mach1",
            &clip_row("e1", now - DAY, "mach1", "text", "h1", None),
        );
        store.rescan();

        // First save lands for real — the planted hash is a fake, so the
        // first edit of the fixture always writes. It leaves the row holding
        // the real hash of its text, which is what the second save compares
        // against.
        store.edit_text("e1", "clip e1").unwrap();
        assert_eq!(read_all(&db)[0].hash, hash_of(ClipKind::Text, b"clip e1"));

        let before = stamp_of(&db);
        store.edit_text("e1", "clip e1").unwrap();
        assert_eq!(stamp_of(&db), before, "the database file must be untouched");
        assert_eq!(read_all(&db)[0].hash, hash_of(ClipKind::Text, b"clip e1"));

        let _ = fs::remove_dir_all(&dir);
    }

    /// The tab strip only moves when the index does: it sits on the boot
    /// path, which is what the popup asks after a rescan.
    #[test]
    fn the_strip_only_moves_with_the_index() {
        let now = settings::now_ms();
        let (store, dir) = cleanup_store("strip-generation");

        plant(
            &dir,
            "mach1",
            &clip_row("p1", now - DAY, "mach1", "text", "h1", None),
        );
        plant(
            &dir,
            "mach1",
            &clip_row("p2", now - 2 * DAY, "mach1", "text", "h2", None),
        );

        store.rescan();

        // The strip is rebuilt once, then left alone while nothing changes.
        let (generation, tabs) = store.machines_since(None).expect("a first answer");
        assert_eq!(tabs.len(), 3, "全部 + 收藏 + 本机");
        assert!(store.machines_since(Some(generation)).is_none());

        // Another instance's history moves it again.
        plant(
            &dir,
            "mach2",
            &clip_row("p3", now - 3 * DAY, "mach2", "text", "h3", None),
        );
        store.rescan();
        let (next, tabs) = store.machines_since(Some(generation)).expect("a new answer");
        assert_ne!(next, generation);
        assert_eq!(tabs.len(), 4);

        let _ = fs::remove_dir_all(&dir);
    }

    /// A `.pin` an older build left behind becomes a favorite on the rescan
    /// that finds it, and the marker goes. Three shapes have to hold: a plain
    /// pinned clip is snapshotted, one already in favorites is not duplicated,
    /// and one whose `.bin` has not synced down yet keeps its marker until a
    /// later rescan can read the payload — deleting the marker early would
    /// lose exactly what pinning promised to keep.
    #[test]
    fn legacy_pins_migrate_to_favorites_on_rescan() {
        let now = settings::now_ms();
        let (store, dir) = cleanup_store("pin-migration");

        let first = plant(
            &dir,
            "mach1",
            &clip_row("s1", now - DAY, "mach1", "text", "h1", None),
        );
        let second = plant(
            &dir,
            "mach1",
            &clip_row("s2", now - 2 * DAY, "mach1", "text", "h2", None),
        );
        // An image whose blob never arrived: the row is here, the bytes are
        // not, so its payload cannot be read yet.
        let image = plant(
            &dir,
            "mach1",
            &clip_row("img1", now - 3 * DAY, "mach1", "image", "h3", Some("img1.bin")),
        );
        fs::remove_file(image.with_file_name("img1.bin")).unwrap();

        store.rescan();

        // s2 is favorited by hand first, so its pin has nothing to add.
        let payload = store.read_payload("s2").expect("history payload");
        store.add_favorite("s2", &payload).unwrap();
        assert_eq!(store.query_favorites("", &ChipFilter::default(), 10).len(), 1);

        // The markers an older build would have left beside all three.
        fs::write(first.with_file_name("s1.pin"), []).unwrap();
        fs::write(second.with_file_name("s2.pin"), []).unwrap();
        fs::write(image.with_file_name("img1.pin"), []).unwrap();

        store.rescan();

        // s1 joined s2 in favorites — one snapshot each, no duplicate of s2 —
        // and both markers are gone. The image keeps its marker: no payload,
        // no migration, no deletion.
        let favorites = store.query_favorites("", &ChipFilter::default(), 10);
        assert_eq!(favorites.len(), 2);
        assert!(!first.with_file_name("s1.pin").exists());
        assert!(!second.with_file_name("s2.pin").exists());
        assert!(image.with_file_name("img1.pin").exists());
        // The migrated row's star is lit in history, like any favorite.
        let history = store.query(None, "", &ChipFilter::default(), 10);
        assert!(
            history
                .iter()
                .find(|row| row.stem == "s1")
                .expect("the migrated row")
                .favorited
        );

        // A second rescan with nothing new to migrate changes nothing.
        store.rescan();
        assert_eq!(store.query_favorites("", &ChipFilter::default(), 10).len(), 2);
        assert!(image.with_file_name("img1.pin").exists());

        // Once the blob syncs down, the next rescan finishes the job.
        fs::write(image.with_file_name("img1.bin"), b"blob-bytes").unwrap();
        store.rescan();
        assert_eq!(store.query_favorites("", &ChipFilter::default(), 10).len(), 3);
        assert!(!image.with_file_name("img1.pin").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    /// The app builds its index on a worker so the tray does not wait for it. What
    /// that has to keep: the constructor reads nothing, and the rows land once the
    /// walk has run.
    #[test]
    fn a_pending_store_reads_nothing_until_the_worker_walks() {
        let dir = scratch("pending-index");
        let mut config = Settings::default();
        config.sync_root = dir.join("sync");
        config.machine_id = "mach1".to_string();

        plant(
            &dir,
            "mach1",
            &clip_row("s1", settings::now_ms() - DAY, "mach1", "text", "h1", None),
        );

        let store = Store::new_pending(config);
        assert!(
            store.query(None, "", &ChipFilter::default(), 10).is_empty(),
            "the constructor must not read the history"
        );

        store.rescan();
        store.mark_ready();
        assert_eq!(store.query(None, "", &ChipFilter::default(), 10).len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    /// A favorite is an independent snapshot: keeping it marks the history row's
    /// star by content hash, unstarring from history removes it, and deleting the
    /// history row afterwards leaves the favorite and its payload alone.
    #[test]
    fn favorites_are_independent_snapshots_and_mark_history_rows() {
        let now = settings::now_ms();
        let (store, dir) = cleanup_store("favorite-snapshot");
        plant(
            &dir,
            "mach1",
            &clip_row("s1", now - DAY, "mach1", "text", "h11", None),
        );
        store.rescan();

        let history = store.query(None, "", &ChipFilter::default(), 10);
        assert_eq!(history.len(), 1);
        assert!(!history[0].favorited);

        let payload = store.read_payload("s1").expect("history payload");
        store.add_favorite("s1", &payload).unwrap();
        // A second add of the same content is a no-op, not a duplicate row.
        store.add_favorite("s1", &payload).unwrap();

        let history = store.query(None, "", &ChipFilter::default(), 10);
        assert!(history[0].favorited);
        let favorites = store.query_favorites("", &ChipFilter::default(), 10);
        assert_eq!(favorites.len(), 1);
        assert!(favorites[0].favorited);

        // Unstarring from the history row works by content hash across stems.
        assert_eq!(store.unfavorite_history("s1"), 1);
        assert!(store.query_favorites("", &ChipFilter::default(), 10).is_empty());
        assert!(!store.query(None, "", &ChipFilter::default(), 10)[0].favorited);

        store.add_favorite("s1", &payload).unwrap();
        let favorites = store.query_favorites("", &ChipFilter::default(), 10);
        let favorite_stem = favorites[0].stem.clone();

        // Deleting the history row leaves the snapshot and its payload intact.
        assert_eq!(store.delete_selected(&["s1".to_string()]), (1, 0));
        assert!(store.query(None, "", &ChipFilter::default(), 10).is_empty());
        assert_eq!(store.query_favorites("", &ChipFilter::default(), 10).len(), 1);
        match store.read_payload(&favorite_stem) {
            Some(ClipPayload::Text(text)) => assert_eq!(text, "clip s1"),
            other => panic!("expected the favorite text, got {other:?}"),
        }

        let _ = fs::remove_dir_all(&dir);
    }

    /// Images keep their bytes in the favorite's own `.bin`; removing the
    /// favorite takes its copy with it and leaves history alone. The usage scan
    /// must not report that favorite blob as an orphan.
    #[test]
    fn favorites_copy_blobs_and_remove_them() {
        let now = settings::now_ms();
        let (store, dir) = cleanup_store("favorite-blob");
        plant(
            &dir,
            "mach1",
            &clip_row("img1", now - DAY, "mach1", "image", "h22", Some("img1.bin")),
        );
        store.rescan();

        let payload = store.read_payload("img1").expect("image payload");
        assert!(matches!(payload, ClipPayload::Image(_)));
        store.add_favorite("img1", &payload).unwrap();

        let favorites = store.query_favorites("", &ChipFilter::default(), 10);
        assert_eq!(favorites.len(), 1);
        let favorite_stem = favorites[0].stem.clone();
        let favorite_blob = dir
            .join("sync")
            .join("mach1")
            .join(FAVORITES_DIR)
            .join(format!("{favorite_stem}.bin"));
        assert!(favorite_blob.is_file());
        assert!(matches!(
            store.read_payload(&favorite_stem),
            Some(ClipPayload::Image(_))
        ));

        let scan = store.scan_usage();
        let mine = scan
            .machines
            .iter()
            .find(|machine| machine.machine == "mach1")
            .expect("our machine");
        assert_eq!(mine.orphan_blobs, 0, "favorite blobs are not orphans");

        assert_eq!(store.remove_favorites(std::slice::from_ref(&favorite_stem)), 1);
        assert!(store
            .query_favorites("", &ChipFilter::default(), 10)
            .is_empty());
        assert!(!favorite_blob.exists());
        assert!(!store
            .query(None, "", &ChipFilter::default(), 10)
            .is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    /// Another machine's favorite is read from its own folder for the merged
    /// list; removing it here leaves a tombstone beside its row instead of
    /// writing that machine's database, and only the owner reaps the row.
    #[test]
    fn removing_a_remote_favorite_leaves_a_tombstone_for_its_owner() {
        let now = settings::now_ms();
        let (store, dir) = cleanup_store("favorite-tombstone");
        let favorites_folder = dir.join("sync").join("mach2").join(FAVORITES_DIR);
        fs::create_dir_all(&favorites_folder).unwrap();
        let db_path = favorites_folder.join(FAVORITES_DB_NAME);
        let mut remote = clip_row("fremote", now - DAY, "mach2", "text", "h33", None);
        remote.text = Some("remote favorite".to_string());
        insert_row(&db_path, &remote).unwrap();

        plant(
            &dir,
            "mach1",
            &clip_row("h1", now, "mach1", "text", "h33", None),
        );
        store.rescan();
        assert_eq!(store.query_favorites("", &ChipFilter::default(), 10).len(), 1);
        assert!(store.query(None, "", &ChipFilter::default(), 10)[0].favorited);

        assert_eq!(store.remove_favorites(&["fremote".to_string()]), 1);
        assert!(store.query_favorites("", &ChipFilter::default(), 10).is_empty());
        let marker = favorites_folder.join("fremote.del");
        assert!(marker.is_file());
        assert_eq!(read_all(&db_path).len(), 1);
        store.reap_hidden_favorites();
        assert_eq!(read_all(&db_path).len(), 1, "not ours to reap");

        let mut owner_settings = Settings::default();
        owner_settings.sync_root = dir.join("sync");
        owner_settings.machine_id = "mach2".to_string();
        let owner = Store::new(owner_settings);
        owner.reap_hidden_favorites();
        assert!(read_all(&db_path).is_empty());
        assert!(!marker.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
