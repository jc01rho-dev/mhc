//! Stamps closed and reopened session states onto remote listing rows until a newer snapshot arrives
//! (`thread/remote/closed-rows.ts`; omo #14170, #14273, #14280).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};

use serde_json::Value;

use crate::thread::adapter::BoxFuture;
use crate::thread::remote::agentd::link::now_ms;

use super::ports::{
    RemoteCommandOutcome, RemoteDevice, RemoteListing, RemoteLocateOutcome, RemoteLookupOutcome,
    RemoteSessionRow, RemoteSessionsPort, RemoteThreadSurface, RemoteWatchHandlers,
    RemoteWatchOptions, RemoteWatchOutcome, RowSource, SessionCommandOptions,
};

/// How long a close/reopen mark is kept before expiring if its row never reappears in a listing
/// (`#14181` L3).
pub const CLOSED_ROW_MARK_MAX_AGE_MS: i64 = 15 * 60_000;

/// Maximum number of pending close/reopen marks retained per sessions port (`#14181` L3).
pub const CLOSED_ROW_MARK_MAX_ENTRIES: usize = 512;

/// Clock and bounds for a [`ClosedRowsPort`]'s mark ledger; tests pin the clock to expire marks
/// deterministically.
pub struct ClosedRowsOptions {
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    pub max_age_ms: i64,
    pub max_marks: usize,
}

impl Default for ClosedRowsOptions {
    fn default() -> Self {
        Self {
            now: Arc::new(now_ms),
            max_age_ms: CLOSED_ROW_MARK_MAX_AGE_MS,
            max_marks: CLOSED_ROW_MARK_MAX_ENTRIES,
        }
    }
}

#[derive(Debug, Clone)]
enum Mark {
    Closed {
        updated_ms: i64,
        recorded_ms: i64,
        file: Option<String>,
    },
    Reopened {
        updated_ms: i64,
        recorded_ms: i64,
        key: String,
    },
}

impl Mark {
    fn updated_ms(&self) -> i64 {
        match self {
            Self::Closed { updated_ms, .. } | Self::Reopened { updated_ms, .. } => *updated_ms,
        }
    }

    fn recorded_ms(&self) -> i64 {
        match self {
            Self::Closed { recorded_ms, .. } | Self::Reopened { recorded_ms, .. } => *recorded_ms,
        }
    }
}

fn mark_key(row: &RemoteSessionRow) -> String {
    let id = row
        .durable_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .unwrap_or(&row.session_id);
    format!("{}\0{id}", row.device)
}

#[derive(Default)]
struct LedgerState {
    marks: HashMap<String, Mark>,
    /// Mark keys in record order, oldest first, so pruning and eviction need no sort.
    order: VecDeque<String>,
}

struct MarkLedger {
    state: Mutex<LedgerState>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    max_age_ms: i64,
    max_marks: usize,
}

impl MarkLedger {
    fn new(options: ClosedRowsOptions) -> Self {
        Self {
            state: Mutex::new(LedgerState::default()),
            now: options.now,
            max_age_ms: options.max_age_ms,
            max_marks: options.max_marks,
        }
    }

    fn lock(&self) -> MutexGuard<'_, LedgerState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn now(&self) -> i64 {
        (self.now)()
    }

    /// Drops every mark recorded more than `max_age_ms` before `at`. Record order is chronological,
    /// so the walk stops at the first mark still within its TTL.
    fn prune(&self, at: i64) {
        let mut state = self.lock();
        while let Some(key) = state.order.pop_front() {
            let fresh = state
                .marks
                .get(&key)
                .is_some_and(|mark| at - mark.recorded_ms() <= self.max_age_ms);
            if fresh {
                state.order.push_front(key);
                break;
            }
            state.marks.remove(&key);
        }
    }

    /// Records `mark` as the newest mark for `key`, evicting the oldest once the ledger is full.
    fn record(&self, key: String, mark: Mark) {
        self.prune(mark.recorded_ms());
        let mut state = self.lock();
        state.marks.remove(&key);
        state.order.retain(|held| held.as_str() != key.as_str());
        state.marks.insert(key.clone(), mark);
        state.order.push_back(key);
        while state.marks.len() > self.max_marks {
            let Some(oldest) = state.order.pop_front() else {
                break;
            };
            state.marks.remove(&oldest);
        }
    }

    fn forget(state: &mut LedgerState, key: &str) {
        state.marks.remove(key);
        state.order.retain(|held| held.as_str() != key);
    }

    fn settle(&self, mut row: RemoteSessionRow) -> RemoteSessionRow {
        let key = mark_key(&row);
        let mut state = self.lock();
        let Some(mark) = state.marks.get(&key).cloned() else {
            return row;
        };
        let overtaken = row.updated_ms > mark.updated_ms()
            || matches!(&mark, Mark::Reopened { key: reopened_key, .. } if row.session_id == *reopened_key);
        if overtaken {
            Self::forget(&mut state, &key);
            return row;
        }
        match mark {
            Mark::Closed { file, .. } => {
                row.state = "ended".to_owned();
                if let Some(file) = file {
                    row.session_file = Some(file);
                }
            }
            Mark::Reopened {
                key: reopened_key, ..
            } => {
                row.session_id = reopened_key;
                if row.state == "ended" {
                    row.state = "idle".to_owned();
                }
                row.source = Some(RowSource::Live);
            }
        }
        row
    }
}

