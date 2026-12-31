use crate::runtime_context::TaskRuntimeContext;
use senpi_task::{
    completion::{CompletionNotifier, FlushInput, FlushResult, TransitionReason},
    store::StoreError,
};
use std::sync::{Arc, Mutex, PoisonError};

/// Marks the parent session's transitions so completion pushes buffer instead of arriving mid-transition.
///
/// Facts overlap: a switch can be announced during a compaction, shutdown can cut short either, and
/// two switches can be pending at once (concurrent newSession/switchSession). Each fact owns its own
/// flag/counter; the runtime sees the strongest active one (shutdown > switch > compact) and the buffer
/// is released only when all are inactive, so a refused switch cannot release what a compaction still
/// holds. A DIFFERENT session taking over flushes-as-dropped; the same session resuming delivers.
pub struct SessionTransitionBridge {
    runtime: Arc<Mutex<TaskRuntimeContext>>,
    notifier: CompletionNotifier,
    compacting: bool,
    switches: u32,
    shutdown: bool,
    buffered: Option<String>,
}
impl SessionTransitionBridge {
    pub fn new(runtime: Arc<Mutex<TaskRuntimeContext>>, notifier: CompletionNotifier) -> Self {
        Self {
            runtime,
            notifier,
            compacting: false,
            switches: 0,
            shutdown: false,
            buffered: None,
        }
    }

    fn active(&self) -> bool {
        self.shutdown || self.switches > 0 || self.compacting
    }

    fn strongest(&self) -> Option<TransitionReason> {
        if self.shutdown {
            Some(TransitionReason::SessionShutdown)
        } else if self.switches > 0 {
            Some(TransitionReason::SessionSwitching)
        } else if self.compacting {
            Some(TransitionReason::Compacting)
        } else {
            None
        }
    }

    fn set_runtime(&self, reason: Option<TransitionReason>) {
        self.runtime
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set_transition(reason);
    }

    fn sync(
        &mut self,
        current_session_id: Option<&str>,
    ) -> Result<Option<FlushResult>, StoreError> {
        if self.active() {
            let strongest = self.strongest();
            self.set_runtime(strongest);
            return Ok(None);
        }
        self.set_runtime(None);
        let Some(buffered) = self.buffered.take() else {
            return Ok(None);
        };
        let replaced = current_session_id != Some(buffered.as_str());
        self.notifier
            .flush_buffered(&FlushInput {
                session_id: buffered,
                replaced,
            })
            .map(Some)
    }

    fn mark_fact(&mut self, reason: TransitionReason, session_id: Option<&str>) {
        match reason {
            TransitionReason::Compacting => self.compacting = true,
            TransitionReason::SessionSwitching => self.switches += 1,
            TransitionReason::SessionShutdown => self.shutdown = true,
        }
        self.buffered = session_id.map(str::to_owned);
        let strongest = self.strongest();
        self.set_runtime(strongest);
    }

    pub fn mark(&mut self, reason: TransitionReason, session_id: Option<&str>) {
        self.mark_fact(reason, session_id);
    }

    pub fn on_before_switch(&mut self, session_id: Option<&str>) {
        self.mark_fact(TransitionReason::SessionSwitching, session_id);
    }

    /// The announced switch did not happen: the session stays open.
    pub fn on_switch_failed(
        &mut self,
        current_session_id: Option<&str>,
    ) -> Result<Option<FlushResult>, StoreError> {
        if self.switches == 0 {
            return Ok(None);
        }
        self.switches -= 1;
        self.sync(current_session_id)
    }

    pub fn on_before_compact(&mut self, session_id: Option<&str>) {
        self.mark_fact(TransitionReason::Compacting, session_id);
    }

    /// The compaction ended: applied, refused, stopped or failed. Only the compaction fact it belongs
    /// to is released; a switch or shutdown announced during it stays marked.
    pub fn on_compact(
        &mut self,
        current_session_id: Option<&str>,
    ) -> Result<Option<FlushResult>, StoreError> {
        if !self.compacting {
            return Ok(None);
        }
        self.compacting = false;
        self.sync(current_session_id)
    }

    pub fn on_shutdown(&mut self, session_id: Option<&str>) {
        self.mark_fact(TransitionReason::SessionShutdown, session_id);
    }

    pub fn on_session_start(
        &mut self,
        current_session_id: Option<&str>,
    ) -> Result<Option<FlushResult>, StoreError> {
        self.compacting = false;
        self.switches = 0;
        self.shutdown = false;
        self.sync(current_session_id)
    }

    pub fn resolve(
        &mut self,
        current_session_id: Option<&str>,
    ) -> Result<Option<FlushResult>, StoreError> {
        self.compacting = false;
        self.switches = 0;
        self.shutdown = false;
        self.sync(current_session_id)
    }
}
