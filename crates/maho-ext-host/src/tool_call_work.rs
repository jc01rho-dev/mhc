//! Port of senpi `packages/coding-agent/src/core/extensions/tool-call-work.ts` (senpi#5470).
//!
//! Native difference: a handler future the host stops waiting on is dropped (cancelled) instead of
//! running detached, so dropping a tracked future ends its work at once.

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// senpi `TOOL_CALL_WORK_SETTLE_MS`: how long a run's terminal record waits on that work before it is
/// written anyway, with a warning.
pub const TOOL_CALL_WORK_SETTLE_MS: u64 = 10_000;

#[derive(Default)]
struct Inner {
    running: Mutex<HashSet<u64>>,
    next_id: AtomicU64,
    changed: tokio::sync::Notify,
}

impl Inner {
    fn running(&self) -> std::sync::MutexGuard<'_, HashSet<u64>> {
        self.running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Ends one tracked piece of work when the future that owns it finishes or is dropped.
struct WorkGuard {
    inner: Arc<Inner>,
    id: u64,
}

impl Drop for WorkGuard {
    fn drop(&mut self) {
        self.inner.running().remove(&self.id);
        self.inner.changed.notify_waiters();
    }
}

/// Extension work started inside a tool call (senpi#5470): every tool hook and tool event handler
/// the host runs for one, so a run's terminal lifecycle record can wait for it, bounded.
#[derive(Clone, Default)]
pub struct ToolCallWork {
    inner: Arc<Inner>,
}

impl ToolCallWork {
    /// Records `work` until the returned future finishes or is dropped.
    pub fn track<'a, Fut>(
        &self,
        work: Fut,
    ) -> Pin<Box<dyn Future<Output = Fut::Output> + Send + 'a>>
    where
        Fut: Future + Send + 'a,
    {
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        self.inner.running().insert(id);
        let guard = WorkGuard {
            inner: Arc::clone(&self.inner),
            id,
        };
        Box::pin(async move {
            let _guard = guard;
            work.await
        })
    }

    /// Handlers still running for the current run's tool calls.
    pub fn pending(&self) -> usize {
        self.inner.running().len()
    }

    /// Resolves once every tracked piece of work settled, including work started while waiting, or
    /// when `timeout_ms` passes: then `on_timeout` hears how many are still running.
    pub async fn settled(&self, timeout_ms: u64, on_timeout: impl FnOnce(usize)) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
        loop {
            let notified = self.inner.changed.notified();
            tokio::pin!(notified);
            if notified.as_mut().enable() {
                // A notify already fired before this waiter was armed; re-check without sleeping.
                if self.pending() == 0 {
                    return;
                }
                continue;
            }
            if self.pending() == 0 {
                return;
            }
            tokio::select! {
                () = &mut notified => {}
                () = tokio::time::sleep_until(deadline) => break,
            }
        }
        let pending = self.pending();
        if pending > 0 {
            on_timeout(pending);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn waits_for_tracked_work_including_work_started_while_waiting() {
        let work = ToolCallWork::default();
        let (first_tx, first_rx) = tokio::sync::oneshot::channel::<()>();
        let (second_tx, second_rx) = tokio::sync::oneshot::channel::<()>();
        let (waiting_tx, waiting_rx) = tokio::sync::oneshot::channel::<()>();
        let first = tokio::spawn(work.track(async move {
            let _ = first_rx.await;
        }));
        let waiter = {
            let work = work.clone();
            tokio::spawn(async move {
                let timed_out = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let flag = std::sync::Arc::clone(&timed_out);
                let settled = work.settled(60_000, move |_| {
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                });
                tokio::pin!(settled);
                // The second piece starts before the first ends, so settling must also cover work
                // started after the wait was asked for.
                let _ = waiting_tx.send(());
                settled.await;
                timed_out.load(std::sync::atomic::Ordering::SeqCst)
            })
        };
        waiting_rx.await.expect("waiter inside settled");
        let second = tokio::spawn(work.track(async move {
            let _ = second_rx.await;
        }));
        first_tx.send(()).expect("first receiver");
        first.await.expect("first");
        assert_eq!(work.pending(), 1);
        assert!(!waiter.is_finished());
        second_tx.send(()).expect("second receiver");
        second.await.expect("second");
        assert!(!waiter.await.expect("waiter"));
        assert_eq!(work.pending(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn stops_waiting_at_the_deadline_and_reports_what_is_still_running() {
        let work = ToolCallWork::default();
        let _held = work.track(std::future::pending::<()>());
        let waiter = {
            let work = work.clone();
            tokio::spawn(async move {
                let mut reported = None;
                work.settled(TOOL_CALL_WORK_SETTLE_MS, |pending| reported = Some(pending))
                    .await;
                reported
            })
        };
        tokio::task::yield_now().await;
        tokio::time::advance(std::time::Duration::from_millis(
            TOOL_CALL_WORK_SETTLE_MS - 1,
        ))
        .await;
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        tokio::time::advance(std::time::Duration::from_millis(1)).await;
        let reported = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .expect("waiter bounded")
            .expect("waiter");
        assert_eq!(reported, Some(1));
        assert_eq!(work.pending(), 1);
    }

    #[test]
    fn a_dropped_future_forgets_its_work_at_once() {
        let work = ToolCallWork::default();
        let held = work.track(std::future::pending::<()>());
        assert_eq!(work.pending(), 1);
        drop(held);
        assert_eq!(work.pending(), 0);
    }
}
