//! What the TUI tells a person about memory sync (`sync-status-surface.ts`): the footer shows
//! ` sync blocked` while a failure is shown (`status.rs`), and one notice says why and what to do
//! when it starts or changes kind, then one more when sync recovers. The engine reports transitions
//! only, so a cycle that keeps failing the same way never repeats the notice.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use crate::sync_runner::SyncRepoStatus;

pub const SYNC_RECOVERED_NOTICE: &str = "Memory sync is working again.";

/// One shown sync failure: what broke, and the next step the person can take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncFailure {
    pub kind: String,
    pub reason: String,
    pub action: String,
    /// The service refusal code a client can act on (#12123); `None` unless the code was on the
    /// contract's closed list.
    pub code: Option<&'static str>,
}

/// What a repository's sync reader reports: the engine's status, a shown failure, or one of the two
/// "sync is off" reports (unavailable, invalid configuration), which are not failing cycles and so
/// are treated like "nothing to show" (the runner already logs why sync is off).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncStatusReport {
    Status(SyncRepoStatus),
    Failing(SyncFailure),
}

impl SyncStatusReport {
    fn failure(&self) -> Option<&SyncFailure> {
        match self {
            Self::Failing(failure) => Some(failure),
            Self::Status(_) => None,
        }
    }
}

/// Reads one repository's sync status. Synchronous because every footer refresh in this port runs
/// inside a sync probe; a runner keeps the last engine status per repository and hands it out here.
pub type SyncStatusReader = Arc<dyn Fn(&Path) -> Option<SyncStatusReport> + Send + Sync>;

/// The host surface the notices are written to.
pub trait SyncNoticeUi {
    fn notify(&self, message: &str, level: &str);
}

/// Remembers the failure kind last announced per repository, so only transitions speak.
pub struct SyncStatusNotifier {
    read: SyncStatusReader,
    announced: Mutex<BTreeMap<String, String>>,
    // One transition at a time per repo: two transitions in flight could pass the announced check
    // together or finish out of order and keep an older state (#17970). The entry carries the count
    // of transitions holding or waiting on it and is removed when the last one releases its slot,
    // including while unwinding a panic, so the map stays bounded by the repos in flight.
    queues: Mutex<BTreeMap<String, QueueEntry>>,
}

struct QueueEntry {
    queue: Arc<Mutex<()>>,
    waiters: usize,
}

struct QueueSlot<'a> {
    queues: &'a Mutex<BTreeMap<String, QueueEntry>>,
    key: String,
}

impl Drop for QueueSlot<'_> {
    fn drop(&mut self) {
        let mut queues = self.queues.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = queues.get_mut(&self.key) {
            entry.waiters = entry.waiters.saturating_sub(1);
            if entry.waiters == 0 {
                queues.remove(&self.key);
            }
        }
    }
}

