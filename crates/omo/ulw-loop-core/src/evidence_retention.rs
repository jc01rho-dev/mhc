//! Age-based retention for the project's `.omo/evidence/` (omo #10799).
//!
//! Port of `packages/omo-codex/plugin/components/ulw-loop/src/evidence-retention.ts` at omo
//! `42799a27b7`. QA evidence the agents capture lands under `<project>/.omo/evidence/`; at session
//! start every top-level folder there (and every ulw-loop session folder under `ulw/`) whose newest
//! entry is older than `evidence.retention_days` is deleted.
//!
//! Symlinks are never followed: a linked `.omo` or `.omo/evidence` stops the sweep, and a link inside
//! the tree counts only by its own timestamp and is removed as a link, never through it. The home
//! directory, and any directory that contains it, is never a project: there `.omo` is the OmO home
//! (or no project's), so nothing is swept.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const DAY_SECS: u64 = 86_400;
const EVIDENCE_PATH: [&str; 2] = [".omo", "evidence"];
/// ulw-loop writes every session under one shared folder, so each session folder ages on its own.
const SESSION_GROUPS: [&str; 1] = ["ulw"];

/// Upstream `EvidenceRetentionOptions`: retention in days (0 keeps everything), the clock instant the
/// age is measured against, and the user's home directories (defaulted by [`default_home_dirs`]).
#[derive(Debug, Clone)]
pub struct EvidenceRetentionOptions {
    pub retention_days: u64,
    pub now: SystemTime,
    pub home_dirs: Vec<PathBuf>,
}

impl EvidenceRetentionOptions {
    pub fn new(retention_days: u64, now: SystemTime) -> Self {
        Self {
            retention_days,
            now,
            home_dirs: default_home_dirs(),
        }
    }

    pub fn with_home_dirs(mut self, home_dirs: Vec<PathBuf>) -> Self {
        self.home_dirs = home_dirs;
        self
    }
}

/// What one sweep removed and what it could not remove, as `.omo/evidence/...` display paths.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct EvidenceRetentionResult {
    pub removed: Vec<String>,
    pub failed: Vec<EvidenceRetentionFailure>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceRetentionFailure {
    pub path: String,
    pub message: String,
}

/// Upstream `defaultHomeDirs`: `HOME` and `USERPROFILE` from the process environment plus the
/// operating-system account home (`std::env::home_dir()`).
pub fn default_home_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = ["HOME", "USERPROFILE"]
        .into_iter()
        .filter_map(std::env::var_os)
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .collect();
    if let Some(home) = std::env::home_dir().filter(|dir| !dir.as_os_str().is_empty())
        && !dirs.contains(&home)
    {
        dirs.push(home);
    }
    dirs
}

/// Upstream `sweepExpiredEvidence`: deletes the evidence folders under `repo_root` whose newest
/// entry is older than `retention_days` before `now`.
pub fn sweep_expired_evidence(
    repo_root: &Path,
    options: &EvidenceRetentionOptions,
) -> EvidenceRetentionResult {
    let mut result = EvidenceRetentionResult::default();
    if options.retention_days == 0 || contains_home_dir(repo_root, &options.home_dirs) {
        return result;
    }
    let Some(cutoff) = options.now.checked_sub(Duration::from_secs(
        DAY_SECS.saturating_mul(options.retention_days),
    )) else {
        return result;
    };
    let workspace = repo_root.join(EVIDENCE_PATH[0]);
    let root = workspace.join(EVIDENCE_PATH[1]);
    let folders = match evidence_units(&workspace, &root) {
        Ok(folders) => folders,
        Err(error) => {
            result.failed.push(EvidenceRetentionFailure {
                path: EVIDENCE_PATH.join("/"),
                message: error.to_string(),
            });
            return result;
        }
    };
    for folder in folders {
        let display = display_path(&folder);
        let path = folder
            .iter()
            .fold(root.clone(), |path, name| path.join(name));
        match newest_timestamp(&path) {
            Ok(newest) if newest >= cutoff => continue,
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                result.failed.push(EvidenceRetentionFailure {
                    path: display,
                    message: error.to_string(),
                });
                continue;
            }
        }
        match fs::remove_dir_all(&path) {
            Ok(()) => result.removed.push(display),
            // Another session sweeping the same project removed it meanwhile (upstream `force: true`).
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => result.failed.push(EvidenceRetentionFailure {
                path: display,
                message: error.to_string(),
            }),
        }
    }
    result
}

fn display_path(folder: &[OsString]) -> String {
    EVIDENCE_PATH
        .iter()
        .map(|name| (*name).to_owned())
        .chain(
            folder
                .iter()
                .map(|name| name.to_string_lossy().into_owned()),
        )
        .collect::<Vec<_>>()
        .join("/")
}

// Compared both as given and as real paths, since the cwd and HOME can disagree in symlink form
// (/var vs /private/var).
fn contains_home_dir(repo_root: &Path, home_dirs: &[PathBuf]) -> bool {
    let roots = path_forms(repo_root);
    home_dirs.iter().any(|home| {
        path_forms(home)
            .iter()
            .any(|home| roots.iter().any(|root| home.starts_with(root)))
    })
}

fn path_forms(path: &Path) -> Vec<PathBuf> {
    let given = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    match fs::canonicalize(&given) {
        Ok(real) => vec![given, real],
        Err(_) => vec![given],
    }
}

fn evidence_units(workspace: &Path, root: &Path) -> io::Result<Vec<Vec<OsString>>> {
    if !is_real_directory(workspace)? || !is_real_directory(root)? {
        return Ok(Vec::new());
    }
    retention_units(root)
}

fn retention_units(root: &Path) -> io::Result<Vec<Vec<OsString>>> {
    let mut units = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name();
        if !name
            .to_str()
            .is_some_and(|name| SESSION_GROUPS.contains(&name))
        {
            units.push(vec![name]);
            continue;
        }
        for session in fs::read_dir(entry.path())? {
            let session = session?;
            if session.file_type()?.is_dir() {
                units.push(vec![name.clone(), session.file_name()]);
            }
        }
    }
    Ok(units)
}

/// The newest modification time in the tree at `path`, the directories themselves included. A
/// symlink counts by its own timestamp and is never entered.
fn newest_timestamp(path: &Path) -> io::Result<SystemTime> {
    let mut newest = fs::symlink_metadata(path)?.modified()?;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let child = entry.path();
        let stamp = if entry.file_type()?.is_dir() {
            newest_timestamp(&child)?
        } else {
            fs::symlink_metadata(&child)?.modified()?
        };
        newest = newest.max(stamp);
    }
    Ok(newest)
}

fn is_real_directory(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.is_dir()),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}
