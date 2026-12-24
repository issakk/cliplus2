//! In-memory index of everything found in the synced databases.
//!
//! The databases are the source of truth; this is a projection that a restart
//! rebuilds from scratch. Nothing here is ever persisted, which is exactly why
//! there is no cache to go stale.

use std::collections::HashSet;
use std::path::PathBuf;

use pinyin::ToPinyin;

use crate::clip::{ClipKind, ClipRecord};
use crate::win;

const PREVIEW_CHARS: usize = 160;

#[derive(Clone, Debug)]
pub struct ClipItem {
    pub stem: String,
    pub at: i64,
    pub machine: String,
    pub kind: ClipKind,
    pub hash: String,
    /// The database this entry lives in. Its folder is where the `.bin` and
    /// `.pin` siblings go.
    pub db_path: PathBuf,
    /// Full text, or the retained prefix when `has_blob` is set.
    pub text: String,
    /// A second haystack for pinyin search: first letters, a newline, then the
    /// full syllables. `None` when the clip has no Chinese character to convert.
    pinyin: Option<Box<str>>,
    pub has_blob: bool,
    pub blob_path: PathBuf,
    pub pinned: bool,
    /// Precomputed once at index time so a keystroke never formats anything.
    preview: String,
    meta: String,
    /// The values the second line is built from, kept apart so `app:chrome` cannot
    /// reach a window title and `title:` cannot reach an application. Only the
    /// qualified search terms read these; the row paints `meta`.
    when: String,
    who: String,
    app: String,
    title: String,
}

/// What the list needs to render one row. Deliberately small: the full text can
/// be kilobytes, and this is cloned per keystroke.
#[derive(Clone, Debug)]
pub struct ClipSummary {
    pub stem: String,
    pub preview: String,
    pub meta: String,
    pub pinned: bool,
    /// Whether the same content is in the favorites collection (matched by
    /// content hash, so a copy saved from this row lights the star here too).
    pub favorited: bool,
    /// Whether part of the payload lives in a `.bin`: the popup reads those in
    /// the background rather than on the window thread, and this is how it
    /// tells them apart from the instant inline ones.
    pub has_blob: bool,
    /// 文本/图片/文件:图片行要走缩略图管线,其余行保持纯文本渲染。
    pub kind: ClipKind,
    /// Byte ranges of what the search box matched, into `preview`: sorted, merged,
    /// and empty during a plain browse. The row paints a block behind each one.
    pub preview_hits: Vec<(usize, usize)>,
    /// The same for `meta`. Only a part whose field a term was allowed to read ever
    /// lights up, so a highlight never claims a match the search did not make.
    pub meta_hits: Vec<(usize, usize)>,
}

impl ClipItem {
    pub fn from_record(
        record: &ClipRecord,
        db_path: PathBuf,
        stem: String,
        pinned: bool,
        local_machine: &str,
        now_year: u16,
    ) -> ClipItem {
        let kind = ClipKind::from_name(&record.kind);
        let text = record.text.clone().unwrap_or_default();
        let has_blob = record.blob.is_some();

        let blob_path = match &record.blob {
            Some(name) => db_path.with_file_name(name),
            None => PathBuf::new(),
        };

        let preview = build_preview(kind, &text, has_blob);
        let pinyin = pinyin_haystack(&text);
        let line = Meta::of(record, kind, has_blob, local_machine, now_year);

        ClipItem {
            stem,
            at: record.at,
            machine: record.machine.clone(),
            kind,
            hash: record.hash.clone(),
            db_path,
            text,
            pinyin,
            has_blob,
            blob_path,
            pinned,
            preview,
            meta: line.text(),
            when: line.when,
            who: line.who,
            app: line.app,
            title: line.title,
        }
    }

    pub fn pin_path(&self) -> PathBuf {
        pin_path_for(&self.db_path, &self.stem)
    }

    /// The source window fields, kept private so the painted meta line and the
    /// searchable parts cannot drift; the favorites copy carries them along.
    pub fn source_app(&self) -> &str {
        &self.app
    }

    pub fn source_title(&self) -> &str {
        &self.title
    }

    /// The tombstone beside this clip, if one was left for it.
    pub fn hidden_path(&self) -> PathBuf {
        hidden_path_for(&self.db_path, &self.stem)
    }

    pub fn summary(
        &self,
        preview_hits: Vec<(usize, usize)>,
        meta_hits: Vec<(usize, usize)>,
        favorited: bool,
    ) -> ClipSummary {
        ClipSummary {
            stem: self.stem.clone(),
            preview: self.preview.clone(),
            meta: self.meta.clone(),
            pinned: self.pinned,
            favorited,
            has_blob: self.has_blob,
            kind: self.kind,
            preview_hits,
            meta_hits,
        }
    }
}

/// `<stem>.pin`, in the database's own folder. Pinning adds a sibling marker
/// rather than rewriting the row, so it costs nothing and cannot conflict.
pub fn pin_path_for(db_path: &std::path::Path, stem: &str) -> PathBuf {
    let folder = db_path.parent().unwrap_or(std::path::Path::new(""));
    folder.join(format!("{stem}{}", crate::store::PIN_SUFFIX))
}

/// `<stem>.del`, in the database's own folder: a tombstone. Same shape and the same
/// reasoning as the pin marker — an empty file has identical content on every
/// machine, so two machines leaving one cannot be seen as a conflict.
///
/// It is a *request* as much as a record: the row it names is still there, and only
/// the machine that owns it may take it out. Until that machine does, this file is
/// what keeps the clip off the list everywhere.
pub fn hidden_path_for(db_path: &std::path::Path, stem: &str) -> PathBuf {
    let folder = db_path.parent().unwrap_or(std::path::Path::new(""));
    folder.join(format!("{stem}{}", crate::store::HIDDEN_SUFFIX))
}

#[derive(Default)]
pub struct Index {
    /// Descending by `at`, maintained by binary insertion so a query never sorts.
    items: Vec<ClipItem>,
    stems: HashSet<String>,
    hashes: HashSet<String>,
    /// Stems another instance has tombstoned. Held as a set rather than as a flag on
    /// the item, because the items are rebuilt from scratch whenever a database
    /// changes: a flag would come back false and the clip would reappear, whereas a
    /// read consults this set and `forget_db` never touches it.
    hidden: HashSet<String>,
    /// Bumped by every change a reader could see.
    ///
    /// The popup rebuilds its tab strip only when this moved: the strip cannot
    /// change unless a clip arrived, a database was loaded, or a pin or tombstone
    /// landed, and walking the whole index for it on every keystroke was a second
    /// pass beside the query itself.
    generation: u64,
}

impl Index {
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// See the field: the popup compares it to know whether the tab strip moved.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Bumps the generation for a change the index does not hold: a machine's
    /// `name.txt` decides the tab strip's labels, and the strip is rebuilt only
    /// when this number moves. One rename, one extra rebuild.
    pub fn touch(&mut self) {
        self.generation += 1;
    }


    pub fn has_hash(&self, hash: &str) -> bool {
        self.hashes.contains(hash)
    }

    /// The newest visible clip carrying `hash`, for the capture path: a re-copied
    /// clip has to surface the copy already stored instead of being swallowed by
    /// the "already stored" answer, and surfacing means knowing which row to move.
    /// Items are newest first, so the first match is the one; hidden copies do not
    /// count — the same visibility rule `has_hash` answers under, so the two never
    /// disagree about whether a capture is a re-copy.
    pub fn newest_by_hash(&self, hash: &str) -> Option<ClipItem> {
        self.items
            .iter()
            .find(|item| item.hash == hash && !self.hidden.contains(&item.stem))
            .cloned()
    }

    pub fn find(&self, stem: &str) -> Option<&ClipItem> {
        self.items.iter().find(|item| item.stem == stem)
    }

