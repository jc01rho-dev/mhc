//! Port of senpi packages/coding-agent/src/core/session-discard.ts.
//!
//! The creator's mirror cannot tell whether another process has started a conversation (senpi#8483):
//! a header-only file is only discarded while the file still holds exactly the lines that mirror would
//! write.

use std::io::{ErrorKind, Read};
use std::path::Path;

use serde_json::Value;

/// The lines `entries` would write to the session file, as one transcript buffer.
fn transcript(entries: &[Value]) -> Vec<u8> {
    let mut expected = String::new();
    for entry in entries {
        expected.push_str(&crate::session_manager::serialize_entry(entry));
        expected.push('\n');
    }
    expected.into_bytes()
}

/// Whether the file at `path` holds exactly `expected`. A file that is gone is not a match. The file is
/// compared by size first and read only up to one byte past `expected`, so a transcript another writer has
/// grown is refused without loading it.
fn matches(path: &Path, expected: &[u8]) -> std::io::Result<bool> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if file.metadata()?.len() != expected.len() as u64 {
        return Ok(false);
    }
    let mut actual = Vec::with_capacity(expected.len());
    file.take(expected.len() as u64 + 1)
        .read_to_end(&mut actual)?;
    Ok(actual == expected)
}

/// Discards the session file at `path` while it still holds exactly the transcript `entries` would write
/// and `still_owned` says this manager still owns it (senpi#8483). A competing append or replacement
/// between the first comparison and the rename survives: the removed file is linked back without
/// overwriting a new occupant. Returns whether the transcript was discarded.
pub fn discard_unchanged_transcript(
    path: &str,
    entries: &[Value],
    still_owned: impl Fn() -> bool,
) -> std::io::Result<bool> {
    let expected = transcript(entries);
    let path = Path::new(path);
    let staged = path.with_file_name(format!(
        "{}.discard-{}",
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        uuid::Uuid::new_v4()
    ));
    if !matches(path, &expected)? || !still_owned() {
        return Ok(false);
    }
    match std::fs::rename(path, &staged) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    }
    // Check the file actually removed from the namespace. A competing append or replacement between
    // the first comparison and the rename must survive.
    let disposable = match matches(&staged, &expected) {
        Ok(same) => same && still_owned(),
        Err(error) => {
            if std::fs::hard_link(&staged, path).is_ok() {
                let _ = std::fs::remove_file(&staged);
            }
            return Err(error);
        }
    };
    if !disposable {
        // Link back without overwriting a new occupant: another writer may own `path` again by now.
        std::fs::hard_link(&staged, path)?;
    }
    std::fs::remove_file(&staged)?;
    Ok(disposable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_manager::serialize_entry;
    use serde_json::json;

    fn entries() -> Vec<Value> {
        vec![json!({"type":"session","id":"s","version":3})]
    }

    #[test]
    fn discards_a_transcript_that_still_holds_exactly_the_mirror() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("s.jsonl");
        let written = transcript(&entries());
        std::fs::write(&path, &written).expect("write");
        assert!(
            discard_unchanged_transcript(&path.to_string_lossy(), &entries(), || true)
                .expect("discard")
        );
        assert!(!path.exists());
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .expect("dir")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert!(names.is_empty(), "leftovers: {names:?}");
    }

    #[test]
    fn keeps_a_transcript_another_writer_has_grown() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("s.jsonl");
        let mut written = transcript(&entries());
        written.extend_from_slice(
            format!(
                "{}\n",
                serialize_entry(&json!({"type":"message","id":"m1","parentId":"s"}))
            )
            .as_bytes(),
        );
        std::fs::write(&path, &written).expect("write");
        assert!(
            !discard_unchanged_transcript(&path.to_string_lossy(), &entries(), || true)
                .expect("discard")
        );
        assert_eq!(std::fs::read(&path).expect("read"), written);
    }

    #[test]
    fn a_transcript_larger_than_the_mirror_is_refused_by_size() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("s.jsonl");
        let written = transcript(&entries());
        let mut grown = written.clone();
        grown.extend_from_slice(&[b'x'; 1024]);
        std::fs::write(&path, &grown).expect("write");
        assert!(
            !discard_unchanged_transcript(&path.to_string_lossy(), &entries(), || true)
                .expect("discard")
        );
        assert_eq!(
            std::fs::metadata(&path).expect("metadata").len(),
            grown.len() as u64
        );
    }

    #[test]
    fn a_lost_ownership_check_keeps_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("s.jsonl");
        std::fs::write(&path, transcript(&entries())).expect("write");
        assert!(
            !discard_unchanged_transcript(&path.to_string_lossy(), &entries(), || false)
                .expect("discard")
        );
        assert!(path.exists());
    }

    #[test]
    fn a_missing_file_is_not_a_discard() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("missing.jsonl");
        assert!(
            !discard_unchanged_transcript(&path.to_string_lossy(), &entries(), || true)
                .expect("discard")
        );
    }
}
