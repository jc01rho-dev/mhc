//! Port of senpi packages/coding-agent/src/core/subscription-limits/usage-poller.ts.
//!
//! Polls each signed-in subscription account's usage endpoint into the process's limit store, so an
//! account's windows are known before its first turn. Every process on the machine shares one cache
//! file, so a machine makes one request per account per interval however many sessions are open.
//!
//! deviation: the store, the account listing and the abort signal are injected (`PollReport`,
//! `PollAccount`, `AbortSignal`) instead of imported from limit-store / usage-accounts / auth-lane, so
//! this module has no dependency on those ports; the host wires them in `UsagePollingOptions`.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use super::limit_store::AccountLimits;
use super::limit_windows::LimitWindow;
use super::usage_accounts::{UnaskableAccount, UnreadReason};
use super::usage_cache::{
    CachedReading, UsageCacheFile, claimed_by, is_claimed, is_due, read_usage_cache, usage_key,
    with_claims, with_results, write_usage_cache,
};
use super::usage_endpoints::{UsageError, UsageFetch, UsageProvider, fetch_usage_json, read_usage};
use serde::Serialize;

/// Claude's numbers move in five-hour blocks and its endpoint is the stricter one, so it is read half as often.
pub const fn poll_interval_ms(provider: UsageProvider) -> i64 {
    match provider {
        UsageProvider::AnthropicSubscription => 300_000,
        UsageProvider::ChatgptSubscription => 150_000,
    }
}
const TICK: Duration = Duration::from_secs(30);
const MAX_BACKOFF_MS: i64 = 60 * 60_000;
/// A person's account list looks again at an account it has nothing current to show for at most this often.
const FILL_MIN_AGE_MS: i64 = 10_000;
/// How long an account list waits for that look.
const FILL_WAIT: Duration = Duration::from_secs(3);
/// Intervals to wait before asking again about a login only `/login` can fix.
const SIGNED_OUT_INTERVALS: i64 = 5;
/// Shown when a login only `/login` can fix is the reason a poll could not ask (usage-accounts.ts).
pub const SIGN_IN_NEEDED: &str = "auth stale - run /login";
/// A refused env token: only a different `CLAUDE_CODE_OAUTH_TOKEN` can change the answer, not `/login`.
pub const ENV_TOKEN_REFUSED: &str = "limits unavailable for this token";
/// The endpoint doesn't serve this kind of sign-in (Sign in with ChatGPT): a new one gets the same
/// answer (senpi#7117).
pub const SIGN_IN_WITHOUT_LIMITS: &str = "limits can't be read for this kind of sign-in";

/// Flips to `true` on shutdown.
pub type AbortSignal = tokio::sync::watch::Receiver<bool>;

/// What an account's credential read gave: a token, the sign-in message to show, an unreadable macOS Keychain
/// item, or a claude CLI token past its expiry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessOutcome {
    Access(String),
    Error(String),
    KeychainUnreadable,
    TokenExpired,
}

/// `None`: nothing usable to ask with right now.
pub type AccessResult = Option<AccessOutcome>;
pub type AccessFuture = Pin<Box<dyn Future<Output = AccessResult> + Send>>;

#[derive(Clone)]
pub struct PollAccount {
    pub provider: UsageProvider,
    pub account: String,
    /// The token comes from the process environment, so `/login` cannot replace it (senpi#8540).
    pub from_env: bool,
    pub access: Arc<dyn Fn(AbortSignal) -> AccessFuture + Send + Sync>,
    /// Whether the stored token is past its expiry, where that can be told without asking (senpi#9661).
    pub expired: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

/// How far this process is with the signed-in accounts' usage, beside the store's records (senpi#9661).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageReadingsState {
    Reading,
    Finished,
    Failed,
}

/// Why the looks themselves cannot run (senpi `UsageReadings.reason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageReadingsFailure {
    NotPolling,
    AccountsUnreadable,
    /// Upstream's poller-level failure; this port reports every failure per account, so it is never emitted.
    PollFailed,
}

/// A signed-in account with no record in the store, and why (senpi `UsageReadings.unread`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnreadReading {
    pub provider: UsageProvider,
    pub account: String,
    pub reason: UnreadReason,
}

/// `get_subscription_limits`' `readings` (senpi `UsageReadings`, senpi#9661).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsageReadings {
    pub state: UsageReadingsState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<UsageReadingsFailure>,
    pub unread: Vec<UnreadReading>,
}

/// What one usage-endpoint poll learned about an account: its full window set, or why it could not ask.
#[derive(Debug, Clone, PartialEq)]
pub enum PollReport {
    Windows {
        windows: Vec<LimitWindow>,
        plan: Option<String>,
        codex_plan_allowed: bool,
        reported_at_ms: i64,
    },
    Error {
        error: String,
        reported_at_ms: i64,
    },
}

pub type ReportSink = Arc<dyn Fn(&str, &str, PollReport) + Send + Sync>;
pub type ListAccountsFuture = Pin<Box<dyn Future<Output = Vec<PollAccount>> + Send>>;
pub type ListAccounts = Arc<dyn Fn() -> ListAccountsFuture + Send + Sync>;
pub type ListUnaskableFuture =
    Pin<Box<dyn Future<Output = Result<Vec<UnaskableAccount>, String>> + Send>>;
/// The stored accounts `list_accounts` leaves out (usage-accounts.ts `listUnaskableAccounts`).
pub type ListUnaskable = Arc<dyn Fn() -> ListUnaskableFuture + Send + Sync>;

#[derive(Clone)]
pub struct UsagePollerDeps {
    pub report: ReportSink,
    pub cache_path: PathBuf,
    pub list_accounts: ListAccounts,
    /// The stored accounts `list_accounts` leaves out; absent, none.
    pub list_unaskable: Option<ListUnaskable>,
    pub fetch: UsageFetch,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
}

/// The times of the cached reading and of the expired-token look an account last handed the store.
#[derive(Default)]
struct Adopted {
    updated_at: Option<i64>,
    token_expired_at: Option<i64>,
}

/// What the latest pass knew (senpi `UsagePoller.#seen`).
#[derive(Clone)]
struct Seen {
    accounts: BTreeMap<String, PollAccount>,
    unaskable: Vec<UnaskableAccount>,
    cached: BTreeMap<String, CachedReading>,
}

pub struct UsagePoller {
    deps: UsagePollerDeps,
    /// What each account last handed the store, so an unchanged reading or token expiry is not re-announced.
    adopted: Mutex<HashMap<String, Adopted>>,
    /// One pass at a time; `fill` waits for the pass in flight before looking itself.
    pass: tokio::sync::Mutex<()>,
    /// What the latest pass knew; `None` before the first one listed the accounts.
    seen: Mutex<Option<Seen>>,
    /// Why the looks cannot run, if they cannot (senpi `UsagePoller.#failure`).
    failure: Mutex<Option<UsageReadingsFailure>>,
}

fn key_of(account: &PollAccount) -> String {
    usage_key(account.provider.as_str(), &account.account)
}

impl UsagePoller {
    pub fn new(deps: UsagePollerDeps) -> Self {
        Self {
            deps,
            adopted: Mutex::new(HashMap::new()),
            pass: tokio::sync::Mutex::new(()),
            seen: Mutex::new(None),
            failure: Mutex::new(None),
        }
    }

