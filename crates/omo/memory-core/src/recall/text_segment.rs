//! One immutable file of the recall text store (pin `recall/text-segment.ts`): the bodies and
//! normalized texts of a set of notes, addressed by git blob id. It is written once under a temporary
//! name, synced, and renamed to a name derived from its own index, so a reader sees a complete file or
//! none, and a name never changes its content.
//!
//! Layout: magic and version (8 bytes); chunks, each the normalized texts of some notes followed by
//! their bodies, all UTF-8; the index as JSON; a footer with the index offset, its length and its
//! SHA-1. Normalized texts sit next to each other because a search reads all of them and a body is
//! read for a returned note only.

use std::collections::{HashMap, HashSet};
use std::fs::{File, Metadata};
use std::io::{Error, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use super::bm25::{DocumentKey, sha1_digest};
use crate::fs::resilient;
use crate::search::query::normalize_text;

pub(crate) const SEGMENT_SUFFIX: &str = ".seg";
const MAGIC: u32 = 0x5854_524f;
const FORMAT_VERSION: u32 = 1;
const HEADER_BYTES: u64 = 8;
const FOOTER_BYTES: u64 = 40;
/// Text buffered before a chunk is written, and the largest single read of a scan that holds more
/// than one note.
const CHUNK_BYTES: u64 = 4 * 1024 * 1024;

/// The record of one blob: its parsed text, or the fact that it is not a valid memory file.
pub(crate) struct SegmentInput {
    pub(crate) oid: String,
    description: Option<String>,
    text_key: DocumentKey,
    body: Vec<u8>,
    haystack: Vec<u8>,
}

impl SegmentInput {
    /// `parsed` is `(description, body)`; `None` records an invalid blob so it is not read again.
    pub(crate) fn new(oid: String, parsed: Option<(&str, &str)>) -> Self {
        let Some((description, body)) = parsed else {
            return Self {
                oid,
                description: None,
                text_key: DocumentKey::default(),
                body: Vec::new(),
                haystack: Vec::new(),
            };
        };
        let text = format!("{description}\n{body}");
        Self {
            oid,
            description: Some(description.to_string()),
            text_key: sha1_digest(text.as_bytes()),
            body: body.as_bytes().to_vec(),
            haystack: normalize_text(&text).into_bytes(),
        }
    }
}

/// oid, description, text key, haystack offset and length, body offset and length, haystack CRC-32.
#[derive(Serialize, Deserialize)]
struct IndexRow(String, Option<String>, DocumentKey, u64, u64, u64, u64, u32);

#[derive(Serialize, Deserialize)]
struct SegmentIndex {
    fingerprint: String,
    rows: Vec<IndexRow>,
}

/// Where one note's text is in its segment.
pub(crate) struct SegmentEntry {
    pub(crate) oid: String,
    pub(crate) description: Option<String>,
    pub(crate) text_key: DocumentKey,
    haystack_offset: u64,
    haystack_bytes: u64,
    body_offset: u64,
    body_bytes: u64,
    checksum: u32,
}

impl SegmentEntry {
    pub(crate) fn bytes(&self) -> u64 {
        self.haystack_bytes + self.body_bytes
    }
}

/// `Changed`: the file answered with other bytes than were written. `Unreadable`: the system
/// refused, which says nothing about the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Damage {
    Unreadable,
    Changed,
}

/// Two files under one name have different identities; so do a file and the same file after a write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileIdentity {
    inode: u64,
    length: u64,
    modified: Option<SystemTime>,
}

impl FileIdentity {
    pub(crate) fn of(metadata: &Metadata) -> Self {
        #[cfg(unix)]
        let inode = std::os::unix::fs::MetadataExt::ino(metadata);
        #[cfg(not(unix))]
        let inode = 0;
        Self {
            inode,
            length: metadata.len(),
            modified: metadata.modified().ok(),
        }
    }
}

struct SegmentState {
    identity: FileIdentity,
    damage: Option<Damage>,
    /// Offset and length of the haystacks whose checksum held since the file was last seen
    /// modified. The length keeps an empty one apart from the text that starts where it does.
    verified: HashSet<(u64, u64)>,
}

pub(crate) struct TextSegment {
    path: PathBuf,
    pub(crate) entries: HashMap<String, Arc<SegmentEntry>>,
    state: Mutex<SegmentState>,
}

