//! Port of senpi `anthropic-subscription/claude-cli-owner-refresh.ts` (v2026.12.6; senpi#8193, senpi#8196).
//!
//! Renews a stale owner login once, however many engines find it stale at the same time. Refreshes are
//! serialized per owner account dir, in this process and across processes, and the login is read again once the
//! lock is held: a login another holder already renewed is used as it is, so the owner's refresh token is never
//! sent twice. A refresh past its deadline (45 s by default — longer than the CLI's own seconds-scale renewal,
//! shorter than an unanswered macOS Keychain prompt would stall a turn) is aborted and the lock released. A lock
//! lost while held aborts the refresh and surfaces the loss: the new holder may be renewing the same login, and
//! two runs must never send the owner's refresh token at once (senpi#8196).
use crate::claude_cli_login::ClaudeCliLoginRead;
use maho_ai::utils::abort::{AbortController, AbortReason, AbortSignal};
use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// How long one refresh run may hold the lock. The claude CLI renews within seconds; a run still going is waiting
/// on something nobody answers (on macOS, a Keychain access prompt), and holding the lock longer only stalls
/// every turn.
pub const OWNER_REFRESH_TIMEOUT: Duration = Duration::from_secs(45);
/// Longer than a refresh at its deadline, so a contender waits out a live refresh.
const OWNER_REFRESH_LOCK_WAIT_BUDGET: Duration = Duration::from_secs(60);

/// A refresh run that did not finish within its deadline: it was aborted and the lock released.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnerLoginRefreshTimeout {
    pub timeout: Duration,
}

impl std::fmt::Display for OwnerLoginRefreshTimeout {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "owner_login_refresh_timeout: the claude CLI did not finish renewing the login within {} ms",
            self.timeout.as_millis()
        )
    }
}

impl std::error::Error for OwnerLoginRefreshTimeout {}

/// The wait between tries at the lock (senpi `LockRetryWait`); the default is a plain timer.
pub type LockRetryWait = Arc<
    dyn Fn(Duration, &AbortSignal) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

/// Inputs to [`refresh_owner_login`] (senpi `OwnerLoginRefresh`): the login is re-read under the lock, and
/// `refresh` runs only while that read still says stale.
pub struct OwnerLoginRefreshInput<'a> {
    pub owner_account_dir: &'a Path,
    pub read: &'a (
            dyn Fn() -> std::pin::Pin<Box<dyn Future<Output = ClaudeCliLoginRead> + Send>>
                + Send
                + Sync
        ),
    pub refresh: &'a (
            dyn Fn(
        AbortSignal,
    ) -> std::pin::Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>>
                + Send
                + Sync
        ),
    pub timeout: Duration,
    pub signal: Option<&'a AbortSignal>,
    pub wait: Option<LockRetryWait>,
}

/// The lock for a login refresh is beside the account dir, never inside it: the claude CLI takes its own refresh
/// lock inside its config dir, and the refresh this lock guards runs that CLI. Named from the dir's resolved
/// path, so the owner's engine and a linked one reaching the dir through a linked agent dir (senpi#7968) take
/// the same lock.
pub fn login_refresh_lock_file(
    account_dir: impl AsRef<Path>,
) -> anyhow::Result<std::path::PathBuf> {
    let resolved = std::fs::canonicalize(account_dir.as_ref())?;
    Ok(resolved.with_extension("refresh-lock"))
}

