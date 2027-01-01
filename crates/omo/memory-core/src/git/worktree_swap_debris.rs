//! Settles the sibling names an interrupted worktree swap leaves behind (`worktree-swap-debris.ts`).
//!
//! `GitPathStateStore` swaps a worktree file through sibling names (`path_state_files`): the target is
//! renamed to `.<name>.omo-moved-<pid>-<uuid>`, a new file is written through `.<name>.omo-<pid>-<uuid>`,
//! and a deletion reserves the target as a directory holding `.omo-reservation`, claimed through
//! `.<name>.omo-reserved-<pid>-<uuid>`. A writer that dies between those steps leaves the names behind,
//! and every later write saw them as foreign dirt. Every write entry point settles them first, under the
//! memory-write lock.
//!
//! Ownership: only the writer whose pid a name carries ever touches that name, so a pid proven dead
//! proves its names abandoned. The repository-user scan is required on top wherever the host can answer
//! it; where it cannot, the dead pid alone settles pid-named debris, and a pid-less reservation directory
//! with no dead writer's name beside it is kept.
//!
//! Content: the only bytes ever deleted are a copy git already has: a moved or claimed file equal to the
//! HEAD or index blob or to the file now at the target, a temporary (always a copy of a git object), or a
//! reservation marker that is empty or holds a UUID. Anything else is kept and reported through
//! [`StrandedWorktreeSwapError`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use crate::locks::process_identity::{ProcessLiveness, get_pid_liveness};

use super::errors::GitError;
use super::exec::GitExecResult;
use super::path_state_files::{assert_safe_parents, restore_moved_worktree_file};

const UUID: &str = "[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}";
const RESERVATION_MARKER: &str = ".omo-reservation";

fn pattern(source: &str) -> Regex {
    Regex::new(source).unwrap_or_else(|error| unreachable!("static swap-name pattern: {error}"))
}

static MOVED_NAME: LazyLock<Regex> =
    LazyLock::new(|| pattern(&format!(r"^\.(.+)\.omo-moved-([0-9]+)-{UUID}$")));
static RESERVED_NAME: LazyLock<Regex> =
    LazyLock::new(|| pattern(&format!(r"^\.(.+)\.omo-reserved-([0-9]+)-{UUID}$")));
static TEMPORARY_NAME: LazyLock<Regex> =
    LazyLock::new(|| pattern(&format!(r"^\.(.+)\.omo-([0-9]+)-{UUID}$")));
static MARKER_CONTENT: LazyLock<Regex> = LazyLock::new(|| pattern(&format!("^{UUID}$")));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArtifactKind {
    Moved,
    Claimed,
    ClaimDirectory,
    Temporary,
    Reservation,
}

#[derive(Debug, Clone)]
struct Artifact {
    kind: ArtifactKind,
    path: String,
    target: String,
    pid: Option<u32>,
}

/// Why a swap name was left in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeptWorktreeSwapReason {
    OwnerAlive,
    RepoInUse,
    OwnerUnknown,
    Ambiguous,
    ContentNotInGit,
    TargetOccupied,
    NotSwapDebris,
}

impl KeptWorktreeSwapReason {
    fn waits_for_a_process(self) -> bool {
        matches!(self, Self::OwnerAlive | Self::RepoInUse)
    }

