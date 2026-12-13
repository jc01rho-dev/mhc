//! Port of senpi packages/coding-agent/src/core/lockfile-policy.ts.

#[cfg(unix)]
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const FILE_STORAGE_LOCK_STALE_MS: u64 = 30_000;
pub const FILE_STORAGE_LOCK_UPDATE_MS: u64 = 10_000;
pub const FILE_STORAGE_LOCK_RETRY_BUDGET_MS: u64 = 5_500;
pub const FILE_STORAGE_LOCK_RETRY_MIN_DELAY_MS: u64 = 100;
pub const FILE_STORAGE_LOCK_RETRY_MAX_DELAY_MS: u64 = 1_000;
pub const FILE_STORAGE_SYNC_LOCK_BUDGET_MS: u64 = 1_000;

/// senpi `LocalCredentialStoreBusyError` (senpi#7279): one asynchronous operation in this process holds the
/// credential store lock while a synchronous writer waits for it. Waiting would stall the event loop, so the
/// sync writer fails fast instead; the caller retries once the local operation settles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalCredentialStoreBusyError {
    pub path: String,
}

impl LocalCredentialStoreBusyError {
    pub fn new(path: impl Into<String>) -> Self {
        Self { path: path.into() }
    }

    pub fn message(&self) -> String {
        "A local asynchronous credential operation holds the store lock. Retry after it completes."
            .to_owned()
    }
}

impl std::fmt::Display for LocalCredentialStoreBusyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for LocalCredentialStoreBusyError {}

/// senpi `localAsyncAuthLocks` (senpi#7279): the resolved paths this process's asynchronous operations hold the
/// store lock for, keyed by an owner token so a release never clears another holder's claim.
static LOCAL_ASYNC_AUTH_LOCKS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, u64>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));
static LOCAL_ASYNC_AUTH_LOCK_OWNER: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

fn local_async_lock_path(path: &str) -> PathBuf {
    match std::path::absolute(path) {
        Ok(resolved) => resolved,
        Err(_) => PathBuf::from(path),
    }
}

/// Claims `path` for one asynchronous holder and returns its owner token.
pub fn claim_local_async_auth_lock(path: &str) -> u64 {
    let owner = LOCAL_ASYNC_AUTH_LOCK_OWNER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    LOCAL_ASYNC_AUTH_LOCKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(local_async_lock_path(path), owner);
    owner
}

/// Releases `path` when `owner` still owns it.
pub fn release_local_async_auth_lock(path: &str, owner: u64) {
    let mut locks = LOCAL_ASYNC_AUTH_LOCKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = local_async_lock_path(path);
    if locks.get(&key) == Some(&owner) {
        locks.remove(&key);
    }
}

/// Whether one of this process's asynchronous operations holds `path`'s store lock right now.
pub fn has_local_async_auth_lock(path: &str) -> bool {
    LOCAL_ASYNC_AUTH_LOCKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains_key(&local_async_lock_path(path))
}

#[cfg(unix)]
#[derive(Clone)]
pub struct FactsLockBrokerConfig {
    pub endpoint: PathBuf,
    pub auth_path: PathBuf,
    pub settings_path: PathBuf,
}

#[cfg(unix)]
static FACTS_LOCK_BROKER: OnceLock<Mutex<Option<FactsLockBrokerConfig>>> = OnceLock::new();

#[cfg(unix)]
fn broker_config() -> Option<FactsLockBrokerConfig> {
    FACTS_LOCK_BROKER.get()?.lock().ok()?.clone()
}

#[cfg(unix)]
pub fn install_facts_lock_broker(config: FactsLockBrokerConfig) {
    *FACTS_LOCK_BROKER
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(config);
}

#[cfg(unix)]
pub struct FactsLockBrokerScope;

#[cfg(unix)]
impl FactsLockBrokerScope {
    pub fn install(config: FactsLockBrokerConfig) -> Self {
        install_facts_lock_broker(config);
        Self
    }
}

#[cfg(unix)]
impl Drop for FactsLockBrokerScope {
    fn drop(&mut self) {
        clear_facts_lock_broker();
    }
}

