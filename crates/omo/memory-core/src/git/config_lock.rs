//! Git lock contention detection, retry policies, and serialized config mutations.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::Duration;

use super::errors::GitError;

const ATTEMPTS: usize = 5;
const BASE_DELAY_MS: u64 = 25;

static CONFIG_LOCKS: Mutex<Option<HashMap<PathBuf, Arc<Mutex<()>>>>> = Mutex::new(None);

fn get_dir_lock(dir: &Path) -> Arc<Mutex<()>> {
    let mut guard = CONFIG_LOCKS.lock().unwrap();
    let map = guard.get_or_insert_with(HashMap::new);
    let key = dir.to_path_buf();
    map.entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

#[cfg(test)]
pub(crate) fn config_mutation_lock_is_held(dir: &Path) -> bool {
    matches!(
        get_dir_lock(dir).try_lock(),
        Err(std::sync::TryLockError::WouldBlock)
    )
}

/// Tests whether an error message or GitError represents Git config file lock contention.
pub fn is_git_config_lock_error_str(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("could not lock config file")
        || (lower.contains("unable to create '") && lower.contains("config.lock'"))
}

/// Tests whether a GitError represents Git config file lock contention.
pub fn is_git_config_lock_error(err: &GitError) -> bool {
    is_git_config_lock_error_str(&err.to_string())
}

/// Tests whether an error message or GitError represents any transient Git lock contention.
pub fn is_git_lock_error_str(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("could not lock config file")
        || (lower.contains("unable to create '") && lower.contains(".lock'"))
        || lower.contains("cannot lock ref")
        || lower.contains("another git process seems to be running")
}

/// Tests whether a GitError represents any transient Git lock contention.
pub fn is_git_lock_error(err: &GitError) -> bool {
    is_git_lock_error_str(&err.to_string())
}

/// A concurrent prune can remove an empty object fanout directory just before Git writes into it.
pub fn is_git_object_dir_race_error_str(text: &str) -> bool {
    text.to_ascii_lowercase()
        .contains("unable to create temporary file: no such file or directory")
}

/// Object-directory maintenance failures are retryable, but are not stranded lock files.
pub fn is_git_object_dir_race_error(err: &GitError) -> bool {
    is_git_object_dir_race_error_str(&err.to_string())
}

/// Executes a config mutation serialized per repository directory with retries.
pub fn with_serialized_git_config_mutation<T, F>(dir: &Path, mutate: F) -> Result<T, GitError>
where
    F: FnMut() -> Result<T, GitError>,
{
    let lock = get_dir_lock(dir);
    let _guard = lock.lock().unwrap();
    retry_config_mutation(mutate)
}

fn retry_config_mutation<T, F>(mutate: F) -> Result<T, GitError>
where
    F: FnMut() -> Result<T, GitError>,
{
    retry_while(mutate, is_git_config_lock_error)
}

/// Retries transient Git lock contention and the object-directory maintenance race.
pub fn with_git_lock_retry<T, F>(operation: F) -> Result<T, GitError>
where
    F: FnMut() -> Result<T, GitError>,
{
    with_git_transient_retry(operation)
}

/// The same retry policy for sync-engine adapters that preserve a different error type.
pub fn with_git_transient_retry<T, E, F>(operation: F) -> Result<T, E>
where
    E: std::fmt::Display,
    F: FnMut() -> Result<T, E>,
{
    retry_while(operation, |err| {
        let text = err.to_string();
        is_git_lock_error_str(&text) || is_git_object_dir_race_error_str(&text)
    })
}

fn retry_while<T, E>(
    mut operation: impl FnMut() -> Result<T, E>,
    retryable: impl Fn(&E) -> bool,
) -> Result<T, E> {
    for retry in 0..ATTEMPTS - 1 {
        match operation() {
            Err(err) if retryable(&err) => sleep(Duration::from_millis(BASE_DELAY_MS << retry)),
            outcome => return outcome,
        }
    }
    operation()
}