/// Wraps a [`RemoteSessionsPort`] so local close and reopen outcomes remain visible across `sessions` and `listing`
/// calls until the account listing catches up.
pub struct ClosedRowsPort {
    inner: Arc<dyn RemoteSessionsPort>,
    ledger: Arc<MarkLedger>,
}

impl ClosedRowsPort {
    pub fn new(inner: Arc<dyn RemoteSessionsPort>, options: ClosedRowsOptions) -> Self {
        Self {
            inner,
            ledger: Arc::new(MarkLedger::new(options)),
        }
    }
}

impl RemoteSessionsPort for ClosedRowsPort {
    fn this_device(&self) -> BoxFuture<Option<String>> {
        self.inner.this_device()
    }

    fn this_device_name(&self) -> BoxFuture<Option<String>> {
        self.inner.this_device_name()
    }

    fn devices(&self) -> BoxFuture<Result<Vec<RemoteDevice>, String>> {
        self.inner.devices()
    }

    fn sessions(&self, device: Option<String>) -> BoxFuture<Result<Vec<RemoteSessionRow>, String>> {
        let fut = self.inner.sessions(device);
        let ledger = Arc::clone(&self.ledger);
        Box::pin(async move {
            let rows = fut.await?;
            ledger.prune(ledger.now());
            Ok(rows.into_iter().map(|row| ledger.settle(row)).collect())
        })
    }

    fn listing(&self, device: Option<String>) -> BoxFuture<Result<RemoteListing, String>> {
        let fut = self.inner.listing(device);
        let ledger = Arc::clone(&self.ledger);
        Box::pin(async move {
            let mut listed = fut.await?;
            ledger.prune(ledger.now());
            listed.rows = listed
                .rows
                .into_iter()
                .map(|row| ledger.settle(row))
                .collect();
            Ok(listed)
        })
    }

    fn locate(&self, device: String, engine_id: String) -> BoxFuture<RemoteLocateOutcome> {
        self.inner.locate(device, engine_id)
    }

    fn lookup(&self, device: String, durable_id: String) -> BoxFuture<RemoteLookupOutcome> {
        self.inner.lookup(device, durable_id)
    }

    fn lookup_alone(
        &self,
        device: String,
        durable_id: String,
        timeout_ms: i64,
    ) -> BoxFuture<Option<RemoteLookupOutcome>> {
        self.inner.lookup_alone(device, durable_id, timeout_ms)
    }

    fn can_lookup(&self) -> BoxFuture<bool> {
        self.inner.can_lookup()
    }

    fn can_wake(&self) -> BoxFuture<bool> {
        self.inner.can_wake()
    }

    fn endpoint_keys(&self, device: String) -> BoxFuture<Option<Vec<Value>>> {
        self.inner.endpoint_keys(device)
    }

    fn endpoint_command(&self, device: String, rpc: Value) -> BoxFuture<RemoteCommandOutcome> {
        self.inner.endpoint_command(device, rpc)
    }

    fn session_command(
        &self,
        device: String,
        session_id: String,
        rpc: Value,
        options: SessionCommandOptions,
    ) -> BoxFuture<RemoteCommandOutcome> {
        self.inner.session_command(device, session_id, rpc, options)
    }

    fn closed(&self, row: &RemoteSessionRow, file: Option<&str>, at: Option<i64>) {
        let updated_ms = row.updated_ms.max(at.unwrap_or(row.updated_ms));
        self.ledger.record(
            mark_key(row),
            Mark::Closed {
                updated_ms,
                recorded_ms: self.ledger.now(),
                file: file.map(str::to_owned),
            },
        );
        self.inner.closed(row, file, at);
    }

    fn reopened(&self, row: &RemoteSessionRow, key: &str) {
        self.ledger.record(
            mark_key(row),
            Mark::Reopened {
                updated_ms: row.updated_ms,
                recorded_ms: self.ledger.now(),
                key: key.to_owned(),
            },
        );
        self.inner.reopened(row, key);
    }