    /// One pass: adopt what siblings already read, fetch what is due and claimed by this process, publish.
    pub async fn poll_once(&self, signal: AbortSignal) {
        let Ok(_guard) = self.pass.try_lock() else {
            return;
        };
        self.poll_pass(signal, None).await;
    }

    /// Answered from the latest pass, without a read of its own (senpi `UsagePoller.readings`).
    pub fn readings(&self) -> UsageReadings {
        let shown = super::limit_store::subscription_limits().snapshot();
        self.readings_for(&shown)
    }

    /// `readings` against the same store snapshot the caller built `accounts` from, so an account adopted between
    /// two snapshots is not both missing from `accounts` and missing from `unread`.
    pub fn readings_for(&self, shown_accounts: &[AccountLimits]) -> UsageReadings {
        let shown: std::collections::HashSet<String> = shown_accounts
            .iter()
            .map(|record| usage_key(&record.provider, &record.account))
            .collect();
        let seen = self
            .seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut unread = Vec::new();
        if let Some(seen) = &seen {
            for (key, account) in &seen.accounts {
                if shown.contains(key) {
                    continue;
                }
                unread.push(UnreadReading {
                    provider: account.provider,
                    account: account.account.clone(),
                    reason: unread_reason(account, seen.cached.get(key)),
                });
            }
            for account in &seen.unaskable {
                if shown.contains(&usage_key(account.provider.as_str(), &account.account)) {
                    continue;
                }
                unread.push(UnreadReading {
                    provider: account.provider,
                    account: account.account.clone(),
                    reason: account.reason,
                });
            }
        }
        let failure = *self
            .failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(reason) = failure {
            return UsageReadings {
                state: UsageReadingsState::Failed,
                reason: Some(reason),
                unread,
            };
        }
        let reading = seen.is_none()
            || unread
                .iter()
                .any(|account| account.reason == UnreadReason::Reading);
        UsageReadings {
            state: if reading {
                UsageReadingsState::Reading
            } else {
                UsageReadingsState::Finished
            },
            reason: None,
            unread,
        }
    }

    /// Looks now, for a person's account list, at the provider's accounts that have nothing current to show: a token
    /// renewed after the last look is used at once instead of at the next scheduled one. Joins a pass under way.
    /// Answers false while a sibling process is still asking.
    pub async fn fill(&self, provider: UsageProvider, signal: AbortSignal) -> bool {
        let _guard = self.pass.lock().await;
        self.poll_pass(signal, Some((provider, true))).await;
        let cache = read_usage_cache(&self.deps.cache_path);
        let now = (self.deps.now)();
        let prefix = usage_key(provider.as_str(), "");
        !cache
            .fetching
            .keys()
            .any(|key| key.starts_with(prefix.as_str()) && is_claimed(&cache, key, now))
    }

    /// Answers `false` when the account listing itself could not run (senpi `#list`'s `accounts_unreadable`).
    async fn poll_pass(&self, signal: AbortSignal, refresh: Option<(UsageProvider, bool)>) -> bool {
        let accounts: BTreeMap<String, PollAccount> = (self.deps.list_accounts)()
            .await
            .into_iter()
            .map(|account| (key_of(&account), account))
            .collect();
        let unaskable = match &self.deps.list_unaskable {
            Some(list) => match list().await {
                Ok(unaskable) => unaskable,
                Err(_) => {
                    *self
                        .failure
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some(UsageReadingsFailure::AccountsUnreadable);
                    return false;
                }
            },
            None => Vec::new(),
        };
        // A pass that could list the accounts clears an earlier `accounts_unreadable`, whether it came through
        // `poll_once` or `fill`.
        *self
            .failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        let path = self.deps.cache_path.as_path();
        let before = read_usage_cache(path);
        *self
            .seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Seen {
            accounts: accounts.clone(),
            unaskable: unaskable.clone(),
            cached: before.accounts.clone(),
        });
        self.adopt(&before, &accounts);
        let now = (self.deps.now)();
        let due: Vec<String> = accounts
            .iter()
            .filter(|(key, account)| {
                is_due(&before, key, now)
                    || refresh.is_some_and(|(provider, blank_only)| {
                        account.provider == provider
                            && blank_only
                            && is_blank_due(&before, key, now, account.provider)
                    })
            })
            .map(|(key, _)| key.clone())
            .collect();
        if due.is_empty() {
            return true;
        }
        let token = uuid::Uuid::new_v4().to_string();
        write_usage_cache(path, &with_claims(&before, &due, now, &token));
        let owned = claimed_by(&read_usage_cache(path), &due, &token);
        let reads = owned.iter().filter_map(|key| {
            let account = accounts.get(key)?;
            let previous = before.accounts.get(key).cloned();
            let signal = signal.clone();
            let key = key.clone();
            Some(async move { (key, self.read(account, previous, signal).await) })
        });
        let results: HashMap<String, CachedReading> =
            futures::future::join_all(reads).await.into_iter().collect();
        let after = with_results(&read_usage_cache(path), &results, &token);
        write_usage_cache(path, &after);
        *self
            .seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Seen {
            accounts: accounts.clone(),
            unaskable,
            cached: after.accounts.clone(),
        });
        self.adopt(&after, &accounts);
        true
    }

    fn adopt(&self, cache: &UsageCacheFile, accounts: &BTreeMap<String, PollAccount>) {
        let mut adopted = self
            .adopted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (key, account) in accounts {
            let Some(reading) = cache.accounts.get(key) else {
                continue;
            };
            let last = adopted.entry(key.clone()).or_default();
            // A placeholder says only that the next look is scheduled: handing it to the store would blank the windows
            // a turn's rate-limit event recorded before the first poll (senpi#5627).
            if !reading.pending && last.updated_at != Some(reading.updated_at) {
                last.updated_at = Some(reading.updated_at);
                let report = match &reading.error {
                    Some(error) => PollReport::Error {
                        error: error.clone(),
                        reported_at_ms: reading.updated_at,
                    },
                    None => PollReport::Windows {
                        windows: reading.windows.clone(),
                        plan: reading.plan.clone(),
                        codex_plan_allowed: reading.codex_plan_allowed,
                        reported_at_ms: reading.updated_at,
                    },
                };
                (self.deps.report)(account.provider.as_str(), &account.account, report);
            }
            if last.token_expired_at != reading.token_expired_at {
                last.token_expired_at = reading.token_expired_at;
                if let Some(token_expired_at) = reading.token_expired_at {
                    (self.deps.report)(
                        account.provider.as_str(),
                        &account.account,
                        PollReport::Error {
                            error: super::limit_store::TOKEN_EXPIRED.to_owned(),
                            reported_at_ms: token_expired_at,
                        },
                    );
                }
            }
        }
    }

    async fn read(
        &self,
        account: &PollAccount,
        previous: Option<CachedReading>,
        signal: AbortSignal,
    ) -> CachedReading {
        let interval = poll_interval_ms(account.provider);
        let now = (self.deps.now)();
        let credential = (account.access)(signal).await;
        if credential.is_none()
            || matches!(&credential, Some(AccessOutcome::KeychainUnreadable))
            || matches!(&credential, Some(AccessOutcome::TokenExpired))
        {
            // Nothing to ask with yet: keep what is known and look again next interval, or, so that polls do not keep
            // raising a macOS Keychain prompt, after the longest backoff. An expired token is recorded beside the last
            // windows so the account list can say it renews on the next turn.
            let keychain_unreadable =
                matches!(&credential, Some(AccessOutcome::KeychainUnreadable));
            let token_expired_at =
                matches!(&credential, Some(AccessOutcome::TokenExpired)).then_some(now);
            let kept = previous.unwrap_or(CachedReading {
                windows: vec![],
                plan: None,
                codex_plan_allowed: false,
                error: None,
                updated_at: now,
                next_at: now,
                pending: true,
                keychain_unreadable: false,
                token_expired_at: None,
            });
            return CachedReading {
                keychain_unreadable,
                token_expired_at,
                next_at: now
                    + if keychain_unreadable {
                        MAX_BACKOFF_MS
                    } else {
                        interval
                    },
                ..kept
            };
        }
        let access = match credential {
            Some(AccessOutcome::Access(access)) => access,
            Some(AccessOutcome::Error(error)) => {
                return CachedReading {
                    windows: vec![],
                    plan: None,
                    codex_plan_allowed: false,
                    error: Some(error),
                    updated_at: now,
                    next_at: now + SIGNED_OUT_INTERVALS * interval,
                    pending: false,
                    keychain_unreadable: false,
                    token_expired_at: None,
                };
            }
            Some(AccessOutcome::KeychainUnreadable) | Some(AccessOutcome::TokenExpired) | None => {
                unreachable!("handled above")
            }
        };
        match read_usage(account.provider, &access, &self.deps.fetch).await {
            Ok(reading) => CachedReading {
                windows: reading.windows,
                plan: reading.plan,
                codex_plan_allowed: reading.codex_plan_allowed,
                error: None,
                updated_at: now,
                next_at: now + interval,
                pending: false,
                keychain_unreadable: false,
                token_expired_at: None,
            },
            Err(error) => {
                let failure = describe_failure(&error, interval, account.from_env);
                CachedReading {
                    windows: vec![],
                    plan: None,
                    codex_plan_allowed: false,
                    error: Some(failure.error),
                    updated_at: now,
                    next_at: now + failure.wait_ms.min(MAX_BACKOFF_MS),
                    pending: false,
                    keychain_unreadable: false,
                    token_expired_at: None,
                }
            }
        }
    }
}

