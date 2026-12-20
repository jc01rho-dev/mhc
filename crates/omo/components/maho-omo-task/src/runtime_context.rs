use crate::skill_invocation_tracker::SkillInvocationTracker;
use maho_ext_api::{ExtensionContext, ExtensionMode, ExtensionUi, ModelRegistry, NotificationType};
use senpi_task::completion::{ParentState, TransitionReason};
use senpi_task::tools::task::spawn_policy::SpawnPolicyDeps;
use std::{path::PathBuf, sync::Arc};

/// The spawn policy the task component answers every agent spawn with.
pub type SharedSpawnPolicy = Arc<dyn SpawnPolicyDeps + Send + Sync>;

pub struct TaskRuntimeContext {
    hold_context: Option<ExtensionContext>,
    cwd: PathBuf,
    model_registry: Option<Arc<dyn ModelRegistry>>,
    idle: bool,
    transition: Option<TransitionReason>,
    ui: Option<Arc<dyn ExtensionUi>>,
    session_id: Option<String>,
    session_file: Option<PathBuf>,
    mode: Option<ExtensionMode>,
    tracker: Option<Arc<SkillInvocationTracker>>,
    live_config: Option<crate::planner::ResolveOmoConfig>,
}
impl TaskRuntimeContext {
    pub fn new(cwd: PathBuf) -> Self {
        Self {
            hold_context: None,
            cwd,
            model_registry: None,
            idle: true,
            transition: None,
            ui: None,
            session_id: None,
            session_file: None,
            mode: None,
            tracker: None,
            live_config: None,
        }
    }
    /// Publishes the tracker before any consumer that spawns agents outside the task tool asks
    /// for it: the workpool admission copies it once when its engine is composed.
    pub fn set_tracker(&mut self, tracker: Arc<SkillInvocationTracker>) {
        self.tracker = Some(tracker);
    }
    pub fn tracker(&self) -> Option<Arc<SkillInvocationTracker>> {
        self.tracker.clone()
    }
    pub fn set_live_config(&mut self, config: crate::planner::ResolveOmoConfig) {
        self.live_config = Some(config);
    }
    pub fn live_config(&self) -> Option<crate::planner::ResolveOmoConfig> {
        self.live_config.clone()
    }
    pub fn capture_from(&mut self, ctx: &ExtensionContext) {
        self.hold_context = Some(ctx.clone());
        if !ctx.cwd.as_os_str().is_empty() {
            self.cwd = ctx.cwd.clone();
        }
        self.model_registry = Some(ctx.model_registry.clone());
        // A context of another session must not keep the previous session's UI and mode: the
        // warning of a Resume reaches only the session that owns it (omo 225dc01053).
        let session_id = ctx.session_manager.session_id();
        if self.session_id.as_deref() != Some(session_id) {
            self.ui = None;
            self.mode = None;
        }
        self.session_id = Some(session_id.into());
        self.session_file = ctx.session_manager.session_file().map(ToOwned::to_owned);
        self.ui = Some(ctx.ui.clone());
        self.mode = Some(ctx.mode);
        self.idle = (ctx.is_idle_fn)();
    }
    pub fn get_pause_state(&self) -> Result<serde_json::Value, maho_ext_api::ExtensionFailure> {
        self.hold_context.as_ref().map_or_else(
            || Ok(serde_json::json!({"pauseSeq": 0, "holds": []})),
            ExtensionContext::get_pause_state,
        )
    }
    pub fn fence_run(
        &self,
        run_ref: serde_json::Value,
    ) -> Result<(), maho_ext_api::ExtensionFailure> {
        self.hold_context
            .as_ref()
            .ok_or_else(|| maho_ext_api::ExtensionFailure::new("Task run fencing is unavailable"))?
            .fence_run(run_ref)
    }
    pub fn release_run_fence(
        &self,
        run_ref: serde_json::Value,
    ) -> Result<bool, maho_ext_api::ExtensionFailure> {
        let Some(ctx) = self.hold_context.as_ref() else {
            return Ok(false);
        };
        if !ctx
            .session_manager
            .extension_context_actions()
            .is_some_and(|actions| actions.supports_release_run_fence())
        {
            return Ok(false);
        }
        ctx.release_run_fence(run_ref)?;
        Ok(true)
    }
    pub fn clear_ui(&mut self) {
        self.ui = None;
    }
    pub fn set_transition(&mut self, transition: Option<TransitionReason>) {
        self.transition = transition;
    }
    pub fn cwd(&self) -> &std::path::Path {
        &self.cwd
    }
    pub fn model_registry(&self) -> Option<&Arc<dyn ModelRegistry>> {
        self.model_registry.as_ref()
    }
    pub fn ui(&self) -> Option<&Arc<dyn ExtensionUi>> {
        self.ui.as_ref()
    }
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }
    pub fn session_file(&self) -> Option<&std::path::Path> {
        self.session_file.as_deref()
    }
    pub fn mode(&self) -> Option<ExtensionMode> {
        self.mode
    }
    /// `notifyResumeFailure`: a Resume warning is only ever shown for the session that owns it,
    /// while it is not switching or shutting down and has a surface to show it on (omo 225dc01053).
    pub fn notify_resume_failure(&self, parent_session_id: &str, text: &str) -> bool {
        if self.session_id.as_deref() != Some(parent_session_id)
            || matches!(
                self.transition,
                Some(TransitionReason::SessionSwitching | TransitionReason::SessionShutdown)
            )
        {
            return false;
        }
        if matches!(self.mode, Some(ExtensionMode::Print | ExtensionMode::Json)) {
            maho_ext_api::diagnostic(text);
        } else if let Some(ui) = &self.ui {
            ui.notify(text, NotificationType::Warning);
        } else {
            return false;
        }
        true
    }
    pub fn parent_state(&self) -> ParentState {
        match self.transition {
            Some(TransitionReason::Compacting) => ParentState::Compacting,
            Some(TransitionReason::SessionSwitching) => ParentState::SessionSwitching,
            Some(TransitionReason::SessionShutdown) => ParentState::SessionShutdown,
            None => {
                if self.idle {
                    ParentState::Idle
                } else {
                    ParentState::Streaming
                }
            }
        }
    }
}
impl crate::engine_run_pause::ResumeFailureNotifier for std::sync::Mutex<TaskRuntimeContext> {
    fn pause_state(&self) -> Option<crate::engine_hold_reader::EngineHoldState> {
        let runtime = self
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        runtime
            .get_pause_state()
            .ok()
            .as_ref()
            .and_then(crate::engine_hold_reader::native_pause_state)
    }
    fn notify_resume_failure(&self, parent_session_id: &str, text: &str) -> bool {
        let runtime = self
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        runtime.notify_resume_failure(parent_session_id, text)
    }
}
