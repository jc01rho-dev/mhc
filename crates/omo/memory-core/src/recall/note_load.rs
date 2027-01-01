//! Loads the notes of one revision so that their text can stay out of the heap (pin
//! `recall/note-load.ts`): from the text store when it holds a blob, from git otherwise, and into the
//! store once the heap holds more than a small memory's worth.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use super::bm25_persist::RecallTermErrorHandler;
use super::note::{NoteText, StoredNoteText, TextOrigin};
use super::provider::{LoadedBlobs, RecallDocument, parse_recall_document};
use super::text_segment::{SegmentEntry, SegmentInput, TextSegment};
use super::text_store::{RecallTextStore, SegmentSink};
use crate::git::{GitError, GitMemoryRepo, GitTreeBlobEntry};
use crate::memfs::parse_memory_file;

/// UTF-16 units of note text a process keeps in its heap per repository; a smaller memory never uses
/// the disk.
pub(crate) const MAX_HEAP_TEXT_UNITS: usize = 4 * 1024 * 1024;
/// Notes read from git at once while the store is filled.
const FILL_BATCH: usize = 256;
/// How long a session waits for another one that is already writing the same corpus.
pub(crate) const FILL_WAIT_MS: u64 = 20_000;

/// The notes of one repository with their text in the store.
pub(crate) struct NoteTexts {
    store: RecallTextStore,
    origin: Arc<TextOrigin>,
    max_heap_units: usize,
    fill_wait_ms: u64,
}

impl NoteTexts {
    /// `None` when the repository's git dir cannot hold a store.
    pub(crate) fn open(
        repo: &GitMemoryRepo,
        on_error: RecallTermErrorHandler,
        max_heap_units: usize,
        fill_wait_ms: u64,
    ) -> Option<Self> {
        let store = RecallTextStore::open(&repo.dir, Arc::clone(&on_error))?;
        Some(Self {
            store,
            origin: Arc::new(TextOrigin {
                repo: repo.clone(),
                on_error,
            }),
            max_heap_units,
            fill_wait_ms,
        })
    }

    pub(crate) fn dir(&self) -> &Path {
        self.store.repo_dir()
    }

    /// True once a read failed: the corpus has to be loaded again.
    pub(crate) fn is_damaged(&self) -> bool {
        self.store.is_damaged()
    }

    /// Every note leaves here with a text that can be read. A store that cannot be written leaves the
    /// text in the heap.
    pub(crate) fn load(
        &mut self,
        repo: &GitMemoryRepo,
        entries: &[GitTreeBlobEntry],
        previous: &LoadedBlobs,
    ) -> Result<LoadedBlobs, GitError> {
        let live: HashSet<String> = entries.iter().map(|entry| entry.oid.clone()).collect();
        self.store.refresh();
        // A memory whose notes are all stored writes nothing, and only a write removes what earlier
        // revisions left behind. Without this those files stayed on the disk and in the index of
        // every session. It never waits for the lock.
        if self.store.has_stale(&live) {
            let _ = self.write(&live, 0, |_, _| Ok(()));
        }
        // Read until the notes are known to be a small memory, which stays in the heap, or a large
        // one, which never may.
        let oids = missing(&self.store, entries, previous);
        let mut blobs = BTreeMap::new();
        let mut read_units = 0;
        for batch in oids.chunks(FILL_BATCH) {
            if read_units > self.max_heap_units {
                break;
            }
            for (oid, content) in repo.read_blobs(batch)? {
                read_units += content.encode_utf16().count();
                blobs.insert(oid, content);
            }
        }
        // Also when only the last batch passed the limit: this is the write that waits for a session
        // already writing the notes.
        if read_units > self.max_heap_units {
            drop(blobs);
            self.write(&live, self.fill_wait_ms, |store, sink| {
                for batch in missing(store, entries, previous).chunks(FILL_BATCH) {
                    for (oid, content) in repo.read_blobs(batch).map_err(std::io::Error::other)? {
                        let parsed = parse_memory_file(&content).ok();
                        let text = parsed.as_ref().map(|parsed| {
                            (
                                parsed.frontmatter.description.as_str(),
                                parsed.body.as_str(),
                            )
                        });
                        sink.add(SegmentInput::new(oid, text))?;
                    }
                }
                Ok(())
            });
            blobs = repo.read_blobs(&missing(&self.store, entries, previous))?;
        }

        let mut loaded = self.assemble(repo, entries, previous, &blobs)?;

        let heap_units: usize = loaded
            .values()
            .filter_map(|(_, document)| document.as_ref())
            .map(|document| document.body.heap_utf16_units())
            .sum();
        if heap_units > self.max_heap_units {
            self.write(&live, 0, |store, sink| add_heap_notes(store, sink, &loaded));
        }

        // The write above may have stored the notes in the heap, removed a segment whose notes a
        // newer one covers, or found a segment that another search saw fail.
        let mut orphans = Vec::new();
        for (oid, document) in loaded.values_mut() {
            let Some(document) = document else {
                continue;
            };
            let stored = document.body.stored();
            match self.store.find(oid) {
                // Also moves a note off an older file that a newer one covers.
                Some((segment, text))
                    if stored.is_none_or(|stored| !Arc::ptr_eq(&stored.segment, &segment)) =>
                {
                    document.body = self.stored_text(segment, text);
                }
                None if stored.is_some() => orphans.push(oid.clone()),
                Some(_) | None => {}
            }
        }
        if !orphans.is_empty() {
            let bodies = self.origin.bodies_from_git(&orphans);
            for (oid, document) in loaded.values_mut() {
                if let (Some(document), Some(body)) = (document, bodies.get(oid.as_str())) {
                    document.body = NoteText::from(body.as_str());
                }
            }
        }
        Ok(loaded)
    }