impl SyncStatusNotifier {
    pub fn new(read: SyncStatusReader) -> Self {
        Self {
            read,
            announced: Mutex::new(BTreeMap::new()),
            queues: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn changed(&self, repo: &Path, ui: Option<&dyn SyncNoticeUi>) {
        let key_repo = repo.to_string_lossy().into_owned();
        let queue = {
            let mut queues = self.queues.lock().unwrap_or_else(PoisonError::into_inner);
            let entry = queues
                .entry(key_repo.clone())
                .or_insert_with(|| QueueEntry {
                    queue: Arc::new(Mutex::new(())),
                    waiters: 0,
                });
            entry.waiters += 1;
            Arc::clone(&entry.queue)
        };
        let _slot = QueueSlot {
            queues: &self.queues,
            key: key_repo.clone(),
        };
        let _serialized = queue.lock().unwrap_or_else(PoisonError::into_inner);
        self.announce(&key_repo, repo, ui);
    }

    fn announce(&self, key_repo: &str, repo: &Path, ui: Option<&dyn SyncNoticeUi>) {
        let status = (self.read)(repo);
        let mut announced = self
            .announced
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let failure = status.as_ref().and_then(|s| s.failure());
        let previous = announced.get(key_repo).cloned();
        let Some(failure) = failure else {
            announced.remove(key_repo);
            if previous.is_some()
                && let Some(ui) = ui
            {
                ui.notify(SYNC_RECOVERED_NOTICE, "info");
            }
            return;
        };
        let key = format!("{}\n{}", failure.kind, failure.action);
        if previous.as_deref() == Some(key.as_str()) {
            return;
        }
        announced.insert(key_repo.to_string(), key);
        if let Some(ui) = ui {
            ui.notify(
                &format!(
                    "Memory sync is blocked. {} {}",
                    failure.reason, failure.action
                ),
                "warning",
            );
        }
    }
}

pub struct SyncStatusChange<'a> {
    pub repo: &'a Path,
    /// Whether the repo belongs to the active session; only that session's footer and notices show it.
    pub is_active_repo: bool,
    pub notifier: Option<&'a SyncStatusNotifier>,
    pub ui: Option<&'a dyn SyncNoticeUi>,
    /// Redraws the active session's footer, then pushes the desktop snapshot.
    pub apply: &'a mut dyn FnMut() -> Result<(), String>,
}

/// One engine status change, delivered to the notice, the footer and the desktop snapshot. A repo that
/// is not the active session's still feeds the notifier (with no UI), so its notice state follows
/// every transition.
pub fn deliver_sync_status_change(change: SyncStatusChange<'_>) -> Result<(), String> {
    if !change.is_active_repo {
        if let Some(notifier) = change.notifier {
            notifier.changed(change.repo, None);
        }
        return Ok(());
    }
    if let Some(notifier) = change.notifier {
        notifier.changed(change.repo, change.ui);
    }
    (change.apply)()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Ui(Vec<(String, String)>);

    impl SyncNoticeUi for RefCell<Ui> {
        fn notify(&self, message: &str, level: &str) {
            self.borrow_mut().0.push((message.into(), level.into()));
        }
    }

    fn failing(kind: &str, reason: &str, action: &str) -> Option<SyncStatusReport> {
        Some(SyncStatusReport::Failing(SyncFailure {
            kind: kind.into(),
            reason: reason.into(),
            action: action.into(),
            code: None,
        }))
    }

    fn reader(status: Option<SyncStatusReport>) -> SyncStatusReader {
        Arc::new(move |_: &Path| status.clone())
    }

    #[test]
    fn the_first_failure_is_announced_once_and_a_repeat_is_silent() {
        let notifier =
            SyncStatusNotifier::new(reader(failing("auth", "Token expired.", "Run /login.")));
        let ui = RefCell::new(Ui::default());
        notifier.changed(Path::new("/repo"), Some(&ui));
        notifier.changed(Path::new("/repo"), Some(&ui));
        let notices = &ui.borrow().0;
        assert_eq!(notices.len(), 1);
        assert_eq!(
            notices[0].0,
            "Memory sync is blocked. Token expired. Run /login."
        );
        assert_eq!(notices[0].1, "warning");
    }

    #[test]
    fn a_changed_failure_kind_speaks_again_and_a_recovery_says_so_once() {
        let status = Arc::new(Mutex::new(failing("auth", "Token expired.", "Run /login.")));
        let seen = status.clone();
        let notifier =
            SyncStatusNotifier::new(Arc::new(move |_: &Path| seen.lock().unwrap().clone()));
        let ui = RefCell::new(Ui::default());
        notifier.changed(Path::new("/repo"), Some(&ui));
        *status.lock().unwrap() = failing("network", "Host unreachable.", "Check your connection.");
        notifier.changed(Path::new("/repo"), Some(&ui));
        *status.lock().unwrap() = None;
        notifier.changed(Path::new("/repo"), Some(&ui));
        notifier.changed(Path::new("/repo"), Some(&ui));
        let notices = ui.borrow().0.clone();
        assert_eq!(notices.len(), 3);
        assert!(notices[1].0.contains("Host unreachable."));
        assert_eq!(notices[2], (SYNC_RECOVERED_NOTICE.into(), "info".into()));
    }

    #[test]
    fn a_failed_read_changes_no_notice() {
        let calls = Arc::new(Mutex::new(0));
        let seen = calls.clone();
        let notifier = SyncStatusNotifier::new(Arc::new(move |_: &Path| {
            *seen.lock().unwrap() += 1;
            None
        }));
        let ui = RefCell::new(Ui::default());
        notifier.changed(Path::new("/repo"), Some(&ui));
        assert!(ui.borrow().0.is_empty());
        assert_eq!(*calls.lock().unwrap(), 1);
    }

    #[test]
    fn an_inactive_repository_feeds_the_notifier_without_touching_the_footer() {
        let notifier =
            SyncStatusNotifier::new(reader(failing("auth", "Token expired.", "Run /login.")));
        let ui = RefCell::new(Ui::default());
        let footer = std::cell::Cell::new(0);
        let rpc = std::cell::Cell::new(0);
        let mut apply = || {
            footer.set(footer.get() + 1);
            rpc.set(rpc.get() + 1);
            Ok(())
        };
        deliver_sync_status_change(SyncStatusChange {
            repo: Path::new("/other"),
            is_active_repo: false,
            notifier: Some(&notifier),
            ui: Some(&ui),
            apply: &mut apply,
        })
        .unwrap();
        assert!(ui.borrow().0.is_empty());
        assert_eq!((footer.get(), rpc.get()), (0, 0));
        // Its state still followed the transition, so the next active change knows it was already announced.
        let active = RefCell::new(Ui::default());
        let mut redraw = || {
            footer.set(footer.get() + 1);
            Ok(())
        };
        deliver_sync_status_change(SyncStatusChange {
            repo: Path::new("/other"),
            is_active_repo: true,
            notifier: Some(&notifier),
            ui: Some(&active),
            apply: &mut redraw,
        })
        .unwrap();
        assert!(active.borrow().0.is_empty());
        assert_eq!(footer.get(), 1);
    }

    struct SharedUi(Mutex<Vec<(String, String)>>);

    impl SyncNoticeUi for SharedUi {
        fn notify(&self, message: &str, level: &str) {
            self.0.lock().unwrap().push((message.into(), level.into()));
        }
    }

    #[test]
    fn concurrent_changes_for_one_repo_are_serialized_and_announce_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let (first_started_tx, first_started_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (second_done_tx, second_done_rx) = mpsc::channel::<()>();
        let first_started = Mutex::new(first_started_tx);
        let release = Mutex::new(release_rx);
        let reads = Arc::new(AtomicUsize::new(0));
        let reads_ref = Arc::clone(&reads);
        let notifier = Arc::new(SyncStatusNotifier::new(Arc::new(move |_: &Path| {
            let call = reads_ref.fetch_add(1, Ordering::SeqCst) + 1;
            if call == 1 {
                let _ = first_started.lock().unwrap().send(());
                let _ = release.lock().unwrap().recv();
            }
            failing(
                "offline",
                "Cannot reach the service.",
                "Check your connection.",
            )
        })));
        let ui = Arc::new(SharedUi(Mutex::new(Vec::new())));
        let first = {
            let notifier = Arc::clone(&notifier);
            let ui = Arc::clone(&ui);
            std::thread::spawn(move || notifier.changed(Path::new("/repo"), Some(ui.as_ref())))
        };
        first_started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("first read started");
        let second = {
            let notifier = Arc::clone(&notifier);
            let ui = Arc::clone(&ui);
            std::thread::spawn(move || {
                notifier.changed(Path::new("/repo"), Some(ui.as_ref()));
                let _ = second_done_tx.send(());
            })
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let queued = notifier
                .queues
                .lock()
                .unwrap()
                .get("/repo")
                .is_some_and(|entry| entry.waiters == 2);
            if queued {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the second transition never queued behind the first"
            );
            std::thread::yield_now();
        }
        assert!(
            second_done_rx.try_recv().is_err(),
            "the second transition must wait for the first"
        );
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        release_tx.send(()).unwrap();
        first.join().unwrap();
        second.join().unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), 2);
        let notices = ui.0.lock().unwrap().clone();
        assert_eq!(
            notices,
            vec![(
                "Memory sync is blocked. Cannot reach the service. Check your connection."
                    .to_string(),
                "warning".to_string()
            )]
        );
        assert!(notifier.queues.lock().unwrap().is_empty());
    }

    #[test]
    fn the_per_repo_queue_entry_is_dropped_once_the_transition_finishes() {
        let notifier =
            SyncStatusNotifier::new(reader(failing("auth", "Token expired.", "Run /login.")));
        let ui = RefCell::new(Ui::default());

        notifier.changed(Path::new("/repo"), Some(&ui));

        assert!(notifier.queues.lock().unwrap().is_empty());
    }
}