    fn read(
        &self,
        device: String,
        session_id: String,
        tail: usize,
    ) -> BoxFuture<RemoteCommandOutcome> {
        self.inner.read(device, session_id, tail)
    }

    fn watch(
        &self,
        device: String,
        session_id: String,
        handlers: RemoteWatchHandlers,
        options: RemoteWatchOptions,
    ) -> BoxFuture<RemoteWatchOutcome> {
        self.inner.watch(device, session_id, handlers, options)
    }
}

struct WrappedEntry {
    sessions: Weak<dyn RemoteSessionsPort>,
    wrapped: Weak<ClosedRowsPort>,
}

/// Cached [`with_closed_rows`] wrappers keyed by the wrapped sessions port, so every tool surface built
/// over the same port shares one ledger instead of double-wrapping it.
static WRAPPED: OnceLock<Mutex<Vec<WrappedEntry>>> = OnceLock::new();

/// Wraps a [`RemoteThreadSurface`] with a [`ClosedRowsPort`] while sharing its client, aliases and `last_listed`.
pub fn with_closed_rows(remote: Arc<RemoteThreadSurface>) -> Arc<RemoteThreadSurface> {
    let cache = WRAPPED.get_or_init(|| Mutex::new(Vec::new()));
    let mut entries = cache.lock().unwrap_or_else(PoisonError::into_inner);
    entries.retain(|entry| entry.sessions.strong_count() > 0 && entry.wrapped.strong_count() > 0);
    let existing = entries.iter().find_map(|entry| {
        let sessions = entry.sessions.upgrade()?;
        let wrapped = entry.wrapped.upgrade()?;
        let matches = std::ptr::addr_eq(Arc::as_ptr(&sessions), Arc::as_ptr(&remote.sessions))
            || std::ptr::addr_eq(Arc::as_ptr(&wrapped), Arc::as_ptr(&remote.sessions));
        matches.then_some(wrapped)
    });
    let wrapped = match existing {
        Some(wrapped) => wrapped,
        None => {
            let created = Arc::new(ClosedRowsPort::new(
                Arc::clone(&remote.sessions),
                ClosedRowsOptions::default(),
            ));
            entries.push(WrappedEntry {
                sessions: Arc::downgrade(&remote.sessions),
                wrapped: Arc::downgrade(&created),
            });
            created
        }
    };
    let sessions: Arc<dyn RemoteSessionsPort> = wrapped;
    Arc::new(RemoteThreadSurface {
        sessions,
        client: Arc::clone(&remote.client),
        aliases: remote.aliases.clone(),
        last_listed: remote.last_listed.clone(),
    })
}