impl TextSegment {
    /// The segment, or only the file's identity when it is not a complete segment written with this
    /// fingerprint.
    pub(crate) fn open(
        path: &Path,
        fingerprint: &str,
    ) -> std::io::Result<(FileIdentity, Option<Self>)> {
        let mut file = File::open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(Error::other(format!(
                "recall text segment {}: not a regular file",
                path.display()
            )));
        }
        let identity = FileIdentity::of(&metadata);
        let index = read_index(&mut file, metadata.len())?;
        let Some(index) = index.filter(|index| index.fingerprint == fingerprint) else {
            return Ok((identity, None));
        };
        let entries = index
            .rows
            .into_iter()
            .map(
                |IndexRow(
                    oid,
                    description,
                    text_key,
                    haystack_offset,
                    haystack_bytes,
                    body_offset,
                    body_bytes,
                    checksum,
                )| {
                    let entry = SegmentEntry {
                        oid: oid.clone(),
                        description,
                        text_key,
                        haystack_offset,
                        haystack_bytes,
                        body_offset,
                        body_bytes,
                        checksum,
                    };
                    (oid, Arc::new(entry))
                },
            )
            .collect();
        let segment = Self {
            path: path.to_path_buf(),
            entries,
            state: Mutex::new(SegmentState {
                identity,
                damage: None,
                verified: HashSet::new(),
            }),
        };
        Ok((identity, Some(segment)))
    }

    fn state(&self) -> MutexGuard<'_, SegmentState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn damage(&self) -> Option<Damage> {
        self.state().damage
    }

    pub(crate) fn identity(&self) -> FileIdentity {
        self.state().identity
    }

    pub(crate) fn modified(&self) -> Option<SystemTime> {
        self.state().identity.modified
    }

    fn changed(&self, reason: &str) -> Error {
        self.state().damage = Some(Damage::Changed);
        Error::new(
            ErrorKind::InvalidData,
            format!("recall text segment {}: {reason}", self.path.display()),
        )
    }

    fn unreadable(&self, cause: &Error) -> Error {
        self.state().damage.get_or_insert(Damage::Unreadable);
        Error::new(
            cause.kind(),
            format!(
                "recall text segment {}: cannot be read: {cause}",
                self.path.display()
            ),
        )
    }

    // The file is opened per use, not held open: a held handle keeps Windows from removing the
    // repository, and the name guarantees that a file opened again was written with the same content.
    fn open_file(&self) -> std::io::Result<File> {
        let file = File::open(&self.path).map_err(|error| self.unreadable(&error))?;
        let metadata = file.metadata().map_err(|error| self.unreadable(&error))?;
        let identity = FileIdentity::of(&metadata);
        let mut state = self.state();
        if state.identity != identity {
            state.identity = identity;
            state.verified.clear();
        }
        Ok(file)
    }

    fn fill(&self, file: &mut File, target: &mut [u8], position: u64) -> std::io::Result<()> {
        file.seek(SeekFrom::Start(position))
            .and_then(|_| file.read_exact(target))
            .map_err(|error| {
                if error.kind() == ErrorKind::UnexpectedEof {
                    self.changed("it ends early")
                } else {
                    self.unreadable(&error)
                }
            })
    }

    fn read(&self, position: u64, length: u64) -> std::io::Result<Vec<u8>> {
        let length = usize::try_from(length).map_err(|_| self.changed("a length is too large"))?;
        let mut target = vec![0u8; length];
        if length > 0 {
            let mut file = self.open_file()?;
            self.fill(&mut file, &mut target, position)?;
        }
        Ok(target)
    }

    /// The body, checked against the key of the text it was written from.
    pub(crate) fn read_body(&self, entry: &SegmentEntry) -> std::io::Result<String> {
        let body = String::from_utf8(self.read(entry.body_offset, entry.body_bytes)?)
            .map_err(|_| self.changed("a body is not UTF-8"))?;
        let description = entry.description.as_deref().unwrap_or_default();
        let text = format!("{description}\n{body}");
        if entry.description.is_some() && sha1_digest(text.as_bytes()) != entry.text_key {
            return Err(self.changed("a body does not match"));
        }
        Ok(body)
    }

    /// The record as the writer takes it, to carry a live note into a new segment. Checked, so that a
    /// damaged text is never carried on as a good one.
    pub(crate) fn input(&self, entry: &SegmentEntry) -> std::io::Result<SegmentInput> {
        let body = match &entry.description {
            Some(_) => self.read_body(entry)?,
            None => String::new(),
        };
        let haystack = self.read(entry.haystack_offset, entry.haystack_bytes)?;
        self.verify(entry, &haystack)?;
        Ok(SegmentInput {
            oid: entry.oid.clone(),
            description: entry.description.clone(),
            text_key: entry.text_key,
            body: body.into_bytes(),
            haystack,
        })
    }

    /// Each text is checked once per file: checking all of them on every search would cost as much
    /// as the search.
    fn verify(&self, entry: &SegmentEntry, haystack: &[u8]) -> std::io::Result<()> {
        let key = (entry.haystack_offset, entry.haystack_bytes);
        if self.state().verified.contains(&key) {
            return Ok(());
        }
        if crc32(haystack) != entry.checksum {
            return Err(self.changed("a normalized text does not match"));
        }
        self.state().verified.insert(key);
        Ok(())
    }

    /// Visits the normalized text of every item in file order, a few large reads for a whole corpus.
    /// `items` is left in the order visited, so after an error the unvisited ones are its tail.
    pub(crate) fn scan(
        &self,
        items: &mut [(usize, Arc<SegmentEntry>)],
        visit: &mut dyn FnMut(usize, &str),
    ) -> std::io::Result<()> {
        items.sort_by_key(|(_, entry)| entry.haystack_offset);
        let mut file = self.open_file()?;
        let mut window: Vec<u8> = Vec::new();
        let mut first = 0;
        while first < items.len() {
            let start = items[first].1.haystack_offset;
            let mut next = first;
            let mut end = start;
            while let Some((_, entry)) = items.get(next) {
                let entry_end = entry.haystack_offset + entry.haystack_bytes;
                if next > first && entry_end - start > CHUNK_BYTES {
                    break;
                }
                end = end.max(entry_end);
                next += 1;
            }
            let length =
                usize::try_from(end - start).map_err(|_| self.changed("a length is too large"))?;
            window.resize(length, 0);
            self.fill(&mut file, &mut window, start)?;
            for (position, entry) in &items[first..next] {
                let from = (entry.haystack_offset - start) as usize;
                let haystack = window
                    .get(from..from + entry.haystack_bytes as usize)
                    .ok_or_else(|| self.changed("it ends early"))?;
                self.verify(entry, haystack)?;
                let text = std::str::from_utf8(haystack)
                    .map_err(|_| self.changed("a normalized text is not UTF-8"))?;
                visit(*position, text);
            }
            first = next;
        }
        Ok(())
    }
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(bytes);
    crc.sum()
}

