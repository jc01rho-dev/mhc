//! Edge-driven wakes for a session's inbox drain (senpi `modes/interactive/session-control-wake.ts`, `WakeScheduler`).
//! Nothing here runs on a timer while the inbox watch works: every pass is caused by an edge. An inbox whose watch
//! never confirmed is polled instead (`poll_inbox`).
//!
//! One pass runs at a time. Edges that arrive while a pass runs are merged into exactly ONE more pass after it
//! returns, never dropped and never multiplied. Every requester is answered with the result of the pass that covered
//! its edge.
//!
//! The one port of the file: the scheduler both the terminal endpoint and the host's `HostSessionControl` run, the
//! inbox watch (`watchInbox`) and the SIGCONT edge (`onProcessContinue`).
use futures::future::BoxFuture;
use maho_core::delivery_timing::{DeliveryPhase, DeliveryTimer, begin_delivery_phase};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;

/// The reason a coalesced pass reports: the edge a held delivery is waiting for wins.
pub const REASON_PRIORITY: [&str; 7] = [
    "submission",
    "draft_cleared",
    "idle",
    "continue",
    "command",
    "emitted",
    "inbox",
];

/// `SessionControlDrainResult`: `{ admitted: [...] }`.
pub type DrainResult = Value;

pub fn empty_result() -> DrainResult {
    json!({"admitted": []})
}

pub type WakePass =
    Arc<dyn Fn(Value) -> BoxFuture<'static, Result<DrainResult, String>> + Send + Sync>;
pub type WakeError = Arc<dyn Fn(String) + Send + Sync>;

#[derive(Default)]
struct WakeBatch {
    /// The wait of the batch's emitted edge for its pass (senpi#8704).
    reconcile_wait: Option<DeliveryTimer>,
    reasons: BTreeSet<&'static str>,
    delivery_ids: Vec<String>,
    waiters: Vec<oneshot::Sender<DrainResult>>,
}

#[derive(Default)]
struct State {
    running: bool,
    disposed: bool,
    next: Option<WakeBatch>,
}

#[derive(Clone)]
pub struct WakeScheduler {
    state: Arc<Mutex<State>>,
    /// Edges arrive on threads with no runtime (the inbox watch runs on `notify`'s own thread), so passes are
    /// spawned through the runtime the scheduler was created on.
    runtime: tokio::runtime::Handle,
    pass: WakePass,
    on_error: WakeError,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The `session_control_wake` event one batch covers.
fn wake_event(batch: &WakeBatch) -> Value {
    let reasons = REASON_PRIORITY
        .into_iter()
        .filter(|reason| batch.reasons.contains(reason))
        .collect::<Vec<_>>();
    let mut event = json!({
        "type": "session_control_wake",
        "reason": reasons.first().copied().unwrap_or("inbox"),
        "reasons": reasons,
    });
    if !batch.delivery_ids.is_empty() {
        event["delivery_ids"] = json!(batch.delivery_ids);
    }
    event
}

impl WakeScheduler {
    /// Must be called within a tokio runtime; every pass runs on it, whichever thread requests the wake.
    pub fn new(pass: WakePass, on_error: WakeError) -> Self {
        Self {
            state: Arc::default(),
            runtime: tokio::runtime::Handle::current(),
            pass,
            on_error,
        }
    }

    /// Resolves with the result of the pass that covers this edge; a disposed scheduler answers `admitted: []`.
    pub fn request(
        &self,
        reason: &str,
        delivery_ids: &[String],
    ) -> BoxFuture<'static, DrainResult> {
        let (sender, receiver) = oneshot::channel();
        let start = {
            let mut state = lock(&self.state);
            if state.disposed {
                return Box::pin(async { empty_result() });
            }
            let batch = state.next.get_or_insert_with(WakeBatch::default);
            if let Some(reason) = REASON_PRIORITY.into_iter().find(|known| *known == reason) {
                let first = batch.reasons.insert(reason);
                if first && reason == "emitted" {
                    batch.reconcile_wait = begin_delivery_phase(DeliveryPhase::ReconcileWait);
                }
            }
            for id in delivery_ids {
                if !batch.delivery_ids.contains(id) {
                    batch.delivery_ids.push(id.clone());
                }
            }
            batch.waiters.push(sender);
            !std::mem::replace(&mut state.running, true)
        };
        if start {
            self.runtime.spawn(self.clone().run());
        }
        Box::pin(async move { receiver.await.unwrap_or_else(|_| empty_result()) })
    }

    /// Stops every later pass and answers the waiters of the batch not yet started with `admitted: []`.
    pub fn dispose(&self) {
        let batch = {
            let mut state = lock(&self.state);
            state.disposed = true;
            state.next.take()
        };
        for waiter in batch.map(|batch| batch.waiters).unwrap_or_default() {
            let _ = waiter.send(empty_result());
        }
    }

