use maho_ext_api::AbortSignal;
use notify::Watcher;
use std::{path::Path, time::Duration};

// fs.watch can report the temporary rename source before the atomic destination is visible,
// with no later event for the destination on Linux. Recheck a bounded number of times after
// each watch event, and keep a slow backstop for a missing watcher or a lost event.
const EVENT_RECHECK_DELAY_MS: u64 = 25;
const EVENT_RECHECK_LIMIT: u32 = 4;
const BACKSTOP_INTERVAL_MS: u64 = 1_000;

type Changes = tokio::sync::mpsc::UnboundedReceiver<notify::Result<notify::Event>>;

#[derive(Debug, PartialEq, Eq)]
pub enum SentinelWaitResult {
    Present,
    Timeout,
}

/// Watches `directory` and reports each change on the returned channel. The watcher is `None` when
/// the directory cannot be watched, and the caller then relies on the backstop.
///
/// Access events (open, close, read) are dropped: they say a file was looked at, not that the state
/// changed. notify's inotify mask includes `IN_OPEN`, and every check of a run re-reads `ledger.json`
/// in this very directory, so waking on those events made each read start the next one and the
/// reflection thread spun at 100% CPU for the whole run. Node's `fs.watch`, which the original used,
/// never reports them.
fn watch_changes(directory: &Path) -> (Option<notify::RecommendedWatcher>, Changes) {
    let (events, received) = tokio::sync::mpsc::unbounded_channel();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if event.as_ref().is_ok_and(|event| event.kind.is_access()) {
            return;
        }
        let _ = events.send(event);
    })
    .ok();
    if watcher.as_mut().is_some_and(|watcher| {
        watcher
            .watch(directory, notify::RecursiveMode::NonRecursive)
            .is_err()
    }) {
        watcher = None;
    }
    (watcher, received)
}

