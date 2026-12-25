//! Status-time file reference reads (senpi#9465).
//!
//! A status answer waits a bounded time for a key file, joins a read of the same file that is still
//! in flight, and has at most two reads in flight per process. An ended read is not remembered, so a
//! repaired file counts on the next answer. Requests still read synchronously and wait for their file.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use maho_ai::utils::config_reference_error::{ConfigReferenceError, ConfigReferenceReason};
use tokio::sync::{Semaphore, watch};

use crate::config_reference_file::{
    ConfigReferenceFileReader, ConfigReferenceReadError, OwnedFileReference, config_reference_path,
    file_reference_value, read_config_reference_file_owned,
};
use crate::lockfile_policy::FILE_STORAGE_SYNC_LOCK_BUDGET_MS;

/// A read that hangs keeps its file thread; status answers risk at most two of them.
const MAX_READS: usize = 2;

/// `auth check` asks about one provider and nothing polls it, so a share that is slow on first access
/// may take longer.
pub const AUTH_CHECK_FILE_WAIT_MS: u64 = 10_000;

/// Reads one file for status; injected by tests.
pub type StatusReferenceRead =
    Arc<dyn Fn(OwnedFileReference) -> Result<String, ConfigReferenceError> + Send + Sync>;

type ReadOutcome = Result<String, ConfigReferenceReason>;

#[derive(Clone)]
struct ReadEntry {
    since: tokio::time::Instant,
    outcome: watch::Receiver<Option<ReadOutcome>>,
}

struct GateInner {
    reads: HashMap<PathBuf, ReadEntry>,
}

struct StatusReadGate {
    inner: Mutex<GateInner>,
    semaphore: Arc<Semaphore>,
    #[cfg(test)]
    idle: watch::Sender<bool>,
}

impl StatusReadGate {
    fn new() -> Self {
        Self {
            inner: Mutex::new(GateInner {
                reads: HashMap::new(),
            }),
            semaphore: Arc::new(Semaphore::new(MAX_READS)),
            #[cfg(test)]
            idle: watch::channel(true).0,
        }
    }

    fn join(
        self: &Arc<Self>,
        path: PathBuf,
        input: OwnedFileReference,
        read: StatusReferenceRead,
    ) -> ReadEntry {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = inner.reads.get(&path) {
            return entry.clone();
        }
        let (tx, rx) = watch::channel(None);
        let entry = ReadEntry {
            since: tokio::time::Instant::now(),
            outcome: rx,
        };
        inner.reads.insert(path.clone(), entry.clone());
        #[cfg(test)]
        {
            let _ = self.idle.send_replace(false);
        }
        drop(inner);
        let gate = self.clone();
        let semaphore = self.semaphore.clone();
        tokio::spawn(async move {
            let _permit = semaphore.acquire_owned().await.ok();
            let result = tokio::task::spawn_blocking(move || (read)(input)).await;
            let outcome = match result {
                Ok(Ok(text)) => Ok(text),
                Ok(Err(error)) => Err(error.reason),
                Err(_) => Err(ConfigReferenceReason::Unreadable),
            };
            {
                let mut inner = gate
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                inner.reads.remove(&path);
                #[cfg(test)]
                if inner.reads.is_empty() {
                    let _ = gate.idle.send_replace(true);
                }
            }
            let _ = tx.send(Some(outcome));
        });
        entry
    }

    async fn outcome(
        self: &Arc<Self>,
        path: PathBuf,
        input: OwnedFileReference,
        read: StatusReferenceRead,
        wait: Duration,
        deadline: tokio::time::Instant,
    ) -> Option<ReadOutcome> {
        // An answer that is out of time would start a read nobody waits for.
        if deadline <= tokio::time::Instant::now() {
            return None;
        }
        let entry = self.join(path, input, read);
        let limit = deadline.min(entry.since + wait);
        let now = tokio::time::Instant::now();
        if limit <= now {
            return None;
        }
        let left = limit - now;
        let mut outcome = entry.outcome;
        if let Some(value) = outcome.borrow().clone() {
            return Some(value);
        }
        let sleeper = tokio::time::sleep(left);
        tokio::pin!(sleeper);
        loop {
            tokio::select! {
                changed = outcome.changed() => {
                    if changed.is_err() {
                        return outcome
                            .borrow()
                            .clone()
                            .or(Some(Err(ConfigReferenceReason::Unreadable)));
                    }
                    if let Some(value) = outcome.borrow_and_update().clone() {
                        return Some(value);
                    }
                }
                _ = &mut sleeper => return None,
            }
        }
    }
}