#[cfg(test)]
mod rpc_tests {
    use super::*;
    #[test]
    fn sync_rpc_preserves_failure_details_and_machine_consumed_fields() {
        use memory_core::sync::engine::{
            EngineStatus,
            failure::{SyncFailure as EngineFailure, SyncFailureKind},
        };
        let value = rpc_status(&crate::sync_runner::SyncRepoStatus::Engine(
            EngineStatus::Failing {
                failure: EngineFailure {
                    kind: SyncFailureKind::StrandedLock,
                    paths: vec!["/repo/.git/index.lock".into()],
                    reason: "locked".into(),
                    action: "unlock".into(),
                    code: None,
                },
                since: 0,
                attempts: 3,
            },
        ));
        assert_eq!(
            value,
            serde_json::json!({"state":"failing","failure":{"kind":"stranded_lock","reason":"locked","action":"unlock","sinceISO":"1970-01-01T00:00:00.000Z","attempts":3,"paths":["/repo/.git/index.lock"]}})
        );
        let refused = rpc_status(&crate::sync_runner::SyncRepoStatus::Engine(
            EngineStatus::Failing {
                failure: EngineFailure {
                    kind: SyncFailureKind::ServiceRefused,
                    paths: vec![],
                    reason: "This device was removed from your account. Sign in again to sync."
                        .into(),
                    action: "Sign in to OmO again on this device to sync memory.".into(),
                    code: Some("device_revoked"),
                },
                since: 0,
                attempts: 1,
            },
        ));
        assert_eq!(
            refused["failure"]["code"],
            serde_json::json!("device_revoked")
        );
        assert_eq!(
            refused["failure"]["kind"],
            serde_json::json!("service_refused")
        );
        let floored = rpc_status(&crate::sync_runner::SyncRepoStatus::Engine(
            EngineStatus::Failing {
                failure: EngineFailure {
                    kind: SyncFailureKind::ClientUpdateRequired,
                    paths: vec![],
                    reason: "Update OmO to keep syncing.".into(),
                    action: "Update OmO on this device to keep syncing; sync is paused until then."
                        .into(),
                    code: Some("client_update_required"),
                },
                since: 0,
                attempts: 1,
            },
        ));
        assert_eq!(
            floored["failure"],
            serde_json::json!({"kind":"client_update_required","reason":"Update OmO to keep syncing.","action":"Update OmO on this device to keep syncing; sync is paused until then.","sinceISO":"1970-01-01T00:00:00.000Z","attempts":1,"code":"client_update_required"})
        );
        assert_eq!(
            rpc_status(&crate::sync_runner::SyncRepoStatus::Engine(
                EngineStatus::Synced {
                    at: 0,
                    updated_while_offline: 0
                }
            )),
            serde_json::json!({"state":"synced","lastSyncedAtISO":"1970-01-01T00:00:00.000Z"})
        );
    }
}