    fn text(self) -> &'static str {
        match self {
            Self::OwnerAlive => "the memory write that made it may still be running",
            Self::RepoInUse => {
                "another process is working in the memory repository, or that could not be ruled out"
            }
            Self::OwnerUnknown => {
                "no process could be named as its owner on this host; remove it if no omo session is writing memory"
            }
            Self::Ambiguous => {
                "several interrupted copies of the same file differ and none matches what git has"
            }
            Self::ContentNotInGit => {
                "its content is not in git and differs from the file now in place"
            }
            Self::TargetOccupied => "something other than a regular file is in its place",
            Self::NotSwapDebris => "it holds more than an interrupted write leaves behind",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptWorktreeSwapArtifact {
    pub path: String,
    pub reason: KeptWorktreeSwapReason,
    pub pids: Vec<u32>,
}

/// Swap debris that could not be settled without risking memory content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrandedWorktreeSwapError {
    pub kept: Vec<KeptWorktreeSwapArtifact>,
    /// Every kept file waits for a process that may still own it: the same attempt can succeed once
    /// that process exits.
    pub waiting: bool,
}

impl StrandedWorktreeSwapError {
    pub fn from_kept(kept: Vec<KeptWorktreeSwapArtifact>) -> Self {
        let waiting = !kept.is_empty()
            && kept
                .iter()
                .all(|artifact| artifact.reason.waits_for_a_process());
        Self { kept, waiting }
    }
}

impl fmt::Display for StrandedWorktreeSwapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "An interrupted memory write left file(s) in the memory repository, kept so that no memory content is lost."
        )?;
        let (waiting, manual): (Vec<_>, Vec<_>) = self
            .kept
            .iter()
            .partition(|kept| kept.reason.waits_for_a_process());
        if !waiting.is_empty() {
            write!(
                f,
                "\nLeft for the process that may still own them; the next memory write settles them once it exits:"
            )?;
            for kept in waiting {
                describe_kept(f, kept)?;
            }
        }
        if !manual.is_empty() {
            write!(
                f,
                "\nNeed a person to decide: move each back to the file it was renamed from if that file is missing,\nor delete it if it is a copy you do not need, then retry the memory write:"
            )?;
            for kept in manual {
                describe_kept(f, kept)?;
            }
        }
        Ok(())
    }
}

impl std::error::Error for StrandedWorktreeSwapError {}

fn describe_kept(f: &mut fmt::Formatter<'_>, kept: &KeptWorktreeSwapArtifact) -> fmt::Result {
    write!(f, "\n- {}: {}", kept.path, kept.reason.text())?;
    if !kept.pids.is_empty() {
        let pids: Vec<String> = kept.pids.iter().map(u32::to_string).collect();
        write!(f, " (pid {})", pids.join(", "))?;
    }
    Ok(())
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct WorktreeSwapRecovery {
    pub restored: Vec<String>,
    pub removed: Vec<String>,
    pub kept: Vec<KeptWorktreeSwapArtifact>,
}

type RunGit<'a> = &'a dyn Fn(&[String]) -> Result<GitExecResult, GitError>;

fn sibling(path: &str, name: &str) -> String {
    match path.rsplit_once('/') {
        Some((parent, _)) => format!("{parent}/{name}"),
        None => name.to_string(),
    }
}

/// Even with `core.quotePath=false`, porcelain C-quotes a path that holds `"`, `\` or a control
/// character, with octal escapes for the raw bytes it does not print.
fn unquote_porcelain_path(raw: &str) -> String {
    let Some(body) = raw
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    else {
        return raw.to_string();
    };
    let mut bytes = Vec::with_capacity(body.len());
    let mut input = body.bytes().peekable();
    while let Some(byte) = input.next() {
        if byte != b'\\' {
            bytes.push(byte);
            continue;
        }
        let Some(escaped) = input.next() else {
            bytes.push(byte);
            break;
        };
        let decoded = match escaped {
            b'0'..=b'7' => {
                let mut value = u32::from(escaped - b'0');
                for _ in 0..2 {
                    let Some(digit) = input.next_if(|next| (b'0'..=b'7').contains(next)) else {
                        break;
                    };
                    value = value * 8 + u32::from(digit - b'0');
                }
                // git never prints an escape above \377.
                (value & 0xff) as u8
            }
            b'a' => 7,
            b'b' => 8,
            b't' => 9,
            b'n' => 10,
            b'v' => 11,
            b'f' => 12,
            b'r' => 13,
            other => other,
        };
        bytes.push(decoded);
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Whether a swap name can have been made for `name`. The store never swaps these, and `..` or `.git`
/// as a target would reach outside the memory files.
fn is_swappable(name: &str) -> bool {
    !matches!(name, "." | "..") && !name.eq_ignore_ascii_case(".git")
}

fn find_artifacts(porcelain: &str) -> Vec<Artifact> {
    let mut found = BTreeMap::new();
    for line in porcelain.lines() {
        let Some(raw) = line.strip_prefix("?? ") else {
            continue;
        };
        let path = unquote_porcelain_path(raw);
        let (parent, name) = match path.rsplit_once('/') {
            Some((parent, name)) => (Some(parent), name),
            None => (None, path.as_str()),
        };
        if name == RESERVATION_MARKER {
            let Some(holder) = parent else {
                continue;
            };
            let holder_name = holder.rsplit_once('/').map_or(holder, |(_, name)| name);
            let artifact = match RESERVED_NAME.captures(holder_name) {
                None => Artifact {
                    kind: ArtifactKind::Reservation,
                    path: holder.to_string(),
                    target: holder.to_string(),
                    pid: None,
                },
                Some(claim) if !is_swappable(&claim[1]) => continue,
                Some(claim) => Artifact {
                    kind: ArtifactKind::ClaimDirectory,
                    path: holder.to_string(),
                    target: sibling(holder, &claim[1]),
                    // An unparsable pid reads as 0, which is never proven dead.
                    pid: Some(claim[2].parse().unwrap_or(0)),
                },
            };
            found.insert(artifact.path.clone(), artifact);
            continue;
        }
        let matched = [
            (ArtifactKind::Moved, &MOVED_NAME),
            (ArtifactKind::Claimed, &RESERVED_NAME),
            (ArtifactKind::Temporary, &TEMPORARY_NAME),
        ]
        .into_iter()
        .find_map(|(kind, names)| names.captures(name).map(|captures| (kind, captures)));
        let Some((kind, captures)) = matched.filter(|(_, captures)| is_swappable(&captures[1]))
        else {
            continue;
        };
        let artifact = Artifact {
            kind,
            target: sibling(&path, &captures[1]),
            pid: Some(captures[2].parse().unwrap_or(0)),
            path: path.clone(),
        };
        found.insert(artifact.path.clone(), artifact);
    }
    found.into_values().collect()
}

fn owner_proven_dead(artifact: &Artifact) -> bool {
    artifact.pid.is_none_or(|pid| {
        pid != std::process::id() && get_pid_liveness(pid) == ProcessLiveness::Dead
    })
}

enum Entry {
    Missing,
    File,
    Directory(Vec<String>),
    Other,
}

fn entry_at(path: &Path) -> Result<Entry, GitError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Entry::Missing),
        Err(error) => return Err(GitError::Io(error)),
    };
    if metadata.is_file() {
        return Ok(Entry::File);
    }
    if !metadata.is_dir() {
        return Ok(Entry::Other);
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(path)? {
        names.push(entry?.file_name().to_string_lossy().into_owned());
    }
    Ok(Entry::Directory(names))
}

fn holds_only_marker(entry: &Entry, directory: &Path) -> bool {
    let Entry::Directory(names) = entry else {
        return false;
    };
    if names.iter().any(|name| name != RESERVATION_MARKER) {
        return false;
    }
    names.is_empty()
        || fs::read_to_string(directory.join(RESERVATION_MARKER))
            .is_ok_and(|marker| marker.is_empty() || MARKER_CONTENT.is_match(&marker))
}

/// The swap names of one target.
struct TargetGroup<'a> {
    dir: &'a Path,
    git: RunGit<'a>,
    target: &'a str,
    recovery: &'a mut WorktreeSwapRecovery,
}

