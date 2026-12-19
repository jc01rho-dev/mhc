//! The age prune for the Python bytecode cache this process chose (upstream #16342).
//!
//! With `PYTHONPYCACHEPREFIX` set, CPython ignores existing `__pycache__` folders and compiles every
//! interpreter's modules into the prefix, and nothing removes them again, so the cache grows without
//! limit. [`prune_python_bytecode_cache`] removes the files nothing read or wrote for
//! [`PYTHON_BYTECODE_MAX_AGE_MS`], bounded by [`PYTHON_BYTECODE_PRUNE_MAX_ENTRIES`]. A prefix the
//! user set is never pruned.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

/// A bytecode file nothing read or rewrote for this long belongs to an interpreter or checkout that is gone.
pub const PYTHON_BYTECODE_MAX_AGE_MS: u64 = 30 * 24 * 60 * 60 * 1_000;
/// One prune visits at most this many entries, so a large cache costs a bounded slice of one startup.
pub const PYTHON_BYTECODE_PRUNE_MAX_ENTRIES: usize = 20_000;

/// What one prune visited and removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PruneResult {
    pub visited: usize,
    pub removed: usize,
}

/// Removes bytecode under `root` that nothing read or wrote within [`PYTHON_BYTECODE_MAX_AGE_MS`],
/// then the directories that leaves empty; `root` itself stays. Links are never followed, and an
/// entry another prune removes first is simply skipped.
pub fn prune_python_bytecode_cache(
    root: &Path,
    now: SystemTime,
    max_entries: usize,
) -> PruneResult {
    if !std::fs::symlink_metadata(root).is_ok_and(|metadata| metadata.is_dir()) {
        return PruneResult::default();
    }
    let cutoff = now
        .checked_sub(Duration::from_millis(PYTHON_BYTECODE_MAX_AGE_MS))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let mut budget = PruneBudget {
        left: max_entries,
        visited: 0,
        removed: 0,
    };
    prune_dir(root, cutoff, &mut budget);
    PruneResult {
        visited: budget.visited,
        removed: budget.removed,
    }
}

struct PruneBudget {
    left: usize,
    visited: usize,
    removed: usize,
}

fn prune_dir(dir: &Path, cutoff: SystemTime, budget: &mut PruneBudget) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if budget.left == 0 {
            return;
        }
        budget.left -= 1;
        budget.visited += 1;
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            prune_dir(&path, cutoff, budget);
            std::fs::remove_dir(&path).ok();
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        // A file whose age cannot be read is never assumed stale.
        let Some(freshest) = [metadata.accessed().ok(), metadata.modified().ok()]
            .into_iter()
            .flatten()
            .max()
        else {
            continue;
        };
        if freshest < cutoff && std::fs::remove_file(&path).is_ok() {
            budget.removed += 1;
        }
    }
}

/// The prefix this process chose at startup, when it chose one; empty when the user set either
/// Python variable or no cache directory is known, and then nothing is ever pruned.
static OWNED_PREFIX: OnceLock<Option<PathBuf>> = OnceLock::new();
static PRUNED: OnceLock<()> = OnceLock::new();

/// The prefix this process may prune: the one [`super::setup::startup_process_env`] would set, or
/// `None` when the user set `PYTHONDONTWRITEBYTECODE` or `PYTHONPYCACHEPREFIX` (even to an empty
/// string), since then the cache is theirs.
fn env_has_var(env: &HashMap<String, String>, name: &str, case_insensitive: bool) -> bool {
    if case_insensitive {
        env.keys().any(|key| key.eq_ignore_ascii_case(name))
    } else {
        env.contains_key(name)
    }
}

pub fn owned_python_pycache_prefix(env: &HashMap<String, String>) -> Option<PathBuf> {
    if env_has_var(env, "PYTHONDONTWRITEBYTECODE", cfg!(windows))
        || env_has_var(env, "PYTHONPYCACHEPREFIX", cfg!(windows))
    {
        return None;
    }
    super::setup::python_pycache_prefix(env).map(PathBuf::from)
}

/// Records the prefix chosen from the startup environment, while the process is still
/// single-threaded; a later call keeps the first answer.
pub fn record_owned_prefix(env: &HashMap<String, String>) {
    let _ = OWNED_PREFIX.set(owned_python_pycache_prefix(env));
}

