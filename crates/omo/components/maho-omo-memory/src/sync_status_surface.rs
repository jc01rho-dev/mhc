//! What the TUI tells a person about memory sync (#10637).
//!
//! The footer shows ` sync blocked` while a failure is shown, and one notice says why and what
//! to do when it starts or changes kind, then one more when sync recovers. The engine reports
//! transitions only, so a cycle that keeps failing the same way never repeats the notice.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

pub const SYNC_RECOVERED_NOTICE: &str = "Memory sync is working again.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncNoticeLevel {
    Info,
    Warning,
    Error,
}

pub trait SyncNoticeUi: Send + Sync {
    fn notify(&self, message: &str, level: SyncNoticeLevel);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncSurfaceFailure {
    pub kind: String,
    pub reason: String,
    pub action: String,
    pub paths: Vec<String>,
    /// The service refusal code a client can act on (#12123), when the code was on the contract's
    /// closed list; `None` otherwise.
    pub code: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncSurfaceStatus {
    Synced,
    NeverSynced,
    Paused,
    Unavailable,
    ConfigInvalid { variable: String },
    Failing(SyncSurfaceFailure),
}

pub type SyncStatusReader = Arc<
    dyn Fn(&Path) -> Pin<Box<dyn Future<Output = Option<SyncSurfaceStatus>> + Send>> + Send + Sync,
>;

pub struct SyncStatusNotifier {
    read: SyncStatusReader,
    announced: Mutex<BTreeMap<PathBuf, String>>,
    // One transition at a time per repo: the read and the notice both await, and two transitions in
    // flight could pass the announced check together or finish out of order and keep an older state.
    // The entry carries the count of transitions holding or waiting on it and is removed when the
    // last one releases its slot, including on cancellation or panic, so the map stays bounded by
    // the repos in flight.
    queues: Mutex<BTreeMap<PathBuf, QueueEntry>>,
}

struct QueueEntry {
    queue: Arc<tokio::sync::Mutex<()>>,
    waiters: usize,
}

struct QueueSlot<'a> {
    queues: &'a Mutex<BTreeMap<PathBuf, QueueEntry>>,
    key: PathBuf,
}

impl Drop for QueueSlot<'_> {
    fn drop(&mut self) {
        let mut queues = self
            .queues
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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

    pub async fn changed(&self, repo: &Path, ui: Option<&dyn SyncNoticeUi>) {
        let key = repo.to_path_buf();
        let queue = {
            let mut queues = self
                .queues
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entry = queues.entry(key.clone()).or_insert_with(|| QueueEntry {
                queue: Arc::new(tokio::sync::Mutex::new(())),
                waiters: 0,
            });
            entry.waiters += 1;
            Arc::clone(&entry.queue)
        };
        let _slot = QueueSlot {
            queues: &self.queues,
            key,
        };
        let _serialized = queue.lock_owned().await;
        self.announce(repo, ui).await;
    }

    async fn announce(&self, repo: &Path, ui: Option<&dyn SyncNoticeUi>) {
        let status = (self.read)(repo).await;
        let failure = match status {
            Some(SyncSurfaceStatus::Failing(f)) => Some(f),
            _ => None,
        };
        let mut announced = self
            .announced
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = announced.get(repo).cloned();
        let Some(failure) = failure else {
            announced.remove(repo);
            if previous.is_some()
                && let Some(ui) = ui
            {
                ui.notify(SYNC_RECOVERED_NOTICE, SyncNoticeLevel::Info);
            }
            return;
        };
        let key = if failure.paths.is_empty() {
            format!("{}\n{}", failure.kind, failure.action)
        } else {
            format!(
                "{}\n{}\n{}",
                failure.kind,
                failure.action,
                failure.paths.join(",")
            )
        };
        if previous.as_deref() == Some(&key) {
            return;
        }
        announced.insert(repo.to_path_buf(), key);
        if let Some(ui) = ui {
            let message = format!(
                "Memory sync is blocked. {} {}",
                failure.reason, failure.action
            );
            ui.notify(&message, SyncNoticeLevel::Warning);
        }
    }
}

pub struct SyncStatusChange<'a> {
    pub repo: &'a Path,
    pub is_active_repo: bool,
    pub notifier: Option<&'a SyncStatusNotifier>,
    pub ui: Option<&'a dyn SyncNoticeUi>,
    pub refresh_footer: Box<dyn Fn() + 'a>,
    pub push_rpc: Box<dyn Fn() -> Pin<Box<dyn Future<Output = ()> + Send>> + 'a>,
}