impl TargetGroup<'_> {
    fn settle(&mut self, artifacts: &[Artifact]) -> Result<(), GitError> {
        if assert_safe_parents(self.dir, self.target).is_err() {
            self.keep(artifacts, KeptWorktreeSwapReason::TargetOccupied);
            return Ok(());
        }
        // The store writes these names as regular files; a symlink is not its own and is not followed.
        let mut settled = Vec::new();
        for artifact in artifacts {
            if matches!(
                artifact.kind,
                ArtifactKind::Temporary | ArtifactKind::Moved | ArtifactKind::Claimed
            ) {
                match entry_at(&self.abs(&artifact.path))? {
                    Entry::File => {}
                    Entry::Missing => continue,
                    Entry::Directory(_) | Entry::Other => {
                        self.keep([artifact], KeptWorktreeSwapReason::NotSwapDebris);
                        continue;
                    }
                }
            }
            settled.push(artifact);
        }
        let artifacts = settled;
        for artifact in &artifacts {
            match artifact.kind {
                ArtifactKind::Temporary => self.remove(&artifact.path)?,
                ArtifactKind::ClaimDirectory => {
                    self.remove_marker_directory(&artifact.path, &artifact.path)?;
                }
                _ => {}
            }
        }
        let files: Vec<&Artifact> = artifacts
            .iter()
            .copied()
            .filter(|a| matches!(a.kind, ArtifactKind::Moved | ArtifactKind::Claimed))
            .collect();
        let reservation = artifacts
            .iter()
            .copied()
            .find(|a| a.kind == ArtifactKind::Reservation);
        let at_target = entry_at(&self.abs(self.target))?;
        if matches!(at_target, Entry::Directory(_)) && (reservation.is_some() || !files.is_empty())
        {
            let target = self.target;
            let reported = reservation.map_or(target, |r| r.path.as_str());
            if !self.remove_marker_directory(target, reported)? {
                self.keep(files, KeptWorktreeSwapReason::TargetOccupied);
                return Ok(());
            }
        } else if let Some(reservation) = reservation {
            self.keep([reservation], KeptWorktreeSwapReason::NotSwapDebris);
        }
        if files.is_empty() {
            return Ok(());
        }
        let mut remaining = files.clone();
        if matches!(entry_at(&self.abs(self.target))?, Entry::Missing) {
            let Some(chosen) = self.choose_restore(&files)? else {
                self.keep(files, KeptWorktreeSwapReason::Ambiguous);
                return Ok(());
            };
            if !restore_moved_worktree_file(self.dir, self.target, &self.abs(&chosen.path))? {
                self.keep(files, KeptWorktreeSwapReason::TargetOccupied);
                return Ok(());
            }
            self.recovery.restored.push(chosen.path.clone());
            remaining.retain(|file| file.path != chosen.path);
        }
        if remaining.is_empty() {
            return Ok(());
        }
        if !matches!(entry_at(&self.abs(self.target))?, Entry::File) {
            self.keep(remaining, KeptWorktreeSwapReason::TargetOccupied);
            return Ok(());
        }
        let current = fs::read(self.abs(self.target))?;
        for file in remaining {
            if fs::read(self.abs(&file.path))? == current || self.in_git(&file.path)? {
                self.remove(&file.path)?;
            } else {
                self.keep([file], KeptWorktreeSwapReason::ContentNotInGit);
            }
        }
        Ok(())
    }

    fn choose_restore<'f>(&self, files: &[&'f Artifact]) -> Result<Option<&'f Artifact>, GitError> {
        let [first, rest @ ..] = files else {
            return Ok(None);
        };
        let content = fs::read(self.abs(&first.path))?;
        let mut identical = true;
        for file in rest {
            identical &= fs::read(self.abs(&file.path))? == content;
        }
        if identical {
            return Ok(Some(*first));
        }
        for revision in [format!(":{}", self.target), format!("HEAD:{}", self.target)] {
            let Some(wanted) = self.revision_blob(&revision)? else {
                continue;
            };
            for file in files {
                if self.hashes(&file.path)?.contains(&wanted) {
                    return Ok(Some(*file));
                }
            }
        }
        Ok(None)
    }

    fn in_git(&self, path: &str) -> Result<bool, GitError> {
        let mut known = BTreeSet::new();
        known.extend(self.revision_blob(&format!(":{}", self.target))?);
        known.extend(self.revision_blob(&format!("HEAD:{}", self.target))?);
        Ok(!known.is_disjoint(&self.hashes(path)?))
    }

    /// Both the raw bytes and the bytes through the target's filters, so either form of a tracked blob
    /// matches.
    fn hashes(&self, path: &str) -> Result<BTreeSet<String>, GitError> {
        let file = self.abs(path).to_string_lossy().into_owned();
        let mut oids = BTreeSet::new();
        for filter in [
            "--no-filters".to_string(),
            format!("--path={}", self.target),
        ] {
            let result = (self.git)(&[
                "hash-object".to_string(),
                filter,
                "--".to_string(),
                file.clone(),
            ])?;
            if result.code == 0 {
                oids.insert(result.stdout.trim().to_string());
            }
        }
        Ok(oids)
    }

    fn revision_blob(&self, revision: &str) -> Result<Option<String>, GitError> {
        let result = (self.git)(&[
            "rev-parse".to_string(),
            "-q".to_string(),
            "--verify".to_string(),
            revision.to_string(),
        ])?;
        Ok((result.code == 0).then(|| result.stdout.trim().to_string()))
    }

    fn remove_marker_directory(&mut self, path: &str, reported: &str) -> Result<bool, GitError> {
        let directory = self.abs(path);
        let entry = entry_at(&directory)?;
        if matches!(entry, Entry::Missing) {
            return Ok(true);
        }
        if !holds_only_marker(&entry, &directory) {
            self.recovery.kept.push(KeptWorktreeSwapArtifact {
                path: reported.to_string(),
                reason: KeptWorktreeSwapReason::NotSwapDebris,
                pids: Vec::new(),
            });
            return Ok(false);
        }
        match fs::remove_file(directory.join(RESERVATION_MARKER)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(GitError::Io(error)),
        }
        fs::remove_dir(&directory)?;
        self.recovery.removed.push(reported.to_string());
        Ok(true)
    }

    fn remove(&mut self, path: &str) -> Result<(), GitError> {
        match fs::remove_file(self.abs(path)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(GitError::Io(error)),
        }
        self.recovery.removed.push(path.to_string());
        Ok(())
    }

    fn keep<'f>(
        &mut self,
        artifacts: impl IntoIterator<Item = &'f Artifact>,
        reason: KeptWorktreeSwapReason,
    ) {
        keep_all(&mut self.recovery.kept, artifacts, reason, &[]);
    }

    fn abs(&self, path: &str) -> PathBuf {
        self.dir.join(path)
    }
}