fn read_range(file: &mut File, position: u64, length: u64) -> std::io::Result<Option<Vec<u8>>> {
    let Ok(length) = usize::try_from(length) else {
        return Ok(None);
    };
    let mut target = vec![0u8; length];
    file.seek(SeekFrom::Start(position))?;
    match file.read_exact(&mut target) {
        Ok(()) => Ok(Some(target)),
        Err(error) if error.kind() == ErrorKind::UnexpectedEof => Ok(None),
        Err(error) => Err(error),
    }
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    let slice = bytes.get(at..at + 4)?;
    slice.try_into().ok().map(u32::from_le_bytes)
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    let slice = bytes.get(at..at + 8)?;
    slice.try_into().ok().map(u64::from_le_bytes)
}

/// The index of a complete segment of this format; `None` for anything else.
fn read_index(file: &mut File, size: u64) -> std::io::Result<Option<SegmentIndex>> {
    if size < HEADER_BYTES + FOOTER_BYTES {
        return Ok(None);
    }
    let (Some(header), Some(footer)) = (
        read_range(file, 0, HEADER_BYTES)?,
        read_range(file, size - FOOTER_BYTES, FOOTER_BYTES)?,
    ) else {
        return Ok(None);
    };
    if u32_at(&header, 0) != Some(MAGIC) || u32_at(&header, 4) != Some(FORMAT_VERSION) {
        return Ok(None);
    }
    let (Some(offset), Some(length)) = (u64_at(&footer, 0), u64_at(&footer, 8)) else {
        return Ok(None);
    };
    let end = offset
        .checked_add(length)
        .and_then(|end| end.checked_add(FOOTER_BYTES));
    if offset < HEADER_BYTES || end != Some(size) {
        return Ok(None);
    }
    let Some(bytes) = read_range(file, offset, length)? else {
        return Ok(None);
    };
    if footer.get(16..36) != Some(sha1_digest(&bytes).as_slice()) {
        return Ok(None);
    }
    // Later reads add and subtract these ranges unchecked, so a row outside the texts makes the file
    // no segment.
    let inside = |position: u64, length: u64| {
        position >= HEADER_BYTES
            && position
                .checked_add(length)
                .is_some_and(|end| end <= offset)
    };
    Ok(serde_json::from_slice::<SegmentIndex>(&bytes)
        .ok()
        .filter(|index| {
            index
                .rows
                .iter()
                .all(|row| inside(row.3, row.4) && inside(row.5, row.6))
        }))
}