pub async fn deliver_sync_status_change(change: SyncStatusChange<'_>) {
    if !change.is_active_repo {
        if let Some(notifier) = change.notifier {
            notifier.changed(change.repo, None).await;
        }
        return;
    }
    if let Some(notifier) = change.notifier {
        notifier.changed(change.repo, change.ui).await;
    }
    (change.refresh_footer)();
    (change.push_rpc)().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestUi {
        notices: Mutex<Vec<(String, SyncNoticeLevel)>>,
    }

    impl TestUi {
        fn new() -> Self {
            Self {
                notices: Mutex::new(Vec::new()),
            }
        }
    }

    impl SyncNoticeUi for TestUi {
        fn notify(&self, message: &str, level: SyncNoticeLevel) {
            self.notices
                .lock()
                .unwrap()
                .push((message.to_string(), level));
        }
    }

    fn poll_once<F: Future + ?Sized>(future: Pin<&mut F>) -> std::task::Poll<F::Output> {
        use std::task::{Context as TaskContext, Waker};
        let waker = Waker::noop();
        let mut cx = TaskContext::from_waker(waker);
        future.poll(&mut cx)
    }

    fn failing(kind: &str, reason: &str, action: &str) -> SyncSurfaceStatus {
        SyncSurfaceStatus::Failing(SyncSurfaceFailure {
            kind: kind.to_string(),
            reason: reason.to_string(),
            action: action.to_string(),
            paths: Vec::new(),
            code: None,
        })
    }

    #[tokio::test]
    async fn given_sync_transitions_when_notifier_hears_them_then_person_gets_one_notice_per_failure()
     {
        let current_status: Arc<Mutex<Option<SyncSurfaceStatus>>> =
            Arc::new(Mutex::new(Some(SyncSurfaceStatus::Synced)));
        let status_ref = current_status.clone();
        let reader: SyncStatusReader = Arc::new(move |_repo| {
            let s = status_ref.lock().unwrap().clone();
            Box::pin(async move { s })
        });
        let notifier = SyncStatusNotifier::new(reader);
        let ui = TestUi::new();

        notifier.changed(Path::new("/repo"), Some(&ui)).await;
        assert!(ui.notices.lock().unwrap().is_empty());

        *current_status.lock().unwrap() = Some(failing(
            "offline",
            "Cannot reach the service.",
            "Check your connection.",
        ));
        notifier.changed(Path::new("/repo"), Some(&ui)).await;
        notifier.changed(Path::new("/repo"), Some(&ui)).await;

        *current_status.lock().unwrap() = Some(failing(
            "auth_expired",
            "Sign-in expired.",
            "Sign in to OmO again.",
        ));
        notifier.changed(Path::new("/repo"), Some(&ui)).await;

        *current_status.lock().unwrap() = Some(SyncSurfaceStatus::Synced);
        notifier.changed(Path::new("/repo"), Some(&ui)).await;
        notifier.changed(Path::new("/repo"), Some(&ui)).await;

        let notices = ui.notices.lock().unwrap().clone();
        assert_eq!(
            notices,
            vec![
                (
                    "Memory sync is blocked. Cannot reach the service. Check your connection."
                        .to_string(),
                    SyncNoticeLevel::Warning
                ),
                (
                    "Memory sync is blocked. Sign-in expired. Sign in to OmO again.".to_string(),
                    SyncNoticeLevel::Warning
                ),
                (SYNC_RECOVERED_NOTICE.to_string(), SyncNoticeLevel::Info),
            ]
        );
    }

    #[tokio::test]
    async fn given_a_stranded_lock_that_moves_then_new_notice_naming_new_path() {
        let current_status: Arc<Mutex<Option<SyncSurfaceStatus>>> = Arc::new(Mutex::new(Some(
            SyncSurfaceStatus::Failing(SyncSurfaceFailure {
                kind: "stranded_lock".to_string(),
                reason: "A git lock blocks sync.".to_string(),
                action: "Run /memory unlock /m/.git/index.lock.".to_string(),
                paths: vec!["/m/.git/index.lock".to_string()],
                code: None,
            }),
        )));
        let status_ref = current_status.clone();
        let reader: SyncStatusReader = Arc::new(move |_repo| {
            let s = status_ref.lock().unwrap().clone();
            Box::pin(async move { s })
        });
        let notifier = SyncStatusNotifier::new(reader);
        let ui = TestUi::new();

        notifier.changed(Path::new("/repo"), Some(&ui)).await;

        *current_status.lock().unwrap() = Some(SyncSurfaceStatus::Failing(SyncSurfaceFailure {
            kind: "stranded_lock".to_string(),
            reason: "A git lock blocks sync.".to_string(),
            action: "Run /memory unlock /m/.git/HEAD.lock.".to_string(),
            paths: vec!["/m/.git/HEAD.lock".to_string()],
            code: None,
        }));
        notifier.changed(Path::new("/repo"), Some(&ui)).await;
        notifier.changed(Path::new("/repo"), Some(&ui)).await;

        let notices = ui.notices.lock().unwrap().clone();
        assert_eq!(
            notices,
            vec![
                (
                    "Memory sync is blocked. A git lock blocks sync. Run /memory unlock /m/.git/index.lock.".to_string(),
                    SyncNoticeLevel::Warning
                ),
                (
                    "Memory sync is blocked. A git lock blocks sync. Run /memory unlock /m/.git/HEAD.lock.".to_string(),
                    SyncNoticeLevel::Warning
                ),
            ]
        );
    }

    #[tokio::test]
    async fn given_two_concurrent_changes_reading_the_same_failing_status_then_person_is_told_once()
    {
        let (first_started_tx, first_started_rx) = tokio::sync::oneshot::channel::<()>();
        let (first_release_tx, first_release_rx) = tokio::sync::oneshot::channel::<()>();
        let reads = Arc::new(Mutex::new(0usize));
        let started = Arc::new(Mutex::new(Some(first_started_tx)));
        let release = Arc::new(tokio::sync::Mutex::new(Some(first_release_rx)));
        let reads_ref = reads.clone();
        let started_ref = started.clone();
        let reader: SyncStatusReader = Arc::new(move |_repo| {
            let reads_ref = reads_ref.clone();
            let started_ref = started_ref.clone();
            let release = release.clone();
            Box::pin(async move {
                let call = {
                    let mut reads = reads_ref.lock().unwrap();
                    *reads += 1;
                    *reads
                };
                if call == 1 {
                    if let Some(tx) = started_ref.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = release.lock().await.take() {
                        let _ = rx.await;
                    }
                }
                Some(failing(
                    "offline",
                    "Cannot reach the service.",
                    "Check your connection.",
                ))
            })
        });
        let notifier = Arc::new(SyncStatusNotifier::new(reader));
        let ui = Arc::new(TestUi::new());
        let first = {
            let notifier = notifier.clone();
            let ui = ui.clone();
            tokio::spawn(async move {
                notifier
                    .changed(Path::new("/repo"), Some(ui.as_ref()))
                    .await;
            })
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), first_started_rx)
            .await
            .expect("first read started")
            .unwrap();
        let mut second = Box::pin(notifier.changed(Path::new("/repo"), Some(ui.as_ref())));
        assert!(
            poll_once(second.as_mut()).is_pending(),
            "second transition must wait for the first"
        );
        assert_eq!(*reads.lock().unwrap(), 1);
        first_release_tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), first)
            .await
            .expect("first finished")
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), second)
            .await
            .expect("second finished");
        assert_eq!(*reads.lock().unwrap(), 2);
        let notices = ui.notices.lock().unwrap().clone();
        assert_eq!(
            notices,
            vec![(
                "Memory sync is blocked. Cannot reach the service. Check your connection."
                    .to_string(),
                SyncNoticeLevel::Warning
            )]
        );
    }

    #[tokio::test]
    async fn given_an_older_change_finishing_after_a_newer_one_then_newer_failure_stays_announced()
    {
        let (older_started_tx, older_started_rx) = tokio::sync::oneshot::channel::<()>();
        let (older_release_tx, older_release_rx) = tokio::sync::oneshot::channel::<()>();
        let reads = Arc::new(Mutex::new(0usize));
        let started = Arc::new(Mutex::new(Some(older_started_tx)));
        let release = Arc::new(tokio::sync::Mutex::new(Some(older_release_rx)));
        let reads_ref = reads.clone();
        let started_ref = started.clone();
        let reader: SyncStatusReader = Arc::new(move |_repo| {
            let reads_ref = reads_ref.clone();
            let started_ref = started_ref.clone();
            let release = release.clone();
            Box::pin(async move {
                let call = {
                    let mut reads = reads_ref.lock().unwrap();
                    *reads += 1;
                    *reads
                };
                match call {
                    1 => {
                        if let Some(tx) = started_ref.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        if let Some(rx) = release.lock().await.take() {
                            let _ = rx.await;
                        }
                        Some(failing("offline", "older reason", "older action"))
                    }
                    _ => Some(failing("offline", "newer reason", "newer action")),
                }
            })
        });
        let notifier = Arc::new(SyncStatusNotifier::new(reader));
        let ui = Arc::new(TestUi::new());
        let first = {
            let notifier = notifier.clone();
            let ui = ui.clone();
            tokio::spawn(async move {
                notifier
                    .changed(Path::new("/repo"), Some(ui.as_ref()))
                    .await;
            })
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), older_started_rx)
            .await
            .expect("older read started")
            .unwrap();
        let mut second = Box::pin(notifier.changed(Path::new("/repo"), Some(ui.as_ref())));
        assert!(
            poll_once(second.as_mut()).is_pending(),
            "the newer change waits for the older one"
        );
        older_release_tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), first)
            .await
            .expect("older finished")
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), second)
            .await
            .expect("newer finished");
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            notifier.changed(Path::new("/repo"), Some(ui.as_ref())),
        )
        .await
        .expect("repeat finished");
        let notices = ui.notices.lock().unwrap().clone();
        assert_eq!(notices.len(), 2);
        assert!(notices[0].0.contains("older reason"));
        assert!(notices[1].0.contains("newer reason"));
    }

    #[tokio::test]
    async fn a_cancelled_pending_transition_releases_its_queue_entry() {
        let (first_started_tx, first_started_rx) = tokio::sync::oneshot::channel::<()>();
        let (first_release_tx, first_release_rx) = tokio::sync::oneshot::channel::<()>();
        let started = Arc::new(Mutex::new(Some(first_started_tx)));
        let release = Arc::new(tokio::sync::Mutex::new(Some(first_release_rx)));
        let started_ref = started.clone();
        let reader: SyncStatusReader = Arc::new(move |_repo| {
            let started_ref = started_ref.clone();
            let release = release.clone();
            Box::pin(async move {
                if let Some(tx) = started_ref.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = release.lock().await.take() {
                    let _ = rx.await;
                }
                None
            })
        });
        let notifier = Arc::new(SyncStatusNotifier::new(reader));
        let ui = Arc::new(TestUi::new());
        let first = {
            let notifier = notifier.clone();
            let ui = ui.clone();
            tokio::spawn(async move {
                notifier
                    .changed(Path::new("/repo"), Some(ui.as_ref()))
                    .await;
            })
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), first_started_rx)
            .await
            .expect("first read started")
            .unwrap();
        let mut second = Box::pin(notifier.changed(Path::new("/repo"), Some(ui.as_ref())));
        assert!(poll_once(second.as_mut()).is_pending());
        drop(second);
        first_release_tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), first)
            .await
            .expect("first finished")
            .unwrap();
        assert!(notifier.queues.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_per_repo_queue_entry_is_dropped_once_the_transition_finishes() {
        let reader: SyncStatusReader =
            Arc::new(|_: &Path| Box::pin(async { None::<SyncSurfaceStatus> }));
        let notifier = SyncStatusNotifier::new(reader);

        notifier.changed(Path::new("/repo"), None).await;

        assert!(notifier.queues.lock().unwrap().is_empty());
    }
}