/// A token renewed after a look that found none is asked with next, so that account counts as being read (senpi
/// `unreadReason`).
fn unread_reason(account: &PollAccount, reading: Option<&CachedReading>) -> UnreadReason {
    let Some(reading) = reading.filter(|reading| reading.pending) else {
        return UnreadReason::Reading;
    };
    if reading.keychain_unreadable {
        return UnreadReason::KeychainUnreadable;
    }
    match &account.expired {
        None => UnreadReason::NoToken,
        Some(expired) => {
            if expired() {
                UnreadReason::TokenExpired
            } else {
                UnreadReason::Reading
            }
        }
    }
}

/// An account without current windows, last looked at long enough ago, and not one that would raise a Keychain
/// prompt. An empty reading, or one older than an interval, whose next look is still ahead was postponed without
/// asking, for example by a running older version that cannot read the Keychain. A refused account keeps its backoff.
fn is_blank_due(cache: &UsageCacheFile, key: &str, now: i64, provider: UsageProvider) -> bool {
    let Some(reading) = cache.accounts.get(key) else {
        return false;
    };
    if reading.keychain_unreadable || is_claimed(cache, key, now) {
        return false;
    }
    let interval = poll_interval_ms(provider);
    let postponed = reading.windows.is_empty() || now - reading.updated_at >= interval;
    if reading.token_expired_at.is_none() && (reading.error.is_some() || !postponed) {
        return false;
    }
    now >= reading.next_at - interval + FILL_MIN_AGE_MS
}

#[derive(Debug, PartialEq, Eq)]
pub struct Failure {
    pub error: String,
    pub wait_ms: i64,
}

/// A 429 with `retry-after: 0` means the window is about to roll, so only a positive header earns a long wait.
pub fn describe_failure(error: &UsageError, interval: i64, from_env: bool) -> Failure {
    match error {
        UsageError::Http(http) => match http.status {
            401 if http.code.as_deref() == Some("no_matching_rule") => Failure {
                error: SIGN_IN_WITHOUT_LIMITS.into(),
                wait_ms: MAX_BACKOFF_MS,
            },
            401 | 403 => Failure {
                error: if from_env {
                    ENV_TOKEN_REFUSED
                } else {
                    SIGN_IN_NEEDED
                }
                .into(),
                wait_ms: SIGNED_OUT_INTERVALS * interval,
            },
            429 => Failure {
                error: "rate limited".into(),
                wait_ms: http.retry_after_ms.unwrap_or(interval),
            },
            status => Failure {
                error: format!("HTTP {status}"),
                wait_ms: http.retry_after_ms.unwrap_or(2 * interval),
            },
        },
        UsageError::Other(message) => {
            let lower = message.to_lowercase();
            let timed_out =
                lower.contains("abort") || lower.contains("timeout") || lower.contains("timed out");
            Failure {
                error: if timed_out {
                    "timed out"
                } else {
                    "unreachable"
                }
                .into(),
                wait_ms: 2 * interval,
            }
        }
    }
}

pub struct UsagePollingOptions {
    pub agent_dir: PathBuf,
    pub report: Arc<dyn Fn(String) + Send + Sync>,
    /// Where polled readings go (the process's subscription limit store).
    pub report_limits: ReportSink,
    /// The signed-in accounts a poll can speak for (usage-accounts.ts `listPollAccounts`).
    pub list_accounts: ListAccounts,
    /// The stored accounts `list_accounts` leaves out (usage-accounts.ts `listUnaskableAccounts`).
    pub list_unaskable: Option<ListUnaskable>,
}

/// Stops the poller started by [`start_subscription_usage_polling`].
#[derive(Clone)]
pub struct UsagePollingHandle {
    stop: tokio::sync::watch::Sender<bool>,
    poller: Arc<UsagePoller>,
    report: Arc<dyn Fn(String) + Send + Sync>,
}

impl UsagePollingHandle {
    /// Only the caller's wait ends at `FILL_WAIT`: the look runs in its own task, so a slower one still lands in the
    /// cache and releases its claim.
    async fn fill(&self, provider: UsageProvider) -> bool {
        let poller = Arc::clone(&self.poller);
        let signal = self.stop.subscribe();
        let look = tokio::spawn(async move { poller.fill(provider, signal).await });
        match tokio::time::timeout(FILL_WAIT, look).await {
            Ok(Ok(done)) => done,
            Ok(Err(error)) => {
                (self.report)(format!(
                    "maho subscription limits: usage refresh failed: {error}"
                ));
                true
            }
            Err(_) => false,
        }
    }