/// One bounded prune per process, off the startup thread: the walk is blocking file I/O over up to
/// [`PYTHON_BYTECODE_PRUNE_MAX_ENTRIES`] entries, so the caller defers it past the first paint.
pub fn schedule_deferred_prune() {
    if PRUNED.set(()).is_err() {
        return;
    }
    let Some(Some(prefix)) = OWNED_PREFIX.get() else {
        return;
    };
    let prefix = prefix.clone();
    std::thread::spawn(move || {
        prune_python_bytecode_cache(
            &prefix,
            SystemTime::now(),
            PYTHON_BYTECODE_PRUNE_MAX_ENTRIES,
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytecode(path: &Path, at: SystemTime) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, "pyc").expect("write");
        std::fs::File::options()
            .write(true)
            .open(path)
            .expect("open")
            .set_times(std::fs::FileTimes::new().set_accessed(at).set_modified(at))
            .expect("set times");
    }

    fn ago(now: SystemTime, ms: u64) -> SystemTime {
        now.checked_sub(Duration::from_millis(ms)).expect("past")
    }

    #[test]
    fn prune_removes_only_stale_files_and_the_directories_they_leave_empty() {
        // given: stale and fresh bytecode under the prefix, and a stale file outside it.
        let now = SystemTime::now();
        let dir = tempfile::tempdir().expect("tempdir");
        let prefix = dir.path().join("pycache");
        let stale = prefix.join("old/checkout/mod.cpython-312.pyc");
        let fresh = prefix.join("usr/lib/os.cpython-313.pyc");
        let outside = dir.path().join("outside.pyc");
        bytecode(&stale, ago(now, PYTHON_BYTECODE_MAX_AGE_MS + 60_000));
        bytecode(&fresh, ago(now, 60_000));
        bytecode(&outside, ago(now, PYTHON_BYTECODE_MAX_AGE_MS * 2));

        // when
        let result = prune_python_bytecode_cache(&prefix, now, PYTHON_BYTECODE_PRUNE_MAX_ENTRIES);

        // then: only the stale file and the directories it leaves empty go; the fresh file, the
        // outside file and the root stay.
        assert_eq!(result.removed, 1);
        assert!(!stale.exists());
        assert!(!prefix.join("old").exists());
        assert!(fresh.exists());
        assert!(outside.exists());
        assert!(prefix.exists());
    }

    #[test]
    fn prune_stops_at_the_entry_bound() {
        let now = SystemTime::now();
        let dir = tempfile::tempdir().expect("tempdir");
        let prefix = dir.path().join("pycache");
        for name in ["a", "b", "c", "d", "e"] {
            bytecode(
                &prefix.join(format!("{name}.cpython-312.pyc")),
                ago(now, PYTHON_BYTECODE_MAX_AGE_MS + 60_000),
            );
        }
        let result = prune_python_bytecode_cache(&prefix, now, 2);
        assert_eq!(
            result,
            PruneResult {
                visited: 2,
                removed: 2
            }
        );
        assert_eq!(std::fs::read_dir(&prefix).expect("read").count(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn prune_does_not_follow_symlinks_inside_the_prefix() {
        // given: stale-looking links inside the prefix pointing outside it.
        let now = SystemTime::now();
        let dir = tempfile::tempdir().expect("tempdir");
        let prefix = dir.path().join("pycache");
        let outside_file = dir.path().join("outside.pyc");
        let outside_dir = dir.path().join("outside-dir");
        bytecode(&outside_file, ago(now, PYTHON_BYTECODE_MAX_AGE_MS + 60_000));
        let inside_file = outside_dir.join("mod.cpython-312.pyc");
        bytecode(&inside_file, ago(now, PYTHON_BYTECODE_MAX_AGE_MS + 60_000));
        std::fs::create_dir_all(&prefix).expect("mkdir");
        std::os::unix::fs::symlink(&outside_file, prefix.join("linked.pyc")).expect("symlink file");
        std::os::unix::fs::symlink(&outside_dir, prefix.join("linked-dir")).expect("symlink dir");

        // when
        let result = prune_python_bytecode_cache(&prefix, now, PYTHON_BYTECODE_PRUNE_MAX_ENTRIES);

        // then: nothing inside the prefix was removed through the links, and both targets outside
        // it are untouched.
        assert_eq!(result.removed, 0);
        assert!(outside_file.exists());
        assert!(inside_file.exists());
        assert!(prefix.join("linked.pyc").exists());
        assert!(prefix.join("linked-dir").exists());
    }

    #[cfg(unix)]
    #[test]
    fn prune_does_not_follow_a_symlink_root() {
        let now = SystemTime::now();
        let dir = tempfile::tempdir().expect("tempdir");
        let outside = dir.path().join("outside");
        let stale = outside.join("mod.cpython-312.pyc");
        bytecode(&stale, ago(now, PYTHON_BYTECODE_MAX_AGE_MS + 60_000));
        let link = dir.path().join("pycache-link");
        std::os::unix::fs::symlink(&outside, &link).expect("symlink root");

        let result = prune_python_bytecode_cache(&link, now, PYTHON_BYTECODE_PRUNE_MAX_ENTRIES);

        assert_eq!(result, PruneResult::default());
        assert!(stale.exists());
    }

    #[test]
    fn prune_without_a_prefix_directory_does_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let result = prune_python_bytecode_cache(
            &dir.path().join("never-created"),
            SystemTime::now(),
            PYTHON_BYTECODE_PRUNE_MAX_ENTRIES,
        );
        assert_eq!(result, PruneResult::default());
    }

    #[test]
    fn the_prefix_is_the_processes_only_when_the_user_set_neither_variable() {
        let env = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
            pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect()
        };
        // `python_pycache_prefix` reads the user cache dir from LOCALAPPDATA on Windows and from an
        // absolute XDG_CACHE_HOME elsewhere.
        let cache = if cfg!(windows) {
            ("LOCALAPPDATA", r"C:\cache")
        } else {
            ("XDG_CACHE_HOME", "/cache")
        };
        assert_eq!(
            owned_python_pycache_prefix(&env(&[cache])),
            Some(PathBuf::from(cache.1).join("mhc").join("pycache"))
        );
        for set in ["PYTHONDONTWRITEBYTECODE", "PYTHONPYCACHEPREFIX"] {
            assert_eq!(
                owned_python_pycache_prefix(&env(&[cache, (set, "")])),
                None,
                "{set}"
            );
        }
        let mixed_case = env(&[("PythonPycachePrefix", "/custom")]);
        assert!(env_has_var(&mixed_case, "PYTHONPYCACHEPREFIX", true));
        assert!(!env_has_var(&mixed_case, "PYTHONPYCACHEPREFIX", false));
    }
}
