//! Notes a run cut to less than half while losing most of their lines (#16207), so the completion
//! gate can put them back instead of merging the loss.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::git::exec::GitExec;

use super::completion_repair::Run;

/// A run loses most of a note when it drops at least this many of its lines and more than half of them.
const MIN_LOST_LINES: usize = 50;

struct ChangedNote {
    path: String,
    before: BTreeSet<String>,
    after: BTreeSet<String>,
}

/// Regular files and symlinks. A submodule link names a commit, so it has no text to compare.
fn is_blob_mode(mode: &str) -> bool {
    mode.starts_with("100") || mode.starts_with("120")
}

/// Notes a run cut to less than half while losing most of their lines, with the reason (#16207): a
/// model that means to add one line can write the whole file with only that line. Lines are
/// compared as exact, distinct text. A line that another changed note holds is not lost, so merging
/// repeated lines and moving lines pass; condensing a long note into a short summary does not. A
/// note listed here goes back to its old text and leaves the change, so it keeps no lines for the
/// others: the next screening, which no longer sees it, then agrees with this one. A deleted note
/// is an explicit act and passes. `git` fails when a command fails: an old text that cannot be read
/// never counts as "no note".
pub fn find_shrunk_notes(
    exec: &dyn GitExec,
    dir: &Path,
    base_sha: &str,
    tip_sha: &str,
) -> Result<BTreeMap<String, String>, String> {
    let run = Run::literal_pathspec(exec, dir);
    let range = format!("{base_sha}..{tip_sha}");
    let raw = run.must(&["diff", "--raw", "--no-renames", "-z", range.as_str(), "--"])?;
    let lines_at = |mode: &str, revision: &str, path: &str| -> Result<BTreeSet<String>, String> {
        if !is_blob_mode(mode) {
            return Ok(BTreeSet::new());
        }
        let spec = format!("{revision}:{path}");
        let stdout = run.must(&["cat-file", "blob", spec.as_str()])?;
        Ok(stdout
            .split('\n')
            .map(|line| line.trim_end_matches('\r'))
            .filter(|line| !line.trim().is_empty())
            .map(str::to_string)
            .collect())
    };
    let fields: Vec<&str> = raw.split('\0').collect();
    let mut notes: Vec<ChangedNote> = Vec::new();
    for pair in fields.chunks_exact(2) {
        let entry = pair[0];
        let path = pair[1];
        let modes: Vec<&str> = entry
            .strip_prefix(':')
            .unwrap_or(entry)
            .split(' ')
            .collect();
        let (Some(old_mode), Some(new_mode)) = (modes.first(), modes.get(1)) else {
            continue;
        };
        if !is_blob_mode(new_mode) || !path.ends_with(".md") {
            continue;
        }
        let before = lines_at(old_mode, base_sha, path)?;
        let after = lines_at(new_mode, tip_sha, path)?;
        notes.push(ChangedNote {
            path: path.to_string(),
            before,
            after,
        });
    }
    let mut shrunk: BTreeMap<String, String> = BTreeMap::new();
    loop {
        let landing: Vec<&ChangedNote> = notes
            .iter()
            .filter(|note| !shrunk.contains_key(&note.path))
            .collect();
        let kept: BTreeSet<&str> = landing
            .iter()
            .flat_map(|note| note.after.iter().map(String::as_str))
            .collect();
        let known = shrunk.len();
        for note in &landing {
            if note.after.len() * 2 >= note.before.len() {
                continue;
            }
            let lost = note
                .before
                .iter()
                .filter(|line| !kept.contains(line.as_str()))
                .count();
            if lost < MIN_LOST_LINES || lost * 2 <= note.before.len() {
                continue;
            }
            shrunk.insert(
                note.path.clone(),
                format!(
                    "the change would lose {lost} of {} lines; edit the note instead of rewriting it",
                    note.before.len()
                ),
            );
        }
        if shrunk.len() == known {
            return Ok(shrunk);
        }
    }
}