fn status_read_gate() -> &'static Arc<StatusReadGate> {
    static GATE: OnceLock<Arc<StatusReadGate>> = OnceLock::new();
    GATE.get_or_init(|| Arc::new(StatusReadGate::new()))
}

/// Reads the files of one reference for a status answer, by default in the time that answer already
/// allows a locked auth.json.
pub fn create_status_reference_reader(wait_ms: Option<u64>) -> ConfigReferenceFileReader {
    let read: StatusReferenceRead = Arc::new(|input: OwnedFileReference| {
        read_config_reference_file_owned(&input)
            .map_err(|error| error.into_config_reference_error())
    });
    create_status_reference_reader_with(read, wait_ms)
}

/// `create_status_reference_reader` with an injected file read for tests.
pub fn create_status_reference_reader_with(
    read: StatusReferenceRead,
    wait_ms: Option<u64>,
) -> ConfigReferenceFileReader {
    create_status_reference_reader_with_gate(status_read_gate(), read, wait_ms)
}

fn create_status_reference_reader_with_gate(
    gate: &Arc<StatusReadGate>,
    read: StatusReferenceRead,
    wait_ms: Option<u64>,
) -> ConfigReferenceFileReader {
    let wait_ms = wait_ms.unwrap_or(FILE_STORAGE_SYNC_LOCK_BUDGET_MS);
    let wait = Duration::from_millis(wait_ms);
    let deadline = tokio::time::Instant::now() + wait;
    let gate = gate.clone();
    Arc::new(move |input: OwnedFileReference| {
        let read = read.clone();
        let gate = gate.clone();
        Box::pin(async move {
            let field = input.field.clone();
            let file = input.file.clone();
            let path = config_reference_path(&input.as_ref());
            let Some(outcome) = gate.outcome(path, input, read, wait, deadline).await else {
                return Err(ConfigReferenceReadError::TimedOut { field });
            };
            match outcome {
                Ok(text) => Ok(text),
                Err(reason) => Err(ConfigReferenceReadError::Reference(
                    ConfigReferenceError::new(field, file_reference_value(&file), reason),
                )),
            }
        })
    })
}