#[cfg(unix)]
pub fn facts_lock_broker_config_from_environment() -> Result<Option<FactsLockBrokerConfig>, String>
{
    let endpoint = match std::env::var_os("MAHO_FACTS_LOCK_BROKER") {
        Some(value) => PathBuf::from(value),
        None => return Ok(None),
    };
    let auth_path = std::env::var_os("MAHO_FACTS_AUTH_LOCK_TARGET")
        .map(PathBuf::from)
        .ok_or("facts broker auth target is missing")?;
    let settings_path = std::env::var_os("MAHO_FACTS_SETTINGS_LOCK_TARGET")
        .map(PathBuf::from)
        .ok_or("facts broker settings target is missing")?;
    Ok(Some(FactsLockBrokerConfig {
        endpoint,
        auth_path,
        settings_path,
    }))
}

#[cfg(unix)]
pub fn clear_facts_lock_broker() {
    if let Some(config) = FACTS_LOCK_BROKER.get() {
        *config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

pub fn facts_lock_broker_enabled() -> bool {
    #[cfg(unix)]
    {
        broker_config().is_some()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialStoreBusyError {
    pub path: String,
    pub waited_ms: u64,
}

impl CredentialStoreBusyError {
    pub fn new(path: impl Into<String>, waited_ms: u64) -> Self {
        Self {
            path: path.into(),
            waited_ms,
        }
    }

    pub fn message(&self) -> String {
        format!(
            "Credential store is busy: lock {} was held for {}ms. Another omo process may be refreshing credentials; close unused sessions if contention persists.",
            self.path, self.waited_ms
        )
    }
}

impl std::fmt::Display for CredentialStoreBusyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for CredentialStoreBusyError {}

pub fn is_lock_error(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::WouldBlock
}

fn lock_dir(path: &str) -> PathBuf {
    let mut name = Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    name.push_str(".lock");
    Path::new(path).with_file_name(name)
}

#[derive(Debug)]
pub struct LockGuard {
    dir: PathBuf,
    held: Option<crate::file_lock::HeldFileLock>,
    #[cfg(unix)]
    broker: Option<UnixStream>,
    #[cfg(unix)]
    broker_key: Option<&'static str>,
    /// senpi#7279: the local async claim this guard owns, released when the guard drops.
    local_async_claim: Option<(PathBuf, u64)>,
}

impl LockGuard {
    pub fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        if let Some((path, owner)) = self.local_async_claim.take() {
            release_local_async_auth_lock(&path.to_string_lossy(), owner);
        }
        #[cfg(unix)]
        if self.broker.is_some() {
            return;
        }
        if let Some(held) = &self.held {
            held.release();
        }
        // Removal happens only under the reclaim lock, so a reclaimer between its stale recheck and
        // its rename never sees this directory replaced by a new owner's. A reclaim in progress wins
        // and the directory is left for the staleness timeout; waiting here could hang on a frozen
        // reclaimer.
        let Ok(reclaim) = open_reclaim_lock(&self.dir) else {
            return;
        };
        if reclaim.try_lock().is_err() {
            return;
        }
        if self
            .held
            .as_ref()
            .is_some_and(|held| !held.owns_directory())
        {
            return;
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl LockGuard {
    pub fn held_lock(&self) -> Option<crate::file_lock::HeldFileLock> {
        self.held.clone()
    }
    pub fn assert_held(&self) -> Result<(), String> {
        self.held
            .as_ref()
            .map_or(Ok(()), |held| held.assert_held().map_err(|e| e.to_string()))
    }
    pub fn broker_write(&mut self, content: &str) -> Result<bool, String> {
        self.assert_held()?;
        #[cfg(unix)]
        if let Some(stream) = &mut self.broker {
            let message =
                serde_json::json!({"key": self.broker_key.unwrap_or_default(), "write": content});
            writeln!(stream, "{message}").map_err(|error| error.to_string())?;
            let mut response = Vec::new();
            BufReader::new(stream.try_clone().map_err(|error| error.to_string())?)
                .take(16 * 1024)
                .read_until(b'\n', &mut response)
                .map_err(|error| error.to_string())?;
            if response.last() != Some(&b'\n') {
                return Err("invalid broker response frame".into());
            }
            let result: BrokerResponse =
                serde_json::from_slice(&response).map_err(|error| error.to_string())?;
            return result.result.map(|()| true);
        }
        let _ = content;
        Ok(false)
    }
}

#[cfg(unix)]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct BrokerResponse {
    result: Result<(), String>,
}

/// The directory a lock target lives in, resolved through `.`, `..` and symlinks, plus its file name.
/// The host lock directory sits beside the target, so two spellings with the same identity share it.
#[cfg(unix)]
fn lock_target_identity(path: &Path) -> Option<(PathBuf, std::ffi::OsString)> {
    let name = path.file_name()?.to_owned();
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    Some((std::fs::canonicalize(parent).ok()?, name))
}

/// A broker-owned file spelled another way must still reach the broker: falling back to the host lock
/// there would let two processes write the same credential file under different locks.
#[cfg(unix)]
fn same_lock_target(path: &Path, target: &Path) -> bool {
    path == target
        || lock_target_identity(path)
            .is_some_and(|identity| lock_target_identity(target).as_ref() == Some(&identity))
}

#[cfg(unix)]
fn broker_target(path: &str, config: &FactsLockBrokerConfig) -> Option<&'static str> {
    let path = Path::new(path);
    if same_lock_target(path, &config.auth_path) {
        Some("auth")
    } else if same_lock_target(path, &config.settings_path) {
        Some("settings")
    } else {
        None
    }
}

#[cfg(unix)]
fn broker_refresh_target(path: &str, config: &FactsLockBrokerConfig) -> Option<String> {
    let path = Path::new(path);
    let name = path.file_name()?;
    let auth_name = config.auth_path.file_name()?.to_str()?;
    let identity = name
        .to_str()?
        .strip_prefix(auth_name)?
        .strip_prefix(".refresh-")?;
    let valid = identity.len() == 64
        && identity
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    (valid && same_lock_target(path, &config.auth_path.with_file_name(name)))
        .then(|| format!("refresh:{identity}"))
}

#[cfg(unix)]
fn acquire_broker_lease_with(
    config: &FactsLockBrokerConfig,
    path: &str,
    budget_ms: u64,
) -> Result<Option<LockGuard>, CredentialStoreBusyError> {
    let write_key = broker_target(path, config);
    let Some(key) = write_key
        .map(str::to_owned)
        .or_else(|| broker_refresh_target(path, config))
    else {
        return Ok(None);
    };
    let started = Instant::now();
    let mut stream = UnixStream::connect(&config.endpoint)
        .map_err(|error| CredentialStoreBusyError::new(format!("{path}: {error}"), 0))?;
    let timeout = Duration::from_millis(budget_ms.max(1));
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|error| CredentialStoreBusyError::new(format!("{path}: {error}"), 0))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|error| CredentialStoreBusyError::new(format!("{path}: {error}"), 0))?;
    let request = serde_json::json!({"acquire": key, "budget_ms": budget_ms});
    writeln!(stream, "{request}")
        .map_err(|error| CredentialStoreBusyError::new(format!("{path}: {error}"), 0))?;
    let mut response = Vec::new();
    let frame_size = BufReader::new(
        stream
            .try_clone()
            .map_err(|error| CredentialStoreBusyError::new(format!("{path}: {error}"), 0))?,
    )
    .take(16 * 1024)
    .read_until(b'\n', &mut response)
    .map_err(|error| {
        CredentialStoreBusyError::new(
            format!("{path}: {error}"),
            started.elapsed().as_millis() as u64,
        )
    })?;
    if frame_size == 0 || response.last() != Some(&b'\n') {
        return Err(CredentialStoreBusyError::new(
            format!("{path}: invalid broker response frame"),
            started.elapsed().as_millis() as u64,
        ));
    }
    let response: BrokerResponse = serde_json::from_slice(&response)
        .map_err(|error| CredentialStoreBusyError::new(format!("{path}: {error}"), 0))?;
    response.result.map_err(|error| {
        CredentialStoreBusyError::new(
            format!("{path}: {error}"),
            started.elapsed().as_millis() as u64,
        )
    })?;
    Ok(Some(LockGuard {
        dir: lock_dir(path),
        held: None,
        broker: Some(stream),
        broker_key: write_key,
        local_async_claim: None,
    }))
}

/// A refresh lock is distinct from the auth-file write lock and scoped to one provider and slot.
pub fn refresh_lock_path(auth_path: &str, provider_id: &str, slot_name: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update((provider_id.len() as u64).to_be_bytes());
    hash.update(provider_id.as_bytes());
    hash.update(slot_name.as_bytes());
    format!("{auth_path}.refresh-{:x}", hash.finalize())
}

fn contended() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::WouldBlock, "ELOCKED")
}

