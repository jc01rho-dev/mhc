//! Extra worker tools (spec §6): a worker process calls a tool of the parent's live runtime
//! through request/response files under `<state dir>/workpools/calls/`.
//!
//! The worker writes `<call id>.req.json` (`{pool_id, task_id, tool, params}`); the parent's
//! [`Bridge`] executes the call when the tool is granted to that pool and writes
//! `<call id>.res.json` (`{ok, text, is_error}`). Both sides use temp-file + rename, so a reader
//! never sees a partial file. The parent serves the directory only while it owns pools that grant
//! extra tools; both sides wake on a change of the directory, with a check interval as fallback.
use crate::model::{PoolStatus, codes};
use crate::store::PoolStore;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::Duration;
use tokio::sync::watch;

/// How often the parent looks for calls, and a worker for its answer, when no directory watcher
/// could be started.
pub const CALL_CHECK: Duration = Duration::from_millis(100);
/// The fallback check interval while a directory watcher wakes both sides on each change.
pub const CALL_FALLBACK: Duration = Duration::from_secs(1);
/// How often the parent re-checks which pools grant tools when no record change woke it.
pub const GRANT_RECHECK: Duration = Duration::from_secs(5);
/// How long a worker waits for the parent to answer a call.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallRequest {
    pub pool_id: String,
    pub task_id: String,
    pub tool: String,
    pub params: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallResponse {
    pub text: String,
    pub is_error: bool,
}

pub fn calls_dir(store: &PoolStore) -> PathBuf {
    store.dir().join("calls")
}

fn write_atomic(dir: &Path, name: &str, value: &impl Serialize) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
    let bytes = serde_json::to_vec(value).map_err(std::io::Error::other)?;
    let written = std::fs::File::create(&tmp).and_then(|mut file| {
        file.write_all(&bytes)?;
        file.sync_all()
    });
    written
        .and_then(|()| std::fs::rename(&tmp, dir.join(name)))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
}

/// Wakes a waiter as soon as a directory changes instead of at its next check.
// PERF-DIVERGENCE(docs/cleanroom/specs/workpool.md §6): the parent looks for calls and a worker for
// its answer every 100 ms; this port also wakes both on a file-system event in the directory, keeping
// a 1 s check as the fallback (100 ms when no watcher can be started).
pub(crate) struct DirWake {
    changes: watch::Receiver<u64>,
    watcher: Option<notify::RecommendedWatcher>,
    /// The directory this wake watches, by (device, inode) where the platform exposes it, so a
    /// directory removed and recreated at the same path is not mistaken for the watched one.
    dir_id: Option<(u64, u64)>,
}

impl std::fmt::Debug for DirWake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirWake")
            .field("watching", &self.watcher.is_some())
            .finish_non_exhaustive()
    }
}

impl DirWake {
    /// Watches `dir` (an existing directory, not its subdirectories). Reads never wake; removals
    /// wake only when `removals` is set.
    pub(crate) fn watch(dir: &Path, removals: bool) -> Self {
        use notify::Watcher;
        let (changed, changes) = watch::channel(0_u64);
        let watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            if matches!(&event, Ok(event) if event.kind.is_access() || (!removals && event.kind.is_remove()))
            {
                return;
            }
            changed.send_modify(|n| *n = n.wrapping_add(1));
        })
        .and_then(|mut watcher| {
            watcher.watch(dir, notify::RecursiveMode::NonRecursive)?;
            Ok(watcher)
        })
        .ok();
        Self {
            changes,
            watcher,
            dir_id: dir_identity(dir),
        }
    }

    pub(crate) fn is_watching(&self) -> bool {
        self.watcher.is_some()
    }

    /// Tests only: a wake with a live watcher whose change channel is closed, so the
    /// closed-channel paths of [`DirWake::wait`] and [`wait_for_work`] can be exercised.
    #[cfg(test)]
    pub(crate) fn with_closed_channel(dir: &Path) -> Self {
        use notify::Watcher;
        let watcher = notify::recommended_watcher(|_: notify::Result<notify::Event>| {})
            .and_then(|mut watcher| {
                watcher.watch(dir, notify::RecursiveMode::NonRecursive)?;
                Ok(watcher)
            })
            .ok();
        let (sender, changes) = watch::channel(0_u64);
        drop(sender);
        Self {
            changes,
            watcher,
            dir_id: dir_identity(dir),
        }
    }

    /// Whether the directory currently at `dir`'s path is still the one this wake watches.
    fn watches(&self, dir: &Path) -> bool {
        self.watcher.is_some()
            && match (self.dir_id, dir_identity(dir)) {
                (Some(stored), Some(current)) => stored == current,
                _ => true,
            }
    }

    /// A receiver that reports the changes after this call; take it before checking the directory.
    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        let mut seen = self.changes.clone();
        seen.mark_unchanged();
        seen
    }

    /// Waits until the directory changed since `seen` last returned, or the fallback interval.
    pub(crate) async fn wait(&self, seen: &mut watch::Receiver<u64>) {
        if !self.is_watching() {
            tokio::time::sleep(CALL_CHECK).await;
            return;
        }
        if let Ok(Err(_)) = tokio::time::timeout(CALL_FALLBACK, seen.changed()).await {
            // The watcher stopped reporting: fall back to the plain check interval.
            tokio::time::sleep(CALL_CHECK).await;
        }
    }
}

