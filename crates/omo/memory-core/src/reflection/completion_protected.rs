//! Existing notes a run may not change the way it did (#16207), so the completion gate can put
//! them back instead of merging the change.

use std::collections::BTreeMap;
use std::path::Path;

use crate::git::exec::GitExec;
use crate::memfs::split_frontmatter;

use super::completion_repair::Run;

const FACTS_DIR: &str = "notes/facts/";
/// Notes no run may delete or move, in lower case.
pub const NEVER_DELETED: [&str; 2] = ["system/agreements.md", "system/boundaries.md"];

/// Regular files and symlinks. Anything else, or an absent side, has no text.
fn is_blob_mode(mode: &str) -> bool {
    mode.starts_with("100") || mode.starts_with("120")
}

/// Existing notes a run may not change the way it did, with the reason (#16207). The child's own
/// guard refuses these changes first; this holds for every other way they can reach the branch.
/// A dream may archive facts; a reflection may not. Neither may empty a note.
pub fn find_protected_notes(
    exec: &dyn GitExec,
    dir: &Path,
    base_sha: &str,
    tip_sha: &str,
    dream: bool,
) -> Result<BTreeMap<String, String>, String> {
    let run = Run::literal_pathspec(exec, dir);
    let range = format!("{base_sha}..{tip_sha}");
    let raw = run.must(&[
        "diff",
        "--raw",
        "--no-abbrev",
        "--no-renames",
        "-z",
        range.as_str(),
        "--",
    ])?;
    let fields: Vec<&str> = raw.split('\0').collect();
    let mut found: BTreeMap<String, String> = BTreeMap::new();
    for pair in fields.chunks_exact(2) {
        let entry = pair[0];
        let path = pair[1];
        let parts: Vec<&str> = entry
            .strip_prefix(':')
            .unwrap_or(entry)
            .split(' ')
            .collect();
        let (Some(old_mode), Some(new_mode), Some(old_id), Some(new_id)) =
            (parts.first(), parts.get(1), parts.get(2), parts.get(3))
        else {
            continue;
        };
        let lowercase = path.to_ascii_lowercase();
        if !dream && lowercase.starts_with(FACTS_DIR) {
            found.insert(
                path.to_string(),
                format!("only the facts writer and dreams change {FACTS_DIR}"),
            );
            continue;
        }
        if !is_blob_mode(old_mode) || !lowercase.ends_with(".md") {
            continue;
        }
        if !is_blob_mode(new_mode) && NEVER_DELETED.contains(&lowercase.as_str()) {
            found.insert(
                path.to_string(),
                "the note may not be deleted or moved".to_string(),
            );
            continue;
        }
        let before = run.must(&["cat-file", "blob", old_id])?;
        if is_read_only_note(&before) {
            found.insert(
                path.to_string(),
                "the note is marked read_only: true".to_string(),
            );
        } else if !before.is_empty()
            && is_blob_mode(new_mode)
            && run.must(&["cat-file", "-s", new_id])?.trim() == "0"
        {
            found.insert(
                path.to_string(),
                "the change would leave the note empty; a note is deleted, not emptied".to_string(),
            );
        }
    }
    Ok(found)
}

fn is_read_only_note(content: &str) -> bool {
    let normalized = content.replace("\r\n", "\n").replace('\r', "\n");
    let header = split_frontmatter(&normalized)
        .map(|(header, _)| header)
        .unwrap_or_default();
    header.lines().any(|line| {
        let Some(rest) = line
            .strip_suffix('\r')
            .unwrap_or(line)
            .strip_prefix("read_only:")
        else {
            return false;
        };
        let value = rest.trim();
        let value = value
            .strip_prefix('"')
            .or_else(|| value.strip_prefix('\''))
            .unwrap_or(value);
        let value = value
            .strip_suffix('"')
            .or_else(|| value.strip_suffix('\''))
            .unwrap_or(value);
        value == "true"
    })
}