    /// Returns false when the stem was already known.
    pub fn insert(&mut self, item: ClipItem) -> bool {
        if !self.stems.insert(item.stem.clone()) {
            return false;
        }

        // A hidden clip does not answer the capture path with its hash — see
        // `rebuild_hashes` — and a database reload puts its rows back through here.
        if !item.hash.is_empty() && !self.hidden.contains(&item.stem) {
            self.hashes.insert(item.hash.clone());
        }

        let position = self
            .items
            .partition_point(|existing| existing.at > item.at);
        self.items.insert(position, item);
        self.generation += 1;
        true
    }

    /// Adds a batch the way `insert` adds one item, in a single merge rather than
    /// one shift per row. This is the load path: a month of history is thousands
    /// of rows, and each `insert` moves everything after its position.
    ///
    /// The batch does not have to be sorted; stems already known are skipped.
    pub fn insert_many(&mut self, items: Vec<ClipItem>) {
        let mut batch: Vec<ClipItem> = Vec::with_capacity(items.len());

        for item in items {
            if !self.stems.insert(item.stem.clone()) {
                continue;
            }

            // Same guard as `insert`: this is the path a reloaded database comes
            // back in, and a tombstoned row must not put its hash back in the set.
            if !item.hash.is_empty() && !self.hidden.contains(&item.stem) {
                self.hashes.insert(item.hash.clone());
            }

            batch.push(item);
        }

        if batch.is_empty() {
            return;
        }

        self.generation += 1;

        // Descending by time, and reversed first so that two clips captured in the
        // same millisecond keep the order they were captured in: a stable sort of the
        // reversed batch puts the later one first, which is where `insert` puts it
        // (before everything of the same age).
        batch.reverse();
        batch.sort_by(|left, right| right.at.cmp(&left.at));

        // Sized before either run is moved out of its vector.
        let mut merged = Vec::with_capacity(self.items.len() + batch.len());
        let mut incoming = batch.into_iter().peekable();
        let mut existing = std::mem::take(&mut self.items).into_iter().peekable();

        loop {
            // `>=` on a tie, matching where `insert` puts an item of the same age.
            let take_incoming = match (incoming.peek(), existing.peek()) {
                (Some(new), Some(old)) => new.at >= old.at,
                (Some(_), None) => true,
                (None, _) => false,
            };

            let next = if take_incoming {
                incoming.next()
            } else {
                existing.next()
            };

            match next {
                Some(item) => merged.push(item),
                None => break,
            }
        }

        self.items = merged;
    }

    /// Drops a batch by stem. Retention removes its clips in a burst, and one scan
    /// of the whole index per stem is quadratic.
    pub fn forget_many(&mut self, stems: &HashSet<String>) {
        let mut dropped: HashSet<String> = HashSet::new();
        let mut removed = 0usize;

        self.items.retain(|item| {
            if !stems.contains(&item.stem) {
                return true;
            }

            if !item.hash.is_empty() {
                dropped.insert(item.hash.clone());
            }
            removed += 1;
            false
        });

        for stem in stems {
            self.stems.remove(stem);
        }

        self.forget_hashes(&dropped);

        if removed > 0 {
            self.generation += 1;
        }
    }

    /// Takes a batch of hashes out of the set, except the ones another *visible* clip
    /// still carries: the same content can legitimately have been stored by two
    /// machines, and it can also be hiding behind a tombstone — which does not count,
    /// see `rebuild_hashes`.
    fn forget_hashes(&mut self, dropped: &HashSet<String>) {
        if dropped.is_empty() {
            return;
        }

        self.hashes.retain(|hash| {
            !dropped.contains(hash)
                || self
                    .items
                    .iter()
                    .any(|item| !self.hidden.contains(&item.stem) && &item.hash == hash)
        });
    }

    /// Rebuilds `hashes` from the clips that can still be seen.
    ///
    /// `hashes` is the capture path's "already stored" set, so a clip nobody can see
    /// must not be in it: with a tombstone still answering for its hash, copying that
    /// content again would store nothing and then show nothing either. One pass, and
    /// only when the hidden set actually changed.
    fn rebuild_hashes(&mut self) {
        self.hashes = self
            .items
            .iter()
            .filter(|item| !item.hash.is_empty() && !self.hidden.contains(&item.stem))
            .map(|item| item.hash.clone())
            .collect();
    }

    /// Drops every entry whose database is not in `keep`: one pass over the
    /// index rather than a `forget` per stem, and the same stem-and-hash
    /// cleanup either way. This is the general shape `forget_db` is the
    /// one-path special case of — the rescan uses it to carry out what its
    /// walk no longer sees.
    ///
    /// The hash set loses exactly the hashes no kept row still carries — a
    /// hash two clips share survives when only one of their databases goes.
    pub fn retain_dbs(&mut self, keep: &HashSet<PathBuf>) -> usize {
        // Taken rather than borrowed, because the stem and hash sets are updated
        // from inside the loop and holding a borrow of the items would not allow it.
        let existing = std::mem::take(&mut self.items);
        let total = existing.len();
        let mut kept = Vec::with_capacity(total);
        let mut dropped: HashSet<String> = HashSet::new();

        for item in existing {
            if keep.contains(&item.db_path) {
                kept.push(item);
            } else {
                self.stems.remove(&item.stem);
                if !item.hash.is_empty() {
                    dropped.insert(item.hash);
                }
            }
        }

        let count = total - kept.len();
        self.items = kept;
        self.forget_hashes(&dropped);

        if count > 0 {
            self.generation += 1;
        }

        count
    }

    /// Drops every entry that came out of one container. Used when a database
    /// changed (its rows are re-read from scratch) or disappeared.
    ///
    /// One pass over the index rather than a `forget` per stem: this runs again for
    /// every change to a database, and each of those scans the whole index.
    ///
    /// Deliberately NOT delegated to `retain_dbs`: the two are inverses, and that
    /// is the trap. Here `db_path` names what *goes* and everything else stays;
    /// there the set names what *stays*. Delegating this one wiped every other
    /// database out of the index on each reload.
    pub fn forget_db(&mut self, db_path: &std::path::Path) {
        // Taken rather than borrowed, because the stem and hash sets are updated
        // from inside the loop and holding a borrow of the items would not allow it.
        let existing = std::mem::take(&mut self.items);
        let mut kept = Vec::with_capacity(existing.len());
        let mut dropped: HashSet<String> = HashSet::new();
        let mut removed = 0usize;

        for item in existing {
            if item.db_path == db_path {
                self.stems.remove(&item.stem);
                if !item.hash.is_empty() {
                    dropped.insert(item.hash);
                }
                removed += 1;
            } else {
                kept.push(item);
            }
        }

        self.items = kept;
        self.forget_hashes(&dropped);

        if removed > 0 {
            self.generation += 1;
        }
    }

    pub fn set_pinned(&mut self, stem: &str, pinned: bool) -> bool {
        match self.items.iter_mut().find(|item| item.stem == stem) {
            Some(item) => {
                if item.pinned != pinned {
                    item.pinned = pinned;
                    self.generation += 1;
                }
                true
            }
            None => false,
        }
    }

    /// Re-applies the authoritative pin set gathered by a full folder walk.
    pub fn apply_pin_state(&mut self, pinned: &HashSet<String>) {
        let mut changed = false;

        for item in &mut self.items {
            let next = pinned.contains(&item.stem);
            if item.pinned != next {
                item.pinned = next;
                changed = true;
            }
        }

        if changed {
            self.generation += 1;
        }
    }

    /// Re-applies the authoritative hidden set gathered by a full folder walk.
    ///
    /// Replaced rather than merged: the walk saw every marker in the folder, so a
    /// tombstone somebody removed by hand is a clip that comes back. Skipped when the
    /// set is unchanged, which is the normal case — this runs on every rescan.
    pub fn apply_hidden_state(&mut self, hidden: &HashSet<String>) {
        if self.hidden == *hidden {
            return;
        }

        self.hidden = hidden.clone();
        self.rebuild_hashes();
        self.generation += 1;
    }