    pub fn stop(&self) {
        let _ = self.stop.send(true);
        if let Some(slot) = RUNNING.get() {
            *slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
    }
}

static RUNNING: OnceLock<Mutex<Option<UsagePollingHandle>>> = OnceLock::new();

/// Starts the process's poller once (interactive and RPC modes; never print mode or `--offline`).
/// Must run inside a tokio runtime; `report` receives a pass that failed as a whole.
pub fn start_subscription_usage_polling(options: UsagePollingOptions) -> UsagePollingHandle {
    let slot = RUNNING.get_or_init(|| Mutex::new(None));
    let mut running = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(handle) = running.as_ref() {
        return handle.clone();
    }
    let poller = Arc::new(UsagePoller::new(UsagePollerDeps {
        report: options.report_limits,
        cache_path: options.agent_dir.join("subscription-usage.json"),
        list_accounts: options.list_accounts,
        list_unaskable: options.list_unaskable,
        fetch: fetch_usage_json(),
        now: Arc::new(|| chrono::Utc::now().timestamp_millis()),
    }));
    let (stop, signal) = tokio::sync::watch::channel(false);
    let report = Arc::clone(&options.report);
    let mut stopped = signal.clone();
    let polled = Arc::clone(&poller);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(TICK);
        loop {
            tokio::select! {
                _ = stopped.changed() => break,
                _ = ticker.tick() => {
                    let poller = Arc::clone(&polled);
                    let signal = signal.clone();
                    let report = Arc::clone(&report);
                    // A panicking pass is contained in its own task and surfaced like a failed one.
                    tokio::spawn(async move {
                        if let Err(error) = tokio::spawn(async move { poller.poll_once(signal).await }).await {
                            report(format!("maho subscription limits: usage poll failed: {error}"));
                        }
                    });
                }
            }
        }
    });
    let handle = UsagePollingHandle {
        stop,
        poller: Arc::clone(&poller),
        report: options.report,
    };
    *running = Some(handle.clone());
    handle
}

/// `get_subscription_limits`' `readings`; a process that polls nothing (print mode, `--offline`) says so (senpi
/// `subscriptionUsageReadings`, senpi#9661).
pub fn subscription_usage_readings() -> UsageReadings {
    let shown = super::limit_store::subscription_limits().snapshot();
    subscription_usage_readings_for(&shown)
}

/// `readings` against the snapshot the caller already turned into `accounts`.
pub fn subscription_usage_readings_for(shown: &[AccountLimits]) -> UsageReadings {
    let poller = RUNNING.get().and_then(|slot| {
        slot.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|handle| Arc::clone(&handle.poller))
    });
    readings_from_poller(poller.as_deref(), shown)
}

/// The pure half of [`subscription_usage_readings_for`], testable without the process-wide poller.
fn readings_from_poller(poller: Option<&UsagePoller>, shown: &[AccountLimits]) -> UsageReadings {
    match poller {
        Some(poller) => poller.readings_for(shown),
        None => UsageReadings {
            state: UsageReadingsState::Failed,
            reason: Some(UsageReadingsFailure::NotPolling),
            unread: Vec::new(),
        },
    }
}