    async fn run(self) {
        loop {
            let mut batch = {
                let mut state = lock(&self.state);
                match state.next.take().filter(|_| !state.disposed) {
                    Some(batch) => batch,
                    None => {
                        state.running = false;
                        return;
                    }
                }
            };
            // An emitted edge can be coalesced under another wake's higher priority.
            let waited = batch.reconcile_wait.take().is_some();
            let reconcile_pass = waited
                .then(|| begin_delivery_phase(DeliveryPhase::ReconcilePass))
                .flatten();
            let result = match (self.pass)(wake_event(&batch)).await {
                Ok(result) => result,
                Err(error) => {
                    (self.on_error)(error);
                    empty_result()
                }
            };
            drop(reconcile_pass);
            for waiter in batch.waiters {
                let _ = waiter.send(result.clone());
            }
        }
    }
}

/// Prefix of the engine's own entries in an inbox; a registrant never treats them as deliveries.
pub const INBOX_ENGINE_ENTRY_PREFIX: &str = ".senpi-";
const INBOX_ARM_ATTEMPTS: u32 = 25;
const INBOX_ARM_ATTEMPT_MS: u64 = 200;
/// How often an inbox whose watch never confirmed is checked for entries created or removed.
const INBOX_POLL_MS: u64 = 500;

/// A live inbox watch. `armed` settles once arming did: the watch confirmed, the bounded retry ran
/// out (after the fallback poll read its baseline), or it was stopped.
pub struct InboxWatch {
    pub armed: BoxFuture<'static, ()>,
    stop: Arc<dyn Fn() + Send + Sync>,
    /// Turns `true` once the arming task ended: its last sentinel write and the sentinel's removal are done,
    /// and in the poll fallback the baseline was read and the poll task started.
    arming_done: tokio::sync::watch::Receiver<bool>,
    /// The fallback poll task, so `stop` can abort it and `stopped` can wait for it to end.
    poll_task: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    stopped: Arc<std::sync::atomic::AtomicBool>,
}

impl InboxWatch {
    pub fn stop(&self) {
        (self.stop)();
    }

    /// Settles once nothing this watch started still touches the inbox directory: the arming sentinel's last write
    /// and its removal, and after [`stop`](Self::stop) the fallback poll task, so a caller that removes the
    /// directory after it cannot race them (senpi#7892). Arming ends on its own once [`stop`](Self::stop) ran, so
    /// after it this is bounded by one sentinel write and the poll task's exit.
    pub fn stopped(&self) -> BoxFuture<'static, ()> {
        let mut done = self.arming_done.clone();
        let poll_task = self.poll_task.clone();
        let stopped = self.stopped.clone();
        Box::pin(async move {
            {
                // A dropped sender is an ended task too. The guard must not outlive the statement: it is not
                // `Send`, and the poll task is awaited below.
                let _settled = done.wait_for(|done| *done).await;
            }
            if stopped.load(std::sync::atomic::Ordering::SeqCst) {
                let handle = lock(&poll_task).take();
                if let Some(handle) = handle {
                    handle.abort();
                    let _ = handle.await;
                }
            }
        })
    }

    pub fn stopper(&self) -> Arc<dyn Fn() + Send + Sync> {
        self.stop.clone()
    }
}

/// Whether an inbox event changed an entry (senpi `fs.watch` "rename" and "change": created, removed, renamed or
/// written). inotify also reports opens, reads and closes, which libuv never surfaces.
fn inbox_entry_changed(kind: &notify::EventKind) -> bool {
    !matches!(kind, notify::EventKind::Access(_))
}

/// One watch on the inbox directory.
///
/// The watcher arms asynchronously, and an entry written before it is armed produces no event.
/// Arming is confirmed by a sentinel entry's own event coming back - the sentinel is re-touched until
/// then, bounded, which runs only while arming. An arm that never confirms (a sandbox that refuses
/// FSEvents, a file system with no change events) falls back to `poll_inbox`. Nothing waits on that
/// confirmation: the watch is returned at once and `armed` settles when arming did, so the caller can
/// request the pass that picks up anything created before the watch (or the poll) could see it.
pub async fn watch_inbox(
    inbox_dir: &Path,
    on_change: Arc<dyn Fn() + Send + Sync>,
    on_error: Arc<dyn Fn(String) + Send + Sync>,
) -> Result<InboxWatch, String> {
    watch_inbox_with(
        inbox_dir,
        on_change,
        on_error,
        Box::new(recommended_inbox_watcher),
        InboxTiming::default(),
    )
    .await
}