pub fn report(status: crate::sync_runner::SyncRepoStatus) -> SyncStatusReport {
    match status {
        crate::sync_runner::SyncRepoStatus::Engine(
            memory_core::sync::engine::EngineStatus::Failing { failure, .. },
        ) => SyncStatusReport::Failing(SyncFailure {
            kind: failure_kind(failure.kind).into(),
            reason: failure.reason,
            action: failure.action,
            code: failure.code,
        }),
        other => SyncStatusReport::Status(other),
    }
}
pub fn failure_kind(kind: memory_core::sync::engine::failure::SyncFailureKind) -> &'static str {
    use memory_core::sync::engine::failure::SyncFailureKind::*;
    match kind {
        StrandedLock => "stranded_lock",
        AuthExpired => "auth_expired",
        Offline => "offline",
        ServiceRefused => "service_refused",
        ClientUpdateRequired => "client_update_required",
        Unknown => "unknown",
    }
}
pub fn rpc_status(status: &crate::sync_runner::SyncRepoStatus) -> serde_json::Value {
    use memory_core::sync::engine::EngineStatus;
    let iso = |time| {
        chrono::DateTime::from_timestamp_millis(time)
            .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
    };
    match status {
        crate::sync_runner::SyncRepoStatus::Unavailable { .. } => {
            serde_json::json!({"state":"unavailable"})
        }
        crate::sync_runner::SyncRepoStatus::Engine(state) => match state {
            EngineStatus::NeverSynced => serde_json::json!({"state":"never_synced"}),
            EngineStatus::Synced { at, .. } => {
                serde_json::json!({"state":"synced","lastSyncedAtISO":iso(*at)})
            }
            EngineStatus::Paused { .. } => serde_json::json!({"state":"paused"}),
            EngineStatus::Frozen { reason, since } => {
                serde_json::json!({"state":"frozen","reason":reason.as_str(),"sinceISO":iso(*since)})
            }
            EngineStatus::Failing {
                failure,
                since,
                attempts,
            } => {
                let mut value = serde_json::json!({"state":"failing","failure":{"kind":failure_kind(failure.kind),"reason":failure.reason,"action":failure.action,"sinceISO":iso(*since),"attempts":attempts}});
                if failure.kind == memory_core::sync::engine::failure::SyncFailureKind::StrandedLock
                {
                    value["failure"]["paths"] = serde_json::json!(failure.paths);
                }
                if let Some(code) = failure.code {
                    value["failure"]["code"] = serde_json::json!(code);
                }
                value
            }
        },
    }
}