/// The wake of a worker's calls directory, shared by all its calls (one watcher per directory).
///
/// The cache holds weak references only: the watcher (an OS thread and a platform instance)
/// lives while a call is waiting on it and is released with the last waiter, so distinct
/// directories used in sequence do not leak watchers for the rest of the process. A cached wake
/// that no longer watches the directory now at the path (removed and recreated) is replaced.
pub(crate) fn answer_wake(dir: &Path) -> Arc<DirWake> {
    static WAKES: OnceLock<Mutex<HashMap<PathBuf, Weak<DirWake>>>> = OnceLock::new();
    let mut wakes = WAKES
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    wakes.retain(|_, wake| wake.strong_count() > 0);
    if let Some(wake) = wakes.get(dir).and_then(Weak::upgrade)
        && wake.watches(dir)
    {
        return wake;
    }
    let wake = Arc::new(DirWake::watch(dir, false));
    if wake.is_watching() {
        wakes.insert(dir.to_path_buf(), Arc::downgrade(&wake));
    }
    wake
}

#[cfg(unix)]
fn dir_identity(dir: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(dir)
        .ok()
        .map(|metadata| (metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn dir_identity(_dir: &Path) -> Option<(u64, u64)> {
    None
}

/// Worker side: sends one call and waits for the answer.
pub async fn call(store: &PoolStore, request: &CallRequest) -> CallResponse {
    let dir = calls_dir(store);
    let id = uuid::Uuid::new_v4().simple().to_string();
    // Watching starts before the request exists, so the answer's arrival cannot be missed.
    let watching = std::fs::create_dir_all(&dir).and_then(|()| {
        let wake = answer_wake(&dir);
        let seen = wake.subscribe();
        write_atomic(&dir, &format!("{id}.req.json"), request).map(|()| (wake, seen))
    });
    let (wake, mut seen) = match watching {
        Ok(watching) => watching,
        Err(error) => {
            return CallResponse {
                text: format!(
                    "{}: cannot reach the parent session: {error}",
                    codes::TOOLS_UNAVAILABLE
                ),
                is_error: true,
            };
        }
    };
    let response_path = dir.join(format!("{id}.res.json"));
    let deadline = tokio::time::Instant::now() + CALL_TIMEOUT;
    while tokio::time::Instant::now() < deadline {
        if let Ok(bytes) = std::fs::read(&response_path) {
            let _ = std::fs::remove_file(&response_path);
            return serde_json::from_slice(&bytes).unwrap_or_else(|error| CallResponse {
                text: format!(
                    "{}: unreadable answer from the parent session: {error}",
                    codes::TOOLS_UNAVAILABLE
                ),
                is_error: true,
            });
        }
        wake.wait(&mut seen).await;
    }
    let _ = std::fs::remove_file(dir.join(format!("{id}.req.json")));
    CallResponse {
        text: format!(
            "{}: the parent session did not answer",
            codes::TOOLS_UNAVAILABLE
        ),
        is_error: true,
    }
}

/// Executes a granted tool in the parent runtime.
pub type Executor =
    std::sync::Arc<dyn Fn(String, Value) -> crate::host::BoxFuture<CallResponse> + Send + Sync>;

/// Parent side: waits for a call or a pool record change, at most the fallback interval; returns
/// whether the records changed.
pub(crate) async fn wait_for_work(
    calls: &DirWake,
    calls_seen: &mut watch::Receiver<u64>,
    records: &DirWake,
    records_seen: &mut watch::Receiver<u64>,
) -> bool {
    // A closed channel means a watcher stopped reporting: fall back to the plain check interval
    // instead of waiting out the 1 s fallback.
    if !calls.is_watching()
        || !records.is_watching()
        || calls_seen.has_changed().is_err()
        || records_seen.has_changed().is_err()
    {
        tokio::time::sleep(CALL_CHECK).await;
        let changed = records.is_watching() && records_seen.has_changed().unwrap_or(false);
        records_seen.mark_unchanged();
        return changed;
    }
    tokio::select! {
        result = calls_seen.changed() => {
            if result.is_err() {
                tokio::time::sleep(CALL_CHECK).await;
            }
            false
        }
        result = records_seen.changed() => {
            if result.is_err() {
                tokio::time::sleep(CALL_CHECK).await;
            }
            true
        }
        () = tokio::time::sleep(CALL_FALLBACK) => false,
    }
}

/// Parent side: answers the pending calls once.
pub async fn serve_once(store: &PoolStore, execute: &Executor) {
    let dir = calls_dir(store);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let pending: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".req.json") && !n.starts_with('.'))
        })
        .collect();
    for path in pending {
        let Some(id) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".req.json"))
            .map(str::to_owned)
        else {
            continue;
        };
        let request: Option<CallRequest> = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok());
        let _ = std::fs::remove_file(&path);
        let response = match request {
            None => CallResponse {
                text: format!("{}: malformed tool call", codes::INVALID_INPUT),
                is_error: true,
            },
            Some(request) => match store.load(&request.pool_id) {
                Ok(Some(record))
                    if record.status != PoolStatus::Cancelled
                        && record.tools.contains(&request.tool)
                        && record.worker(&request.task_id).is_some() =>
                {
                    execute(request.tool, request.params).await
                }
                Ok(_) => CallResponse {
                    text: format!(
                        "{}: this tool is not granted to this worker",
                        codes::POLICY_DENIED
                    ),
                    is_error: true,
                },
                Err(error) => CallResponse {
                    text: error.to_string(),
                    is_error: true,
                },
            },
        };
        if let Err(error) = write_atomic(&dir, &format!("{id}.res.json"), &response) {
            maho_ext_api::diagnostic(&format!(
                "workpool: cannot answer a worker tool call: {error}"
            ));
        }
    }
}

/// Whether any pool in `store` grants extra tools and is not cancelled.
pub fn has_granting_pools(store: &PoolStore) -> bool {
    store.load_all().into_iter().any(|(_, loaded)| {
        loaded
            .is_ok_and(|record| record.status != PoolStatus::Cancelled && !record.tools.is_empty())
    })
}