fn keep_all<'f>(
    kept: &mut Vec<KeptWorktreeSwapArtifact>,
    artifacts: impl IntoIterator<Item = &'f Artifact>,
    reason: KeptWorktreeSwapReason,
    pids: &[u32],
) {
    kept.extend(
        artifacts
            .into_iter()
            .map(|artifact| KeptWorktreeSwapArtifact {
                path: artifact.path.clone(),
                reason,
                pids: pids.to_vec(),
            }),
    );
}

/// Settles the swap names listed as untracked in `porcelain`. `processes_working_in` answers the pids
/// other than this process working inside the repository, or `None` when that cannot be told.
pub fn recover_stranded_worktree_swaps(
    dir: &Path,
    git: &dyn Fn(&[String]) -> Result<GitExecResult, GitError>,
    porcelain: &str,
    processes_working_in: &dyn Fn(&Path) -> Option<Vec<u32>>,
) -> Result<WorktreeSwapRecovery, GitError> {
    let mut recovery = WorktreeSwapRecovery::default();
    let mut groups: BTreeMap<String, Vec<Artifact>> = BTreeMap::new();
    for artifact in find_artifacts(porcelain) {
        groups
            .entry(artifact.target.clone())
            .or_default()
            .push(artifact);
    }
    let mut settleable = Vec::new();
    for (target, members) in groups {
        // One live writer on a target owns every swap name there: touching its siblings could undo its
        // write.
        let alive: BTreeSet<u32> = members
            .iter()
            .filter(|member| !owner_proven_dead(member))
            .filter_map(|member| member.pid)
            .collect();
        if alive.is_empty() {
            settleable.push((target, members));
        } else {
            let pids: Vec<u32> = alive.into_iter().collect();
            keep_all(
                &mut recovery.kept,
                &members,
                KeptWorktreeSwapReason::OwnerAlive,
                &pids,
            );
        }
    }
    if settleable.is_empty() {
        return Ok(recovery);
    }
    match processes_working_in(dir) {
        Some(users) if !users.is_empty() => {
            for (_, members) in &settleable {
                keep_all(
                    &mut recovery.kept,
                    members,
                    KeptWorktreeSwapReason::RepoInUse,
                    &users,
                );
            }
            return Ok(recovery);
        }
        Some(_) => {}
        None => {
            // No answer from the host: only a dead pid in a name proves who owned the target's debris.
            let (owned, unowned): (Vec<_>, Vec<_>) = settleable
                .into_iter()
                .partition(|(_, members)| members.iter().any(|member| member.pid.is_some()));
            for member in unowned.iter().flat_map(|(_, members)| members) {
                let path = dir.join(&member.path);
                let reason = if holds_only_marker(&entry_at(&path)?, &path) {
                    KeptWorktreeSwapReason::OwnerUnknown
                } else {
                    KeptWorktreeSwapReason::NotSwapDebris
                };
                keep_all(&mut recovery.kept, [member], reason, &[]);
            }
            settleable = owned;
        }
    }
    for (target, members) in &settleable {
        TargetGroup {
            dir,
            git,
            target,
            recovery: &mut recovery,
        }
        .settle(members)?;
    }
    Ok(recovery)
}

#[cfg(test)]
#[path = "worktree_swap_debris_tests.rs"]
mod tests;