/// How long arming retries for the sentinel's own event, and how often a watch that never confirmed polls
/// its directory. Production uses the constants above; tests shorten both.
#[derive(Clone, Copy)]
struct InboxTiming {
    arm_attempts: u32,
    arm_attempt_ms: u64,
    poll_ms: u64,
}

impl Default for InboxTiming {
    fn default() -> Self {
        Self {
            arm_attempts: INBOX_ARM_ATTEMPTS,
            arm_attempt_ms: INBOX_ARM_ATTEMPT_MS,
            poll_ms: INBOX_POLL_MS,
        }
    }
}

/// The live watch on the inbox directory, held only to keep the OS watch (and the event callback it owns)
/// alive: dropping it ends the watch and releases the callback's state.
type LiveWatcher = Box<dyn Send>;
type InboxEventCallback = Box<dyn FnMut(notify::Result<notify::Event>) + Send>;
type InboxWatcherFactory =
    Box<dyn FnOnce(&Path, InboxEventCallback) -> Result<LiveWatcher, String> + Send>;

/// Creates the platform inbox watch, delivering its events to `on_event`.
fn recommended_inbox_watcher(
    inbox_dir: &Path,
    on_event: InboxEventCallback,
) -> Result<LiveWatcher, String> {
    let mut watcher = notify::recommended_watcher(on_event).map_err(|error| error.to_string())?;
    notify::Watcher::watch(&mut watcher, inbox_dir, notify::RecursiveMode::NonRecursive)
        .map_err(|error| error.to_string())?;
    Ok(Box::new(watcher))
}

/// [`watch_inbox`] with its watcher source and timing injected, so a test can drive the confirmation
/// outcome, the poll fallback and `stop` end to end with a watch it controls.
async fn watch_inbox_with(
    inbox_dir: &Path,
    on_change: Arc<dyn Fn() + Send + Sync>,
    on_error: Arc<dyn Fn(String) + Send + Sync>,
    make_watcher: InboxWatcherFactory,
    timing: InboxTiming,
) -> Result<InboxWatch, String> {
    create_private_dir_all(inbox_dir).map_err(|error| error.to_string())?;
    let sentinel = format!("{INBOX_ENGINE_ENTRY_PREFIX}armed-{}", uuid::Uuid::new_v4());
    let (confirm_tx, confirm_rx) = tokio::sync::watch::channel(None::<bool>);
    let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sentinel_name = sentinel.clone();
    let confirm = confirm_tx.clone();
    let watch_error = on_error.clone();
    let poll_change = on_change.clone();
    let on_event: InboxEventCallback =
        Box::new(move |event: notify::Result<notify::Event>| match event {
            // An open, read or close changes no entry (senpi's `fs.watch` never surfaces one), and the drain opens
            // the entries it reads: waking on those would re-wake the drain forever.
            Ok(event) if !inbox_entry_changed(&event.kind) => {}
            Ok(event) => {
                for path in &event.paths {
                    let name = path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned());
                    if name.as_deref() == Some(sentinel_name.as_str()) {
                        confirm.send_replace(Some(true));
                    } else if !name
                        .as_deref()
                        .is_some_and(|name| name.starts_with(INBOX_ENGINE_ENTRY_PREFIX))
                    {
                        on_change();
                    }
                }
            }
            Err(error) => watch_error(error.to_string()),
        });
    let watcher = Arc::new(Mutex::new(Some(make_watcher(inbox_dir, on_event)?)));
    let sentinel_path = inbox_dir.join(&sentinel);
    let arm_stopped = stopped.clone();
    let arm_error = on_error.clone();
    let arm_watcher = watcher.clone();
    let poll_directory = inbox_dir.to_path_buf();
    let poll_error = on_error.clone();
    let poll_stopped = stopped.clone();
    let poll_task: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>> = Arc::new(Mutex::new(None));
    let arm_poll_task = poll_task.clone();
    let mut confirmed = confirm_rx;
    let (arming_done_tx, arming_done) = tokio::sync::watch::channel(false);
    let _arming = tokio::spawn(async move {
        let seen = confirm_arm(&sentinel_path, &mut confirmed, &arm_stopped, timing).await;
        if !arm_stopped.load(std::sync::atomic::Ordering::SeqCst) {
            match seen {
                Ok(false) => {
                    // The watch never confirmed, so it is released before the poll reads its baseline: a
                    // late sentinel event can no longer settle `armed` early, a broken watch cannot report
                    // beside the poll, and the two cannot deliver beside each other.
                    let released = lock(&arm_watcher).take();
                    drop(released);
                    match poll_inbox(
                        poll_directory,
                        poll_change,
                        poll_error.clone(),
                        poll_stopped.clone(),
                        timing.poll_ms,
                    )
                    .await
                    {
                        Ok(handle) => {
                            let mut slot = lock(&arm_poll_task);
                            if poll_stopped.load(std::sync::atomic::Ordering::SeqCst) {
                                // `stop` already ran: end the poll here, since no caller will take it.
                                handle.abort();
                                drop(slot);
                                let _ = handle.await;
                            } else {
                                *slot = Some(handle);
                            }
                        }
                        Err(error) => {
                            if !poll_stopped.load(std::sync::atomic::Ordering::SeqCst) {
                                poll_error(error);
                            }
                        }
                    }
                }
                Err(error) => {
                    // Arming failed and no poll replaces the watch: release it before reporting.
                    let released = lock(&arm_watcher).take();
                    drop(released);
                    if !arm_stopped.load(std::sync::atomic::Ordering::SeqCst) {
                        arm_error(error);
                    }
                }
                Ok(true) => {}
            }
        }
        // The poll's baseline is read before `armed` settles and the arming task ends here, so a caller that
        // removes the inbox after `stopped()` cannot race the baseline read either.
        arming_done_tx.send_replace(true);
    });
    let mut armed_done = arming_done.clone();
    let armed: BoxFuture<'static, ()> = Box::pin(async move {
        // Settles when arming ended - the sentinel was confirmed and removed, the bounded retry ran out
        // (after the poll's baseline was read), or it was stopped - never on the sentinel event alone, so a
        // late sentinel event cannot settle `armed` ahead of the poll's baseline.
        let _ = armed_done.wait_for(|done| *done).await;
    });
    let watch_stopped = stopped.clone();
    let stop_watcher = watcher.clone();
    let stop_poll = poll_task.clone();
    let stop: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        stopped.store(true, std::sync::atomic::Ordering::SeqCst);
        confirm_tx.send_replace(Some(false));
        let released = lock(&stop_watcher).take();
        drop(released);
        if let Some(handle) = lock(&stop_poll).as_ref() {
            handle.abort();
        }
    });
    Ok(InboxWatch {
        armed,
        stop,
        arming_done,
        poll_task,
        stopped: watch_stopped,
    })
}

