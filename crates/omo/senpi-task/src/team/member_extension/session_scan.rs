use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::SystemTime;

use serde_json::Value;

/// Detects whether a delivered peer_message envelope has landed in the member's session JSONL.
/// This is the delivery ack the self-poller uses before committing a reservation.
pub fn session_jsonl_contains_message(session_dir: &Path, message_id: &str) -> io::Result<bool> {
    let mut scan = SessionAckScan::default();
    scan.refresh(session_dir)?;
    Ok(scan.contains(message_id))
}

/// Sorted `(name, len, mtime)` of every `*.jsonl` in the session dir. Transcripts are
/// append-only, so an unchanged signature means a previous miss is still a miss.
pub type SessionJsonlSignature = Vec<(String, u64, Option<SystemTime>)>;

pub fn session_jsonl_signature(session_dir: &Path) -> io::Result<SessionJsonlSignature> {
    let read_dir = match fs::read_dir(session_dir) {
        Ok(read_dir) => read_dir,
        Err(error) if is_missing_path(&error) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut signature: SessionJsonlSignature = Vec::new();
    for entry in read_dir {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".jsonl") {
            let metadata = entry.metadata()?;
            signature.push((name, metadata.len(), metadata.modified().ok()));
        }
    }
    signature.sort();
    Ok(signature)
}

pub fn is_missing_path(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
}

fn parse_json_line(line: &str) -> Option<Value> {
    if line.trim().is_empty() {
        return None;
    }
    serde_json::from_str(line).ok()
}

/// Incremental ack index: per file it keeps the inode, the scanned byte offset and the envelope
/// message ids seen in complete lines, so each refresh reads only appended bytes. An unterminated
/// trailing line is withheld until its newline arrives.
#[derive(Default)]
pub struct SessionAckScan {
    files: HashMap<String, FileAckScan>,
}

#[derive(Default)]
struct FileAckScan {
    ino: u64,
    offset: u64,
    residual: Vec<u8>,
    seen: HashSet<String>,
}

#[cfg(unix)]
fn file_inode(metadata: &fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::ino(metadata)
}

/// No stable inode here: a replaced file is detected by shrinking only.
#[cfg(not(unix))]
fn file_inode(_metadata: &fs::Metadata) -> u64 {
    0
}

impl SessionAckScan {
    /// Reads what each `*.jsonl` gained since the last refresh. A missing dir clears the state.
    pub fn refresh(&mut self, session_dir: &Path) -> io::Result<()> {
        let read_dir = match fs::read_dir(session_dir) {
            Ok(read_dir) => read_dir,
            Err(error) if is_missing_path(&error) => {
                self.files.clear();
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let mut names: Vec<String> = Vec::new();
        for entry in read_dir {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".jsonl") {
                names.push(name);
            }
        }
        self.files.retain(|name, _| names.contains(name));
        for name in names {
            let path = session_dir.join(&name);
            let (len, ino) = match fs::metadata(&path) {
                Ok(metadata) => (metadata.len(), file_inode(&metadata)),
                Err(error) if is_missing_path(&error) => {
                    self.files.remove(&name);
                    continue;
                }
                Err(error) => return Err(error),
            };
            let state = self.files.entry(name.clone()).or_default();
            if ino == state.ino && len == state.offset {
                continue;
            }
            let mut file = match fs::File::open(&path) {
                Ok(file) => file,
                Err(error) if is_missing_path(&error) => {
                    self.files.remove(&name);
                    continue;
                }
                Err(error) => return Err(error),
            };
            // The file can be replaced between the stat and the open: judge the one that is read.
            let opened = file.metadata()?;
            let (len, ino) = (opened.len(), file_inode(&opened));
            if ino != state.ino || len < state.offset {
                *state = FileAckScan {
                    ino,
                    ..FileAckScan::default()
                };
            }
            file.seek(SeekFrom::Start(state.offset))?;
            let read = file
                .take(len - state.offset)
                .read_to_end(&mut state.residual)?;
            state.offset += read as u64;
            let complete = state
                .residual
                .iter()
                .rposition(|byte| *byte == b'\n')
                .map_or(0, |at| at + 1);
            for line in state.residual[..complete].split(|byte| *byte == b'\n') {
                collect_line_marker_ids(line, &mut state.seen);
            }
            state.residual.drain(..complete);
        }
        Ok(())
    }

    /// Whether the last refresh saw a peer_message envelope for `message_id` in any file.
    pub fn contains(&self, message_id: &str) -> bool {
        self.files
            .values()
            .any(|state| state.seen.contains(message_id))
    }
}

const MARKER_PREFIX: &str = "messageId=\"";

/// Ids `X` for which a string value holding `<peer_message ` also holds `messageId="X"` (ids never
/// contain a quote).
fn collect_line_marker_ids(raw: &[u8], out: &mut HashSet<String>) {
    let line = String::from_utf8_lossy(raw);
    // The JSON line escapes the quote after `=`, so pre-filter on the unquoted prefix.
    if !line.contains("messageId=") {
        return;
    }
    if let Some(value) = parse_json_line(&line) {
        collect_value_marker_ids(&value, out);
    }
}

fn collect_value_marker_ids(value: &Value, out: &mut HashSet<String>) {
    match value {
        Value::String(text) if text.contains("<peer_message ") => {
            let mut rest = text.as_str();
            while let Some(start) = rest.find(MARKER_PREFIX) {
                rest = &rest[start + MARKER_PREFIX.len()..];
                if let Some(end) = rest.find('"') {
                    out.insert(rest[..end].to_string());
                }
            }
        }
        Value::Array(items) => items
            .iter()
            .for_each(|entry| collect_value_marker_ids(entry, out)),
        Value::Object(map) => map
            .values()
            .for_each(|entry| collect_value_marker_ids(entry, out)),
        _ => {}
    }
}