/// [`with_closed_rows`] with an explicit clock and mark bounds.
pub fn with_closed_rows_options(
    remote: Arc<RemoteThreadSurface>,
    options: ClosedRowsOptions,
) -> Arc<RemoteThreadSurface> {
    Arc::new(RemoteThreadSurface {
        sessions: Arc::new(ClosedRowsPort::new(Arc::clone(&remote.sessions), options)),
        client: Arc::clone(&remote.client),
        aliases: remote.aliases.clone(),
        last_listed: remote.last_listed.clone(),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicI64, Ordering};

    use futures::executor::block_on;

    use super::*;
    use crate::thread::remote::ports::{
        ClientDeviceRow, RemoteClient, RemoteFailure, ServiceStatus,
    };

    struct StubClient;

    impl RemoteClient for StubClient {
        fn devices_list(&self) -> BoxFuture<Result<Vec<ClientDeviceRow>, String>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn service_status(&self) -> BoxFuture<Result<ServiceStatus, RemoteFailure>> {
            Box::pin(async {
                Ok(ServiceStatus {
                    state: "connected".to_owned(),
                    device_id: Some("here".to_owned()),
                })
            })
        }
    }

    struct StubSessions {
        listed: Mutex<RemoteListing>,
    }

    impl RemoteSessionsPort for StubSessions {
        fn sessions(
            &self,
            _device: Option<String>,
        ) -> BoxFuture<Result<Vec<RemoteSessionRow>, String>> {
            let rows = self
                .listed
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .rows
                .clone();
            Box::pin(async move { Ok(rows) })
        }

        fn listing(&self, _device: Option<String>) -> BoxFuture<Result<RemoteListing, String>> {
            let listed = self
                .listed
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            Box::pin(async move { Ok(listed) })
        }

        fn locate(&self, _device: String, _engine_id: String) -> BoxFuture<RemoteLocateOutcome> {
            Box::pin(async {
                RemoteLocateOutcome::Refused {
                    reason: "unknown_session".to_owned(),
                }
            })
        }
    }

    fn base_row(updated_ms: i64, session_id: &str, state: &str) -> RemoteSessionRow {
        RemoteSessionRow {
            device: "b".to_owned(),
            session_id: session_id.to_owned(),
            durable_id: Some("dur-1".to_owned()),
            title: "beta".to_owned(),
            project: "/work/b".to_owned(),
            path: "/work/b".to_owned(),
            state: state.to_owned(),
            updated_ms,
            ..RemoteSessionRow::default()
        }
    }

    #[test]
    fn closed_stamps_ended_until_newer_snapshot_arrives_across_sessions_and_listing() {
        let sessions = Arc::new(StubSessions {
            listed: Mutex::new(RemoteListing {
                rows: vec![base_row(1000, "rk-1", "idle")],
                incomplete: Vec::new(),
                devices: None,
            }),
        });
        let wrapped = with_closed_rows(Arc::new(RemoteThreadSurface::new(
            sessions.clone(),
            Arc::new(StubClient),
            None,
        )));

        let row = base_row(1000, "rk-1", "idle");
        wrapped
            .sessions
            .closed(&row, Some("/b/dur-1.jsonl"), Some(1500));

        let listed = block_on(wrapped.sessions.listing(Some("b".into()))).expect("listing");
        assert_eq!(listed.rows[0].state, "ended");
        assert_eq!(
            listed.rows[0].session_file.as_deref(),
            Some("/b/dur-1.jsonl")
        );
        let rows = block_on(wrapped.sessions.sessions(None)).expect("sessions");
        assert_eq!(rows[0].state, "ended");

        sessions
            .listed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .rows = vec![base_row(1600, "rk-2", "idle")];
        let caught_up = block_on(wrapped.sessions.listing(None)).expect("caught up");
        assert_eq!(caught_up.rows[0].state, "idle");
        assert_eq!(caught_up.rows[0].session_file, None);
    }

    #[test]
    fn reopened_stamps_live_key_until_listing_catches_up() {
        let sessions = Arc::new(StubSessions {
            listed: Mutex::new(RemoteListing {
                rows: vec![base_row(1000, "rk-old", "ended")],
                incomplete: Vec::new(),
                devices: None,
            }),
        });
        let wrapped = with_closed_rows(Arc::new(RemoteThreadSurface::new(
            sessions.clone(),
            Arc::new(StubClient),
            None,
        )));

        let row = base_row(1000, "rk-old", "ended");
        wrapped.sessions.reopened(&row, "rk-new");

        let listed = block_on(wrapped.sessions.listing(None)).expect("listing");
        assert_eq!(listed.rows[0].session_id, "rk-new");
        assert_eq!(listed.rows[0].state, "idle");
        assert_eq!(listed.rows[0].source, Some(RowSource::Live));

        sessions
            .listed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .rows = vec![base_row(1000, "rk-new", "running")];
        let caught_up = block_on(wrapped.sessions.sessions(None)).expect("caught up");
        assert_eq!(caught_up[0].state, "running");
    }

    fn clock_at(clock: &Arc<AtomicI64>) -> Arc<dyn Fn() -> i64 + Send + Sync> {
        let clock = Arc::clone(clock);
        Arc::new(move || clock.load(Ordering::SeqCst))
    }

    #[test]
    fn stale_mark_expires_after_max_age_ms() {
        let clock = Arc::new(AtomicI64::new(10_000));
        let sessions = Arc::new(StubSessions {
            listed: Mutex::new(RemoteListing {
                rows: Vec::new(),
                incomplete: Vec::new(),
                devices: None,
            }),
        });
        let wrapped = with_closed_rows_options(
            Arc::new(RemoteThreadSurface::new(
                sessions.clone(),
                Arc::new(StubClient),
                None,
            )),
            ClosedRowsOptions {
                now: clock_at(&clock),
                max_age_ms: 60_000,
                max_marks: 10,
            },
        );

        let mut stale = base_row(500, "key-absent", "idle");
        stale.durable_id = Some("dur-absent".to_owned());
        wrapped
            .sessions
            .closed(&stale, Some("/repo/absent.jsonl"), Some(500));

        // Still active while within the TTL.
        sessions
            .listed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .rows = vec![stale.clone()];
        let rows = block_on(wrapped.sessions.sessions(None)).expect("within ttl");
        assert_eq!(rows[0].state, "ended");

        // Absent from listings while the clock advances past max_age_ms.
        sessions
            .listed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .rows = Vec::new();
        clock.fetch_add(60_001, Ordering::SeqCst);
        let _ = block_on(wrapped.sessions.sessions(None)).expect("past ttl");

        // Even if the old cached row later reappears, the expired mark has been dropped.
        sessions
            .listed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .rows = vec![stale];
        let rows = block_on(wrapped.sessions.sessions(None)).expect("after expiry");
        assert_eq!(rows[0].state, "idle");
    }

    #[test]
    fn more_rows_than_max_marks_evicts_oldest() {
        let clock = Arc::new(AtomicI64::new(10_000));
        let rows: Vec<RemoteSessionRow> = (0..6)
            .map(|index| {
                let mut row = base_row(500, &format!("key-{index}"), "idle");
                row.durable_id = Some(format!("dur-{index}"));
                row
            })
            .collect();
        let sessions = Arc::new(StubSessions {
            listed: Mutex::new(RemoteListing {
                rows: rows.clone(),
                incomplete: Vec::new(),
                devices: None,
            }),
        });
        let wrapped = with_closed_rows_options(
            Arc::new(RemoteThreadSurface::new(
                sessions.clone(),
                Arc::new(StubClient),
                None,
            )),
            ClosedRowsOptions {
                now: clock_at(&clock),
                max_age_ms: 60_000,
                max_marks: 2,
            },
        );

        for entry in &rows {
            clock.fetch_add(10, Ordering::SeqCst);
            let file = format!("/repo/{}.jsonl", entry.durable_id.as_deref().unwrap_or(""));
            wrapped.sessions.closed(entry, Some(&file), Some(500));
        }

        // Only the newest two marks survive; the oldest four rows keep their listed state.
        let listed = block_on(wrapped.sessions.sessions(None)).expect("evicted");
        let states: Vec<&str> = listed.iter().map(|row| row.state.as_str()).collect();
        assert_eq!(
            states,
            vec!["idle", "idle", "idle", "idle", "ended", "ended"]
        );

        // Re-recording an evicted key makes it the newest mark, so it survives the next eviction.
        clock.fetch_add(10, Ordering::SeqCst);
        wrapped
            .sessions
            .closed(&rows[0], Some("/repo/dur-0.jsonl"), Some(500));
        let listed = block_on(wrapped.sessions.sessions(None)).expect("re-recorded");
        let states: Vec<&str> = listed.iter().map(|row| row.state.as_str()).collect();
        assert_eq!(
            states,
            vec!["ended", "idle", "idle", "idle", "idle", "ended"]
        );
    }

    #[test]
    fn wrappers_over_the_same_sessions_port_share_closed_marks() {
        let sessions: Arc<dyn RemoteSessionsPort> = Arc::new(StubSessions {
            listed: Mutex::new(RemoteListing {
                rows: vec![base_row(1000, "rk-share", "idle")],
                incomplete: Vec::new(),
                devices: None,
            }),
        });
        let first = with_closed_rows(Arc::new(RemoteThreadSurface::new(
            Arc::clone(&sessions),
            Arc::new(StubClient),
            None,
        )));
        let second = with_closed_rows(Arc::new(RemoteThreadSurface::new(
            Arc::clone(&sessions),
            Arc::new(StubClient),
            None,
        )));

        assert!(Arc::ptr_eq(&first.sessions, &second.sessions));

        let row = base_row(1000, "rk-share", "idle");
        first.sessions.closed(&row, Some("/b/dur-1.jsonl"), None);

        let rows = block_on(second.sessions.sessions(None)).expect("sessions");
        assert_eq!(rows[0].state, "ended");
        assert_eq!(rows[0].session_file.as_deref(), Some("/b/dur-1.jsonl"));
    }

    #[test]
    fn rewrapping_a_closed_rows_surface_reuses_the_existing_wrapper() {
        let sessions: Arc<dyn RemoteSessionsPort> = Arc::new(StubSessions {
            listed: Mutex::new(RemoteListing {
                rows: vec![base_row(1000, "rk-idempotent", "idle")],
                incomplete: Vec::new(),
                devices: None,
            }),
        });
        let first = with_closed_rows(Arc::new(RemoteThreadSurface::new(
            sessions,
            Arc::new(StubClient),
            None,
        )));
        let second = with_closed_rows(Arc::clone(&first));

        assert!(std::ptr::addr_eq(
            Arc::as_ptr(&first.sessions),
            Arc::as_ptr(&second.sessions),
        ));

        let row = base_row(1000, "rk-idempotent", "idle");
        first.sessions.closed(&row, Some("/b/dur-1.jsonl"), None);
        let rows = block_on(second.sessions.sessions(None)).expect("sessions");
        assert_eq!(rows[0].state, "ended");
    }
}