/// Waits until no status read is in flight (tests).
#[cfg(test)]
async fn wait_for_gate_idle(gate: &Arc<StatusReadGate>) {
    let mut idle = gate.idle.subscribe();
    while !*idle.borrow_and_update() {
        if idle.changed().await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Condvar, Mutex as StdMutex};

    struct ControlledRead {
        entered: StdMutex<Vec<tokio::sync::oneshot::Sender<()>>>,
        releases: StdMutex<usize>,
        ready: Condvar,
        calls: AtomicUsize,
    }

    impl ControlledRead {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                entered: StdMutex::new(Vec::new()),
                releases: StdMutex::new(0),
                ready: Condvar::new(),
                calls: AtomicUsize::new(0),
            })
        }

        fn expect_entry(&self) -> tokio::sync::oneshot::Receiver<()> {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.entered.lock().expect("entered lock").push(tx);
            rx
        }

        fn release(&self, count: usize) {
            *self.releases.lock().expect("releases lock") += count;
            self.ready.notify_all();
        }

        fn reader(self: &Arc<Self>) -> StatusReferenceRead {
            let this = self.clone();
            Arc::new(move |_input: OwnedFileReference| {
                this.calls.fetch_add(1, Ordering::SeqCst);
                let entered = this.entered.lock().expect("entered lock").pop();
                if let Some(tx) = entered {
                    let _ = tx.send(());
                }
                let mut releases = this.releases.lock().expect("releases lock");
                while *releases == 0 {
                    releases = this.ready.wait(releases).expect("release wait");
                }
                *releases -= 1;
                Ok::<String, ConfigReferenceError>("secret".to_owned())
            })
        }
    }

    fn input(field: &str, file: &str) -> OwnedFileReference {
        OwnedFileReference {
            field: field.to_owned(),
            file: file.to_owned(),
            base_dir: PathBuf::from("/nonexistent-status-reader-test"),
        }
    }

    fn assert_timed_out(error: ConfigReferenceReadError, field: &str) {
        match error {
            ConfigReferenceReadError::TimedOut { field: got } => assert_eq!(got, field),
            other => panic!("expected timed out, got {other:?}"),
        }
    }

    /// Keeps the paused runtime from auto-advancing past a timer while a blocking test read is being
    /// entered or released; time moves only through `advance` in these tests.
    struct KeepTimeRunning {
        stop: Arc<std::sync::atomic::AtomicBool>,
        task: tokio::task::JoinHandle<()>,
    }

    impl KeepTimeRunning {
        fn start() -> Self {
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop_task = stop.clone();
            let task = tokio::spawn(async move {
                while !stop_task.load(Ordering::SeqCst) {
                    tokio::task::yield_now().await;
                }
            });
            Self { stop, task }
        }

        async fn stop(self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = self.task.await;
        }
    }

    async fn wait_for_gate_reads(gate: &Arc<StatusReadGate>, count: usize) {
        for _ in 0..10_000 {
            if gate
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .reads
                .len()
                >= count
            {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("gate did not hold {count} reads");
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_that_does_not_answer_times_out_and_a_later_answer_reads_again() {
        let keep = KeepTimeRunning::start();
        let gate = Arc::new(StatusReadGate::new());
        let control = ControlledRead::new();
        let read = control.reader();
        let reader = create_status_reference_reader_with_gate(&gate, read.clone(), Some(1000));
        let entered = control.expect_entry();
        let reader_for_first = reader.clone();
        let first = tokio::spawn(async move { reader_for_first(input("p.key", "same")).await });
        entered.await.expect("read entered");
        let reader_for_second = reader.clone();
        let second = tokio::spawn(async move { reader_for_second(input("p.key", "same")).await });
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(1000)).await;
        assert_timed_out(first.await.expect("join").expect_err("timeout"), "p.key");
        assert_timed_out(second.await.expect("join").expect_err("timeout"), "p.key");
        assert_eq!(control.calls.load(Ordering::SeqCst), 1);

        // While the read is still blocked, another answer joins it and reports timed-out without a new read.
        let later_reader =
            create_status_reference_reader_with_gate(&gate, read.clone(), Some(1000));
        let later = later_reader(input("p.key", "same")).await;
        assert_timed_out(later.expect_err("still blocked"), "p.key");
        assert_eq!(control.calls.load(Ordering::SeqCst), 1);

        control.release(1);
        wait_for_gate_idle(&gate).await;

        // No result is kept once the read ended: the next answer reads again and sees the repaired value.
        let repaired = create_status_reference_reader_with_gate(&gate, read.clone(), Some(1000));
        control.release(1);
        assert_eq!(
            repaired(input("p.key", "same")).await.expect("repaired"),
            "secret"
        );
        assert_eq!(control.calls.load(Ordering::SeqCst), 2);
        wait_for_gate_idle(&gate).await;
        keep.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_caller_joins_the_in_flight_reads_wait_window() {
        let keep = KeepTimeRunning::start();
        let gate = Arc::new(StatusReadGate::new());
        let control = ControlledRead::new();
        let read = control.reader();
        let reader = create_status_reference_reader_with_gate(&gate, read.clone(), Some(1000));
        let entered = control.expect_entry();
        let first_reader = reader.clone();
        let first = tokio::spawn(async move { first_reader(input("p.key", "same")).await });
        entered.await.expect("read entered");
        tokio::time::advance(Duration::from_millis(600)).await;
        let late_reader = create_status_reference_reader_with_gate(&gate, read.clone(), Some(1000));
        let late = tokio::spawn(async move { late_reader(input("p.key", "same")).await });
        wait_for_gate_reads(&gate, 1).await;
        tokio::time::advance(Duration::from_millis(400)).await;
        assert_timed_out(late.await.expect("join").expect_err("timeout"), "p.key");
        assert_timed_out(first.await.expect("join").expect_err("timeout"), "p.key");
        assert_eq!(control.calls.load(Ordering::SeqCst), 1);
        control.release(1);
        wait_for_gate_idle(&gate).await;
        keep.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn at_most_two_reads_run_and_a_queued_one_times_out() {
        let keep = KeepTimeRunning::start();
        let gate = Arc::new(StatusReadGate::new());
        let control = ControlledRead::new();
        let read = control.reader();
        let reader = create_status_reference_reader_with_gate(&gate, read.clone(), Some(1000));
        let first_entered = control.expect_entry();
        let first_reader = reader.clone();
        let first = tokio::spawn(async move { first_reader(input("p.key", "a")).await });
        let second_entered = control.expect_entry();
        let second_reader = reader.clone();
        let second = tokio::spawn(async move { second_reader(input("p.key", "b")).await });
        first_entered.await.expect("first entered");
        second_entered.await.expect("second entered");
        let _third_entered = control.expect_entry();
        let third_reader = reader.clone();
        let third = tokio::spawn(async move { third_reader(input("p.key", "c")).await });
        wait_for_gate_reads(&gate, 3).await;
        assert_eq!(control.calls.load(Ordering::SeqCst), 2);
        tokio::time::advance(Duration::from_millis(1000)).await;
        assert_timed_out(third.await.expect("join").expect_err("timeout"), "p.key");
        assert_eq!(control.calls.load(Ordering::SeqCst), 2);
        control.release(3);
        wait_for_gate_idle(&gate).await;
        assert_eq!(control.calls.load(Ordering::SeqCst), 3);
        assert_timed_out(first.await.expect("join").expect_err("timeout"), "p.key");
        assert_timed_out(second.await.expect("join").expect_err("timeout"), "p.key");
        keep.stop().await;
    }

    /// A `$concat` part or another key asked for after the answer's time is used up starts no read.
    #[tokio::test(start_paused = true)]
    async fn an_answer_that_is_out_of_time_starts_no_read() {
        let gate = Arc::new(StatusReadGate::new());
        let read: StatusReferenceRead = Arc::new(|_input| Ok("secret".to_owned()));
        let reader = create_status_reference_reader_with_gate(&gate, read, Some(1000));
        tokio::time::advance(Duration::from_millis(1000)).await;
        let late = reader(input("p.key", "next")).await;
        assert_timed_out(late.expect_err("timeout"), "p.key");
        assert!(
            gate.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .reads
                .is_empty()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_keeps_its_reason_and_uses_the_callers_field_and_reference() {
        let keep = KeepTimeRunning::start();
        let gate = Arc::new(StatusReadGate::new());
        let read: StatusReferenceRead = Arc::new(|_input: OwnedFileReference| {
            Err::<String, _>(ConfigReferenceError::new(
                "ignored.field",
                serde_json::json!({ "$file": "ignored" }),
                ConfigReferenceReason::Missing,
            ))
        });
        let reader = create_status_reference_reader_with_gate(&gate, read, Some(1000));
        let error = reader(input("p.key", "key.txt"))
            .await
            .expect_err("refused");
        match error {
            ConfigReferenceReadError::Reference(error) => {
                assert_eq!(error.field, "p.key");
                assert_eq!(error.reference, serde_json::json!({ "$file": "key.txt" }));
                assert_eq!(error.reason, ConfigReferenceReason::Missing);
            }
            other => panic!("expected refusal, got {other:?}"),
        }
        wait_for_gate_idle(&gate).await;
        keep.stop().await;
    }
}
