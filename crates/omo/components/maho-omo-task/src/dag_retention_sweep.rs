use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use senpi_task::dag::store::DagFileStore;

/// Retention is configured in whole days. One sweep per day bounds the extra wait to one day
/// without walking every checkpoint on a widget repaint or an idle runtime's hourly tick.
const SWEEP_PERIOD: Duration = Duration::from_secs(24 * 60 * 60);

pub trait DagRetentionSweepLogger: Send + Sync {
    fn info(&self, message: &str);
    fn warn(&self, message: &str);
}

pub type DagRetentionSweepScheduler = Arc<dyn Fn(Box<dyn FnOnce() + Send>) + Send + Sync>;

/// A repeating sweep registration: `cancel` stops the interval, `thread` is joined on dispose.
pub struct DagRetentionSweepRepeat {
    pub cancel: Box<dyn Fn() + Send + Sync>,
    pub thread: Option<JoinHandle<()>>,
}

pub type DagRetentionSweepRepeater =
    Arc<dyn Fn(Arc<dyn Fn() + Send + Sync>) -> DagRetentionSweepRepeat + Send + Sync>;

pub struct DagRetentionSweepOptions {
    pub schedule: Option<DagRetentionSweepScheduler>,
    pub repeat: Option<DagRetentionSweepRepeater>,
    pub logger: Arc<dyn DagRetentionSweepLogger>,
}

/// A deferred sweep and its daily repeat that outlive `schedule_dag_retention_sweep` for as long
/// as the store is live.
///
/// The sweep writes DAG store artifacts, so a caller that owns the store's directory must be able
/// to await it before tearing that directory down: otherwise the detached worker publishes
/// `runs/`, `results/` or `events/` entries into a directory the owner already removed.
pub struct DagRetentionSweep {
    threads: Vec<JoinHandle<()>>,
    cancel: Option<Box<dyn Fn() + Send + Sync>>,
}

impl DagRetentionSweep {
    fn deferred(sweep: Box<dyn FnOnce() + Send>) -> Self {
        Self {
            threads: vec![std::thread::spawn(sweep)],
            cancel: None,
        }
    }

    fn completed() -> Self {
        Self {
            threads: Vec::new(),
            cancel: None,
        }
    }

    fn with_repeat(mut self, repeat: DagRetentionSweepRepeat) -> Self {
        self.cancel = Some(repeat.cancel);
        if let Some(thread) = repeat.thread {
            self.threads.push(thread);
        }
        self
    }

    /// Stops the daily repeat; the startup sweep already deferred is joined by [`Self::join`].
    pub fn cancel(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel();
        }
    }

    /// Blocks until the deferred sweeps have finished publishing to the store.
    pub fn join(mut self) {
        self.cancel();
        for done in self.threads.drain(..) {
            // A panicking sweep already reports through its logger; joining must not double-panic.
            let _ = done.join();
        }
    }
}

impl Drop for DagRetentionSweep {
    fn drop(&mut self) {
        self.cancel();
        for done in self.threads.drain(..) {
            let _ = done.join();
        }
    }
}

fn default_repeater() -> DagRetentionSweepRepeater {
    Arc::new(|sweep| {
        let stopped = Arc::new((Mutex::new(false), Condvar::new()));
        let thread = {
            let stopped = Arc::clone(&stopped);
            std::thread::spawn(move || {
                let (lock, wake) = &*stopped;
                loop {
                    let guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    let (guard, _) = wake
                        .wait_timeout_while(guard, SWEEP_PERIOD, |stopped| !*stopped)
                        .unwrap_or_else(PoisonError::into_inner);
                    if *guard {
                        break;
                    }
                    drop(guard);
                    sweep();
                }
            })
        };
        let cancel = Box::new(move || {
            let (lock, wake) = &*stopped;
            *lock.lock().unwrap_or_else(PoisonError::into_inner) = true;
            wake.notify_all();
        });
        DagRetentionSweepRepeat {
            cancel,
            thread: Some(thread),
        }
    })
}

pub fn schedule_dag_retention_sweep(
    store: Arc<DagFileStore>,
    options: DagRetentionSweepOptions,
) -> DagRetentionSweep {
    let logger = options.logger;
    let sweep: Arc<dyn Fn() + Send + Sync> = {
        let store = Arc::clone(&store);
        let logger = Arc::clone(&logger);
        Arc::new(move || {
            let report = |run_id: &str, error: &senpi_task::dag::store::DagStoreError| {
                logger.warn(&format!("DAG retention failed for {run_id}: {error}"));
            };
            match store.prune_expired_reporting(None, Some(&report)) {
                Ok(pruned) if !pruned.is_empty() => logger.info(&format!(
                    "DAG retention reclaimed {} expired run(s)",
                    pruned.len()
                )),
                Ok(_) => {}
                Err(error) => logger.warn(&format!("DAG retention sweep failed: {error}")),
            }
        })
    };
    let startup = {
        let sweep = Arc::clone(&sweep);
        Box::new(move || sweep()) as Box<dyn FnOnce() + Send>
    };
    let base = match options.schedule {
        Some(schedule) => {
            schedule(startup);
            DagRetentionSweep::completed()
        }
        None => DagRetentionSweep::deferred(startup),
    };
    let repeat = options.repeat.unwrap_or_else(default_repeater);
    base.with_repeat(repeat(sweep))
}

#[cfg(test)]
#[path = "dag_retention_sweep_tests.rs"]
mod tests;