/// The directory's mtime and sorted entry names. Comparing both catches a create or remove that landed in the
/// same coarse timestamp tick as the previous check (ext4/tmpfs before multigrain timestamps), while the mtime
/// still catches a change that leaves the names alone.
#[derive(PartialEq, Eq)]
struct InboxDirectoryState {
    modified: std::time::SystemTime,
    entries: Vec<std::ffi::OsString>,
}

/// The fallback for a watch that never confirmed. A directory's mtime changes whenever an entry is
/// created, renamed into it or removed, so each changed state is reported as one `on_change`. The baseline
/// is read after the arming sentinel is gone and before `armed` settles; the pass the caller requests
/// then covers anything older. A failed check is reported once and ends the poll.
async fn poll_inbox(
    directory: std::path::PathBuf,
    on_change: Arc<dyn Fn() + Send + Sync>,
    on_error: Arc<dyn Fn(String) + Send + Sync>,
    stopped: Arc<std::sync::atomic::AtomicBool>,
    poll_ms: u64,
) -> Result<tokio::task::JoinHandle<()>, String> {
    let last = inbox_directory_state(&directory).await?;
    let task = tokio::spawn(async move {
        let mut last = last;
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(poll_ms)).await;
            if stopped.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            let now = inbox_directory_state(&directory).await;
            if stopped.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            match now {
                Ok(now) if now == last => {}
                Ok(now) => {
                    last = now;
                    on_change();
                }
                Err(error) => {
                    on_error(error);
                    break;
                }
            }
        }
    });
    Ok(task)
}

async fn inbox_directory_state(directory: &Path) -> Result<InboxDirectoryState, String> {
    let metadata = tokio::fs::metadata(directory)
        .await
        .map_err(|error| error.to_string())?;
    let modified = metadata.modified().map_err(|error| error.to_string())?;
    let mut entries = Vec::new();
    let mut reader = tokio::fs::read_dir(directory)
        .await
        .map_err(|error| error.to_string())?;
    while let Some(entry) = reader
        .next_entry()
        .await
        .map_err(|error| error.to_string())?
    {
        entries.push(entry.file_name());
    }
    entries.sort();
    Ok(InboxDirectoryState { modified, entries })
}

async fn confirm_arm(
    sentinel_path: &Path,
    confirmed: &mut tokio::sync::watch::Receiver<Option<bool>>,
    stopped: &std::sync::atomic::AtomicBool,
    timing: InboxTiming,
) -> Result<bool, String> {
    let mut seen = false;
    let mut attempt = 0;
    let mut failure = None;
    while attempt < timing.arm_attempts
        && !seen
        && !stopped.load(std::sync::atomic::Ordering::SeqCst)
    {
        if let Err(error) = write_private_file(sentinel_path, &attempt.to_string()) {
            failure = Some(error.to_string());
            break;
        }
        seen = tokio::select! {
            result = confirmed.wait_for(Option::is_some) => result.is_ok_and(|value| *value == Some(true)),
            () = tokio::time::sleep(std::time::Duration::from_millis(timing.arm_attempt_ms)) => false,
        };
        attempt += 1;
    }
    match std::fs::remove_file(sentinel_path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => failure = failure.or(Some(error.to_string())),
    }
    failure.map_or(Ok(seen), Err)
}