/// Waits for a run's state to become ready, re-arming the deadline whenever the state changes.
///
/// `deadline_at` is read again on every event and every recheck, so a queued run (no deadline) waits
/// without one and an admitted run arms the deadline its supervisor published. A changed deadline
/// replaces the armed timer instead of adding a second one. Idle waits only pay the one-second
/// backstop; a watch event checks at once and rechecks up to four times at 25 ms because an atomic
/// rename can report the temporary source before the destination is visible. `watch` supplies the
/// watcher and its change channel, so a test can publish events in step with a paused clock.
async fn wait_for_run_state<W>(
    watch: impl FnOnce() -> (Option<W>, Changes),
    ready: impl Fn() -> bool,
    mut deadline_at: impl FnMut() -> Option<f64>,
    now: impl Fn() -> f64,
    signal: Option<&AbortSignal>,
) -> SentinelWaitResult {
    if signal.is_some_and(AbortSignal::is_aborted) {
        return SentinelWaitResult::Timeout;
    }
    if ready() {
        return SentinelWaitResult::Present;
    }
    let abort = async {
        match signal {
            Some(signal) => signal.cancelled().await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(abort);
    let (mut watcher, mut received) = watch();
    let mut backstop = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_millis(BACKSTOP_INTERVAL_MS),
        Duration::from_millis(BACKSTOP_INTERVAL_MS),
    );
    let mut armed: Option<Option<f64>> = None;
    let mut deadline: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
    let mut event_rechecks: u32 = 0;
    let mut recheck_due: Option<tokio::time::Instant> = None;
    loop {
        if ready() {
            return SentinelWaitResult::Present;
        }
        let current = deadline_at();
        if current.is_some_and(|at| at <= now()) {
            return SentinelWaitResult::Timeout;
        }
        if armed != Some(current) {
            armed = Some(current);
            deadline = current.map(|at| {
                Box::pin(tokio::time::sleep(Duration::from_secs_f64(
                    ((at - now()).max(0.0)) / 1000.0,
                )))
            });
        }
        let armed_sleep = async {
            match deadline.as_mut() {
                Some(sleep) => sleep.await,
                None => std::future::pending().await,
            }
        };
        let due = recheck_due;
        let recheck_sleep = async move {
            match due {
                Some(due) => tokio::time::sleep_until(due).await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(armed_sleep);
        tokio::pin!(recheck_sleep);
        tokio::select! {
            _ = &mut abort => return SentinelWaitResult::Timeout,
            _ = &mut armed_sleep => return SentinelWaitResult::Timeout,
            event = received.recv(), if watcher.is_some() => match event {
                Some(Ok(_)) => {
                    event_rechecks = 1;
                    recheck_due = Some(
                        tokio::time::Instant::now() + Duration::from_millis(EVENT_RECHECK_DELAY_MS),
                    );
                }
                _ => {
                    watcher = None;
                }
            },
            _ = &mut recheck_sleep, if recheck_due.is_some() => {
                recheck_due = None;
                if event_rechecks < EVENT_RECHECK_LIMIT {
                    event_rechecks += 1;
                    recheck_due = Some(
                        tokio::time::Instant::now() + Duration::from_millis(EVENT_RECHECK_DELAY_MS),
                    );
                }
            },
            _ = backstop.tick() => {},
        }
    }
}

pub async fn wait_for_run_sentinel(
    path: &Path,
    deadline_at: f64,
    now: impl Fn() -> f64,
    signal: Option<&AbortSignal>,
) -> SentinelWaitResult {
    wait_for_run_state(
        || watch_changes(path.parent().unwrap_or(Path::new("."))),
        || path.exists(),
        || Some(deadline_at),
        now,
        signal,
    )
    .await
}

pub async fn wait_for_run_completion(
    outcome: &Path,
    launch: &Path,
    matching: impl Fn() -> bool,
    deadline: impl FnMut() -> Option<f64>,
    now: impl Fn() -> f64,
    signal: Option<&AbortSignal>,
) -> SentinelWaitResult {
    wait_for_run_state(
        || watch_changes(outcome.parent().unwrap_or(Path::new("."))),
        || outcome.exists() && !launch.exists() && matching(),
        deadline,
        now,
        signal,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    #[tokio::test(start_paused = true)]
    async fn missing_directory_reaches_deadline() {
        assert_eq!(
            wait_for_run_sentinel(
                Path::new("/missing-memory-sentinel/outcome.json"),
                0.0,
                || 0.0,
                None
            )
            .await,
            SentinelWaitResult::Timeout
        );
    }
    #[tokio::test(start_paused = true)]
    async fn stale_attempt_does_not_complete_before_current_publication() {
        let root = tempfile::tempdir().unwrap();
        let outcome = root.path().join("outcome.json");
        let launch = root.path().join("launch.json");
        super::super::run_artifacts::write_run_json_atomic(
            &outcome,
            &serde_json::json!({"attempt":1}),
            0o600,
        )
        .unwrap();
        let wait = wait_for_run_completion(
            &outcome,
            &launch,
            || {
                super::super::run_artifacts::read_run_json::<serde_json::Value>(&outcome).unwrap()["attempt"]
                    == 2
            },
            || Some(5000.0),
            || 0.0,
            None,
        );
        tokio::pin!(wait);
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(wait.as_mut().poll(cx).is_pending()))
                .await
        );
        super::super::run_artifacts::write_run_json_atomic(
            &outcome,
            &serde_json::json!({"attempt":2}),
            0o600,
        )
        .unwrap();
        assert_eq!(wait.await, SentinelWaitResult::Present);
    }
    #[tokio::test]
    async fn abort_resolves_pending_wait_without_deadline_delay() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("outcome.json");
        let signal = AbortSignal::default();
        let wait = wait_for_run_sentinel(&path, 5000.0, || 0.0, Some(&signal));
        tokio::pin!(wait);
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(wait.as_mut().poll(cx).is_pending()))
                .await
        );
        signal.abort();
        assert_eq!(wait.await, SentinelWaitResult::Timeout);
    }
    #[tokio::test]
    async fn directory_event_observes_atomic_publication() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("outcome.json");
        let wait = wait_for_run_sentinel(&path, 5000.0, || 0.0, None);
        tokio::pin!(wait);
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(wait.as_mut().poll(cx).is_pending()))
                .await
        );
        super::super::run_artifacts::write_run_json_atomic(
            &path,
            &serde_json::json!({"attempt":1}),
            0o600,
        )
        .unwrap();
        assert_eq!(wait.await, SentinelWaitResult::Present);
    }
    #[tokio::test]
    async fn a_queued_run_waits_past_its_original_deadline() {
        let root = tempfile::tempdir().unwrap();
        let outcome = root.path().join("outcome.json");
        let launch = root.path().join("launch.json");
        let armed = std::cell::Cell::new(Some(1000.0));
        let wait =
            wait_for_run_completion(&outcome, &launch, || true, || armed.get(), || 0.0, None);
        tokio::pin!(wait);
        // The queued run publishes no deadline at all: the wait stays pending instead of expiring.
        armed.set(None);
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(wait.as_mut().poll(cx).is_pending()))
                .await
        );
        armed.set(Some(50_000.0));
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(wait.as_mut().poll(cx).is_pending()))
                .await
        );
        super::super::run_artifacts::write_run_json_atomic(
            &outcome,
            &serde_json::json!({"attempt":1}),
            0o600,
        )
        .unwrap();
        assert_eq!(wait.await, SentinelWaitResult::Present);
    }
    #[tokio::test]
    async fn reading_a_file_in_the_watched_directory_is_not_a_change() {
        let root = tempfile::tempdir().unwrap();
        let ledger = root.path().join("ledger.json");
        std::fs::write(&ledger, "{}").unwrap();
        let (watcher, mut received) = watch_changes(root.path());
        assert!(watcher.is_some());
        // The read opens the file and inotify reports the open; a wait woken by it would read again.
        std::fs::read(&ledger).unwrap();
        // Events keep their order, so an unfiltered open would arrive before this real change.
        std::fs::write(root.path().join("outcome.json"), "{}").unwrap();
        let first = tokio::time::timeout(std::time::Duration::from_secs(10), received.recv())
            .await
            .expect("the creation of outcome.json is reported")
            .expect("the watcher is alive")
            .expect("a watch event, not a watch error");
        assert!(
            !first.kind.is_access(),
            "an access event woke the wait: {first:?}"
        );
    }
    #[tokio::test(start_paused = true)]
    async fn an_already_past_dynamic_deadline_times_out() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("outcome.json");
        assert_eq!(
            wait_for_run_completion(
                &path,
                &root.path().join("launch.json"),
                || true,
                || Some(0.0),
                || 1000.0,
                None
            )
            .await,
            SentinelWaitResult::Timeout
        );
    }
    #[tokio::test(start_paused = true)]
    async fn an_idle_queued_wait_decodes_the_unchanged_ledger_once() {
        let root = tempfile::tempdir().unwrap();
        let outcome = root.path().join("outcome.json");
        let launch = root.path().join("launch.json");
        super::super::run_artifacts::write_run_json_atomic(
            &root.path().join("ledger.json"),
            &serde_json::json!({"version":1,"queued":true,"deadlineAt":100.0}),
            0o600,
        )
        .unwrap();
        std::fs::write(&launch, "{}").unwrap();
        let ledger_reads = std::cell::Cell::new(0u32);
        let mut reader = super::super::ledger_deadline_reader::ledger_deadline_reader(
            root.path(),
            5_000.0,
            |path: &Path| {
                ledger_reads.set(ledger_reads.get() + 1);
                super::super::run_artifacts::read_run_json::<serde_json::Value>(path)
            },
        );
        let deadline_calls = std::cell::Cell::new(0u32);
        let signal = AbortSignal::default();
        let wait = wait_for_run_completion(
            &outcome,
            &launch,
            || false,
            || {
                deadline_calls.set(deadline_calls.get() + 1);
                reader()
            },
            || 0.0,
            Some(&signal),
        );
        tokio::pin!(wait);
        tokio::select! {
            result = &mut wait => panic!("the queued wait settled early: {result:?}"),
            _ = tokio::time::sleep(Duration::from_secs(60)) => {}
        }
        signal.abort();
        assert_eq!(wait.await, SentinelWaitResult::Timeout);
        assert_eq!(ledger_reads.get(), 1);
        // About 60 backstop checks, plus slack for a watcher (FSEvents) that reports the writes made
        // before the wait late. A 25 ms poll would check 2400 times.
        assert!(
            deadline_calls.get() <= 100,
            "the idle wait checked {} times",
            deadline_calls.get()
        );
    }
    #[tokio::test(start_paused = true)]
    async fn watch_events_recheck_up_to_the_limit_then_leave_the_backstop() {
        let (events, received) = tokio::sync::mpsc::unbounded_channel();
        let unrelated = || Ok(notify::Event::new(notify::EventKind::Any));
        let checks = std::cell::Cell::new(0u32);
        let wait = wait_for_run_state(
            || (Some(()), received),
            || false,
            || {
                checks.set(checks.get() + 1);
                None
            },
            || 0.0,
            None,
        );
        tokio::pin!(wait);
        events.send(unrelated()).unwrap();
        tokio::select! {
            result = &mut wait => panic!("the queued wait settled early: {result:?}"),
            _ = tokio::time::sleep(Duration::from_millis(10)) => {}
        }
        // Arrives while a recheck is armed, so the bounded window restarts from this event.
        events.send(unrelated()).unwrap();
        tokio::select! {
            result = &mut wait => panic!("the queued wait settled early: {result:?}"),
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
        }
        // The first check, one per event, then the bounded rechecks.
        assert_eq!(checks.get(), 3 + EVENT_RECHECK_LIMIT);
        tokio::select! {
            result = &mut wait => panic!("the queued wait settled early: {result:?}"),
            _ = tokio::time::sleep(Duration::from_millis(600)) => {}
        }
        assert_eq!(checks.get(), 4 + EVENT_RECHECK_LIMIT);
    }
    #[tokio::test(start_paused = true)]
    async fn a_state_published_just_after_an_event_is_seen_by_the_first_recheck() {
        let (events, received) = tokio::sync::mpsc::unbounded_channel();
        let published = std::cell::Cell::new(false);
        let wait = wait_for_run_state(
            || (Some(()), received),
            || published.get(),
            || None,
            || 0.0,
            None,
        );
        tokio::pin!(wait);
        events
            .send(Ok(notify::Event::new(notify::EventKind::Any)))
            .unwrap();
        tokio::select! {
            result = &mut wait => panic!("the wait settled before the publication: {result:?}"),
            _ = tokio::time::sleep(Duration::from_millis(10)) => {}
        }
        published.set(true);
        tokio::select! {
            result = &mut wait => assert_eq!(result, SentinelWaitResult::Present),
            _ = tokio::time::sleep(Duration::from_millis(EVENT_RECHECK_DELAY_MS)) => {
                panic!("no recheck observed the publication after the event")
            }
        }
    }
    #[tokio::test(start_paused = true)]
    async fn a_wait_without_a_watcher_checks_only_on_the_backstop() {
        let root = tempfile::tempdir().unwrap();
        let run_dir = root.path().join("run");
        let outcome = run_dir.join("outcome.json");
        let launch = run_dir.join("launch.json");
        let wait = wait_for_run_completion(&outcome, &launch, || true, || None, || 0.0, None);
        tokio::pin!(wait);
        tokio::select! {
            result = &mut wait => panic!("the queued wait settled early: {result:?}"),
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
        }
        std::fs::create_dir_all(&run_dir).unwrap();
        super::super::run_artifacts::write_run_json_atomic(
            &outcome,
            &serde_json::json!({"attempt":1}),
            0o600,
        )
        .unwrap();
        tokio::select! {
            result = &mut wait => panic!("a 25 ms poll observed the outcome before the backstop: {result:?}"),
            _ = tokio::time::sleep(Duration::from_millis(400)) => {}
        }
        tokio::select! {
            result = &mut wait => assert_eq!(result, SentinelWaitResult::Present),
            _ = tokio::time::sleep(Duration::from_millis(200)) => {
                panic!("the one-second backstop did not observe the outcome")
            }
        }
    }
}
