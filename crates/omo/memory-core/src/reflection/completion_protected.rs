//! Existing notes a reflection or dream run may not change the way it did (#16207).
//!
//! The child's own guard refuses these changes first; this holds for every other way they can reach
//! the branch.

use std::collections::BTreeMap;
use std::path::Path;

use crate::git::exec::GitExec;
use crate::memfs::split_frontmatter;

const FACTS_DIR: &str = "notes/facts/";
const BOUNDARIES_PATH: &str = "system/boundaries.md";
const AGREEMENTS_PATH: &str = "system/agreements.md";

fn is_blob_mode(mode: &str) -> bool {
    mode.starts_with("100") || mode.starts_with("120")
}

/// Existing notes a run may not change the way it did, with the reason, for the range
/// `base_sha..tip_sha`.
pub fn find_protected_notes(
    exec: &dyn GitExec,
    dir: &Path,
    base_sha: &str,
    tip_sha: &str,
    dream: bool,
) -> Result<BTreeMap<String, String>, String> {
    let range = format!("{base_sha}..{tip_sha}");
    let raw = exec
        .run_in(
            dir,
            &[
                "diff",
                "--raw",
                "--no-abbrev",
                "--no-renames",
                "-z",
                range.as_str(),
                "--",
            ],
        )
        .map_err(|error| error.to_string())?;
    if raw.code != 0 {
        let stderr = raw.stderr.trim();
        return Err(if stderr.is_empty() {
            "git diff failed".to_string()
        } else {
            stderr.to_string()
        });
    }
    let fields: Vec<&str> = raw.stdout.split('\0').collect();
    let mut found = BTreeMap::new();
    let mut index = 0usize;
    while index + 1 < fields.len() {
        let entry = fields[index];
        let path = fields[index + 1];
        index += 2;
        if entry.is_empty() || path.is_empty() {
            continue;
        }
        let mut parts = entry.trim_start_matches(':').split(' ');
        let old_mode = parts.next().unwrap_or_default();
        let new_mode = parts.next().unwrap_or_default();
        let old_id = parts.next().unwrap_or_default();
        let new_id = parts.next().unwrap_or_default();
        let lowered = path.to_lowercase();
        if !dream && lowered.starts_with(FACTS_DIR) {
            found.insert(
                path.to_string(),
                format!("only the facts writer and dreams change {FACTS_DIR}"),
            );
            continue;
        }
        if lowered == BOUNDARIES_PATH || lowered == AGREEMENTS_PATH {
            found.insert(
                path.to_string(),
                format!("{path} may not be changed, deleted, or moved"),
            );
            continue;
        }
        if !is_blob_mode(old_mode) || !lowered.ends_with(".md") {
            continue;
        }
        let before = match exec.run_in(dir, &["cat-file", "blob", old_id]) {
            Ok(result) if result.code == 0 => result.stdout,
            Ok(result) => {
                let stderr = result.stderr.trim();
                return Err(if stderr.is_empty() {
                    format!("git cat-file blob {old_id} failed")
                } else {
                    stderr.to_string()
                });
            }
            Err(error) => return Err(error.to_string()),
        };
        if is_read_only_note(&before) {
            found.insert(
                path.to_string(),
                "the note is marked read_only: true".to_string(),
            );
        } else if !before.is_empty() && is_blob_mode(new_mode) {
            let size = exec
                .run_in(dir, &["cat-file", "-s", new_id])
                .map_err(|error| error.to_string())?;
            if size.code != 0 {
                let stderr = size.stderr.trim();
                return Err(if stderr.is_empty() {
                    format!("git cat-file -s {new_id} failed")
                } else {
                    stderr.to_string()
                });
            }
            if size.stdout.trim() == "0" {
                found.insert(
                    path.to_string(),
                    "the change would leave the note empty; a note is deleted, not emptied"
                        .to_string(),
                );
            }
        }
    }
    Ok(found)
}

fn is_read_only_note(content: &str) -> bool {
    let normalized = content.replace("\r\n", "\n").replace('\r', "\n");
    let Some((header, _)) = split_frontmatter(&normalized) else {
        return false;
    };
    header.lines().any(|line| {
        let Some(rest) = line.strip_prefix("read_only:") else {
            return false;
        };
        matches!(
            rest.trim_matches([' ', '\t']),
            "true" | "\"true\"" | "'true'"
        )
    })
}

#[cfg(test)]
#[path = "completion_protected_tests.rs"]
mod tests;
