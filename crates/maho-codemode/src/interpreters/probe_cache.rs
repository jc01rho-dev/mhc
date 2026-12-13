//! Port of senpi `interpreters/probe-cache.ts` (senpi#8110): a host-process cache of interpreter
//! `--version` probes keyed by the resolved executable, its probe arguments and its mtime, so a
//! later session (reload, new, child) reuses the answer and a replaced binary is probed again.
//! Only a successful probe is kept; a failed or timed-out probe is retried on the next request.

use std::{
    collections::HashMap,
    future::Future,
    path::Path,
    sync::{Arc, LazyLock, Mutex},
};

type Slot = Arc<tokio::sync::OnceCell<String>>;

#[derive(Default)]
pub struct InterpreterProbeCache {
    entries: Mutex<HashMap<String, Slot>>,
}

impl InterpreterProbeCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// The cached version for this executable as it is on disk now, without probing.
    pub fn peek(&self, resolved_path: &Path, args: &[String]) -> Option<String> {
        let key = cache_key(resolved_path, args)?;
        self.entries
            .lock()
            .expect("interpreter probe cache")
            .get(&key)
            .and_then(|slot| slot.get().cloned())
    }

    /// The cached version, or the answer of `probe` (`Ok(version)` or `Err(detail)`). Concurrent
    /// callers for one key share a single probe; an `Err` is not cached. An executable whose mtime
    /// cannot be read is probed every time.
    pub async fn get_or_probe<F, Fut>(
        &self,
        resolved_path: &Path,
        args: &[String],
        probe: F,
    ) -> Result<String, String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<String, String>>,
    {
        let Some(key) = cache_key(resolved_path, args) else {
            return probe().await;
        };
        let slot = self
            .entries
            .lock()
            .expect("interpreter probe cache")
            .entry(key)
            .or_default()
            .clone();
        slot.get_or_try_init(probe).await.cloned()
    }

    /// Records a version a synchronous caller probed itself; an existing entry is kept.
    pub fn record(&self, resolved_path: &Path, args: &[String], version: impl Into<String>) {
        let Some(key) = cache_key(resolved_path, args) else {
            return;
        };
        let slot = self
            .entries
            .lock()
            .expect("interpreter probe cache")
            .entry(key)
            .or_default()
            .clone();
        // Another caller may have cached this executable first; its answer stands.
        slot.set(version.into()).unwrap_or_default();
    }
}

/// The cache every detector of this host process shares unless it was given its own.
pub static DEFAULT_INTERPRETER_PROBE_CACHE: LazyLock<Arc<InterpreterProbeCache>> =
    LazyLock::new(|| Arc::new(InterpreterProbeCache::new()));

fn cache_key(resolved_path: &Path, args: &[String]) -> Option<String> {
    let modified = std::fs::metadata(resolved_path).ok()?.modified().ok()?;
    let nanos = modified
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    Some(format!(
        "{}\0{}\0{nanos}",
        resolved_path.display(),
        args.join("\0")
    ))
}