    /// Hides a batch the user just deleted. Additive, unlike the walk's replace: the
    /// popup knows the rows it was asked about, not every marker in the folder.
    pub fn hide_many(&mut self, stems: &HashSet<String>) {
        self.hidden.extend(stems.iter().cloned());
        self.rebuild_hashes();
        self.generation += 1;
    }

    /// One marker appeared or went away: the single-row version of the two above, for
    /// the file watcher, which sees one file at a time. Answers whether the set
    /// changed — a stem nobody has a row for is still worth remembering, because the
    /// database it belongs to may only sync in later.
    pub fn set_hidden(&mut self, stem: &str, hidden: bool) -> bool {
        let changed = if hidden {
            self.hidden.insert(stem.to_string())
        } else {
            self.hidden.remove(stem)
        };

        if changed {
            self.rebuild_hashes();
            self.generation += 1;
        }

        changed
    }

    /// Clips another instance has tombstoned here: ours to take out for real, because
    /// this is the only machine allowed to write them. Pinned ones are left alone — a
    /// pin is a promise that this clip survives cleanup, made by whoever pinned it,
    /// and a tombstone does not get to break it.
    pub fn hidden_clips(&self, local_machine: &str) -> Vec<ClipItem> {
        self.items
            .iter()
            .filter(|item| {
                item.machine == local_machine && !item.pinned && self.hidden.contains(&item.stem)
            })
            .cloned()
            .collect()
    }

    /// Every instance that has a clip here, newest activity first. One pass: the
    /// items are already sorted by time, so the first clip seen for an instance
    /// is its newest.
    pub fn machines(&self) -> Vec<(String, i64)> {
        let mut seen: HashSet<&str> = HashSet::new();
        let mut out: Vec<(String, i64)> = Vec::new();

        for item in &self.items {
            // An instance whose clips are all tombstoned has nothing to show, and a
            // tab that opens on an empty list is worse than no tab at all.
            if self.hidden.contains(&item.stem) {
                continue;
            }

            if seen.insert(item.machine.as_str()) {
                out.push((item.machine.clone(), item.at));
            }
        }

        out
    }

    /// Clips eligible for retention: this machine's own, not pinned, and older
    /// than the cutoff their kind gets. `cutoff_ms` answers `None` for a kind
    /// whose retention is off, so one walk applies the three policies without
    /// three scans of the index.
    pub fn stale_clips(
        &self,
        local_machine: &str,
        cutoff_ms: impl Fn(ClipKind) -> Option<i64>,
    ) -> Vec<ClipItem> {
        self.items
            .iter()
            .filter(|item| {
                !item.pinned
                    && item.machine == local_machine
                    && cutoff_ms(item.kind).is_some_and(|cutoff| item.at < cutoff)
            })
            .cloned()
            .collect()
    }

    /// Every clip that is not tombstoned, in index order (newest first), for the
    /// cleanup scans. A snapshot rather than a borrow: the scans stat blob files
    /// afterwards and must not hold the index lock across that disk I/O — the
    /// capture path needs that lock on every copy.
    ///
    /// Tombstoned rows are excluded: they are on their way out already, and
    /// counting them would promise a cleanup of rows the reaper is about to take
    /// anyway.
    pub fn visible_items(&self) -> Vec<ClipItem> {
        self.items
            .iter()
            .filter(|item| !self.hidden.contains(&item.stem))
            .cloned()
            .collect()
    }

    /// Whether this clip is tombstoned: off every list, and due to be reaped by
    /// the machine that owns its folder.
    pub fn is_hidden(&self, stem: &str) -> bool {
        self.hidden.contains(stem)
    }

    /// Runs `visit` over every clip the index holds, tombstones included.
    ///
    /// The usage scan reads the whole history twice — once for the counts the popup
    /// shows, once to match rows against the blob files on disk — and `visible_items`
    /// would clone every preview and source prefix in the index to do it.
    pub fn for_each_item<F: FnMut(&ClipItem)>(&self, mut visit: F) {
        for item in &self.items {
            visit(item);
        }
    }

    /// The hashes of everything visible in this index. The history query marks
    /// its rows against this set so the star in a row can say whether its content
    /// is already in the favorites collection.
    pub fn visible_hashes(&self) -> HashSet<String> {
        self.items
            .iter()
            .filter(|item| !item.hash.is_empty() && !self.hidden.contains(&item.stem))
            .map(|item| item.hash.clone())
            .collect()
    }

    /// Whether any visible row carries this content hash. Used before saving a
    /// snapshot so the same clip cannot pile up in the favorites list.
    pub fn visible_has_hash(&self, hash: &str) -> bool {
        self.items
            .iter()
            .any(|item| item.hash == hash && !self.hidden.contains(&item.stem))
    }

    /// Pinned rows first, then newest first. One pass over the items rather than
    /// a pinned pass followed by a rest pass: with a needle that matches little
    /// or nothing the whole index is walked, and that walk happens on the popup's
    /// window thread once per keystroke, so the constant factor is worth keeping
    /// down.
    ///
    /// `rest` is capped at `limit` even though its final need (`limit` minus the
    /// pinned count) is not known until the walk ends; the tail is cut below, and
    /// the extra rows it may hold are exactly the ones a second pass would have
    /// collected anyway, in the same order.
    ///
    /// `needle` is the search box, split into terms: every one of them has to match,
    /// and a term without a `field:` prefix reads the clip's own text — plus the
    /// source fields the scope boxes add. `chips` also carries the two menu filters,
    /// which constrain every row the same way the machine tab does, pinned ones
    /// included — a filter is a filter.
    pub fn query(
        &self,
        machine: Option<&str>,
        needle: Option<&str>,
        chips: &ChipFilter,
        limit: usize,
    ) -> Vec<ClipSummary> {
        self.query_marking(machine, needle, chips, limit, None)
    }

    /// The history-list query with every hit whose hash is in `favorite_hashes`
    /// marked as favorited. Kept as its own entry point so the plain `query`
    /// signature (and the tests that call it) stay about the history alone.
    pub fn query_with_favorites(
        &self,
        machine: Option<&str>,
        needle: Option<&str>,
        chips: &ChipFilter,
        limit: usize,
        favorite_hashes: &HashSet<String>,
    ) -> Vec<ClipSummary> {
        self.query_marking(machine, needle, chips, limit, Some(favorite_hashes))
    }

    fn query_marking(
        &self,
        machine: Option<&str>,
        needle: Option<&str>,
        chips: &ChipFilter,
        limit: usize,
        favorite_hashes: Option<&HashSet<String>>,
    ) -> Vec<ClipSummary> {
        let terms = needle.map(parse_query).unwrap_or_default();
        let mut pinned: Vec<ClipSummary> = Vec::new();
        let mut rest: Vec<ClipSummary> = Vec::new();

        for item in &self.items {
            // Tombstoned clips are not here for the user, whichever tab is open.
            if self.hidden.contains(&item.stem) {
                continue;
            }

            if let Some(want) = machine {
                if item.machine != want {
                    continue;
                }
            }

            if !chips.allows(item) {
                continue;
            }

            // Empty terms match everything; skipping the call keeps the plain
            // browse path free of a per-row round trip through the parser. That
            // path also paints plain: no search box, nothing lit up.
            let (preview_hits, meta_hits) = if terms.is_empty() {
                (Vec::new(), Vec::new())
            } else {
                if !matches(item, &terms, chips) {
                    continue;
                }
                // What the row has to light up, worked out here, where the fields
                // still stand apart: the painter only has the composed line, and a
                // word in it does not say which part it came from.
                hits_for(item, &terms, chips)
            };

            let favorited = favorite_hashes.is_some_and(|set| set.contains(&item.hash));
            if item.pinned {
                pinned.push(item.summary(preview_hits, meta_hits, favorited));
                // The pinned half is full and nothing unpinned can come before
                // it: the answer is complete even though the walk is not.
                if pinned.len() >= limit {
                    return pinned;
                }
            } else if pinned.len() + rest.len() < limit {
                rest.push(item.summary(preview_hits, meta_hits, favorited));
            }
        }

        let mut out = pinned;
        out.extend(rest.into_iter().take(limit.saturating_sub(out.len())));
        out
    }
}