/// Writes one segment without ever holding more than a chunk of its text. Dropped unfinished, it
/// removes its temporary file.
pub(crate) struct SegmentWriter {
    dir: PathBuf,
    fingerprint: String,
    temp: Option<PathBuf>,
    file: File,
    rows: Vec<IndexRow>,
    pending: Vec<SegmentInput>,
    pending_bytes: u64,
    offset: u64,
}

impl SegmentWriter {
    pub(crate) fn create(dir: &Path, fingerprint: &str) -> std::io::Result<Self> {
        let temp = dir.join(format!(
            "{}.{}.tmp",
            std::process::id(),
            crate::support::random::random_uuid()
        ));
        let file = resilient::create_exclusive(&temp)?;
        let mut writer = Self {
            dir: dir.to_path_buf(),
            fingerprint: fingerprint.to_string(),
            temp: Some(temp),
            file,
            rows: Vec::new(),
            pending: Vec::new(),
            pending_bytes: 0,
            offset: 0,
        };
        let mut header = Vec::with_capacity(HEADER_BYTES as usize);
        header.extend_from_slice(&MAGIC.to_le_bytes());
        header.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        writer.append(&header)?;
        Ok(writer)
    }

    pub(crate) fn add(&mut self, input: SegmentInput) -> std::io::Result<()> {
        self.pending_bytes += (input.body.len() + input.haystack.len()) as u64;
        self.pending.push(input);
        if self.pending_bytes >= CHUNK_BYTES {
            self.flush()?;
        }
        Ok(())
    }

    /// Publishes the segment.
    pub(crate) fn finish(mut self) -> std::io::Result<()> {
        self.flush()?;
        let index = serde_json::to_vec(&SegmentIndex {
            fingerprint: std::mem::take(&mut self.fingerprint),
            rows: std::mem::take(&mut self.rows),
        })?;
        let digest = sha1_digest(&index);
        let mut footer = Vec::with_capacity(FOOTER_BYTES as usize);
        footer.extend_from_slice(&self.offset.to_le_bytes());
        footer.extend_from_slice(&(index.len() as u64).to_le_bytes());
        footer.extend_from_slice(&digest);
        footer.resize(FOOTER_BYTES as usize, 0);
        self.append(&index)?;
        self.append(&footer)?;
        // A rename can reach the disk before the bytes it publishes; after a power loss that is a
        // file of zeros.
        self.file.sync_all()?;
        let name: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        if let Some(temp) = &self.temp {
            resilient::rename(temp, &self.dir.join(format!("{name}{SEGMENT_SUFFIX}")))?;
            self.temp = None;
        }
        Ok(())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let pending = std::mem::take(&mut self.pending);
        self.pending_bytes = 0;
        let mut haystack_at = self.offset;
        let mut body_at = self.offset
            + pending
                .iter()
                .map(|input| input.haystack.len() as u64)
                .sum::<u64>();
        let mut chunk = Vec::new();
        for input in &pending {
            chunk.extend_from_slice(&input.haystack);
        }
        for input in &pending {
            chunk.extend_from_slice(&input.body);
        }
        for input in pending {
            let haystack_bytes = input.haystack.len() as u64;
            let body_bytes = input.body.len() as u64;
            self.rows.push(IndexRow(
                input.oid,
                input.description,
                input.text_key,
                haystack_at,
                haystack_bytes,
                body_at,
                body_bytes,
                crc32(&input.haystack),
            ));
            haystack_at += haystack_bytes;
            body_at += body_bytes;
        }
        self.append(&chunk)
    }

    fn append(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.file.write_all(bytes)?;
        self.offset += bytes.len() as u64;
        Ok(())
    }
}

impl Drop for SegmentWriter {
    fn drop(&mut self) {
        if let Some(temp) = self.temp.take() {
            // A temp file left behind is swept once it is stale.
            let _ = resilient::remove_file(&temp);
        }
    }
}

#[cfg(test)]
#[path = "text_segment_tests.rs"]
mod tests;