fn create_private_dir_all(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path)
    }
}

fn write_private_file(path: &Path, content: &str) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    std::io::Write::write_all(&mut options.open(path)?, content.as_bytes())
}

/// A continue after any stop (`^Z` or an external SIGSTOP) wakes the drain once the terminal has been
/// restored: the listener is persistent, so every stop/continue cycle is covered, and it defers past
/// the handlers that restore the terminal on the same signal.
pub fn on_process_continue(listener: Arc<dyn Fn() + Send + Sync>) -> Box<dyn FnOnce() + Send> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let Ok(mut continued) = signal(SignalKind::from_raw(libc::SIGCONT)) else {
            return Box::new(|| {});
        };
        let task = tokio::spawn(async move {
            while continued.recv().await.is_some() {
                tokio::task::yield_now().await;
                listener();
            }
        });
        Box::new(move || task.abort())
    }
    #[cfg(not(unix))]
    {
        drop(listener);
        Box::new(|| {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn edges_during_a_pass_merge_into_exactly_one_more_pass() {
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let released = Arc::new(tokio::sync::Mutex::new(Some(released)));
        let events = Arc::new(Mutex::new(Vec::new()));
        let (started_tx, started) = tokio::sync::oneshot::channel::<()>();
        let started_tx = Arc::new(Mutex::new(Some(started_tx)));
        let seen = events.clone();
        let scheduler = WakeScheduler::new(
            Arc::new(move |event: Value| {
                let seen = seen.clone();
                let released = released.clone();
                let started_tx = started_tx.clone();
                Box::pin(async move {
                    seen.lock().unwrap().push(event);
                    if let Some(started) = started_tx.lock().unwrap().take() {
                        let _ = started.send(());
                    }
                    if let Some(gate) = released.lock().await.take() {
                        let _ = gate.await;
                    }
                    Ok(json!({"admitted": ["d"]}))
                })
            }),
            Arc::new(|_| {}),
        );
        let first = scheduler.request("inbox", &[]);
        started.await.unwrap();
        let second = scheduler.request("command", &["d1".into()]);
        let third = scheduler.request("idle", &[]);
        release.send(()).unwrap();
        assert_eq!(first.await, json!({"admitted": ["d"]}));
        assert_eq!(second.await, json!({"admitted": ["d"]}));
        third.await;
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[1]["reason"], "idle");
        assert_eq!(events[1]["reasons"], json!(["idle", "command"]));
        assert_eq!(events[1]["delivery_ids"], json!(["d1"]));
    }

    const TIMING_SCENARIO: &str = "MAHO_TEST_WAKE_TIMING_SCENARIO";

    /// The busy drain, then an emitted edge an `idle` wake outranks; ends once the parent closes stdin.
    async fn emitted_edge_behind_a_busy_drain() {
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let released = Arc::new(Mutex::new(Some(released)));
        let scheduler = WakeScheduler::new(
            Arc::new(move |_event: Value| {
                let gate = lock(&released).take();
                Box::pin(async move {
                    if let Some(gate) = gate {
                        gate.await.expect("the busy drain is released");
                    }
                    Ok(empty_result())
                })
            }),
            Arc::new(|error| assert_eq!(error, "", "the drain never fails")),
        );
        let busy = scheduler.request("inbox", &[]);
        tokio::task::yield_now().await;
        let emitted = scheduler.request("emitted", &["private-id".into()]);
        let idle = scheduler.request("idle", &[]);
        release.send(()).expect("the busy drain runs");
        futures::future::join3(busy, emitted, idle).await;
        std::io::copy(&mut std::io::stdin(), &mut std::io::sink()).expect("parent closes stdin");
    }

    /// senpi issue-8704-delivery-timing.test.ts "measures an emitted edge behind a busy drain even when a higher
    /// priority wake coalesces". The records go to the process stderr, so the drain runs in a child of this binary.
    #[tokio::test]
    async fn an_emitted_edge_is_timed_behind_a_busy_drain_when_a_higher_wake_coalesces() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        if std::env::var_os(TIMING_SCENARIO).is_some() {
            return emitted_edge_behind_a_busy_drain().await;
        }
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "session_control_wake::tests::an_emitted_edge_is_timed_behind_a_busy_drain_when_a_higher_wake_coalesces",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(TIMING_SCENARIO, "1")
            .env("SENPI_DELIVERY_TIMING", "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take();
        let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
        let mut output = Vec::new();
        let status = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            while let Some(line) = stderr.next_line().await.unwrap() {
                if line.contains("reconcile_pass finish") {
                    drop(stdin.take());
                }
                output.push(line);
            }
            child.wait().await.unwrap()
        })
        .await
        .expect("the timed drain ends");
        assert!(status.success(), "{output:#?}");
        let waits = output
            .iter()
            .filter_map(|line| line.strip_prefix("senpi delivery-timing "))
            .map(|record| record.split(' ').take(2).collect::<Vec<_>>().join(" "))
            .collect::<Vec<_>>();
        assert_eq!(
            waits,
            [
                "reconcile_wait start",
                "reconcile_wait finish",
                "reconcile_pass start",
                "reconcile_pass finish",
            ]
        );
    }

    #[tokio::test]
    async fn a_failed_pass_reports_and_answers_empty_and_dispose_answers_at_once() {
        let errors = Arc::new(Mutex::new(Vec::new()));
        let sink = errors.clone();
        let scheduler = WakeScheduler::new(
            Arc::new(|_| Box::pin(async { Err("boom".to_owned()) })),
            Arc::new(move |error| sink.lock().unwrap().push(error)),
        );
        assert_eq!(scheduler.request("inbox", &[]).await, empty_result());
        assert_eq!(*errors.lock().unwrap(), ["boom"]);
        scheduler.dispose();
        assert_eq!(scheduler.request("command", &[]).await, empty_result());
    }

    /// The inbox watch requests wakes from `notify`'s thread, which has no runtime context.
    #[tokio::test]
    async fn a_wake_requested_from_a_thread_without_a_runtime_runs_its_pass() {
        let scheduler = WakeScheduler::new(
            Arc::new(|event: Value| {
                Box::pin(async move { Ok(json!({"admitted": [event["reason"]]})) })
            }),
            Arc::new(|_| {}),
        );
        let requester = scheduler.clone();
        let covered = std::thread::spawn(move || {
            assert!(tokio::runtime::Handle::try_current().is_err());
            requester.request("inbox", &[])
        })
        .join()
        .unwrap();
        assert_eq!(covered.await, json!({"admitted": ["inbox"]}));
    }

    /// senpi test/suite/tui-endpoint-inbox-arm.test.ts "stops arming quietly when the watch is stopped before it
    /// was confirmed". On the current-thread test runtime the arming task has not run when `stop` is called, so the
    /// watch is never confirmed and no sentinel is ever written.
    #[tokio::test]
    async fn stops_arming_quietly_when_the_watch_is_stopped_before_it_was_confirmed() {
        let inbox = tempfile::tempdir().unwrap();
        let errors = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = errors.clone();
        let watch = watch_inbox(
            inbox.path(),
            Arc::new(|| {}),
            Arc::new(move |error| sink.lock().unwrap().push(error)),
        )
        .await
        .unwrap();
        watch.stop();
        tokio::time::timeout(std::time::Duration::from_secs(1), watch.armed)
            .await
            .expect("arming settles after stop");
        assert!(errors.lock().unwrap().is_empty());
        assert_eq!(std::fs::read_dir(inbox.path()).unwrap().count(), 0);
    }

    /// senpi test/suite/tui-endpoint-inbox-arm.test.ts "polls the inbox quietly when the watch never confirms":
    /// an arm that never confirmed falls back to polling the inbox directory's mtime and entries.
    #[tokio::test]
    async fn an_unconfirmed_watch_polls_the_inbox_directory() {
        let inbox = tempfile::tempdir().unwrap();
        let (changed_tx, mut changed_rx) = tokio::sync::mpsc::unbounded_channel();
        let errors = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = errors.clone();
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let handle = poll_inbox(
            inbox.path().to_path_buf(),
            Arc::new(move || {
                let _ = changed_tx.send(());
            }),
            Arc::new(move |error| sink.lock().unwrap().push(error)),
            stopped.clone(),
            INBOX_POLL_MS,
        )
        .await
        .unwrap();
        std::fs::write(inbox.path().join("d-late"), "message").unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), changed_rx.recv())
            .await
            .expect("the poll reports the entry")
            .expect("the change sink is alive");
        handle.abort();
        assert!(errors.lock().unwrap().is_empty());
    }

    /// A watch the test hands `watch_inbox_with`: it delivers no events and reports its drop, so the arm
    /// cannot confirm and the watch has to fall back to polling.
    struct SilentWatcher {
        _on_event: InboxEventCallback,
        dropped: tokio::sync::mpsc::UnboundedSender<()>,
    }

    impl Drop for SilentWatcher {
        fn drop(&mut self) {
            let _ = self.dropped.send(());
        }
    }

    /// The watch's own fallback path: an arm that never confirms releases its unconfirmed watch and polls
    /// the inbox without reporting an error, the poll wakes on a new entry, and `stop` ends the poll.
    #[tokio::test]
    async fn an_unconfirmed_watch_drops_its_watcher_and_stop_ends_the_poll() {
        let inbox = tempfile::tempdir().unwrap();
        let (changed_tx, mut changed_rx) = tokio::sync::mpsc::unbounded_channel();
        let (dropped_tx, mut dropped_rx) = tokio::sync::mpsc::unbounded_channel();
        let errors = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = errors.clone();
        let mut watch = watch_inbox_with(
            inbox.path(),
            Arc::new(move || {
                let _ = changed_tx.send(());
            }),
            Arc::new(move |error| sink.lock().unwrap().push(error)),
            Box::new(
                move |_directory: &Path,
                      on_event: InboxEventCallback|
                      -> Result<LiveWatcher, String> {
                    let watcher: LiveWatcher = Box::new(SilentWatcher {
                        _on_event: on_event,
                        dropped: dropped_tx,
                    });
                    Ok(watcher)
                },
            ),
            InboxTiming {
                arm_attempts: 1,
                arm_attempt_ms: 5,
                poll_ms: 20,
            },
        )
        .await
        .unwrap();
        let armed = std::mem::replace(&mut watch.armed, Box::pin(async {}));
        tokio::time::timeout(std::time::Duration::from_secs(3), armed)
            .await
            .expect("arming settles after its bounded retry");
        assert!(errors.lock().unwrap().is_empty());
        // `armed` settles only after the poll's baseline was read, and the unconfirmed watch was already
        // released before it.
        assert_eq!(
            dropped_rx.try_recv(),
            Ok(()),
            "the unconfirmed watcher is dropped before `armed` settles"
        );
        std::fs::write(inbox.path().join("d-late"), "message").unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), changed_rx.recv())
            .await
            .expect("the poll reports the entry")
            .expect("the change sink is alive");
        watch.stop();
        tokio::time::timeout(std::time::Duration::from_secs(1), watch.stopped())
            .await
            .expect("arming ended");
        // `stopped` resolves only after the poll task ended, which drops its change sink.
        assert_eq!(
            changed_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected),
            "the stopped poll task ended before `stopped` settled"
        );
        assert!(errors.lock().unwrap().is_empty());
    }

    /// Waits for the arming task to write its sentinel entry and returns its path.
    async fn await_sentinel(directory: &Path) -> std::path::PathBuf {
        loop {
            let sentinel = std::fs::read_dir(directory)
                .expect("inbox readable")
                .flatten()
                .map(|entry| entry.file_name())
                .find(|name| {
                    name.to_string_lossy()
                        .starts_with(INBOX_ENGINE_ENTRY_PREFIX)
                });
            if let Some(name) = sentinel {
                return directory.join(name);
            }
            tokio::task::yield_now().await;
        }
    }

    fn entry_created(path: &Path) -> notify::Event {
        notify::Event::new(notify::EventKind::Create(notify::event::CreateKind::File))
            .add_path(path.to_path_buf())
    }

    /// A watch the test can fire events into: it keeps the callback in a shared slot and clears it on drop,
    /// so a released watch no longer delivers events.
    struct SharedWatcher {
        callback: Arc<Mutex<Option<InboxEventCallback>>>,
        dropped: tokio::sync::mpsc::UnboundedSender<()>,
    }

    impl Drop for SharedWatcher {
        fn drop(&mut self) {
            let released = lock(&self.callback).take();
            drop(released);
            let _ = self.dropped.send(());
        }
    }

    /// A watch whose arm confirms keeps its native watch: the sentinel's own event ends arming, `armed`
    /// settles with no error, and a later entry still wakes `on_change`.
    #[tokio::test]
    async fn a_confirmed_watch_keeps_its_watcher_and_wakes_on_an_entry() {
        let inbox = tempfile::tempdir().unwrap();
        let (changed_tx, mut changed_rx) = tokio::sync::mpsc::unbounded_channel();
        let (dropped_tx, mut dropped_rx) = tokio::sync::mpsc::unbounded_channel();
        let errors = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = errors.clone();
        let callback: Arc<Mutex<Option<InboxEventCallback>>> = Arc::new(Mutex::new(None));
        let factory_callback = callback.clone();
        let mut watch = watch_inbox_with(
            inbox.path(),
            Arc::new(move || {
                let _ = changed_tx.send(());
            }),
            Arc::new(move |error| sink.lock().unwrap().push(error)),
            Box::new(
                move |_directory: &Path,
                      on_event: InboxEventCallback|
                      -> Result<LiveWatcher, String> {
                    *lock(&factory_callback) = Some(on_event);
                    let watcher: LiveWatcher = Box::new(SharedWatcher {
                        callback: factory_callback,
                        dropped: dropped_tx,
                    });
                    Ok(watcher)
                },
            ),
            InboxTiming {
                arm_attempts: 1,
                arm_attempt_ms: 60_000,
                poll_ms: 20,
            },
        )
        .await
        .unwrap();
        let sentinel = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            await_sentinel(inbox.path()),
        )
        .await
        .expect("arming writes its sentinel");
        // The sentinel's own event is the arm's confirmation, as the native watch delivers it.
        if let Some(on_event) = lock(&callback).as_mut() {
            on_event(Ok(entry_created(&sentinel)));
        } else {
            panic!("the watch keeps its callback while it arms");
        }
        let armed = std::mem::replace(&mut watch.armed, Box::pin(async {}));
        tokio::time::timeout(std::time::Duration::from_secs(3), armed)
            .await
            .expect("arming settles once the sentinel confirmed");
        assert!(errors.lock().unwrap().is_empty());
        assert_eq!(
            dropped_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty),
            "a confirmed watch is kept"
        );
        if let Some(on_event) = lock(&callback).as_mut() {
            on_event(Ok(entry_created(&inbox.path().join("d-live"))));
        } else {
            panic!("the confirmed watch stays live");
        }
        tokio::time::timeout(std::time::Duration::from_secs(3), changed_rx.recv())
            .await
            .expect("the watch reports the entry")
            .expect("the change sink is alive");
        watch.stop();
        tokio::time::timeout(std::time::Duration::from_secs(1), watch.stopped())
            .await
            .expect("arming ended");
        assert_eq!(
            dropped_rx.try_recv(),
            Ok(()),
            "stop releases the confirmed watch"
        );
        assert!(errors.lock().unwrap().is_empty());
    }

    /// A failed check is reported once and ends the poll, even when the inbox directory is removed under it.
    #[tokio::test]
    async fn a_failed_inbox_poll_reports_once_and_ends() {
        let inbox = tempfile::tempdir().unwrap();
        let directory = inbox.path().to_path_buf();
        let (errors_tx, mut errors_rx) = tokio::sync::mpsc::unbounded_channel();
        let changes = Arc::new(Mutex::new(Vec::<()>::new()));
        let change_sink = changes.clone();
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let handle = poll_inbox(
            directory.clone(),
            Arc::new(move || change_sink.lock().unwrap().push(())),
            Arc::new(move |error| {
                let _ = errors_tx.send(error);
            }),
            stopped.clone(),
            INBOX_POLL_MS,
        )
        .await
        .unwrap();
        std::fs::remove_dir_all(&directory).unwrap();
        let error = tokio::time::timeout(std::time::Duration::from_secs(3), errors_rx.recv())
            .await
            .expect("the failed check is reported")
            .expect("the error sink is alive");
        assert!(!error.is_empty());
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(3), errors_rx.recv())
                .await
                .expect("the poll task exits after reporting once"),
            None,
            "the poll ends after reporting the failure once"
        );
        assert!(changes.lock().unwrap().is_empty());
        handle.abort();
    }

    /// A stopped poll reports no change even when an entry lands afterwards.
    #[tokio::test]
    async fn a_stopped_inbox_poll_reports_no_change() {
        let inbox = tempfile::tempdir().unwrap();
        let (changed_tx, mut changed_rx) = tokio::sync::mpsc::unbounded_channel();
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _handle = poll_inbox(
            inbox.path().to_path_buf(),
            Arc::new(move || {
                let _ = changed_tx.send(());
            }),
            Arc::new(|_| {}),
            stopped.clone(),
            INBOX_POLL_MS,
        )
        .await
        .unwrap();
        stopped.store(true, std::sync::atomic::Ordering::SeqCst);
        std::fs::write(inbox.path().join("d-late"), "message").unwrap();
        // The sink closing proves the task ended on its own; `stop` aborting a live poll is covered above.
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(3), changed_rx.recv())
                .await
                .expect("the stopped poll task exits"),
            None,
            "a stopped poll reports nothing"
        );
    }

    #[test]
    fn an_access_changes_no_entry_and_every_other_kind_does() {
        use notify::EventKind;
        use notify::event::{AccessKind, AccessMode, CreateKind, RemoveKind};
        assert!(inbox_entry_changed(&EventKind::Create(CreateKind::File)));
        assert!(inbox_entry_changed(&EventKind::Remove(RemoveKind::File)));
        assert!(!inbox_entry_changed(&EventKind::Access(AccessKind::Open(
            AccessMode::Any
        ))));
    }
}