/// One search term: which field it reads, and the word to look for in it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Field {
    Text,
    When,
    Machine,
    App,
    Title,
    Kind,
}

/// What the buttons beside the search box hold, in two families. The two boxes
/// are *scope*: checked, bare terms also look in the source fields, and a search
/// only ever gets wider. The two menus are *filters*: a kind or a time bound the
/// rows have to pass, and a row that fails stays hidden even if its text matched.
///
/// `Default` is everything off, which is what every popup opens with. The time
/// is an absolute bound so this struct never reads the clock; the popup turns
/// "今天/近7天" into that bound at query time.
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct ChipFilter {
    /// Bare terms also read the exe name the clip was copied from.
    pub in_app: bool,
    /// Bare terms also read the window title at capture time.
    pub in_title: bool,
    pub kind: Option<ClipKind>,
    pub since_ms: Option<i64>,
}

impl ChipFilter {
    /// Whether one item passes the two filters. Off is the common state, and two
    /// `None`s answer without touching the row. The boxes do not appear here on
    /// purpose: they are not a condition a row can fail, only more places to look.
    fn allows(&self, item: &ClipItem) -> bool {
        self.kind.is_none_or(|kind| item.kind == kind)
            && self.since_ms.is_none_or(|since| item.at >= since)
    }
}

/// Splits the search box into terms: whitespace-separated, each one either a bare
/// word or `field:value`.
///
/// A prefix that is not one of the known names is left in the term, so a clip that
/// says `12:30` or `http://…` is still found by what it says rather than being read
/// as a field nobody has. A Chinese IME turns the colon full-width — `app：chrome`
/// — and a term that then read as plain text would find nothing where a field was
/// meant, so both spellings name a field. The values are already lowercased by the
/// caller, which is what the case-insensitive compare below wants.
fn parse_query(raw: &str) -> Vec<(Field, String)> {
    raw.split_whitespace()
        .map(|token| {
            match token
                .split_once(':')
                .or_else(|| token.split_once('：'))
                .and_then(|(name, value)| field_of(name).map(|field| (field, value.to_string())))
            {
                Some(term) => term,
                None => (Field::Text, token.to_string()),
            }
        })
        .collect()
}

fn field_of(name: &str) -> Option<Field> {
    Some(match name {
        "time" => Field::When,
        "machine" => Field::Machine,
        "app" => Field::App,
        "title" => Field::Title,
        "kind" => Field::Kind,
        _ => return None,
    })
}

/// Every term has to match: `foo bar` is what says both, and `kind:image foo` is the
/// images that say foo.
fn matches(item: &ClipItem, terms: &[(Field, String)], chips: &ChipFilter) -> bool {
    terms
        .iter()
        .all(|(field, value)| matches_term(item, *field, value, chips))
}

/// One term against one item. Two fields answer to more than one spelling: the
/// machine to what the row shows (`本机`) as well as to its id, and the kind to
/// `图片` as well as to `image`.
fn matches_term(item: &ClipItem, field: Field, needle: &str, chips: &ChipFilter) -> bool {
    let hits = |haystack: &str| contains_ignore_case(haystack, needle);

    match field {
        // A bare term reads the clip's text; the source fields join in when their
        // boxes are checked, and together they are one OR — the term is found in
        // any of the places the scope covers. Qualified terms (`app:` `title:`)
        // do not come through here, so the boxes never narrow a search.
        Field::Text => {
            hits(&item.text)
                // The pinyin strand is ASCII by construction, so a term with
                // any CJK in it can only match the text above; skipping the
                // scan keeps a Chinese query from walking every pinyin haystack.
                || (needle.is_ascii()
                    && item.pinyin.as_deref().is_some_and(|pinyin| hits(pinyin)))
                || (chips.in_app && hits(&item.app))
                || (chips.in_title && hits(&item.title))
        }
        Field::When => hits(&item.when),
        Field::Machine => hits(&item.machine) || hits(&item.who),
        Field::App => hits(&item.app),
        Field::Title => hits(&item.title),
        Field::Kind => hits(item.kind.label()) || hits(item.kind.name()),
    }
}

/// The next place `needle` sits in `hay` at or after `from`, if there is one.
///
/// Byte-wise is safe here: UTF-8 continuation bytes all have the high bit set,
/// so a non-ASCII byte can never compare equal to an ASCII needle byte, and CJK
/// passes through untouched. That is also what lets the caller cut a painted line
/// at these offsets — a match always covers whole characters. `needle` is already
/// lowercased, the same way the search terms are.
fn find_from(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || needle.len() > hay.len() {
        return None;
    }

    let first = needle[0];
    let last_start = hay.len() - needle.len();

    let mut index = from;
    while index <= last_start {
        if hay[index].to_ascii_lowercase() == first
            && hay[index..index + needle.len()]
                .iter()
                .zip(needle)
                .all(|(a, b)| a.to_ascii_lowercase() == *b)
        {
            return Some(index);
        }
        index += 1;
    }

    None
}

/// ASCII-case-insensitive substring search with no allocation. An empty term
/// matches everything, which is what a box holding only a space has to do.
fn contains_ignore_case(haystack: &str, needle_lower: &str) -> bool {
    needle_lower.is_empty() || find_from(haystack.as_bytes(), needle_lower.as_bytes(), 0).is_some()
}

/// Every place `needle` sits in `haystack`, left to right and non-overlapping.
fn find_ranges(haystack: &str, needle: &str) -> Vec<(usize, usize)> {
    let hay = haystack.as_bytes();
    let needle = needle.as_bytes();

    let mut out = Vec::new();
    let mut from = 0;

    while let Some(at) = find_from(hay, needle, from) {
        out.push((at, at + needle.len()));
        from = at + needle.len();
    }

    out
}

/// Sorted, non-overlapping ranges: two terms can cover the same word, and a word
/// painted twice would come out looking different from one painted once.
fn merge_ranges(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    ranges.sort_unstable();

    let mut out: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        match out.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => out.push((start, end)),
        }
    }

    out
}

/// Where `needle` sits inside `part`, as byte ranges into the composed `line`.
///
/// A row paints one second line, so a field has to be found back in it to be lit
/// up. The parts are appended in order and none of them is a substring of the
/// machine or the timestamp, so the first occurrence is the part's own place.
fn part_ranges(line: &str, part: &str, needle: &str) -> Vec<(usize, usize)> {
    if part.is_empty() {
        return Vec::new();
    }

    let Some(start) = line.find(part) else {
        return Vec::new();
    };

    find_ranges(&line[start..start + part.len()], needle)
        .into_iter()
        .map(|(from, to)| (start + from, start + to))
        .collect()
}

