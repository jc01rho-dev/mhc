//! The recall text store (pin `recall/text-store.ts`): note text on disk instead of in the heap of
//! every process. It lives in the memory repository's git dir as a set of immutable segments
//! (`text_segment`). Like the persisted BM25 terms it is a derived cache and never a source of truth:
//! it is not committed or synced, and a note it does not hold is read from git.
//!
//! Safety does not rest on the lock. Texts are addressed by git blob id, so whichever segment
//! answers, the text is the same one, and two processes that write at once only waste space. The lock
//! keeps many sessions that start together from each writing the whole corpus.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Error, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use super::bm25_persist::RecallTermErrorHandler;
use super::bm25_persist_gate::{is_recall_term_save_excluded, track_recall_term_save};
use super::text_segment::{
    Damage, FileIdentity, SEGMENT_SUFFIX, SegmentEntry, SegmentInput, SegmentWriter, TextSegment,
};
use crate::fs::resilient;
use crate::locks::{
    AcquireLockError, AcquireLockOptions, CreateLockRecordOptions, acquire_lock,
    create_lock_record, release_lock,
};
use crate::memfs::parse_memory_file;
use crate::search::query::normalize_text;

pub const RECALL_TEXT_STORE_NAME: &str = "omo-recall-text";
/// Bump with any change to `parse_memory_file` or `normalize_text`; the probe may not exercise it.
const TEXT_VERSION: u32 = 1;
const FINGERPRINT_PROBE: &str =
    "---\ndescription: \"Probe: İ \\\"q\\\"\"\n---\nÀ  B\n\tＡ 한글\u{3000}Σ\n";
/// A temp file this old belongs to a write whose process died before its rename.
const STALE_TEMP: Duration = Duration::from_secs(10 * 60);
/// How long a segment stays after newer ones hold every note it still serves. A process that loaded
/// its corpus just before keeps reading the old file.
pub(crate) const SEGMENT_GRACE: Duration = Duration::from_secs(60 * 60);
const LOCK_NAME: &str = "write.lock";
/// How long a file of another version of this store stays. Both versions can run side by side for
/// days, and each would otherwise remove what the other one reads.
const FOREIGN_SEGMENT: Duration = Duration::from_secs(7 * 24 * 60 * 60);

fn fingerprint() -> String {
    let (description, body) = parse_memory_file(FINGERPRINT_PROBE)
        .map(|parsed| (parsed.frontmatter.description, parsed.body))
        .unwrap_or_default();
    let normalized = normalize_text(&body);
    serde_json::json!([TEXT_VERSION, description, body, normalized]).to_string()
}

/// A file this version cannot use: a damaged one, or a segment of another version. It is not opened
/// again until another file takes the name.
struct Rejected {
    identity: FileIdentity,
    damaged: bool,
}

/// The new segment one write builds; the file is created by the first note added.
pub(crate) struct SegmentSink {
    dir: PathBuf,
    fingerprint: String,
    writer: Option<SegmentWriter>,
    written: HashSet<String>,
}

impl SegmentSink {
    pub(crate) fn add(&mut self, input: SegmentInput) -> std::io::Result<()> {
        if !self.written.insert(input.oid.clone()) {
            return Ok(());
        }
        let writer = match &mut self.writer {
            Some(writer) => writer,
            None => self
                .writer
                .insert(SegmentWriter::create(&self.dir, &self.fingerprint)?),
        };
        writer.add(input)
    }
}

pub(crate) struct RecallTextStore {
    repo_dir: PathBuf,
    dir: PathBuf,
    fingerprint: String,
    segments: BTreeMap<String, Arc<TextSegment>>,
    rejected: HashMap<String, Rejected>,
    on_error: RecallTermErrorHandler,
}

impl RecallTextStore {
    /// `None` when `.git` is not a directory (a worktree or submodule checkout).
    pub(crate) fn open(repo_dir: &Path, on_error: RecallTermErrorHandler) -> Option<Self> {
        let git_dir = repo_dir.join(".git");
        if !resilient::metadata(&git_dir).is_ok_and(|metadata| metadata.is_dir()) {
            return None;
        }
        Some(Self {
            repo_dir: repo_dir.to_path_buf(),
            dir: git_dir.join(RECALL_TEXT_STORE_NAME),
            fingerprint: fingerprint(),
            segments: BTreeMap::new(),
            rejected: HashMap::new(),
            on_error,
        })
    }

    pub(crate) fn repo_dir(&self) -> &Path {
        &self.repo_dir
    }

    /// True once a read failed: the notes that read from here have to be loaded again.
    pub(crate) fn is_damaged(&self) -> bool {
        self.segments
            .values()
            .any(|segment| segment.damage().is_some())
    }

