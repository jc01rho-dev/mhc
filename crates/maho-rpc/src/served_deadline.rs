//! A deadline charged for time the runtime could run, not wall clock (senpi `served-deadline.ts`, senpi#7168).
//!
//! A plain timer armed before a stall fires right after it, possibly before the exchange it guards has read bytes the
//! peer sent in time. So on fire this deadline first yields one turn and polls the exchange once more, then extends
//! one slice when the timer fired late (the runtime could not run) or when that turn consumed input. It measures its
//! own lateness instead of reading another ticker's ledger (`loop_blocked_time`), which may not have run yet.
//! Extensions are bounded by count and by a wall-clock ceiling, so a silent peer is always refused. Time is
//! `tokio::time::Instant`, so a paused test clock drives it.
use std::future::Future;
use std::time::Duration;
use tokio::time::Instant;

pub const SERVED_DEADLINE_LATE_MS: u64 = 100;
pub const SERVED_DEADLINE_MAX_EXTENSIONS: u32 = 3;
pub const SERVED_DEADLINE_CEILING_MS: u64 = 30_000;

/// senpi `armServedDeadline`, as a driver of the guarded exchange: `Some(output)` when `run` completes inside its
/// served budget, `None` when the deadline expired (`run` is dropped unfinished). `progress` is a counter that moves
/// whenever the exchange consumes input.
pub async fn run_with_served_deadline<T>(
    slice_ms: u64,
    progress: impl Fn() -> usize,
    run: impl Future<Output = T>,
) -> Option<T> {
    let started_at = Instant::now();
    let mut extensions = 0;
    let mut run = std::pin::pin!(run);
    loop {
        let due_at = Instant::now() + Duration::from_millis(slice_ms);
        tokio::select! {
            biased;
            output = run.as_mut() => return Some(output),
            () = tokio::time::sleep_until(due_at) => {}
        }
        let late = Instant::now().saturating_duration_since(due_at)
            > Duration::from_millis(SERVED_DEADLINE_LATE_MS);
        let before = progress();
        tokio::task::yield_now().await;
        // One more poll after the turn: input the peer already sent is consumed before the deadline is judged.
        if let std::task::Poll::Ready(output) = futures::poll!(run.as_mut()) {
            return Some(output);
        }
        let extend = late || progress() != before;
        let within_ceiling =
            started_at.elapsed() < Duration::from_millis(SERVED_DEADLINE_CEILING_MS);
        if extend && extensions < SERVED_DEADLINE_MAX_EXTENSIONS && within_ceiling {
            extensions += 1;
            continue;
        }
        return None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn an_exchange_that_finishes_inside_its_slice_returns_its_output() {
        let result = run_with_served_deadline(1_000, || 0, async { 7 }).await;
        assert_eq!(result, Some(7));
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_peer_is_refused_once_its_extensions_are_spent() {
        let result = run_with_served_deadline(100, || 0, std::future::pending::<()>()).await;
        assert!(result.is_none());
    }
}