fn is_stale(dir: &Path) -> bool {
    std::fs::metadata(dir)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age.as_millis() as u64 > FILE_STORAGE_LOCK_STALE_MS)
}

/// `<lock>.reclaim` beside the lock directory. It is never removed: every reclaimer and every
/// releasing owner must lock the same file across directory replacements.
fn open_reclaim_lock(dir: &Path) -> std::io::Result<std::fs::File> {
    let mut name = dir.file_name().unwrap_or_default().to_os_string();
    name.push(".reclaim");
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.with_file_name(name))
}

fn try_acquire(dir: &Path) -> std::io::Result<()> {
    match std::fs::create_dir(dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            if is_stale(dir) {
                reclaim_stale_lock(dir)?;
                // Another process can take the freed name before this create: contention, not failure.
                return std::fs::create_dir(dir).map_err(|error| {
                    if error.kind() == std::io::ErrorKind::AlreadyExists {
                        contended()
                    } else {
                        error
                    }
                });
            }
            Err(contended())
        }
        Err(error) => Err(error),
    }
}

/// Take a stale lock directory away without letting two processes both win.
///
/// A plain `remove_dir_all` + `create_dir` is a check-then-act race and, on NTFS, fails outright
/// while the victim's handles are still open (the directory enters delete-pending). Renaming the
/// directory is the atomic claim: exactly one racer's rename succeeds, and whoever wins then owns
/// the name and can create a fresh lock directory.
///
/// The rename alone does not prove the renamed directory is the stale one: a new owner can create a
/// fresh directory after the caller's first check. Reclaimers and releasing owners therefore
/// serialize on the reclaim lock, and staleness is checked again under it, so the directory that
/// passes the recheck is the one renamed.
fn reclaim_stale_lock(dir: &Path) -> std::io::Result<()> {
    let reclaim = open_reclaim_lock(dir)?;
    reclaim.try_lock()?;
    if !is_stale(dir) {
        return Err(contended());
    }
    let claimed = dir.with_file_name(format!(
        ".{}.stale.{}",
        dir.file_name().unwrap_or_default().to_string_lossy(),
        uuid::Uuid::new_v4()
    ));
    match std::fs::rename(dir, &claimed) {
        Ok(()) => {
            // The claim is ours; a failed cleanup only leaves a directory behind, never the lock.
            let _ = std::fs::remove_dir_all(&claimed);
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        // Another racer claimed it first: report contention, not corruption.
        Err(_) => Err(contended()),
    }
}

pub fn acquire_lock_sync(
    path: &str,
    budget_ms: u64,
) -> Result<LockGuard, CredentialStoreBusyError> {
    #[cfg(unix)]
    return acquire_lock_sync_with_config(path, budget_ms, broker_config().as_ref());
    #[cfg(not(unix))]
    acquire_host_lock_sync(path, budget_ms)
}

#[cfg(unix)]
fn acquire_lock_sync_with_config(
    path: &str,
    budget_ms: u64,
    config: Option<&FactsLockBrokerConfig>,
) -> Result<LockGuard, CredentialStoreBusyError> {
    if let Some(config) = config
        && let Some(guard) = acquire_broker_lease_with(config, path, budget_ms)?
    {
        return Ok(guard);
    }
    acquire_host_lock_sync(path, budget_ms)
}

pub fn acquire_host_lock_sync(
    path: &str,
    budget_ms: u64,
) -> Result<LockGuard, CredentialStoreBusyError> {
    let dir = lock_dir(path);
    if let Some(parent) = dir.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let started = Instant::now();
    let mut delay_ms = FILE_STORAGE_LOCK_RETRY_MIN_DELAY_MS;
    loop {
        match try_acquire(&dir) {
            Ok(()) => {
                let held = crate::file_lock::HeldFileLock::new(Path::new(path), &dir, None)
                    .map_err(|e| CredentialStoreBusyError::new(format!("{path}: {e}"), 0))?;
                held.start_heartbeat();
                return Ok(LockGuard {
                    dir,
                    held: Some(held),
                    #[cfg(unix)]
                    broker: None,
                    #[cfg(unix)]
                    broker_key: None,
                    local_async_claim: None,
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                // senpi#7279: a local asynchronous holder is *this* process's own work, so waiting for it would
                // stall the caller behind something only it can settle. Fail fast instead of burning the budget.
                if has_local_async_auth_lock(path) {
                    let busy = LocalCredentialStoreBusyError::new(path);
                    return Err(CredentialStoreBusyError::new(
                        format!("{path}: {}", busy.message()),
                        0,
                    ));
                }
                let waited = started.elapsed().as_millis() as u64;
                if waited >= budget_ms {
                    return Err(CredentialStoreBusyError::new(path, waited));
                }
                std::thread::sleep(Duration::from_millis(
                    delay_ms.min(budget_ms.saturating_sub(waited)).max(1),
                ));
                delay_ms = (delay_ms * 2).min(FILE_STORAGE_LOCK_RETRY_MAX_DELAY_MS);
            }
            Err(error) => {
                return Err(CredentialStoreBusyError::new(
                    format!("{path}: {error}"),
                    started.elapsed().as_millis() as u64,
                ));
            }
        }
    }
}

pub async fn acquire_lock_async(
    path: &str,
    budget_ms: u64,
) -> Result<LockGuard, CredentialStoreBusyError> {
    // senpi#7279: while this asynchronous holder waits for or holds the lock, the store lock is this process's
    // own, so a synchronous writer to the same path fails fast rather than stalling behind it. The claim is
    // released when the returned guard drops, because the async operation owns the lock until then.
    let owner = claim_local_async_auth_lock(path);
    let result = acquire_lock_async_inner(path, budget_ms).await;
    match result {
        Ok(mut guard) => {
            guard.local_async_claim = Some((local_async_lock_path(path), owner));
            Ok(guard)
        }
        Err(error) => {
            release_local_async_auth_lock(path, owner);
            Err(error)
        }
    }
}

async fn acquire_lock_async_inner(
    path: &str,
    budget_ms: u64,
) -> Result<LockGuard, CredentialStoreBusyError> {
    #[cfg(unix)]
    if broker_config().is_some() {
        let path = path.to_owned();
        return tokio::task::spawn_blocking(move || acquire_lock_sync(&path, budget_ms))
            .await
            .map_err(|error| CredentialStoreBusyError::new(error.to_string(), 0))?;
    }
    let dir = lock_dir(path);
    if let Some(parent) = dir.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let started = Instant::now();
    let mut delay_ms = FILE_STORAGE_LOCK_RETRY_MIN_DELAY_MS;
    loop {
        match try_acquire(&dir) {
            Ok(()) => {
                let held = crate::file_lock::HeldFileLock::new(Path::new(path), &dir, None)
                    .map_err(|e| CredentialStoreBusyError::new(format!("{path}: {e}"), 0))?;
                held.start_heartbeat();
                return Ok(LockGuard {
                    dir,
                    held: Some(held),
                    #[cfg(unix)]
                    broker: None,
                    #[cfg(unix)]
                    broker_key: None,
                    local_async_claim: None,
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                let waited = started.elapsed().as_millis() as u64;
                if waited >= budget_ms {
                    return Err(CredentialStoreBusyError::new(path, waited));
                }
                tokio::time::sleep(Duration::from_millis(
                    delay_ms.min(budget_ms.saturating_sub(waited)).max(1),
                ))
                .await;
                delay_ms = (delay_ms * 2).min(FILE_STORAGE_LOCK_RETRY_MAX_DELAY_MS);
            }
            Err(error) => {
                return Err(CredentialStoreBusyError::new(
                    format!("{path}: {error}"),
                    started.elapsed().as_millis() as u64,
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_lock_child_process() {
        use std::io::{BufRead, Write};
        let Some(path) = std::env::var_os("MAHO_TEST_REFRESH_LOCK_CHILD") else {
            return;
        };
        let path = path.to_string_lossy();
        let _guard = acquire_host_lock_sync(&path, 0).expect("child lock");
        println!("CHILD_REFRESH_LOCK_READY");
        std::io::stdout().flush().expect("flush child event");
        let mut line = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut line)
            .expect("release");
    }

    #[tokio::test]
    async fn refresh_lock_excludes_another_process() {
        use std::process::Stdio;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let tmp = tempfile::tempdir().expect("tempdir");
        let auth = tmp.path().join("auth.json");
        let path = refresh_lock_path(&auth.to_string_lossy(), "fixture", "work");
        let mut child =
            tokio::process::Command::new(std::env::current_exe().expect("test executable"))
                .args([
                    "--exact",
                    "lockfile_policy::tests::refresh_lock_child_process",
                    "--nocapture",
                ])
                .env("MAHO_TEST_REFRESH_LOCK_CHILD", &path)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .expect("spawn child test");
        let mut output = BufReader::new(child.stdout.take().expect("child output")).lines();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(line) = output.next_line().await.expect("child output line") {
                if line.contains("CHILD_REFRESH_LOCK_READY") {
                    return;
                }
            }
            panic!("child exited before acquiring lock");
        })
        .await
        .expect("child lock deadline");
        assert!(acquire_host_lock_sync(&path, 0).is_err());
        child
            .stdin
            .take()
            .expect("child input")
            .write_all(b"release\n")
            .await
            .expect("release child");
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(5), child.wait())
                .await
                .expect("child exit deadline")
                .expect("child exit")
                .success()
        );
        assert!(acquire_host_lock_sync(&path, 0).is_ok());
    }

    /// senpi#7279: a synchronous credential write no longer stalls while a local asynchronous operation holds the
    /// same store lock - the async operation registers itself, and the sync writer fails fast.
    #[tokio::test]
    async fn a_sync_writer_fails_fast_against_a_local_async_holder() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let target = tmp.path().join("auth.json");
        std::fs::write(&target, "{}").expect("write");
        let path = target.to_string_lossy().into_owned();
        let _held = acquire_lock_async(&path, FILE_STORAGE_SYNC_LOCK_BUDGET_MS)
            .await
            .expect("async lock");
        assert!(has_local_async_auth_lock(&path));
        let started = std::time::Instant::now();
        let error = acquire_lock_sync(&path, FILE_STORAGE_SYNC_LOCK_BUDGET_MS).expect_err("busy");
        assert!(
            started.elapsed().as_millis() < 900,
            "the sync writer must fail fast, not burn its whole budget: {:?}",
            started.elapsed()
        );
        assert!(
            error.message().contains("Retry after it completes"),
            "{}",
            error.message()
        );
        drop(_held);
        assert!(!has_local_async_auth_lock(&path));
        assert!(acquire_lock_sync(&path, 0).is_ok());
    }

    #[test]
    fn acquires_and_releases_a_lock() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let target = tmp.path().join("auth.json");
        std::fs::write(&target, "{}").expect("write");
        let path = target.to_string_lossy().into_owned();
        let guard = acquire_lock_sync(&path, FILE_STORAGE_SYNC_LOCK_BUDGET_MS).expect("lock");
        assert!(guard.path().exists());
        let dir = lock_dir(&path);
        drop(guard);
        assert!(!dir.exists());
    }

    #[test]
    fn reports_a_busy_store_when_the_budget_elapses() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let target = tmp.path().join("auth.json");
        std::fs::write(&target, "{}").expect("write");
        let path = target.to_string_lossy().into_owned();
        let _held = acquire_lock_sync(&path, FILE_STORAGE_SYNC_LOCK_BUDGET_MS).expect("lock");
        let error = acquire_lock_sync(&path, 50).expect_err("busy");
        assert!(
            error
                .message()
                .starts_with("Credential store is busy: lock ")
        );
        assert!(error.message().contains("was held for"));
    }

    #[cfg(unix)]
    #[test]
    fn unrelated_target_uses_exclusive_host_lock_and_releases_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let config = FactsLockBrokerConfig {
            endpoint: tmp.path().join("missing.sock"),
            auth_path: tmp.path().join("auth.json"),
            settings_path: tmp.path().join("settings.json"),
        };
        let path = tmp
            .path()
            .join("sessions.json")
            .to_string_lossy()
            .into_owned();
        let guard = acquire_lock_sync_with_config(&path, 0, Some(&config)).expect("host lock");
        assert!(guard.held_lock().is_some());
        assert!(acquire_host_lock_sync(&path, 0).is_err());
        drop(guard);
        let next = acquire_host_lock_sync(&path, 0).expect("released host lock");
        drop(next);
        assert!(!lock_dir(&path).exists());
    }

    #[cfg(unix)]
    #[test]
    fn broker_failure_for_owned_targets_does_not_fall_back_to_host() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let config = FactsLockBrokerConfig {
            endpoint: tmp.path().join("missing.sock"),
            auth_path: tmp.path().join("auth.json"),
            settings_path: tmp.path().join("settings.json"),
        };
        let auth = config.auth_path.to_string_lossy().into_owned();
        let settings = config.settings_path.to_string_lossy().into_owned();
        let refresh = refresh_lock_path(&auth, "fixture", "slot");
        for path in [&auth, &settings, &refresh] {
            let error = acquire_lock_sync_with_config(path, 0, Some(&config))
                .expect_err("owned target must report broker failure");
            assert!(error.message().contains(path.as_str()));
            assert!(!lock_dir(path).exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn aliased_spellings_of_owned_targets_still_go_to_the_broker() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().canonicalize().expect("canonical tempdir");
        std::fs::create_dir(root.join("nested")).expect("nested dir");
        std::os::unix::fs::symlink(&root, root.join("link")).expect("directory symlink");
        let config = FactsLockBrokerConfig {
            endpoint: root.join("missing.sock"),
            auth_path: root.join("auth.json"),
            settings_path: root.join("settings.json"),
        };
        let auth = config.auth_path.to_string_lossy().into_owned();
        let refresh = refresh_lock_path(&auth, "fixture", "slot");
        let refresh_name = Path::new(&refresh)
            .file_name()
            .expect("refresh file name")
            .to_owned();
        let aliases = [
            root.join("nested/../auth.json"),
            root.join("link/auth.json"),
            root.join(".").join("settings.json"),
            root.join("link").join(&refresh_name),
        ];
        for alias in aliases {
            let alias = alias.to_string_lossy().into_owned();
            let error = acquire_lock_sync_with_config(&alias, 0, Some(&config))
                .expect_err("an alias of an owned target must not take the host lock");
            assert!(
                error.message().contains(alias.as_str()),
                "{}",
                error.message()
            );
            assert!(!lock_dir(&alias).exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn owned_target_acquires_and_releases_broker_lease() {
        use std::os::unix::net::UnixListener;
        let tmp = tempfile::tempdir().expect("tempdir");
        let config = FactsLockBrokerConfig {
            endpoint: tmp.path().join("broker.sock"),
            auth_path: tmp.path().join("auth.json"),
            settings_path: tmp.path().join("settings.json"),
        };
        let listener = UnixListener::bind(&config.endpoint).expect("bind broker");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept broker client");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("read timeout");
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            let mut request = String::new();
            reader.read_line(&mut request).expect("read request");
            writeln!(stream, "{}", serde_json::json!({"result": {"Ok": null}}))
                .expect("grant lease");
            // The lease is released by closing the connection; the read timeout above bounds this wait.
            let mut remaining = Vec::new();
            let released = reader.read_to_end(&mut remaining).map(|_| ());
            (request, released)
        });
        let auth = config.auth_path.to_string_lossy().into_owned();
        let guard = acquire_lock_sync_with_config(&auth, 5_000, Some(&config))
            .expect("broker grants lease");
        assert!(guard.held_lock().is_none());
        assert!(!lock_dir(&auth).exists());
        drop(guard);
        let (request, released) = server.join().expect("broker thread");
        let request: serde_json::Value = serde_json::from_str(&request).expect("parse request");
        assert_eq!(request["acquire"], "auth");
        released.expect("broker observes lease release");
    }

    fn stale_lock(owner: &str) -> (tempfile::TempDir, String, PathBuf) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        let dir = lock_dir(&path);
        std::fs::create_dir(&dir).expect("lock directory");
        std::fs::write(dir.join("owner-token"), owner).expect("owner token");
        filetime::set_file_mtime(&dir, filetime::FileTime::from_unix_time(0, 0)).expect("age lock");
        (tmp, path, dir)
    }

    fn hold_reclaim_lock(dir: &Path) -> std::fs::File {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.with_file_name(format!(
                "{}.reclaim",
                dir.file_name().expect("lock name").to_string_lossy()
            )))
            .expect("reclaim lock file");
        file.try_lock().expect("hold reclaim lock");
        file
    }

    fn owner_token(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("owner-token")).expect("owner token")
    }

    #[test]
    fn stale_recovery_replaces_abandoned_directory() {
        let (_tmp, path, dir) = stale_lock("abandoned");
        let guard = acquire_host_lock_sync(&path, 0).expect("stale lock is recovered");
        assert_ne!(owner_token(&dir), "abandoned");
        assert!(guard.assert_held().is_ok());
        drop(guard);
        assert!(!dir.exists());
    }

    #[test]
    fn stale_recovery_lock_contention_is_retryable() {
        let (_tmp, path, dir) = stale_lock("abandoned");
        let holder = hold_reclaim_lock(&dir);
        let error = reclaim_stale_lock(&dir).expect_err("another reclaimer holds the lock");
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
        let busy = acquire_host_lock_sync(&path, 0).expect_err("contended reclaim");
        assert_eq!(
            busy.path, path,
            "contention must be reported as busy, not as an I/O failure"
        );
        assert_eq!(owner_token(&dir), "abandoned");
        drop(holder);
        assert!(acquire_host_lock_sync(&path, 0).is_ok());
    }

    #[test]
    fn stale_recovery_preserves_new_owner() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        let owner = acquire_host_lock_sync(&path, 0).expect("new owner");
        let dir = owner.path().to_path_buf();
        let token = owner_token(&dir);
        let error = reclaim_stale_lock(&dir).expect_err("a fresh directory is not reclaimed");
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
        assert_eq!(owner_token(&dir), token);
        assert!(owner.assert_held().is_ok());
    }

    #[test]
    fn release_leaves_the_directory_to_an_in_progress_reclaim() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        let guard = acquire_host_lock_sync(&path, 0).expect("lock");
        let dir = guard.path().to_path_buf();
        let holder = hold_reclaim_lock(&dir);
        drop(guard);
        assert!(dir.exists(), "a reclaimer may be renaming this directory");
        drop(holder);
        filetime::set_file_mtime(&dir, filetime::FileTime::from_unix_time(0, 0)).expect("age lock");
        assert!(acquire_host_lock_sync(&path, 0).is_ok());
    }
}

#[cfg(test)]
mod loss_tests {
    use super::*;
    #[test]
    fn replacement_owner_is_not_deleted_or_allowed_to_write() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory
            .path()
            .join("auth.json")
            .to_string_lossy()
            .into_owned();
        let guard = acquire_host_lock_sync(&path, 0).expect("lock");
        assert!(guard.assert_held().is_ok());
        let lock_path = guard.path().to_path_buf();
        std::fs::write(lock_path.join("owner-token"), "replacement").expect("replace");
        assert!(guard.assert_held().is_err());
        drop(guard);
        assert!(lock_path.exists());
    }
}