    /// Where the note's text is: in the newest file that holds it, because an older one that a newer
    /// one covers is what a later write removes.
    pub(crate) fn find(&self, oid: &str) -> Option<(Arc<TextSegment>, Arc<SegmentEntry>)> {
        self.segments
            .values()
            .filter(|segment| segment.damage().is_none())
            .filter_map(|segment| segment.entries.get(oid).map(|entry| (segment, entry)))
            .max_by_key(|(segment, _)| segment.modified())
            .map(|(segment, entry)| (Arc::clone(segment), Arc::clone(entry)))
    }

    /// Whether `segment` is still served; it may have been removed since its text was found.
    pub(crate) fn serves(&self, segment: &Arc<TextSegment>) -> bool {
        self.segments
            .values()
            .any(|held| Arc::ptr_eq(held, segment) && held.damage().is_none())
    }

    /// Follows the segments other processes wrote and removed. What cannot be read here is reported,
    /// and its notes come from git. A lost segment is opened again, because the refusal may have been
    /// a passing one.
    pub(crate) fn refresh(&mut self) {
        let names = self.names();
        // A refusal is of one file and ends with it, whoever removed it. The next file under this
        // name can have the same identity.
        self.rejected.retain(|name, _| names.contains(name));
        let mut segments = BTreeMap::new();
        for name in names {
            if !name.ends_with(SEGMENT_SUFFIX) {
                continue;
            }
            let known = self.segments.get(&name).cloned();
            if let Some(known) = &known
                && known.damage() == Some(Damage::Changed)
            {
                let rejected = Rejected {
                    identity: known.identity(),
                    damaged: true,
                };
                self.rejected.insert(name.clone(), rejected);
            }
            let segment = match known {
                Some(known) if known.damage().is_none() => Some(known),
                _ => self.open_segment(&name),
            };
            if let Some(segment) = segment {
                segments.insert(name, segment);
            }
        }
        self.segments = segments;
    }

    /// Writes what `fill` adds, together with the live text of segments that hold mostly dead text,
    /// as one new segment. `fill` runs under the lock and after a refresh, so it can skip what another
    /// process just wrote. `Ok(false)` when another process holds the lock or a restore replaces the
    /// repository.
    pub(crate) fn write(
        &mut self,
        live: &HashSet<String>,
        wait_ms: u64,
        fill: impl FnOnce(&Self, &mut SegmentSink) -> std::io::Result<()>,
    ) -> std::io::Result<bool> {
        // Tracked before the check, so a restore that starts in between waits for this write.
        let _tracked = track_recall_term_save(&self.repo_dir);
        if is_recall_term_save_excluded(&self.repo_dir) {
            return Ok(false);
        }
        resilient::create_dir_all(&self.dir)?;
        let lock = self.dir.join(LOCK_NAME);
        let record = create_lock_record("recall-text", CreateLockRecordOptions::default())
            .map_err(Error::other)?;
        let options = AcquireLockOptions {
            wait_timeout_ms: Some(wait_ms),
            retry_delay_ms: Some(100),
            cancellation: None,
        };
        match acquire_lock(&lock, &record, &options) {
            Ok(()) => {}
            Err(AcquireLockError::Contention(_)) => {
                // The holder may have published what this process is missing while it waited.
                self.refresh();
                return Ok(false);
            }
            Err(error) => return Err(Error::other(error)),
        }
        let written = self.write_locked(live, fill);
        if let Err(error) = release_lock(&lock, &record) {
            (self.on_error)(&error);
        }
        written
    }

    fn write_locked(
        &mut self,
        live: &HashSet<String>,
        fill: impl FnOnce(&Self, &mut SegmentSink) -> std::io::Result<()>,
    ) -> std::io::Result<bool> {
        self.refresh();
        self.remove_stale(live);
        let mut sink = SegmentSink {
            dir: self.dir.clone(),
            fingerprint: self.fingerprint.clone(),
            writer: None,
            written: HashSet::new(),
        };
        fill(self, &mut sink)?;
        // Only a write that has something new also compacts; otherwise there is nothing to carry the
        // text into.
        if sink.writer.is_some() {
            for (segment, entry) in self.sparse_texts(live) {
                // A text that cannot be carried over is read from git; the new notes are published
                // either way.
                match segment.input(&entry) {
                    Ok(input) => sink.add(input)?,
                    Err(error) => (self.on_error)(&error),
                }
            }
        }
        if is_recall_term_save_excluded(&self.repo_dir) {
            return Ok(false);
        }
        if let Some(writer) = sink.writer.take() {
            writer.finish()?;
        }
        self.refresh();
        Ok(true)
    }

