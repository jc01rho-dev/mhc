//! The body of one recalled note: in the heap, or read from the on-disk text store when a search
//! asks for it (pin `recall/note.ts`). Git is the source of truth: a read the store cannot answer is
//! answered from the note's blob, so a removed or damaged file never changes a result.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use super::bm25::DocumentKey;
use super::bm25_persist::RecallTermErrorHandler;
use super::text_segment::{SegmentEntry, TextSegment};
use crate::git::GitMemoryRepo;
use crate::memfs::parse_memory_file;

/// Where stored notes are read from again, and who is told when a file failed.
pub(crate) struct TextOrigin {
    pub(crate) repo: GitMemoryRepo,
    pub(crate) on_error: RecallTermErrorHandler,
}

impl TextOrigin {
    /// The bodies of `oids` read from git in one process; a blob that cannot be read is reported.
    pub(crate) fn bodies_from_git(&self, oids: &[String]) -> BTreeMap<String, String> {
        match self.repo.read_blobs(oids) {
            Ok(blobs) => blobs
                .into_iter()
                .filter_map(|(oid, content)| {
                    parse_memory_file(&content)
                        .ok()
                        .map(|parsed| (oid, parsed.body))
                })
                .collect(),
            Err(error) => {
                (self.on_error)(&std::io::Error::other(error));
                BTreeMap::new()
            }
        }
    }
}

/// A note's text in the on-disk store.
pub(crate) struct StoredNoteText {
    pub(crate) segment: Arc<TextSegment>,
    pub(crate) entry: Arc<SegmentEntry>,
    pub(crate) origin: Arc<TextOrigin>,
}

impl StoredNoteText {
    fn body(&self) -> String {
        match self.segment.read_body(&self.entry) {
            Ok(body) => body,
            Err(error) => {
                (self.origin.on_error)(&error);
                self.origin
                    .bodies_from_git(std::slice::from_ref(&self.entry.oid))
                    .remove(&self.entry.oid)
                    .unwrap_or_default()
            }
        }
    }
}

/// A note's body. Cloning never copies the text.
#[derive(Clone)]
pub struct NoteText(Text);

#[derive(Clone)]
enum Text {
    Heap(Arc<str>),
    Stored(Arc<StoredNoteText>),
}

impl NoteText {
    pub(crate) fn from_stored(stored: StoredNoteText) -> Self {
        Self(Text::Stored(Arc::new(stored)))
    }

    /// The body; a stored one is read from disk on every call, so read it once per use.
    pub fn read(&self) -> Cow<'_, str> {
        match &self.0 {
            Text::Heap(body) => Cow::Borrowed(body),
            Text::Stored(stored) => Cow::Owned(stored.body()),
        }
    }

    pub fn is_on_disk(&self) -> bool {
        matches!(self.0, Text::Stored(_))
    }

    pub(crate) fn stored(&self) -> Option<&StoredNoteText> {
        match &self.0 {
            Text::Heap(_) => None,
            Text::Stored(stored) => Some(stored),
        }
    }

    /// SHA-1 of the text the BM25 terms are made from, when it is known without reading the body.
    pub(crate) fn stored_key(&self) -> Option<DocumentKey> {
        self.stored().map(|stored| stored.entry.text_key)
    }

    /// UTF-16 units of text this note keeps in the heap.
    pub(crate) fn heap_utf16_units(&self) -> usize {
        match &self.0 {
            Text::Heap(body) => body.encode_utf16().count(),
            Text::Stored(_) => 0,
        }
    }
}

impl Default for NoteText {
    fn default() -> Self {
        Self::from(String::new())
    }
}

impl From<String> for NoteText {
    fn from(body: String) -> Self {
        Self(Text::Heap(body.into()))
    }
}

impl From<&str> for NoteText {
    fn from(body: &str) -> Self {
        Self(Text::Heap(body.into()))
    }
}

impl PartialEq for NoteText {
    fn eq(&self, other: &Self) -> bool {
        // One blob has one body. Two blobs may too: the id covers the frontmatter.
        if let (Text::Stored(left), Text::Stored(right)) = (&self.0, &other.0)
            && left.entry.oid == right.entry.oid
        {
            return true;
        }
        self.read() == other.read()
    }
}

impl Eq for NoteText {}

impl fmt::Debug for NoteText {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Text::Heap(body) => fmt::Debug::fmt(body, formatter),
            Text::Stored(stored) => write!(formatter, "Stored({})", stored.entry.oid),
        }
    }
}