/// Has this process's poller look now at `provider`'s accounts with nothing current to show, for a person's account
/// list. Answers whether every look is over; false once the wait is done or while a sibling process is asking.
pub async fn fill_subscription_usage(provider: UsageProvider) -> bool {
    let handle = RUNNING.get().and_then(|slot| {
        slot.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    });
    match handle {
        Some(handle) => handle.fill(provider).await,
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subscription_limits::usage_endpoints::UsageHttpError;
    use serde_json::json;
    use std::sync::atomic::Ordering;

    const INTERVAL: i64 = 1000;

    fn http(status: u16, retry_after_ms: Option<i64>) -> UsageError {
        UsageHttpError {
            status,
            retry_after_ms,
            code: None,
        }
        .into()
    }

    /// senpi#7117: the usage endpoint refuses Sign in with ChatGPT tokens with 401 `no_matching_rule`,
    /// although the same token serves turns. That is no stale login, and it is asked again hourly.
    #[test]
    fn a_sign_in_without_readable_limits_is_no_stale_login() {
        let refused = UsageError::Http(UsageHttpError {
            status: 401,
            retry_after_ms: None,
            code: Some("no_matching_rule".into()),
        });
        assert_eq!(
            describe_failure(&refused, INTERVAL, false),
            Failure {
                error: SIGN_IN_WITHOUT_LIMITS.into(),
                wait_ms: MAX_BACKOFF_MS,
            }
        );
        for code in [None, Some("token_expired".to_owned())] {
            let other = UsageError::Http(UsageHttpError {
                status: 401,
                retry_after_ms: None,
                code,
            });
            assert_eq!(
                describe_failure(&other, INTERVAL, false).error,
                SIGN_IN_NEEDED
            );
        }
    }

    #[test]
    fn failures_are_described_with_their_waits() {
        assert_eq!(
            describe_failure(&http(401, None), INTERVAL, false),
            Failure {
                error: SIGN_IN_NEEDED.into(),
                wait_ms: 5000
            }
        );
        assert_eq!(
            describe_failure(&http(429, None), INTERVAL, false).wait_ms,
            1000
        );
        assert_eq!(
            describe_failure(&http(429, Some(7)), INTERVAL, false),
            Failure {
                error: "rate limited".into(),
                wait_ms: 7
            }
        );
        assert_eq!(
            describe_failure(&http(500, None), INTERVAL, false),
            Failure {
                error: "HTTP 500".into(),
                wait_ms: 2000
            }
        );
        assert_eq!(
            describe_failure(
                &UsageError::Other("request timed out".into()),
                INTERVAL,
                false
            )
            .error,
            "timed out"
        );
        assert_eq!(
            describe_failure(&UsageError::Other("dns".into()), INTERVAL, false).error,
            "unreachable"
        );
    }

    #[tokio::test]
    async fn a_pass_claims_fetches_reports_and_then_waits() {
        let directory = tempfile::tempdir().expect("tempdir");
        let reports: Arc<Mutex<Vec<PollReport>>> = Arc::default();
        let sink = Arc::clone(&reports);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let fetch: UsageFetch = Arc::new(move |_url, _headers| {
            counted.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(json!({"limits": [{"kind": "session", "percent": 5}]})) })
        });
        let account = PollAccount {
            provider: UsageProvider::AnthropicSubscription,
            account: "default".into(),
            from_env: false,
            expired: None,
            access: Arc::new(|_| {
                Box::pin(async { Some(AccessOutcome::Access("token".to_owned())) })
            }),
        };
        let poller = UsagePoller::new(UsagePollerDeps {
            report: Arc::new(move |_, _, report| sink.lock().expect("lock").push(report)),
            cache_path: directory.path().join("subscription-usage.json"),
            list_unaskable: None,
            list_accounts: Arc::new(move || {
                let account = account.clone();
                Box::pin(async move { vec![account] })
            }),
            fetch,
            now: Arc::new(|| 1_000),
        });
        let (_stop, signal) = tokio::sync::watch::channel(false);
        poller.poll_once(signal.clone()).await;
        poller.poll_once(signal).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let reports = reports.lock().expect("lock");
        assert_eq!(reports.len(), 1);
        assert!(
            matches!(&reports[0], PollReport::Windows { windows, .. } if windows[0].id == "claude:5h")
        );
    }

    fn placeholder_poller(
        directory: &std::path::Path,
        reports: Arc<Mutex<Vec<PollReport>>>,
        now: i64,
    ) -> UsagePoller {
        let account = PollAccount {
            provider: UsageProvider::AnthropicSubscription,
            account: "cli".into(),
            from_env: false,
            expired: None,
            access: Arc::new(|_| Box::pin(async { None })),
        };
        UsagePoller::new(UsagePollerDeps {
            report: Arc::new(move |_, _, report| reports.lock().expect("lock").push(report)),
            cache_path: directory.join("subscription-usage.json"),
            list_unaskable: None,
            list_accounts: Arc::new(move || {
                let account = account.clone();
                Box::pin(async move { vec![account] })
            }),
            fetch: Arc::new(|_url, _headers| {
                Box::pin(async { Err(UsageError::Other("no request without a token".into())) })
            }),
            now: Arc::new(move || now),
        })
    }

    fn turn_window() -> LimitWindow {
        LimitWindow {
            id: "claude:5h".into(),
            label: "5h".into(),
            window_minutes: Some(300),
            used_percent: 63.0,
            resets_at: None,
        }
    }

    /// senpi 5627 (kept by senpi#5768): a poll with nothing to ask with caches a pending placeholder, and adopting
    /// it must never replace the windows a turn recorded before the first poll.
    #[tokio::test]
    async fn a_placeholder_reading_keeps_the_windows_a_turn_recorded() {
        let directory = tempfile::tempdir().expect("tempdir");
        let reports: Arc<Mutex<Vec<PollReport>>> = Arc::default();
        let store = crate::subscription_limits::limit_store::SubscriptionLimitStore::new();
        store.record(
            "anthropic-subscription",
            "cli",
            &[turn_window()],
            chrono::DateTime::from_timestamp_millis(1_000).expect("time"),
        );
        let sink = Arc::clone(&reports);
        let store = Arc::new(store);
        let recording = Arc::clone(&store);
        let poller = UsagePoller::new(UsagePollerDeps {
            report: Arc::new(move |provider, account, report| {
                sink.lock().expect("lock").push(report.clone());
                recording.report(provider, account, report);
            }),
            ..placeholder_poller(directory.path(), Arc::default(), 2_000).deps
        });
        let (_stop, signal) = tokio::sync::watch::channel(false);
        poller.poll_once(signal).await;
        let snapshot = store.snapshot();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].windows, vec![turn_window()]);
        assert!(reports.lock().expect("lock").is_empty());
        assert!(read_usage_cache(&directory.path().join("subscription-usage.json"))
            .accounts["anthropic-subscription/cli"]
            .pending);
    }

    /// The same, for a sibling process that adopts the placeholder another process cached.
    #[tokio::test]
    async fn a_sibling_process_keeps_its_turn_windows_over_a_cached_placeholder() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("subscription-usage.json");
        let (_stop, signal) = tokio::sync::watch::channel(false);
        placeholder_poller(directory.path(), Arc::default(), 2_000)
            .poll_once(signal.clone())
            .await;
        assert!(read_usage_cache(&path).accounts["anthropic-subscription/cli"].pending);
        let reports: Arc<Mutex<Vec<PollReport>>> = Arc::default();
        let sink = Arc::clone(&reports);
        let store =
            Arc::new(crate::subscription_limits::limit_store::SubscriptionLimitStore::new());
        store.record(
            "anthropic-subscription",
            "cli",
            &[turn_window()],
            chrono::DateTime::from_timestamp_millis(1_000).expect("time"),
        );
        let recording = Arc::clone(&store);
        let poller = UsagePoller::new(UsagePollerDeps {
            report: Arc::new(move |provider, account, report| {
                sink.lock().expect("lock").push(report.clone());
                recording.report(provider, account, report);
            }),
            ..placeholder_poller(directory.path(), Arc::default(), 3_000).deps
        });
        poller.poll_once(signal).await;
        assert_eq!(store.snapshot()[0].windows, vec![turn_window()]);
        assert!(reports.lock().expect("lock").is_empty());
    }

    /// A placeholder cached while no credential was usable must not strand the account: once a later poll can
    /// ask, its real reading replaces the placeholder (`pending: false`) and the store adopts the new windows.
    #[tokio::test]
    async fn a_placeholder_replaced_by_a_real_reading_is_adopted_not_stranded() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("subscription-usage.json");
        let available = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let gated = Arc::clone(&available);
        let account = PollAccount {
            provider: UsageProvider::AnthropicSubscription,
            account: "cli".into(),
            from_env: false,
            expired: None,
            access: Arc::new(move |_| {
                let gated = Arc::clone(&gated);
                Box::pin(async move {
                    if gated.load(Ordering::SeqCst) {
                        Some(AccessOutcome::Access("token".to_owned()))
                    } else {
                        None
                    }
                })
            }),
        };
        let access_clone = Arc::clone(&account.access);
        let reports: Arc<Mutex<Vec<PollReport>>> = Arc::default();
        let sink = Arc::clone(&reports);
        let clock = Arc::new(std::sync::atomic::AtomicI64::new(2_000));
        let ticking = Arc::clone(&clock);
        let fetch: UsageFetch = Arc::new(|_url, _headers| {
            Box::pin(async { Ok(json!({"limits": [{"kind": "session", "percent": 42}]})) })
        });
        let poller = UsagePoller::new(UsagePollerDeps {
            report: Arc::new(move |_, _, report| sink.lock().expect("lock").push(report)),
            cache_path: path.clone(),
            list_unaskable: None,
            list_accounts: Arc::new(move || {
                let account = PollAccount {
                    provider: UsageProvider::AnthropicSubscription,
                    account: "cli".into(),
                    from_env: false,
                    expired: None,
                    access: Arc::clone(&access_clone),
                };
                Box::pin(async move { vec![account] })
            }),
            fetch,
            now: Arc::new(move || ticking.load(Ordering::SeqCst)),
        });
        let (_stop, signal) = tokio::sync::watch::channel(false);
        // First poll: no credential yet, so the cache holds a pending placeholder and nothing is reported.
        poller.poll_once(signal.clone()).await;
        let first = read_usage_cache(&path).accounts["anthropic-subscription/cli"].clone();
        assert!(first.pending);
        assert!(first.windows.is_empty());
        assert!(reports.lock().expect("lock").is_empty());
        // Next poll after the interval, now with a credential: the real reading replaces the placeholder.
        clock.store(2_000 + 300_000, Ordering::SeqCst);
        available.store(true, Ordering::SeqCst);
        poller.poll_once(signal).await;
        let second = read_usage_cache(&path).accounts["anthropic-subscription/cli"].clone();
        assert!(!second.pending);
        assert_eq!(second.windows.len(), 1);
        assert_eq!(second.windows[0].id, "claude:5h");
        assert_eq!(second.windows[0].used_percent, 42.0);
        let reports = reports.lock().expect("lock");
        assert_eq!(reports.len(), 1);
        match &reports[0] {
            PollReport::Windows {
                windows,
                reported_at_ms,
                ..
            } => {
                assert_eq!(*reported_at_ms, 2_000 + 300_000);
                assert_eq!(windows.len(), 1);
                assert_eq!(windows[0].used_percent, 42.0);
            }
            PollReport::Error { .. } => panic!("a real reading must report windows, not an error"),
        }
    }

    fn fill_poller(
        directory: &std::path::Path,
        state: Arc<Mutex<FillState>>,
        reports: Arc<Mutex<Vec<PollReport>>>,
    ) -> UsagePoller {
        let list_state = Arc::clone(&state);
        let fetch_state = Arc::clone(&state);
        let now = Arc::clone(&state);
        UsagePoller::new(UsagePollerDeps {
            report: Arc::new(move |_, _, report| reports.lock().expect("lock").push(report)),
            cache_path: directory.join("subscription-usage.json"),
            list_unaskable: None,
            list_accounts: Arc::new(move || {
                let list_state = Arc::clone(&list_state);
                Box::pin(async move {
                    let state = Arc::clone(&list_state);
                    vec![PollAccount {
                        provider: UsageProvider::AnthropicSubscription,
                        account: "my".into(),
                        from_env: false,
                        expired: None,
                        access: Arc::new(move |_| {
                            let state = Arc::clone(&state);
                            Box::pin(async move {
                                let mut guard = state.lock().expect("lock");
                                guard.looks += 1;
                                Some(guard.access.clone())
                            })
                        }),
                    }]
                })
            }),
            fetch: Arc::new(move |_url, _headers| {
                let state = Arc::clone(&fetch_state);
                Box::pin(async move {
                    let (gate, fail) = {
                        let mut guard = state.lock().expect("lock");
                        guard.requests += 1;
                        (guard.answer.take(), guard.fail)
                    };
                    if let Some(gate) = gate {
                        let _ = gate.await;
                    }
                    if fail {
                        return Err(UsageError::Http(
                            crate::subscription_limits::usage_endpoints::UsageHttpError {
                                status: 429,
                                retry_after_ms: Some(60_000),
                                code: None,
                            },
                        ));
                    }
                    Ok(json!({"limits": [{"kind": "session", "percent": 41}]}))
                })
            }),
            now: Arc::new(move || now.lock().expect("lock").now),
        })
    }

    struct FillState {
        now: i64,
        access: AccessOutcome,
        looks: usize,
        requests: usize,
        answer: Option<tokio::sync::oneshot::Receiver<()>>,
        fail: bool,
    }

    fn fill_state(access: AccessOutcome) -> Arc<Mutex<FillState>> {
        Arc::new(Mutex::new(FillState {
            now: 1_800_000_000_000,
            access,
            looks: 0,
            requests: 0,
            answer: None,
            fail: false,
        }))
    }

    fn fill_signal() -> AbortSignal {
        tokio::sync::watch::channel(false).1
    }

    #[tokio::test]
    async fn fill_asks_at_once_for_an_account_whose_token_was_renewed_after_the_last_look() {
        let directory = tempfile::tempdir().expect("tempdir");
        let state = fill_state(AccessOutcome::TokenExpired);
        let reports: Arc<Mutex<Vec<PollReport>>> = Arc::default();
        let poller = fill_poller(directory.path(), Arc::clone(&state), reports);
        poller.poll_once(fill_signal()).await;
        state.lock().expect("lock").access = AccessOutcome::Access("dummy-access".into());
        state.lock().expect("lock").now += 20_000;
        assert!(
            poller
                .fill(UsageProvider::AnthropicSubscription, fill_signal())
                .await
        );
        let cache = read_usage_cache(&directory.path().join("subscription-usage.json"));
        let reading = cache.accounts["anthropic-subscription/my"].clone();
        assert_eq!(reading.windows[0].used_percent, 41.0);
        assert!(reading.error.is_none());
        assert!(reading.token_expired_at.is_none());
    }

    #[tokio::test]
    async fn fill_looks_at_a_blank_account_at_most_every_ten_seconds_and_skips_a_fresh_reading() {
        let directory = tempfile::tempdir().expect("tempdir");
        let state = fill_state(AccessOutcome::TokenExpired);
        let reports: Arc<Mutex<Vec<PollReport>>> = Arc::default();
        let poller = fill_poller(directory.path(), Arc::clone(&state), reports);
        poller.poll_once(fill_signal()).await;
        state.lock().expect("lock").now += 9_999;
        poller
            .fill(UsageProvider::AnthropicSubscription, fill_signal())
            .await;
        assert_eq!(state.lock().expect("lock").looks, 1);
        state.lock().expect("lock").access = AccessOutcome::Access("dummy-access".into());
        state.lock().expect("lock").now += 1;
        poller
            .fill(UsageProvider::AnthropicSubscription, fill_signal())
            .await;
        state.lock().expect("lock").now += 100_000;
        poller
            .fill(UsageProvider::AnthropicSubscription, fill_signal())
            .await;
        let state = state.lock().expect("lock");
        assert_eq!(state.looks, 2);
        assert_eq!(state.requests, 1);
    }

    #[tokio::test]
    async fn fill_asks_about_a_blank_postponed_by_an_older_version_and_leaves_a_refused_account_alone()
     {
        let directory = tempfile::tempdir().expect("tempdir");
        let cache_path = directory.path().join("subscription-usage.json");
        let now = 1_800_000_000_000i64;
        write_usage_cache(
            &cache_path,
            &UsageCacheFile {
                accounts: BTreeMap::from([(
                    "anthropic-subscription/my".to_owned(),
                    CachedReading {
                        windows: vec![],
                        plan: None,
                        codex_plan_allowed: false,
                        error: None,
                        updated_at: now - 900_000,
                        next_at: now + 200_000,
                        pending: true,
                        keychain_unreadable: false,
                        token_expired_at: None,
                    },
                )]),
                fetching: BTreeMap::new(),
            },
        );
        let state = fill_state(AccessOutcome::Access("dummy-access".into()));
        state.lock().expect("lock").now = now;
        let reports: Arc<Mutex<Vec<PollReport>>> = Arc::default();
        let poller = fill_poller(directory.path(), Arc::clone(&state), Arc::clone(&reports));
        poller
            .fill(UsageProvider::AnthropicSubscription, fill_signal())
            .await;
        assert_eq!(state.lock().expect("lock").requests, 1);
        // A refused account keeps its backoff.
        let directory = tempfile::tempdir().expect("tempdir");
        let cache_path = directory.path().join("subscription-usage.json");
        write_usage_cache(
            &cache_path,
            &UsageCacheFile {
                accounts: BTreeMap::from([(
                    "anthropic-subscription/my".to_owned(),
                    CachedReading {
                        windows: vec![],
                        plan: None,
                        codex_plan_allowed: false,
                        error: Some("rate limited".into()),
                        updated_at: now - 900_000,
                        next_at: now + 200_000,
                        pending: false,
                        keychain_unreadable: false,
                        token_expired_at: None,
                    },
                )]),
                fetching: BTreeMap::new(),
            },
        );
        let state = fill_state(AccessOutcome::Access("dummy-access".into()));
        state.lock().expect("lock").now = now;
        let poller = fill_poller(directory.path(), Arc::clone(&state), reports);
        poller
            .fill(UsageProvider::AnthropicSubscription, fill_signal())
            .await;
        assert_eq!(state.lock().expect("lock").requests, 0);
    }

    #[tokio::test]
    async fn fill_does_not_reread_an_unreadable_keychain_item_and_joins_a_running_pass() {
        let directory = tempfile::tempdir().expect("tempdir");
        let state = fill_state(AccessOutcome::KeychainUnreadable);
        let reports: Arc<Mutex<Vec<PollReport>>> = Arc::default();
        let poller = Arc::new(fill_poller(directory.path(), Arc::clone(&state), reports));
        poller.poll_once(fill_signal()).await;
        state.lock().expect("lock").now += 60_000;
        poller
            .fill(UsageProvider::AnthropicSubscription, fill_signal())
            .await;
        assert_eq!(state.lock().expect("lock").looks, 1);

        // A fill waits for a pass already under way, then looks once.
        let directory = tempfile::tempdir().expect("tempdir");
        let state = fill_state(AccessOutcome::Access("dummy-access".into()));
        let (sender, receiver) = tokio::sync::oneshot::channel();
        state.lock().expect("lock").answer = Some(receiver);
        let reports: Arc<Mutex<Vec<PollReport>>> = Arc::default();
        let poller = Arc::new(fill_poller(directory.path(), Arc::clone(&state), reports));
        let running = Arc::clone(&poller);
        let first = tokio::spawn(async move { running.poll_once(fill_signal()).await });
        // Wait until the first pass has claimed and entered fetch.
        while state.lock().expect("lock").requests == 0 {
            tokio::task::yield_now().await;
        }
        let filling = Arc::clone(&poller);
        let fill = tokio::spawn(async move {
            filling
                .fill(UsageProvider::AnthropicSubscription, fill_signal())
                .await
        });
        let _ = sender.send(());
        assert!(fill.await.expect("fill"));
        first.await.expect("first pass");
        assert_eq!(state.lock().expect("lock").requests, 1);
    }

    /// The wait is the caller's alone: a look slower than `FILL_WAIT` still lands and releases its claim, so the next
    /// one is not turned away by it.
    #[tokio::test(start_paused = true)]
    async fn a_look_past_the_callers_wait_still_lands_and_releases_its_claim() {
        let directory = tempfile::tempdir().expect("tempdir");
        let cache_path = directory.path().join("subscription-usage.json");
        let state = fill_state(AccessOutcome::Access("dummy-access".into()));
        let (answer, gate) = tokio::sync::oneshot::channel();
        state.lock().expect("lock").answer = Some(gate);
        let (landed, mut reported) = tokio::sync::mpsc::unbounded_channel();
        let handle = UsagePollingHandle {
            stop: tokio::sync::watch::channel(false).0,
            poller: Arc::new(UsagePoller::new(UsagePollerDeps {
                report: Arc::new(move |_, _, report| {
                    landed.send(report).expect("the test is listening");
                }),
                ..fill_poller(directory.path(), Arc::clone(&state), Arc::default()).deps
            })),
            report: Arc::new(|failure| panic!("{failure}")),
        };
        assert!(!handle.fill(UsageProvider::AnthropicSubscription).await);
        assert!(
            read_usage_cache(&cache_path)
                .fetching
                .contains_key("anthropic-subscription/my")
        );

        answer
            .send(())
            .expect("the look is still waiting for its answer");
        let report = tokio::time::timeout(Duration::from_secs(5), reported.recv())
            .await
            .expect("bounded wait")
            .expect("report");
        assert!(matches!(report, PollReport::Windows { .. }));
        let cache = read_usage_cache(&cache_path);
        assert!(cache.fetching.is_empty());
        assert_eq!(
            cache.accounts["anthropic-subscription/my"].windows[0].used_percent,
            41.0
        );
        assert!(handle.fill(UsageProvider::AnthropicSubscription).await);
        assert_eq!(state.lock().expect("lock").requests, 1);
    }

    #[tokio::test]
    async fn a_look_that_fails_as_a_whole_is_reported_and_ends_the_wait() {
        let directory = tempfile::tempdir().expect("tempdir");
        let failures: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = Arc::clone(&failures);
        let state = fill_state(AccessOutcome::TokenExpired);
        let handle = UsagePollingHandle {
            stop: tokio::sync::watch::channel(false).0,
            poller: Arc::new(UsagePoller::new(UsagePollerDeps {
                list_accounts: Arc::new(|| panic!("no account listing")),
                ..fill_poller(directory.path(), state, Arc::default()).deps
            })),
            report: Arc::new(move |failure| sink.lock().expect("lock").push(failure)),
        };
        assert!(handle.fill(UsageProvider::AnthropicSubscription).await);
        assert_eq!(failures.lock().expect("lock").len(), 1);
    }

    /// An expired token is announced once for each look that found it, not on every pass that reads it back.
    #[tokio::test]
    async fn an_expired_token_is_reported_once_for_each_look_that_found_it() {
        let directory = tempfile::tempdir().expect("tempdir");
        let state = fill_state(AccessOutcome::TokenExpired);
        let reports: Arc<Mutex<Vec<PollReport>>> = Arc::default();
        let poller = fill_poller(directory.path(), Arc::clone(&state), Arc::clone(&reports));
        let first = state.lock().expect("lock").now;
        let second = first + poll_interval_ms(UsageProvider::AnthropicSubscription);
        for now in [first, first + 30_000, second, second + 30_000] {
            state.lock().expect("lock").now = now;
            poller.poll_once(fill_signal()).await;
        }
        assert_eq!(state.lock().expect("lock").looks, 2);
        assert_eq!(
            *reports.lock().expect("lock"),
            [first, second].map(|reported_at_ms| PollReport::Error {
                error: crate::subscription_limits::limit_store::TOKEN_EXPIRED.to_owned(),
                reported_at_ms,
            })
        );
    }

    #[tokio::test]
    async fn fill_reports_not_done_while_a_sibling_process_still_holds_the_claim() {
        let directory = tempfile::tempdir().expect("tempdir");
        let cache_path = directory.path().join("subscription-usage.json");
        let now = 1_800_000_000_000i64;
        write_usage_cache(
            &cache_path,
            &UsageCacheFile {
                accounts: BTreeMap::new(),
                fetching: BTreeMap::from([(
                    "anthropic-subscription/my".to_owned(),
                    crate::subscription_limits::usage_cache::FetchClaim {
                        claimed_at: now,
                        token: "sibling".into(),
                    },
                )]),
            },
        );
        let state = fill_state(AccessOutcome::Access("dummy-access".into()));
        state.lock().expect("lock").now = now;
        let reports: Arc<Mutex<Vec<PollReport>>> = Arc::default();
        let poller = fill_poller(directory.path(), Arc::clone(&state), reports);
        assert!(
            !poller
                .fill(UsageProvider::AnthropicSubscription, fill_signal())
                .await
        );
        assert_eq!(state.lock().expect("lock").requests, 0);
    }

    #[tokio::test]
    async fn readings_name_unaskable_accounts_and_say_when_the_look_is_over() {
        let directory = tempfile::tempdir().expect("tempdir");
        let unaskable = vec![UnaskableAccount {
            provider: UsageProvider::AnthropicSubscription,
            account: "work".into(),
            reason: UnreadReason::SignInRequired,
        }];
        let poller = UsagePoller::new(UsagePollerDeps {
            report: Arc::new(|_, _, _| {}),
            cache_path: directory.path().join("subscription-usage.json"),
            list_accounts: Arc::new(|| Box::pin(async { Vec::new() })),
            list_unaskable: Some(Arc::new(move || {
                let unaskable = unaskable.clone();
                Box::pin(async move { Ok(unaskable) })
            })),
            fetch: Arc::new(|_, _| Box::pin(async { Err(UsageError::Other("unused".into())) })),
            now: Arc::new(|| 1_000),
        });
        assert_eq!(poller.readings_for(&[]).state, UsageReadingsState::Reading);
        poller.poll_once(fill_signal()).await;
        let readings = poller.readings_for(&[]);
        assert_eq!(readings.state, UsageReadingsState::Finished);
        assert_eq!(
            serde_json::to_value(&readings).expect("json"),
            json!({
                "state": "finished",
                "unread": [{
                    "provider": "anthropic-subscription",
                    "account": "work",
                    "reason": "sign_in_required"
                }]
            })
        );
    }

    #[tokio::test]
    async fn an_unreadable_account_listing_is_a_failed_reading() {
        let directory = tempfile::tempdir().expect("tempdir");
        let poller = UsagePoller::new(UsagePollerDeps {
            report: Arc::new(|_, _, _| {}),
            cache_path: directory.path().join("subscription-usage.json"),
            list_accounts: Arc::new(|| Box::pin(async { Vec::new() })),
            list_unaskable: Some(Arc::new(|| {
                Box::pin(async { Err("unreadable".to_owned()) })
            })),
            fetch: Arc::new(|_, _| Box::pin(async { Err(UsageError::Other("unused".into())) })),
            now: Arc::new(|| 1_000),
        });
        poller.poll_once(fill_signal()).await;
        let readings = poller.readings_for(&[]);
        assert_eq!(readings.state, UsageReadingsState::Failed);
        assert_eq!(
            readings.reason,
            Some(UsageReadingsFailure::AccountsUnreadable)
        );
    }

    #[test]
    fn a_process_that_polls_nothing_says_so() {
        let readings = readings_from_poller(None, &[]);
        assert_eq!(readings.state, UsageReadingsState::Failed);
        assert_eq!(readings.reason, Some(UsageReadingsFailure::NotPolling));
        assert!(readings.unread.is_empty());
    }

    #[test]
    fn unread_reason_classifies_every_look_outcome() {
        let account = |expired: Option<bool>| PollAccount {
            provider: UsageProvider::AnthropicSubscription,
            account: "work".into(),
            from_env: false,
            access: Arc::new(|_| Box::pin(async { None::<AccessOutcome> })),
            expired: expired.map(|expired| -> Arc<dyn Fn() -> bool + Send + Sync> {
                Arc::new(move || expired)
            }),
        };
        let reading = |pending: bool, keychain_unreadable: bool| CachedReading {
            windows: Vec::new(),
            plan: None,
            codex_plan_allowed: false,
            error: None,
            updated_at: 1_000,
            next_at: 2_000,
            pending,
            keychain_unreadable,
            token_expired_at: None,
        };
        assert_eq!(
            unread_reason(&account(None), Some(&reading(false, false))),
            UnreadReason::Reading
        );
        assert_eq!(unread_reason(&account(None), None), UnreadReason::Reading);
        assert_eq!(
            unread_reason(&account(None), Some(&reading(true, true))),
            UnreadReason::KeychainUnreadable
        );
        assert_eq!(
            unread_reason(&account(None), Some(&reading(true, false))),
            UnreadReason::NoToken
        );
        assert_eq!(
            unread_reason(&account(Some(true)), Some(&reading(true, false))),
            UnreadReason::TokenExpired
        );
        assert_eq!(
            unread_reason(&account(Some(false)), Some(&reading(true, false))),
            UnreadReason::Reading
        );
    }

    #[tokio::test]
    async fn readings_for_omits_accounts_in_the_snapshot() {
        let directory = tempfile::tempdir().expect("tempdir");
        let unaskable = vec![
            UnaskableAccount {
                provider: UsageProvider::AnthropicSubscription,
                account: "shown".into(),
                reason: UnreadReason::SignInRequired,
            },
            UnaskableAccount {
                provider: UsageProvider::AnthropicSubscription,
                account: "hidden".into(),
                reason: UnreadReason::SignInRequired,
            },
        ];
        let poller = UsagePoller::new(UsagePollerDeps {
            report: Arc::new(|_, _, _| {}),
            cache_path: directory.path().join("subscription-usage.json"),
            list_accounts: Arc::new(|| Box::pin(async { Vec::new() })),
            list_unaskable: Some(Arc::new(move || {
                let unaskable = unaskable.clone();
                Box::pin(async move { Ok(unaskable) })
            })),
            fetch: Arc::new(|_, _| Box::pin(async { Err(UsageError::Other("unused".into())) })),
            now: Arc::new(|| 1_000),
        });
        poller.poll_once(fill_signal()).await;
        let shown = [AccountLimits {
            provider: "anthropic-subscription".into(),
            account: "shown".into(),
            windows: Vec::new(),
            reported_at: "2026-01-01T00:00:00Z".into(),
            window_reported_at: None,
            plan: None,
            codex_plan_allowed: false,
            error: None,
        }];
        let readings = poller.readings_for(&shown);
        assert_eq!(readings.state, UsageReadingsState::Finished);
        assert_eq!(
            readings.unread,
            vec![UnreadReading {
                provider: UsageProvider::AnthropicSubscription,
                account: "hidden".into(),
                reason: UnreadReason::SignInRequired,
            }]
        );
    }

    #[tokio::test]
    async fn a_successful_pass_clears_an_unreadable_listing_failure() {
        let directory = tempfile::tempdir().expect("tempdir");
        let unreadable = Arc::new(Mutex::new(true));
        let flag = Arc::clone(&unreadable);
        let poller = UsagePoller::new(UsagePollerDeps {
            report: Arc::new(|_, _, _| {}),
            cache_path: directory.path().join("subscription-usage.json"),
            list_accounts: Arc::new(|| Box::pin(async { Vec::new() })),
            list_unaskable: Some(Arc::new(move || {
                let unreadable = *flag.lock().expect("lock");
                Box::pin(async move {
                    if unreadable {
                        Err("unreadable".to_owned())
                    } else {
                        Ok(Vec::new())
                    }
                })
            })),
            fetch: Arc::new(|_, _| Box::pin(async { Err(UsageError::Other("unused".into())) })),
            now: Arc::new(|| 1_000),
        });
        poller.poll_once(fill_signal()).await;
        assert_eq!(
            poller.readings_for(&[]).reason,
            Some(UsageReadingsFailure::AccountsUnreadable)
        );
        *unreadable.lock().expect("lock") = false;
        poller
            .fill(UsageProvider::AnthropicSubscription, fill_signal())
            .await;
        let readings = poller.readings_for(&[]);
        assert_eq!(readings.state, UsageReadingsState::Finished);
        assert_eq!(readings.reason, None);
        *unreadable.lock().expect("lock") = true;
        poller.poll_once(fill_signal()).await;
        assert_eq!(
            poller.readings_for(&[]).reason,
            Some(UsageReadingsFailure::AccountsUnreadable)
        );
        *unreadable.lock().expect("lock") = false;
        poller.poll_once(fill_signal()).await;
        assert_eq!(poller.readings_for(&[]).reason, None);
    }
}