/// In-process serialization per lock file (senpi `serializeByKey` on the lockfile path); the file lock below
/// serializes processes.
fn serialize_by_lock_file(key: &str) -> Arc<tokio::sync::Mutex<()>> {
    static TAILS: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let tails = TAILS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = tails
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard
        .entry(key.to_owned())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

fn timer_wait() -> LockRetryWait {
    Arc::new(|delay: Duration, signal: &AbortSignal| {
        let signal = signal.clone();
        Box::pin(async move {
            let _ =
                maho_ai::utils::abort::race_with_abort_signal(tokio::time::sleep(delay), &signal)
                    .await;
        })
    })
}

/// Acquire the refresh lock, retrying with exponential backoff up to the wait budget (senpi
/// `acquireLoginRefreshLock`). `on_lost` runs when another holder takes the lock while it is held (senpi#8196).
async fn acquire_login_refresh_lock(
    lockfile_path: &str,
    signal: Option<&AbortSignal>,
    wait: &LockRetryWait,
    on_lost: maho_core::file_lock::OnLostCallback,
) -> Result<
    (
        maho_core::lockfile_policy::LockGuard,
        maho_core::file_lock::HeldFileLock,
    ),
    String,
> {
    let started = std::time::Instant::now();
    let mut attempt = 0_u32;
    loop {
        if let Some(signal) = signal {
            signal
                .throw_if_aborted()
                .map_err(|reason| reason.to_string())?;
        }
        match maho_core::file_lock::lock_with_loss_handling(lockfile_path, on_lost.clone()).await {
            Ok(held) => return Ok(held),
            Err(_error) => {
                let waited = started.elapsed();
                if waited >= OWNER_REFRESH_LOCK_WAIT_BUDGET {
                    return Err(maho_core::lockfile_policy::CredentialStoreBusyError::new(
                        lockfile_path,
                        waited.as_millis() as u64,
                    )
                    .message());
                }
                let backoff = Duration::from_millis(
                    (maho_core::lockfile_policy::FILE_STORAGE_LOCK_RETRY_MIN_DELAY_MS
                        << attempt.min(10))
                    .min(maho_core::lockfile_policy::FILE_STORAGE_LOCK_RETRY_MAX_DELAY_MS),
                );
                let remaining = OWNER_REFRESH_LOCK_WAIT_BUDGET.saturating_sub(waited);
                attempt += 1;
                let fallback = AbortController::new();
                let fallback_signal = fallback.signal();
                let effective = signal.unwrap_or(&fallback_signal);
                wait(backoff.min(remaining), effective).await;
            }
        }
    }
}

/// Runs `refresh` until it settles, the deadline passes or the caller aborts, whichever comes first; the last two
/// abort its signal and reject at once, so the lock is released even when the run ignores the abort (senpi
/// `refreshWithin`, with the #8196 lock-loss signal folded into the caller's abort).
async fn refresh_within(
    refresh: &(
         dyn Fn(AbortSignal) -> std::pin::Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>>
             + Send
             + Sync
     ),
    timeout: Duration,
    stop: Option<AbortSignal>,
) -> anyhow::Result<()> {
    if let Some(stop) = &stop {
        stop.throw_if_aborted().map_err(anyhow::Error::from)?;
    }
    let deadline = AbortController::new();
    let timer = tokio::spawn({
        let deadline = deadline.clone();
        async move {
            tokio::time::sleep(timeout).await;
            deadline.abort(Some(
                AbortReason::new(
                    "OwnerLoginRefreshTimeout",
                    "the claude CLI did not finish renewing the login",
                )
                .with_payload(OwnerLoginRefreshTimeout { timeout }),
            ));
        }
    });
    let forward = stop.as_ref().map(|source| {
        let deadline = deadline.clone();
        source.add_abort_listener(move |reason| {
            deadline.abort(Some(reason.clone()));
        })
    });
    let deadline_signal = deadline.signal();
    let refreshing = refresh(deadline_signal.clone());
    let stopped = async {
        deadline_signal.cancelled().await;
        let reason = deadline_signal
            .reason()
            .unwrap_or_else(AbortReason::dom_default);
        match reason.payload::<OwnerLoginRefreshTimeout>() {
            Some(elapsed) => anyhow::Error::new(elapsed.clone()),
            None => anyhow::Error::from(reason),
        }
    };
    let result = match futures_lite_select(refreshing, stopped).await {
        RefreshRace::Left(result) => result,
        RefreshRace::Right(error) => Err(error),
    };
    timer.abort();
    if let (Some(source), Some(id)) = (&stop, forward) {
        source.remove_abort_listener(id);
    }
    result
}

enum RefreshRace<L, R> {
    Left(L),
    Right(R),
}

async fn futures_lite_select<L, R>(
    left: impl Future<Output = L>,
    right: impl Future<Output = R>,
) -> RefreshRace<L, R> {
    tokio::select! {
        biased;
        result = left => RefreshRace::Left(result),
        result = right => RefreshRace::Right(result),
    }
}

/// A signal combining the caller's abort and the lock-loss abort (senpi#8196's `AbortSignal.any`), so whichever
/// stops first stops the refresh.
fn combined_stop(
    caller: Option<&AbortSignal>,
    lost: &AbortSignal,
) -> (
    AbortSignal,
    Option<(ListenerRegistration, ListenerRegistration)>,
) {
    match caller {
        Some(caller) if !caller.same_signal(lost) => {
            let combined = AbortController::new();
            let caller_abort = combined.clone();
            let caller_id = caller.add_abort_listener(move |reason| {
                caller_abort.abort(Some(reason.clone()));
            });
            let lost_abort = combined.clone();
            let lost_id = lost.add_abort_listener(move |reason| {
                lost_abort.abort(Some(reason.clone()));
            });
            if caller.aborted() {
                combined.abort(caller.reason());
            }
            if lost.aborted() {
                combined.abort(lost.reason());
            }
            (
                combined.signal(),
                Some((
                    ListenerRegistration {
                        signal: caller.clone(),
                        id: caller_id,
                    },
                    ListenerRegistration {
                        signal: lost.clone(),
                        id: lost_id,
                    },
                )),
            )
        }
        _ => (lost.clone(), None),
    }
}

/// A listener a combined abort registered, removed when the refresh settles.
struct ListenerRegistration {
    signal: AbortSignal,
    id: maho_ai::utils::abort::ListenerId,
}

impl ListenerRegistration {
    fn remove(self) {
        self.signal.remove_abort_listener(self.id);
    }
}

/// Renews a stale owner login once, however many engines find it stale at the same time (senpi#8193). Answers the
/// login as it stands after the refresh; a login that is not stale under the lock is never refreshed. A refresh
/// past `timeout` is aborted and throws [`OwnerLoginRefreshTimeout`] once the lock is released. A lock lost while
/// held aborts the refresh and throws the loss (senpi#8196).
pub async fn refresh_owner_login(
    input: OwnerLoginRefreshInput<'_>,
) -> anyhow::Result<ClaudeCliLoginRead> {
    let lock_path = login_refresh_lock_file(input.owner_account_dir)?;
    let lock_key = lock_path.to_string_lossy().into_owned();
    let wait = input.wait.clone().unwrap_or_else(timer_wait);
    let tail = serialize_by_lock_file(&lock_key);
    let _serial = tail.lock().await;
    let lost = AbortController::new();
    let lost_abort = lost.clone();
    let on_lost: maho_core::file_lock::OnLostCallback = Some(Arc::new(
        move |error: &maho_core::file_lock::FileLockLostError| {
            lost_abort.abort(Some(AbortReason::new(
                "FileLockLostError",
                format!("{error}"),
            )));
        },
    ));
    let (guard, held) = acquire_login_refresh_lock(&lock_key, input.signal, &wait, on_lost)
        .await
        .map_err(|error| anyhow::anyhow!(error))?;
    let result = async {
        let current = (input.read)().await;
        if !matches!(current, ClaudeCliLoginRead::Stale) {
            return Ok(current);
        }
        // senpi#8196: a loss during the read means the refresh must not start at all.
        held.assert_held().map_err(anyhow::Error::from)?;
        let (stop, registered) = combined_stop(input.signal, &lost.signal());
        let refreshed = refresh_within(input.refresh, input.timeout, Some(stop)).await;
        if let Some((caller_listener, lost_listener)) = registered {
            caller_listener.remove();
            lost_listener.remove();
        }
        refreshed?;
        Ok((input.read)().await)
    }
    .await;
    drop(guard);
    result
}

/// Waits out a refresh another engine holds for this account dir's login, so a turn on the account's own store
/// never starts while its refresh token is being rotated. The lock is released before the turn: the claude CLI
/// serializes its own refreshes inside the config dir (senpi `awaitLoginRefresh`).
pub async fn await_login_refresh(
    account_dir: impl AsRef<Path>,
    signal: Option<&AbortSignal>,
    wait: Option<LockRetryWait>,
) -> anyhow::Result<()> {
    let lock_path = login_refresh_lock_file(account_dir)?;
    let lock_key = lock_path.to_string_lossy().into_owned();
    let wait = wait.unwrap_or_else(timer_wait);
    let tail = serialize_by_lock_file(&lock_key);
    let _serial = tail.lock().await;
    // Released at once with no work under it, so a loss in between has nothing to stop.
    let (guard, _held) =
        acquire_login_refresh_lock(&lock_key, signal, &wait, Some(Arc::new(|_| {})))
            .await
            .map_err(|error| anyhow::anyhow!(error))?;
    drop(guard);
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn owner_dir() -> (tempfile::TempDir, std::path::PathBuf) {
        let temp = tempfile::tempdir().expect("temp");
        let dir = temp
            .path()
            .join("anthropic-subscription-claude")
            .join("0123456789abcdef0123456789abcdef");
        std::fs::create_dir_all(&dir).expect("account dir");
        (temp, dir)
    }

    type ReadFn = Arc<
        dyn Fn() -> std::pin::Pin<Box<dyn Future<Output = ClaudeCliLoginRead> + Send>>
            + Send
            + Sync,
    >;
    type RefreshFn = Arc<
        dyn Fn(AbortSignal) -> std::pin::Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>>
            + Send
            + Sync,
    >;

    #[tokio::test(start_paused = true)]
    async fn a_refresh_past_the_deadline_aborts_its_signal_and_releases_the_lock() {
        let (_temp, dir) = owner_dir();
        let aborted_seen = Arc::new(AtomicBool::new(false));
        let aborted2 = aborted_seen.clone();
        let read: ReadFn = Arc::new(|| Box::pin(async { ClaudeCliLoginRead::Stale }));
        let refresh: RefreshFn = Arc::new(move |signal: AbortSignal| {
            let aborted = aborted2.clone();
            Box::pin(async move {
                signal.cancelled().await;
                if signal.aborted() {
                    aborted.store(true, Ordering::SeqCst);
                }
                // Ignore the abort and keep running until dropped, like a CLI blocked on a prompt.
                std::future::pending::<()>().await;
                Ok(())
            })
        });
        let input = OwnerLoginRefreshInput {
            owner_account_dir: &dir,
            read: &*read,
            refresh: &*refresh,
            timeout: Duration::from_secs(45),
            signal: None,
            wait: None,
        };
        let result = refresh_owner_login(input).await;
        assert!(
            result
                .expect_err("deadline")
                .downcast_ref::<OwnerLoginRefreshTimeout>()
                .is_some(),
            "the deadline refusal is the timeout, not the run's own outcome"
        );
        assert!(
            aborted_seen.load(Ordering::SeqCst),
            "the refresh signal was aborted at the deadline"
        );
        await_login_refresh(&dir, None, None)
            .await
            .expect("lock released");
    }

    #[tokio::test]
    async fn a_login_renewed_under_the_lock_is_used_without_a_second_refresh() {
        let (_temp, dir) = owner_dir();
        let refreshes = Arc::new(AtomicUsize::new(0));
        let refresh2 = refreshes.clone();
        let refresh: RefreshFn = Arc::new(move |_signal: AbortSignal| {
            let refreshes = refresh2.clone();
            Box::pin(async move {
                refreshes.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        });
        let read: ReadFn =
            Arc::new(|| Box::pin(async { ClaudeCliLoginRead::Token("renewed-by-holder".into()) }));
        let input = OwnerLoginRefreshInput {
            owner_account_dir: &dir,
            read: &*read,
            refresh: &*refresh,
            timeout: Duration::from_secs(45),
            signal: None,
            wait: None,
        };
        let login = refresh_owner_login(input).await.expect("usable login");
        assert_eq!(login, ClaudeCliLoginRead::Token("renewed-by-holder".into()));
        assert_eq!(
            refreshes.load(Ordering::SeqCst),
            0,
            "the refresh token is never sent twice"
        );
    }

    #[tokio::test]
    async fn a_lock_lost_before_the_refresh_starts_refuses_without_running_it() {
        let (_temp, dir) = owner_dir();
        let refreshes = Arc::new(AtomicUsize::new(0));
        let refresh2 = refreshes.clone();
        let refresh: RefreshFn = Arc::new(move |_signal: AbortSignal| {
            let refreshes = refresh2.clone();
            Box::pin(async move {
                refreshes.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        });
        let lock_file = login_refresh_lock_file(&dir).expect("lock file");
        let read: ReadFn = Arc::new(move || {
            let lock_file = lock_file.clone();
            Box::pin(async move {
                // `take()` stands for the holder's lock refresh finding the refresh lock taken: the lock
                // directory is gone and a replacement holds it (senpi#8196's fake).
                let mut name = lock_file
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                name.push_str(".lock");
                let lock_dir = lock_file.with_file_name(name);
                let _ = std::fs::remove_dir_all(&lock_dir);
                std::fs::create_dir(&lock_dir).expect("replacement lock dir");
                ClaudeCliLoginRead::Stale
            })
        });
        let input = OwnerLoginRefreshInput {
            owner_account_dir: &dir,
            read: &*read,
            refresh: &*refresh,
            timeout: Duration::from_secs(45),
            signal: None,
            wait: None,
        };
        let result = refresh_owner_login(input).await;
        assert!(result.is_err(), "a lost lock refuses before the refresh");
        assert_eq!(
            refreshes.load(Ordering::SeqCst),
            0,
            "no refresh token is sent after the loss"
        );
    }
}
