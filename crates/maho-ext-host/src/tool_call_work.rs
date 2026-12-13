//! Port of senpi `packages/coding-agent/src/core/extensions/tool-call-work.ts` (senpi#5470).
//!
//! Extension work started inside a tool call: every tool hook and tool event handler the host calls
//! for one. Most of it settles while the host waits; a handler the host stopped waiting on (an abort
//! or a deadline) is dropped in this port instead of running detached, so the work that can still be
//! running is the abort teardown the host itself schedules and any handler future the turn deadline
//! released. The run's terminal lifecycle record waits for that work, bounded, so the order follows
//! the work and not the timing of the handler.

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

/// senpi `TOOL_CALL_WORK_SETTLE_MS`: how long a run's terminal record waits on that work before it is
/// written anyway, with a warning.
pub const TOOL_CALL_WORK_SETTLE_MS: u64 = 10_000;

/// Extension work started inside a tool call (senpi#5470): records each handler future while it
/// runs and reports once none of them is left, or when the settle deadline passes.
#[derive(Clone, Default)]
pub struct ToolCallWork {
    running: Arc<Mutex<HashSet<u64>>>,
    next_id: Arc<std::sync::atomic::AtomicU64>,
}

impl ToolCallWork {
    /// Records `work` while it runs. The finished marker is removed by the outer future this
    /// returns, so a wait that abandons the future forgets the work at once.
    pub fn track<'a, Fut>(
        &self,
        work: Fut,
    ) -> Pin<Box<dyn Future<Output = Fut::Output> + Send + 'a>>
    where
        Fut: Future + Send + 'a,
    {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id);
        let running = Arc::clone(&self.running);
        let boxed: Pin<Box<dyn Future<Output = Fut::Output> + Send + 'a>> = Box::pin(async move {
            let outcome = work.await;
            running
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&id);
            outcome
        });
        boxed
    }

    /// Handlers still running for the current run's tool calls.
    pub fn pending(&self) -> usize {
        self.running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// Resolves once every tracked piece of work settled, including work started while waiting, or
    /// when `timeout_ms` passes: then `on_timeout` hears how many are still running, and the caller
    /// writes its record without them.
    pub async fn settled(&self, timeout_ms: u64, on_timeout: impl FnOnce(usize)) {
        if self.pending() == 0 {
            return;
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
        loop {
            if self.pending() == 0 {
                return;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let slice = remaining.min(std::time::Duration::from_millis(25));
            tokio::time::sleep(slice).await;
        }
        on_timeout(self.pending());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn waits_for_tracked_work_including_work_started_while_waiting() {
        let work = ToolCallWork::default();
        let (second_ready_tx, second_ready_rx) =
            tokio::sync::oneshot::channel::<tokio::sync::oneshot::Sender<()>>();
        let mut first = Box::pin(work.track(async move {
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            let _ = second_ready_tx.send(tx);
            let _ = rx.await;
        }));
        assert!(matches!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(first.as_mut().poll(cx))).await,
            std::task::Poll::Ready(())
        ));
        let waiter = {
            let work = work.clone();
            tokio::spawn(async move {
                let mut timed_out = false;
                work.settled(1_000, |_| timed_out = true).await;
                timed_out
            })
        };
        let second_tx = second_ready_rx.await.expect("first handler registered");
        second_tx.send(()).expect("second receiver");
        assert!(!waiter.await.expect("waiter"));
        assert_eq!(work.pending(), 0);
    }

    #[tokio::test]
    async fn stops_waiting_at_the_deadline_and_reports_what_is_still_running() {
        let work = ToolCallWork::default();
        let _held = work.track(std::future::pending::<()>());
        let mut reported = None;
        work.settled(20, |pending| reported = Some(pending)).await;
        assert_eq!(reported, Some(1));
        assert_eq!(work.pending(), 1);
    }

    #[tokio::test]
    async fn a_dropped_future_forgets_its_work_at_once() {
        let work = ToolCallWork::default();
        let held = work.track(std::future::pending::<()>());
        assert_eq!(work.pending(), 1);
        drop(held);
        assert_eq!(work.pending(), 0);
    }
}