    /// The live texts of every segment that serves less than half of the text it holds, without the
    /// ones a fuller segment holds too.
    fn sparse_texts(&self, live: &HashSet<String>) -> Vec<(Arc<TextSegment>, Arc<SegmentEntry>)> {
        let mut sparse = Vec::new();
        let mut full: HashSet<&str> = HashSet::new();
        for segment in self.segments.values() {
            let total: u64 = segment.entries.values().map(|entry| entry.bytes()).sum();
            let kept: Vec<&Arc<SegmentEntry>> = segment
                .entries
                .values()
                .filter(|entry| live.contains(&entry.oid))
                .collect();
            let kept_bytes: u64 = kept.iter().map(|entry| entry.bytes()).sum();
            if kept_bytes * 2 < total {
                sparse.extend(
                    kept.into_iter()
                        .map(|entry| (Arc::clone(segment), Arc::clone(entry))),
                );
            } else {
                full.extend(kept.into_iter().map(|entry| entry.oid.as_str()));
            }
        }
        sparse.retain(|(_, entry)| !full.contains(entry.oid.as_str()));
        sparse
    }

    /// Whether a write would remove files. It looks without the lock; the write looks again under it.
    pub(crate) fn has_stale(&self, live: &HashSet<String>) -> bool {
        !self.stale_names(live).is_empty()
    }

    fn remove_stale(&mut self, live: &HashSet<String>) {
        for name in self.stale_names(live) {
            self.remove(&name);
            self.segments.remove(&name);
        }
    }

    /// The temp files of dead writes, and segments whose live notes newer segments have held for a while.
    fn stale_names(&self, live: &HashSet<String>) -> Vec<String> {
        let now = SystemTime::now();
        let mut ages: HashMap<String, Duration> = HashMap::new();
        let mut stale: Vec<String> = Vec::new();
        for name in self.names() {
            let Ok(metadata) = resilient::metadata(&self.dir.join(&name)) else {
                continue;
            };
            let age = metadata
                .modified()
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .unwrap_or_default();
            let useless = self.rejected.get(&name).is_some_and(|rejected| {
                rejected.identity == FileIdentity::of(&metadata)
                    && (rejected.damaged || age > FOREIGN_SEGMENT)
            });
            if useless || (name.ends_with(".tmp") && age > STALE_TEMP) {
                stale.push(name.clone());
            }
            ages.insert(name, age);
        }
        let age_of = |name: &String| ages.get(name).copied().unwrap_or_default();
        let mut settled: Vec<(String, Arc<TextSegment>)> = self
            .segments
            .iter()
            .filter(|(name, _)| age_of(name) > SEGMENT_GRACE)
            .map(|(name, segment)| (name.clone(), Arc::clone(segment)))
            .collect();
        settled.sort_by_key(|(name, _)| age_of(name));
        let mut covered: HashSet<String> = HashSet::new();
        for (name, segment) in settled {
            let serves: Vec<&String> = segment
                .entries
                .keys()
                .filter(|oid| live.contains(*oid) && !covered.contains(*oid))
                .collect();
            if serves.is_empty() {
                stale.push(name);
            }
            covered.extend(serves.into_iter().cloned());
        }
        stale
    }

    /// Windows refuses while a reader has the file open, and a read-only disk always; the next write
    /// tries again.
    fn remove(&mut self, name: &str) {
        match resilient::remove_file(&self.dir.join(name)) {
            Err(error) if error.kind() != ErrorKind::NotFound => (self.on_error)(&error),
            _ => {
                self.rejected.remove(name);
            }
        }
    }

    fn open_segment(&mut self, name: &str) -> Option<Arc<TextSegment>> {
        let path = self.dir.join(name);
        if let Some(rejected) = self.rejected.get(name)
            && resilient::metadata(&path)
                .is_ok_and(|metadata| FileIdentity::of(&metadata) == rejected.identity)
        {
            return None;
        }
        match TextSegment::open(&path, &self.fingerprint) {
            Ok((identity, segment)) => {
                if segment.is_none() {
                    let rejected = Rejected {
                        identity,
                        damaged: false,
                    };
                    self.rejected.insert(name.to_string(), rejected);
                } else {
                    self.rejected.remove(name);
                }
                segment.map(Arc::new)
            }
            Err(error) => {
                if error.kind() != ErrorKind::NotFound {
                    (self.on_error)(&error);
                }
                None
            }
        }
    }

    fn names(&self) -> Vec<String> {
        match resilient::read_dir_names(&self.dir) {
            Ok(names) => names,
            Err(error) => {
                if error.kind() != ErrorKind::NotFound {
                    (self.on_error)(&error);
                }
                Vec::new()
            }
        }
    }
}

#[cfg(test)]
#[path = "text_store_tests.rs"]
mod tests;
