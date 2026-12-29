use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::backend::{BACKEND_FILE, BackendKind, IsolationBackend, Result};
use crate::backends::btrfs::remove_dir_all_force;
use crate::owner::{
    OwnerLiveness, OwnerProbe, RETAINED_FILE, SAVED_FILE, hostname, read_owner_liveness,
    read_owner_marker,
};
use crate::process_identity::process_owner_probe;
use crate::util::now_ms;

pub type BackendRef = Arc<dyn IsolationBackend>;

#[derive(Default)]
pub struct SweepOptions {
    pub backends: Vec<BackendRef>,
    pub probe: Option<Arc<dyn OwnerProbe>>,
    pub now: Option<u64>,
    /// Clones whose work the caller's own records prove saved, each with the id of the task it was made for.
    pub saved: HashMap<PathBuf, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedEntry {
    pub path: PathBuf,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SweepResult {
    pub reclaimed: Vec<PathBuf>,
    pub kept: Vec<PathBuf>,
    pub skipped: Vec<SkippedEntry>,
}

fn is_isolation_dir_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix('t') else {
        return false;
    };
    if rest.len() < 10 {
        return false;
    }
    let (head, tail) = rest.split_at(10);
    if !head
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return false;
    }
    if tail.is_empty() {
        return true;
    }
    if let Some(suffix) = tail.strip_prefix(".creating-") {
        return !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit());
    }
    if let Some(suffix) = tail.strip_prefix(".retained-") {
        return !suffix.is_empty()
            && suffix
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    }
    false
}

fn stop_and_remove(path: &Path, backends: &[BackendRef]) -> Result<()> {
    let text = std::fs::read_to_string(path.join(BACKEND_FILE))?;
    let record: serde_json::Value = serde_json::from_str(&text)
        .map_err(|error| crate::backend::IsolationError::other(error.to_string()))?;
    let kind = record
        .get("backend")
        .and_then(|backend| backend.as_str())
        .and_then(BackendKind::parse)
        .ok_or_else(|| crate::backend::IsolationError::other("invalid backend marker"))?;
    let backend = backends
        .iter()
        .find(|backend| backend.kind() == kind)
        .ok_or_else(|| {
            crate::backend::IsolationError::other(format!(
                "No implementation for {}",
                kind.as_str()
            ))
        })?;
    backend.stop(&path.join("m"))?;
    remove_dir_all_force(path)
}

/// Removes one published clone whose owner the CALLER has proven finished and whose work it has proven saved. Only a
/// clone still stamped with `id` on this host is touched: a path that is gone, retained or claimed by another task is
/// left alone.
pub fn reclaim_isolation(base_dir: &Path, id: &str, backends: &[BackendRef]) -> Result<()> {
    let published = base_dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.len() == 11 && is_isolation_dir_name(name));
    if !published || base_dir.join(RETAINED_FILE).try_exists()? {
        return Ok(());
    }
    match read_owner_marker(base_dir)? {
        Some(owner) if owner.id == id && owner.hostname == hostname() => {
            stop_and_remove(base_dir, backends)
        }
        _ => Ok(()),
    }
}

/// A clone may be the only copy of a child's work, so a dead owner alone never condemns it.
fn is_proven_saved(path: &Path, saved: &HashMap<PathBuf, String>) -> Result<bool> {
    // Before it is published, no child has run in it.
    let unpublished = path
        .file_name()
        .is_some_and(|name| name.to_string_lossy().contains(".creating-"));
    if unpublished || path.join(SAVED_FILE).try_exists()? {
        return Ok(true);
    }
    // A record speaks for its own clone only, not for one another task made at the same path.
    let Some(id) = saved.get(path) else {
        return Ok(false);
    };
    Ok(read_owner_marker(path)?.is_some_and(|owner| owner.id == *id))
}

fn sweep_entry(
    path: &Path,
    probe: &dyn OwnerProbe,
    now: u64,
    options: &SweepOptions,
    result: &mut SweepResult,
) -> Result<()> {
    let abandoned = matches!(
        read_owner_liveness(path, probe, now)?,
        OwnerLiveness::Dead | OwnerLiveness::Reclaimable
    );
    if !abandoned || !is_proven_saved(path, &options.saved)? {
        result.kept.push(path.to_path_buf());
        return Ok(());
    }
    stop_and_remove(path, &options.backends)?;
    result.reclaimed.push(path.to_path_buf());
    Ok(())
}

pub fn sweep_stale_isolations(
    root_dirs: &[PathBuf],
    options: &SweepOptions,
) -> Result<SweepResult> {
    let mut result = SweepResult::default();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let default_probe = process_owner_probe();
    let probe: &dyn OwnerProbe = match &options.probe {
        Some(probe) => probe.as_ref(),
        None => &default_probe,
    };
    let now = options.now.unwrap_or_else(now_ms);
    for root in root_dirs {
        if !seen.insert(root.clone()) {
            continue;
        }
        let entries = match std::fs::read_dir(root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                result.skipped.push(SkippedEntry {
                    path: root.clone(),
                    reason: error.to_string(),
                });
                continue;
            }
        };
        for entry in entries {
            let Ok(entry) = entry else { continue };
            let name = entry.file_name().to_string_lossy().into_owned();
            if !is_isolation_dir_name(&name) {
                continue;
            }
            let path = root.join(&name);
            let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
            if !is_dir {
                result.skipped.push(SkippedEntry {
                    path,
                    reason: "not a directory".to_string(),
                });
                continue;
            }
            if let Err(error) = sweep_entry(&path, probe, now, options, &mut result) {
                result.skipped.push(SkippedEntry {
                    path,
                    reason: error.to_string(),
                });
            }
        }
    }
    Ok(result)
}