/// Where the search box's terms land on the two lines a row paints, as byte ranges
/// into `preview` and `meta`, sorted and merged.
///
/// Only the places a term was allowed to look are scanned, and a bare term reaches
/// the source line only inside the part whose box widened it: a row must never light
/// up the same word in a window title the search was not reading.
fn hits_for(
    item: &ClipItem,
    terms: &[(Field, String)],
    chips: &ChipFilter,
) -> (Vec<(usize, usize)>, Vec<(usize, usize)>) {
    let mut preview: Vec<(usize, usize)> = Vec::new();
    let mut meta: Vec<(usize, usize)> = Vec::new();

    for (field, needle) in terms {
        match field {
            Field::Text => {
                preview.extend(find_ranges(&item.preview, needle));
                if chips.in_app {
                    meta.extend(part_ranges(&item.meta, &item.app, needle));
                }
                if chips.in_title {
                    meta.extend(part_ranges(&item.meta, &item.title, needle));
                }
            }
            Field::When => meta.extend(part_ranges(&item.meta, &item.when, needle)),
            Field::Machine => meta.extend(part_ranges(&item.meta, &item.who, needle)),
            Field::App => meta.extend(part_ranges(&item.meta, &item.app, needle)),
            Field::Title => meta.extend(part_ranges(&item.meta, &item.title, needle)),
            // The line prints the label (`图片`), not the column (`image`), so the
            // English spelling of a kind finds its rows without lighting one up.
            Field::Kind => meta.extend(part_ranges(&item.meta, item.kind.label(), needle)),
        }
    }

    (merge_ranges(preview), merge_ranges(meta))
}

/// How much of a clip is converted for pinyin search. The same window the text
/// search covers, so a pinyin hit cannot surface a row whose content the search
/// never read.
const PINYIN_SEARCH_CHARS: usize = 512;

/// The haystack a pinyin query reads: first letters, a newline, then the full
/// syllables.
///
/// Letters and digits that are not Chinese stay as they are, so `bczg` finds
/// `abc中国`; spaces and punctuation are dropped, so `hyjl` still finds
/// `会议，记录`. A term can never contain a newline (the box is split on
/// whitespace), so the initials half and the full-syllable half cannot be
/// matched across. `None` when nothing was converted — an ASCII-only clip has
/// no pinyin to look for, and a copy of it would only cost memory.
fn pinyin_haystack(text: &str) -> Option<Box<str>> {
    let mut initials = String::new();
    let mut full = String::new();
    let mut converted = false;

    for ch in text.chars().take(PINYIN_SEARCH_CHARS) {
        match ch.to_pinyin() {
            Some(pinyin) => {
                initials.push_str(pinyin.first_letter());
                full.push_str(pinyin.plain());
                converted = true;
            }
            None => {
                if ch.is_ascii_alphanumeric() {
                    let lower = ch.to_ascii_lowercase();
                    initials.push(lower);
                    full.push(lower);
                }
            }
        }
    }

    if !converted {
        return None;
    }

    initials.push('\n');
    initials.push_str(&full);
    Some(initials.into_boxed_str())
}

/// What one row shows above the meta line.
///
/// A row is one line tall, so a multi-line clip cannot show any of its other
/// lines — the marker in front is the only way it can say that there are some.
/// It goes in front rather than at the end because a long first line is exactly
/// when it matters, and an ellipsis would eat a suffix.
fn build_preview(kind: ClipKind, text: &str, has_blob: bool) -> String {
    if kind == ClipKind::Image {
        return "[图片]".to_string();
    }

    // The first line with anything in it: a clip that opens with a blank line
    // still has to show what it says.
    let first = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");

    if kind == ClipKind::Files {
        let count = text.lines().filter(|line| !line.trim().is_empty()).count();
        return format!("[文件 x{count}] {first}");
    }

    if first.is_empty() {
        return if text.lines().count() > 1 {
            "(多行空文本)".to_string()
        } else {
            "(空文本)".to_string()
        };
    }

    let marker = match text.lines().count() {
        0 | 1 => String::new(),
        // Only the head of an over-long clip is kept inline, so a count of what
        // is here would be a count of the head, not of what was copied.
        _ if has_blob => "[多行] ".to_string(),
        lines => format!("[{lines} 行] "),
    };

    format!("{marker}{}", truncate_chars(first, PREVIEW_CHARS))
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }

    let mut out: String = text.chars().take(limit).collect();
    out.push('…');
    out
}

/// The timestamp a row carries: `MM-DD hh:mm`, with the year in front of it only
/// when the clip is not from this one. Those four characters come out of the source
/// column on every row, and the list is in time order — a timestamp without a year
/// is from this year, and one with a year is old enough that `01-05` alone would
/// read as five days ago.
///
/// Public because the usage panel prints the same kind of timestamp: a time in this
/// app should read the same way wherever it is shown.
pub fn format_when(at: i64, now_year: u16) -> String {
    let when = win::local_datetime(at);

    if when.year == now_year {
        format!(
            "{:02}-{:02} {:02}:{:02}",
            when.month, when.day, when.hour, when.minute
        )
    } else {
        format!(
            "{}-{:02}-{:02} {:02}:{:02}",
            when.year, when.month, when.day, when.hour, when.minute
        )
    }
}

/// The row's second line, held as its parts.
///
/// One function builds both, so the line and the searchable fields cannot drift:
/// the line is what gets painted, and the parts are what the qualified search terms
/// read — `app:` finds an application, `title:` a window title, never each other.
struct Meta {
    label: &'static str,
    when: String,
    who: String,
    app: String,
    title: String,
    blob_note: &'static str,
}

impl Meta {
    fn of(
        record: &ClipRecord,
        kind: ClipKind,
        has_blob: bool,
        local_machine: &str,
        now_year: u16,
    ) -> Meta {
        let who = if record.machine.is_empty() {
            "?".to_string()
        } else if record.machine == local_machine {
            "本机".to_string()
        } else {
            record.machine.clone()
        };

        Meta {
            label: kind.label(),
            when: format_when(record.at, now_year),
            who,
            app: record.app.clone(),
            title: record.title.clone(),
            blob_note: if has_blob { " · 完整内容在 .bin" } else { "" },
        }
    }

