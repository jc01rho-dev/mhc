//! Port of senpi `interpreters/probe-cache.ts` (senpi#8110): a host-process cache of interpreter
//! `--version` probes keyed by the resolved executable, its probe arguments and its identity on
//! disk, so a later session (reload, new, child) reuses the answer and a replaced binary is probed
//! again. Only a successful probe is kept; a failed or timed-out probe is retried on the next
//! request.

use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    future::Future,
    path::Path,
    sync::{Arc, LazyLock, Mutex},
};

/// A wrapper or shim up to this size is identified by its contents as well: rewritten in place
/// inside one filesystem timestamp tick it keeps its mtime and size, so only the bytes tell the two
/// binaries apart (omo#16743). A real bun binary (about 90 MB) keeps the cheap `mtime:size`
/// identity; replacing it in place with one of identical size inside one tick is not a realistic
/// upgrade.
const DIGESTED_BINARY_MAX_BYTES: u64 = 1024 * 1024;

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
    Some(format!(
        "{}\0{}\0{}",
        resolved_path.display(),
        args.join("\0"),
        binary_identity(resolved_path)?
    ))
}

/// What the executable at `resolved_path` is right now: its mtime and size, plus a sha256 of its
/// contents when it is small enough for a wrapper rewrite to keep both. `None` when that cannot be
/// read, so the caller probes every time instead of trusting an identity it could not establish.
fn binary_identity(resolved_path: &Path) -> Option<String> {
    let metadata = std::fs::metadata(resolved_path).ok()?;
    let modified = metadata.modified().ok()?;
    let nanos = modified
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let size = metadata.len();
    let digest = if size > DIGESTED_BINARY_MAX_BYTES {
        String::new()
    } else {
        let bytes = std::fs::read(resolved_path).ok()?;
        format!(":{:x}", Sha256::digest(&bytes))
    };
    Some(format!("{nanos}:{size}{digest}"))
}