    /// The document of every entry: from `previous`, the store, or `blobs`. A segment another session
    /// found damaged after `blobs` was read leaves its notes in none of them, so git is asked for those.
    pub(super) fn assemble(
        &self,
        repo: &GitMemoryRepo,
        entries: &[GitTreeBlobEntry],
        previous: &LoadedBlobs,
        blobs: &BTreeMap<String, String>,
    ) -> Result<LoadedBlobs, GitError> {
        let mut loaded = LoadedBlobs::new();
        let mut unread = Vec::new();
        for entry in entries {
            let document = match reused(&self.store, entry, previous) {
                Some(document) => document.clone(),
                None => match self.store.find(&entry.oid) {
                    Some((segment, text)) => {
                        text.description.clone().map(|description| RecallDocument {
                            path: entry.path.clone(),
                            description,
                            body: self.stored_text(segment, text),
                        })
                    }
                    None => match blobs.get(&entry.oid) {
                        Some(content) => parse_recall_document(&entry.path, content),
                        None => {
                            unread.push(entry);
                            continue;
                        }
                    },
                },
            };
            loaded.insert(entry.path.clone(), (entry.oid.clone(), document));
        }
        let oids: Vec<String> = unread.iter().map(|entry| entry.oid.clone()).collect();
        let late = repo.read_blobs(&oids)?;
        for entry in unread {
            let content = late
                .get(&entry.oid)
                .ok_or_else(|| missing_blob(&entry.oid, &entry.path))?;
            let document = parse_recall_document(&entry.path, content);
            loaded.insert(entry.path.clone(), (entry.oid.clone(), document));
        }
        Ok(loaded)
    }

    fn stored_text(&self, segment: Arc<TextSegment>, entry: Arc<SegmentEntry>) -> NoteText {
        NoteText::from_stored(StoredNoteText {
            segment,
            entry,
            origin: Arc::clone(&self.origin),
        })
    }

    fn write(
        &mut self,
        live: &HashSet<String>,
        wait_ms: u64,
        fill: impl FnOnce(&RecallTextStore, &mut SegmentSink) -> std::io::Result<()>,
    ) {
        if let Err(error) = self.store.write(live, wait_ms, fill) {
            (self.origin.on_error)(&error);
        }
    }
}

/// The document `previous` holds for this blob, unless its text is no longer served.
fn reused<'a>(
    store: &RecallTextStore,
    entry: &GitTreeBlobEntry,
    previous: &'a LoadedBlobs,
) -> Option<&'a Option<RecallDocument>> {
    let (oid, document) = previous.get(&entry.path)?;
    if oid != &entry.oid {
        return None;
    }
    let stored = document
        .as_ref()
        .and_then(|document| document.body.stored());
    match stored {
        Some(stored) if !store.serves(&stored.segment) => None,
        _ => Some(document),
    }
}

/// The blobs neither `previous` nor the store holds, each once.
fn missing(
    store: &RecallTextStore,
    entries: &[GitTreeBlobEntry],
    previous: &LoadedBlobs,
) -> Vec<String> {
    let mut seen = HashSet::new();
    entries
        .iter()
        .filter(|entry| {
            reused(store, entry, previous).is_none() && store.find(&entry.oid).is_none()
        })
        .filter(|entry| seen.insert(entry.oid.as_str()))
        .map(|entry| entry.oid.clone())
        .collect()
}

fn add_heap_notes(
    store: &RecallTextStore,
    sink: &mut SegmentSink,
    loaded: &LoadedBlobs,
) -> std::io::Result<()> {
    for (oid, document) in loaded.values() {
        let Some(document) = document else {
            continue;
        };
        if document.body.is_on_disk() || store.find(oid).is_some() {
            continue;
        }
        let body = document.body.read();
        let text = (document.description.as_str(), body.as_ref());
        sink.add(SegmentInput::new(oid.clone(), Some(text)))?;
    }
    Ok(())
}

fn missing_blob(oid: &str, path: &str) -> GitError {
    GitError::Other(format!("git cat-file did not return blob {oid} for {path}"))
}