    /// The line the row shows.
    fn text(&self) -> String {
        let Meta {
            label,
            when,
            who,
            app,
            title,
            blob_note,
        } = self;

        // The window it came out of, when there was one to read: which application,
        // and what that window said. A clip from before this was recorded — or from a
        // window this process could not read — simply stops after the machine, and
        // the line then reads exactly as it always did.
        let mut source = String::new();
        for part in [app, title] {
            if !part.is_empty() {
                source.push_str(" · ");
                source.push_str(part);
            }
        }

        format!("{label} · {when} · {who}{source}{blob_note}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(stem: &str, machine: &str, at: i64) -> ClipItem {
        let record = ClipRecord {
            id: stem.to_string(),
            at,
            machine: machine.to_string(),
            kind: "text".to_string(),
            hash: format!("hash-{stem}"),
            text: Some(format!("clip {stem}")),
            length: 8,
            blob: None,
            app: String::new(),
            title: String::new(),
        };

        ClipItem::from_record(
            &record,
            PathBuf::from("C:/sync/clips.db"),
            stem.to_string(),
            false,
            "local",
            crate::settings::current_year(),
        )
    }

    /// The same, but with everything the row's second line is built from filled in:
    /// the fields the qualified search terms read. `machine` is who captured it;
    /// the chips feed off it when the app menu has to match the tab that is open.
    fn sourced(
        stem: &str,
        machine: &str,
        at: i64,
        kind: &str,
        text: &str,
        app: &str,
        title: &str,
    ) -> ClipItem {
        let record = ClipRecord {
            id: stem.to_string(),
            at,
            machine: machine.to_string(),
            kind: kind.to_string(),
            hash: format!("hash-{stem}"),
            text: Some(text.to_string()),
            length: text.len() as i64,
            blob: None,
            app: app.to_string(),
            title: title.to_string(),
        };

        ClipItem::from_record(
            &record,
            PathBuf::from("C:/sync/clips.db"),
            stem.to_string(),
            false,
            "local",
            crate::settings::current_year(),
        )
    }

    /// The search box reads the clip's own text unless a term names a field, and the
    /// fields stay apart from each other: `app:chrome` cannot reach a window title and
    /// `title:` cannot reach an application. A prefix nobody knows stays a word, so a
    /// clip that says `12:30` is still found by what it says.
    #[test]
    fn the_filter_reads_text_unless_a_term_names_a_field() {
        let mut index = Index::default();
        // Distinct timestamps, newest first: the list is in time order, so this is the
        // order the rows come back in.
        index.insert(sourced("a", "local", 3_000, "text", "hello world", "chrome.exe", "Inbox"));
        index.insert(sourced(
            "b",
            "local",
            2_000,
            "image",
            "",
            "paint.exe",
            "chrome.exe — untitled",
        ));
        index.insert(sourced("c", "local", 1_000, "text", "meeting at 12:30", "teams.exe", "Calendar"));

        // The same lowercasing the store does before it hands the filter over.
        let hits = |needle: &str| {
            let needle = needle.trim().to_ascii_lowercase();
            index
                .query(None, Some(&needle), &ChipFilter::default(), 10)
                .into_iter()
                .map(|summary| summary.stem)
                .collect::<Vec<_>>()
        };

        // Content only: the app name on another row's title is not content.
        assert_eq!(hits("hello"), vec!["a"]);
        assert_eq!(hits("chrome"), Vec::<String>::new());

        // Words are separate terms now, so order and distance stop mattering.
        assert_eq!(hits("world hello"), vec!["a"]);
        assert_eq!(hits("hello nope"), Vec::<String>::new());

        // One prefix per field, and each one reads only its own part.
        assert_eq!(hits("app:chrome"), vec!["a"]);
        assert_eq!(hits("title:chrome"), vec!["b"]);
        assert_eq!(hits("title:inbox"), vec!["a"]);
        assert_eq!(hits("kind:image"), vec!["b"]);
        assert_eq!(hits("kind:图片"), vec!["b"]);
        assert_eq!(hits("app:paint kind:image"), vec!["b"]);

        // The machine answers to what the row shows as well as to its id, and the
        // time to what the row prints.
        assert_eq!(hits("machine:本机"), vec!["a", "b", "c"]);
        assert_eq!(hits("machine:local"), vec!["a", "b", "c"]);

        // A colon in the text is text: the prefix is only a prefix when it names a
        // field this program has.
        assert_eq!(hits("12:30"), vec!["c"]);
        assert_eq!(hits("meeting"), vec!["c"]);

        // The full-width colon a Chinese IME types is the same prefix, not a
        // term that silently finds nothing.
        assert_eq!(hits("app：chrome"), vec!["a"]);
        assert_eq!(hits("kind：图片"), vec!["b"]);
        // …and a full-width colon in the *text* stays a text term too: no field
        // is named `12`, so the term is what the clip has to say — and clip c
        // says `12:30` half-width, which is not the same bytes.
        assert_eq!(hits("12：30"), Vec::<String>::new());
    }

    /// Pinyin is the second haystack a bare term reads: `hyjl` and the full
    /// `huiyijilu` both find 「会议记录」, and punctuation between characters does
    /// not break either. A pinyin hit lights nothing up — there is no byte range
    /// in the Chinese text that corresponds to it — but the row is still found.
    #[test]
    fn pinyin_initials_and_full_syllables_find_chinese_text() {
        let mut index = Index::default();
        index.insert(sourced("a", "local", 2_000, "text", "会议，记录：明天", "", ""));
        index.insert(sourced("b", "local", 1_000, "text", "plain ascii", "", ""));

        let hits = |needle: &str| {
            index
                .query(None, Some(needle), &ChipFilter::default(), 10)
                .into_iter()
                .map(|summary| summary.stem)
                .collect::<Vec<_>>()
        };

        assert_eq!(hits("hyjl"), vec!["a"]);
        assert_eq!(hits("huiyijilu"), vec!["a"]);
        // A term that is not in the content and not on the pinyin strand still
        // finds nothing, and does not pull in the ASCII clip.
        assert_eq!(hits("hyjlzzz"), Vec::<String>::new());
        assert_eq!(hits("plain"), vec!["b"]);
    }

    /// What a row lights up is the match itself: a bare word on the content line, a
    /// field term on its own part of the source line, and never the same word in a
    /// part the search was not reading.
    #[test]
    fn hits_light_up_only_where_the_term_was_looking() {
        let mut index = Index::default();
        index.insert(sourced("a", "local", 3_000, "text", "Hello hello world", "notepad.exe", "Inbox"));
        index.insert(sourced("b", "local", 2_000, "text", "a browser", "paint.exe", "chrome.exe — untitled"));
        index.insert(sourced("c", "local", 1_000, "image", "", "snipping.exe", "截图"));

        let rows = |needle: &str, chips: ChipFilter| {
            let needle = needle.trim().to_ascii_lowercase();
            index.query(None, Some(&needle), &chips, 10)
        };
        let stems = |rows: &[ClipSummary]| {
            rows.iter().map(|row| row.stem.clone()).collect::<Vec<_>>()
        };
        let lit = |meta: &str, hits: &[(usize, usize)]| {
            hits.iter().map(|&(from, to)| meta[from..to].to_string()).collect::<Vec<_>>()
        };

        // Both occurrences on the content line, nothing on the source line: the row is
        // here because of what it says, not because of where it came from.
        let found = rows("hello", ChipFilter::default());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].preview_hits, vec![(0, 5), (6, 11)]);
        assert!(found[0].meta_hits.is_empty());

        // `app:` reads the application, and lights it up where the line prints it.
        let found = rows("app:paint", ChipFilter::default());
        assert_eq!(stems(&found), vec!["b"]);
        assert!(found[0].preview_hits.is_empty());
        assert_eq!(lit(&found[0].meta, &found[0].meta_hits), vec!["paint"]);

        // The 应用 box widens a bare word to the application and no further: row b says
        // "chrome" in its *title*, so while only that box is on the row is not found —
        // and there is no title left to light up by mistake.
        assert_eq!(stems(&rows("chrome", ChipFilter::default())), Vec::<String>::new());
        assert_eq!(
            stems(&rows("chrome", ChipFilter { in_app: true, ..ChipFilter::default() })),
            Vec::<String>::new()
        );

        // The 标题 box is what opens it, and the hit lands inside the title.
        let found = rows("chrome", ChipFilter { in_title: true, ..ChipFilter::default() });
        assert_eq!(stems(&found), vec!["b"]);
        assert!(found[0].preview_hits.is_empty());
        assert_eq!(lit(&found[0].meta, &found[0].meta_hits), vec!["chrome"]);

        // A kind is printed in Chinese while the column is English: `kind:图片` lights
        // up the label, `kind:image` finds its rows and lights up nothing.
        let found = rows("kind:图片", ChipFilter::default());
        assert_eq!(stems(&found), vec!["c"]);
        assert_eq!(lit(&found[0].meta, &found[0].meta_hits), vec!["图片"]);
        assert!(rows("kind:image", ChipFilter::default())[0].meta_hits.is_empty());

        // Two terms can cover the same letters: the row paints one block, not two.
        let found = rows("hell ello", ChipFilter::default());
        assert_eq!(found[0].preview_hits, vec![(0, 5), (6, 11)]);

