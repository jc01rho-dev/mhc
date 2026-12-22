use super::completion_contracts::ReflectionCompletionRecord;
use memory_core::reflection::{CompletionResult, ReservationState, ReservedRun};

pub trait ReflectionReservationPort {
    fn read_state(&self) -> Result<ReservationState, String>;
    fn read_state_with_wait(
        &self,
        _wait_timeout_ms: Option<u64>,
    ) -> Result<ReservationState, memory_core::reflection::ReservationError> {
        self.read_state()
            .map_err(memory_core::reflection::ReservationError::Lock)
    }
    fn complete(
        &self,
        run_id: &str,
        outcome: memory_core::reflection::ReflectionOutcome,
    ) -> Result<CompletionResult, String>;
    /// Completes a run with explicit promotion control. Ports that only implement `complete` keep
    /// the default promotion behavior; the store-backed port forwards the options.
    fn complete_with_options(
        &self,
        run_id: &str,
        outcome: memory_core::reflection::ReflectionOutcome,
        options: memory_core::reflection::CompleteOptions,
    ) -> Result<CompletionResult, String> {
        let _ = options;
        self.complete(run_id, outcome)
    }
    /// Completes an active run whose every entry was dropped by completion validation (omo 469fed88d5):
    /// settles the reservation without clearing prior park state. Ports without a store delegate to `complete`.
    fn complete_all_dropped(
        &self,
        run_id: &str,
        outcome: memory_core::reflection::ReflectionOutcome,
    ) -> Result<CompletionResult, String> {
        self.complete(run_id, outcome)
    }
    /// Promotes a lone `pending.json` that a CLI release left behind (omo #12517, DESIGN.r2 4.1b)
    /// under this process. Ports without a store have nothing to promote.
    fn promote_pending(&self, wait_timeout_ms: Option<u64>) -> Result<Option<ReservedRun>, String> {
        let _ = wait_timeout_ms;
        Ok(None)
    }
    /// Moves a queued run that must never launch late aside (omo #15917); see
    /// `run_reconciliation_stale_queue::set_aside_stale_queue`. Ports without a store set nothing aside.
    fn set_aside_pending(
        &self,
        is_stale: &super::run_finalization_types::StaleQueuePredicate<'_>,
        wait_timeout_ms: Option<u64>,
    ) -> Result<Option<ReservedRun>, memory_core::reflection::ReservationError> {
        let _ = (is_stale, wait_timeout_ms);
        Ok(None)
    }
    /// Releases the reservation of a launch that failed before any worker took ownership, leaving
    /// journals and pending work for a healthy launcher (omo #16886). Ports without a store have
    /// nothing to release.
    fn release_failed_launch(&self, run: &ReservedRun) -> Result<(), String> {
        let _ = run;
        Ok(())
    }
}

pub struct ReflectionRunResult {
    pub run_id: String,
    pub outcome: String,
    pub reason: Option<String>,
    pub detail: Option<String>,
    pub completion: ReflectionCompletionRecord,
    pub launch: Option<ReservedRun>,
}

pub struct ExecutionResult {
    pub outcome: String,
    pub reason: Option<String>,
    pub detail: Option<String>,
    pub model: Option<String>,
    pub thinking: Option<String>,
}