        // A plain browse has nothing to light up.
        let found = index.query(None, None, &ChipFilter::default(), 10);
        assert!(found
            .iter()
            .all(|row| row.preview_hits.is_empty() && row.meta_hits.is_empty()));
    }

    /// A tombstone is how one machine asks another to drop a clip it may not delete
    /// itself. Two things have to hold for that to work: the row goes off every list
    /// at once, and its hash stops answering the capture path — otherwise copying that
    /// content again would be "already stored" and then show up nowhere.
    #[test]
    fn a_tombstoned_clip_is_off_the_list_and_off_the_hash_set() {
        let mut index = Index::default();
        index.insert(item("a", "local", 300));
        index.insert(item("b", "local", 200));
        index.insert(item("c", "other", 100));

        let hidden: HashSet<String> = ["b"].iter().map(|stem| stem.to_string()).collect();
        index.hide_many(&hidden);

        let visible = |index: &Index| {
            index
                .query(None, None, &ChipFilter::default(), 10)
                .into_iter()
                .map(|row| row.stem)
                .collect::<Vec<_>>()
        };

        assert_eq!(visible(&index), vec!["a", "c"]);
        assert!(!index.has_hash("hash-b"));

        // The machine that owns the row works from here, and it leaves a pinned clip
        // alone: a pin is a promise that this clip survives cleanup.
        assert_eq!(index.hidden_clips("local").len(), 1);
        index.set_pinned("b", true);
        assert!(index.hidden_clips("local").is_empty());
        index.set_pinned("b", false);

        // A marker somebody removed by hand is a clip that comes back.
        assert!(index.set_hidden("b", false));
        assert_eq!(visible(&index), vec!["a", "b", "c"]);
        assert!(index.has_hash("hash-b"));
    }

    /// Re-copying a clip has to find the copy already stored, and the newest one
    /// at that: that is the row a re-copy re-dates. A tombstoned copy does not
    /// answer for the content — the same visibility rule `has_hash` goes by — so
    /// the two can never disagree about whether a capture is a re-copy.
    #[test]
    fn newest_by_hash_answers_the_newest_visible_copy() {
        let mut index = Index::default();
        let mut oldest = item("c", "local", 100);
        oldest.hash = "shared".to_string();
        let mut newer = item("b", "other", 200);
        newer.hash = "shared".to_string();
        let mut newest = item("a", "local", 300);
        newest.hash = "shared".to_string();
        index.insert(oldest);
        index.insert(newer);
        index.insert(newest);

        assert_eq!(index.newest_by_hash("shared").unwrap().stem, "a");

        // The newest copy sits behind a tombstone: it does not count, and the
        // answer falls to the copy that can still be seen.
        let hidden: HashSet<String> = ["a"].iter().map(|stem| stem.to_string()).collect();
        index.hide_many(&hidden);
        assert_eq!(index.newest_by_hash("shared").unwrap().stem, "b");

        assert!(index.newest_by_hash("hash-x").is_none());
    }

    /// The instance strip and the per-instance filter are what the popup tabs
    /// are built on: one entry per machine, newest activity first, and a tab
    /// that lists only its own clips.
    #[test]
    fn machines_are_listed_once_newest_first() {
        let mut index = Index::default();
        index.insert(item("a1", "aaa", 100));
        index.insert(item("b1", "bbb", 300));
        index.insert(item("a2", "aaa", 200));

        let machines: Vec<String> = index.machines().into_iter().map(|(id, _)| id).collect();
        assert_eq!(machines, vec!["bbb".to_string(), "aaa".to_string()]);

        let mine: Vec<String> = index
            .query(Some("aaa"), None, &ChipFilter::default(), 10)
            .into_iter()
            .map(|summary| summary.stem)
            .collect();
        assert_eq!(mine, vec!["a2".to_string(), "a1".to_string()]);

        assert_eq!(
            index
                .query(None, None, &ChipFilter::default(), 10)
                .len(),
            3
        );
        assert!(index
            .query(Some("bbb"), Some("clip a"), &ChipFilter::default(), 10)
            .is_empty());
    }

    /// The two checkboxes beside the search box are scope, not filters: checked,
    /// a bare term also looks in the exe name and the window title. The row has to
    /// pass only its text — a row matching through a widened source is found, and
    /// a search can only get wider than it was. Qualified terms (`app:` `title:`)
    /// never needed the boxes and do not change under them.
    #[test]
    fn checked_boxes_widen_where_bare_terms_look() {
        let mut index = Index::default();
        index.insert(sourced("a", "local", 3_000, "text", "hello", "chrome.exe", "Inbox"));
        index.insert(sourced("b", "local", 2_000, "text", "world", "paint.exe", "untitled page"));
        // An image has no text at all: with a box checked its source is the only
        // place a bare term can find it.
        index.insert(sourced("c", "local", 1_000, "image", "", "code.exe", "chrome.exe — editor"));

        let stems = |needle: &str, chips: ChipFilter| -> Vec<String> {
            let needle = needle.to_ascii_lowercase();
            index
                .query(None, Some(&needle), &chips, 10)
                .into_iter()
                .map(|summary| summary.stem)
                .collect()
        };

        // Boxes off: `chrome` sits on two rows and must not be found — this is
        // the behaviour everything before the boxes had.
        assert_eq!(stems("chrome", ChipFilter::default()), Vec::<String>::new());

        // 应用 checked: bare terms reach the exe name…
        assert_eq!(
            stems(
                "chrome",
                ChipFilter {
                    in_app: true,
                    ..Default::default()
                }
            ),
            vec!["a"]
        );
        assert_eq!(
            stems(
                "paint",
                ChipFilter {
                    in_app: true,
                    ..Default::default()
                }
            ),
            vec!["b"]
        );

        // …标题 checked, instead: row a's title says Inbox, row c's says chrome —
        // the same word, found in a different place.
        assert_eq!(
            stems(
                "chrome",
                ChipFilter {
                    in_title: true,
                    ..Default::default()
                }
            ),
            vec!["c"]
        );
        assert_eq!(
            stems(
                "untitled",
                ChipFilter {
                    in_title: true,
                    ..Default::default()
                }
            ),
            vec!["b"]
        );

        // The two boxes are one OR over the places a term may live…
        assert_eq!(
            stems(
                "chrome",
                ChipFilter {
                    in_app: true,
                    in_title: true,
                    ..Default::default()
                }
            ),
            vec!["a", "c"]
        );
        // …and still an AND across terms: the second word has to hit somewhere too.
        assert_eq!(
            stems(
                "chrome editor",
                ChipFilter {
                    in_app: true,
                    in_title: true,
                    ..Default::default()
                }
            ),
            vec!["c"]
        );

        // The qualified spellings work exactly as before, boxes or no boxes.
        assert_eq!(stems("app:chrome", ChipFilter::default()), vec!["a"]);
        assert_eq!(stems("title:untitled", ChipFilter::default()), vec!["b"]);
    }

    /// The two menus are real filters, unlike the boxes: a kind or a time bound a
    /// row can fail, chips combine as two conditions, and they AND with whatever
    /// terms the box holds — a filter that cannot reach the rows a term matched
    /// only pretends to work.
    #[test]
    fn menu_chips_narrow_the_list() {
        let mut index = Index::default();
        index.insert(sourced("a", "local", 3_000, "text", "hello", "chrome.exe", "Inbox"));
        index.insert(sourced("b", "local", 2_000, "image", "", "paint.exe", "untitled"));
        index.insert(sourced("c", "local", 1_000, "text", "world", "chrome.exe", "Docs"));

        let stems = |chips: ChipFilter| -> Vec<String> {
            index
                .query(None, None, &chips, 10)
                .into_iter()
                .map(|summary| summary.stem)
                .collect()
        };

        assert_eq!(
            stems(ChipFilter {
                kind: Some(ClipKind::Image),
                ..Default::default()
            }),
            vec!["b"]
        );
        // Inclusive bound: the clip captured exactly at midnight is in.
        assert_eq!(
            stems(ChipFilter {
                since_ms: Some(2_000),
                ..Default::default()
            }),
            vec!["a", "b"]
        );
        // Two chips are two conditions, not two answers.
        assert_eq!(
            stems(ChipFilter {
                kind: Some(ClipKind::Image),
                since_ms: Some(2_500),
                ..Default::default()
            }),
            Vec::<String>::new()
        );

        // A filter also has to survive terms — and cut them down.
        let typed = |chips: ChipFilter| -> Vec<String> {
            index
                .query(None, Some("hello"), &chips, 10)
                .into_iter()
                .map(|summary| summary.stem)
                .collect()
        };
        assert_eq!(
            typed(ChipFilter {
                kind: Some(ClipKind::Text),
                ..Default::default()
            }),
            vec!["a"]
        );
        assert!(typed(ChipFilter {
            kind: Some(ClipKind::Image),
            ..Default::default()
        })
        .is_empty());
    }

    /// `insert_many` is the load path — one merge for a whole month instead of one
    /// shift per row — so it has to land the rows exactly where `insert` would,
    /// including two clips captured in the same millisecond.
    #[test]
    fn batch_insert_and_forget_match_one_at_a_time() {
        let batch = || {
            vec![
                item("a", "aaa", 100),
                item("b", "aaa", 300),
                item("c", "aaa", 200),
                item("d", "aaa", 200),
                item("e", "aaa", 400),
            ]
        };

        let mut one_at_a_time = Index::default();
        for entry in batch() {
            assert!(one_at_a_time.insert(entry));
        }

        let mut merged = Index::default();
        merged.insert_many(batch());

        fn order(index: &Index) -> Vec<String> {
            index
                .query(None, None, &ChipFilter::default(), 10)
                .into_iter()
                .map(|row| row.stem)
                .collect()
        }

        assert_eq!(order(&merged), order(&one_at_a_time));

        // A stem that is already known is skipped here too, which is what keeps a
        // reload of a machine's own month from doubling its rows.
        let mut again = Index::default();
        again.insert(item("a", "aaa", 100));
        again.insert_many(batch());
        assert_eq!(
            again
                .query(None, None, &ChipFilter::default(), 10)
                .len(),
            5
        );

        // And the batch forget takes exactly those rows back out, newest first.
        let stems: HashSet<String> = ["a", "c"]
            .iter()
            .map(|stem| stem.to_string())
            .collect();
        merged.forget_many(&stems);
        assert_eq!(order(&merged), vec!["e", "b", "d"]);
    }

    /// The rescan's backstop: a database the walk no longer sees loses its
    /// rows, stems and hashes — `forget_db` is this over one path. A database
    /// inside the set keeps everything, down to the hash another of its rows
    /// carries.
    #[test]
    fn retain_dbs_drops_everything_outside_the_set() {
        let mut index = Index::default();
        index.insert(item("a", "local", 300));
        index.insert(item("b", "local", 200));

        // The database the items carry: nothing goes.
        let keep: HashSet<PathBuf> = [PathBuf::from("C:/sync/clips.db")].into();
        assert_eq!(index.retain_dbs(&keep), 0);
        assert_eq!(index.query(None, None, &ChipFilter::default(), 10).len(), 2);

        // The walk no longer sees that database: both rows and their hashes go.
        assert_eq!(index.retain_dbs(&HashSet::<PathBuf>::new()), 2);
        assert!(index.query(None, None, &ChipFilter::default(), 10).is_empty());
        assert!(!index.has_hash("hash-a"));
    }

    /// `forget_db` is the inverse of `retain_dbs`: one path names what goes,
    /// every other database stays. Pinned here because delegating it to
    /// `retain_dbs` once inverted exactly that — each reload then wiped all
    /// the *other* databases out of the index, and the store tests caught it.
    #[test]
    fn forget_db_takes_one_database_out_and_leaves_the_rest() {
        let mut index = Index::default();
        index.insert(item("a", "local", 300));

        let record = ClipRecord {
            id: "z".to_string(),
            at: 400,
            machine: "local".to_string(),
            kind: "text".to_string(),
            hash: "hash-z".to_string(),
            text: Some("clip z".to_string()),
            length: 6,
            blob: None,
            app: String::new(),
            title: String::new(),
        };
        index.insert(ClipItem::from_record(
            &record,
            PathBuf::from("C:/sync/other.db"),
            "z".to_string(),
            false,
            "local",
            crate::settings::current_year(),
        ));

        // One database out, the other untouched, stems and hashes both ways.
        index.forget_db(std::path::Path::new("C:/sync/clips.db"));
        let listed: Vec<String> = index
            .query(None, None, &ChipFilter::default(), 10)
            .into_iter()
            .map(|row| row.stem)
            .collect();
        assert_eq!(listed, vec!["z"]);
        assert!(index.has_hash("hash-z"));
        assert!(!index.has_hash("hash-a"));

        // The reload path this serves: forget-then-insert brings the rows back.
        index.insert(item("a", "local", 300));
        assert_eq!(
            index.query(None, None, &ChipFilter::default(), 10).len(),
            2
        );
    }

    /// A row is one line tall, so the preview is the only place that can say a clip
    /// has more lines than the one it shows. Each case gets a look: one line,
    /// several, only blanks, and the over-long clip that keeps just its head inline.
    #[test]
    fn preview_marks_what_does_not_fit() {
        assert_eq!(build_preview(ClipKind::Text, "one line", false), "one line");
        assert_eq!(build_preview(ClipKind::Text, "a\nb", false), "[2 行] a");
        assert_eq!(
            build_preview(ClipKind::Text, "\n\nfirst\nsecond", false),
            "[4 行] first"
        );
        assert_eq!(build_preview(ClipKind::Text, "a\nb", true), "[多行] a");
        assert_eq!(build_preview(ClipKind::Text, "\n\n\n", false), "(多行空文本)");
        assert_eq!(build_preview(ClipKind::Text, "", false), "(空文本)");
        assert_eq!(build_preview(ClipKind::Image, "", false), "[图片]");
        assert_eq!(
            build_preview(ClipKind::Files, "C:\\a.txt\nC:\\b.txt", false),
            "[文件 x2] C:\\a.txt"
        );
    }

    /// The timestamp on a row has no year on purpose, which is only readable because
    /// the list is in time order. What must not happen is the other way round: a clip
    /// from a previous year keeping the short form, where `01-05` reads as five days
    /// ago rather than a year and a month.
    #[test]
    fn the_year_is_written_only_when_it_is_not_this_one() {
        const DAY: i64 = 24 * 60 * 60 * 1000;

        let now = crate::settings::now_ms();
        let this_year = crate::settings::current_year();
        let when = win::local_datetime(now);

        assert_eq!(
            format_when(now, this_year),
            format!(
                "{:02}-{:02} {:02}:{:02}",
                when.month, when.day, when.hour, when.minute
            )
        );

        // 400 days back is a previous calendar year whichever side of New Year this
        // happens to run on, and it is still the short form that has to change.
        let then = now - 400 * DAY;
        let when = win::local_datetime(then);
        assert!(when.year < this_year);

        assert_eq!(
            format_when(then, this_year),
            format!(
                "{}-{:02}-{:02} {:02}:{:02}",
                when.year, when.month, when.day, when.hour, when.minute
            )
        );
    }

    /// The popup rebuilds its tab strip only when `generation` moved, so it has to
    /// move on every change that can put a tab on screen or take one off — and
    /// nowhere else, or the strip would be rebuilt for nothing on every rescan.
    #[test]
    fn the_generation_moves_only_when_the_index_does() {
        let mut index = Index::default();
        assert_eq!(index.generation(), 0);

        assert!(index.insert(item("a", "mach1", 10)));
        let loaded = index.generation();
        assert!(loaded > 0);

        // A row already known changes nothing.
        assert!(!index.insert(item("a", "mach1", 10)));
        assert_eq!(index.generation(), loaded);

        // The same pin state is not a change; the other one is.
        assert!(index.set_pinned("a", false));
        assert_eq!(index.generation(), loaded);
        assert!(index.set_pinned("a", true));
        assert_ne!(index.generation(), loaded);

        // A hidden set that did not move is not one either.
        let shown = index.generation();
        index.apply_hidden_state(&HashSet::from(["a".to_string()]));
        assert_ne!(index.generation(), shown);
        let tombstoned = index.generation();
        index.apply_hidden_state(&HashSet::from(["a".to_string()]));
        assert_eq!(index.generation(), tombstoned);

        // And a batch remove only counts when it removes something.
        index.forget_many(&HashSet::from(["nobody".to_string()]));
        assert_eq!(index.generation(), tombstoned);
        index.forget_many(&HashSet::from(["a".to_string()]));
        assert_ne!(index.generation(), tombstoned);
    }
}
