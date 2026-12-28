use std::{
    future::Future,
    path::Path,
    pin::Pin,
    sync::{Arc, PoisonError},
};

use senpi_task::{
    HELD_START_KIND, HeldStart,
    agents::{interaction_policy_for_agent, invocation_condition_for_agent},
    manager::TaskManager,
    pause::admission_barrier::ResumeCredential,
    runners::in_process::shared_tool_filter::ChildToolRef,
    state::TaskRecord,
    store::TaskRecordStore,
    tools::task::{
        plan_review_contract::extract_plan_paths,
        spawn_policy::{SpawnPolicyDeps, SpawnPolicyVerdict, evaluate_spawn_policy_in},
    },
    workpool::{
        ports::{
            WorkpoolAdmission, WorkpoolAdmissionError, WorkpoolRequest, WorkpoolRequestHandle,
        },
        types::{
            WorkpoolAgent, WorkpoolCaller, WorkpoolEvent, WorkpoolEventKind, WorkpoolItem,
            WorkpoolRecord, WorkpoolSpec, WorkpoolWorker,
        },
    },
};
use tokio::sync::watch;

use crate::{runtime_context::SharedSpawnPolicy, skill_invocation_tracker::SkillInvocationTracker};

pub fn create_workpool_admission(
    manager: Arc<TaskManager>,
) -> Arc<dyn WorkpoolAdmission + Send + Sync> {
    Arc::new(senpi_task::manager::workpool_admission::ManagerWorkpoolAdmission::new(manager))
}

/// Composes the admission a workpool engine of this task engine dispatches through. The tracker
/// the task component published on the runtime is copied here once, so the admission never reads
/// the runtime again and a recovery that runs right after composition already answers to it.
pub fn from_engine(engine: &crate::engine::TaskEngine) -> Arc<dyn WorkpoolAdmission + Send + Sync> {
    let admission = create_workpool_admission(engine.manager.clone());
    let tracker = engine
        .runtime
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .tracker();
    match tracker {
        Some(tracker) => Arc::new(SpawnPolicyAdmission::with_tracker(admission, tracker)),
        None => admission,
    }
}

pub fn create_workpool_engine(
    engine: &crate::engine::TaskEngine,
) -> senpi_task::workpool::engine::WorkpoolEngine {
    senpi_task::workpool::engine::WorkpoolEngine::new(engine.store.state_dir(), from_engine(engine))
}

fn needs_cwd(subagent_type: &str) -> bool {
    interaction_policy_for_agent(subagent_type).is_some()
}

fn reads_session_state(subagent_type: &str) -> bool {
    invocation_condition_for_agent(subagent_type).is_some() || needs_cwd(subagent_type)
}

/// Applies the spawn policy to a pool's subagent the way the task tool applies it to a spawn: the
/// explicit plan path of a plan-review prompt resolves against `cwd`, a denial refuses the pool
/// and a forced prompt replaces the requested one. Category agents carry no spawn policy.
pub fn enforce_spawn_policy(
    policy: &dyn SpawnPolicyDeps,
    agent: &WorkpoolAgent,
    parent_session_id: &str,
    cwd: &str,
) -> Result<WorkpoolAgent, WorkpoolAdmissionError> {
    let WorkpoolAgent::SubagentType {
        prompt,
        subagent_type,
        ..
    } = agent
    else {
        return Ok(agent.clone());
    };
    let subagent_type = subagent_type.trim();
    if cwd.is_empty() && needs_cwd(subagent_type) {
        return Err(WorkpoolAdmissionError(
            "Pool working directory is missing.".into(),
        ));
    }
    match evaluate_spawn_policy_in(
        policy,
        subagent_type,
        prompt,
        parent_session_id,
        Path::new(cwd),
    ) {
        SpawnPolicyVerdict::Allow => Ok(agent.clone()),
        SpawnPolicyVerdict::Deny { message } => Err(WorkpoolAdmissionError(message)),
        SpawnPolicyVerdict::Force { prompt: forced } => {
            let mut enforced = agent.clone();
            if let WorkpoolAgent::SubagentType { prompt, .. } = &mut enforced {
                *prompt = forced;
            }
            Ok(enforced)
        }
    }
}

/// The stored agent was enforced when its pool was created. Dispatch asks the policy again: a
/// denial refuses the turn, and a forced prompt is accepted only when it names the same
/// canonical plan file as the stored one, so a plan that was removed, swapped or linked out of
/// the project cannot be reviewed under a prompt that no longer matches it.
fn recheck_stored_agent(
    policy: &dyn SpawnPolicyDeps,
    agent: &WorkpoolAgent,
    parent_session_id: &str,
    cwd: &str,
) -> Result<(), WorkpoolAdmissionError> {
    let enforced = enforce_spawn_policy(policy, agent, parent_session_id, cwd)?;
    let (
        WorkpoolAgent::SubagentType { prompt: stored, .. },
        WorkpoolAgent::SubagentType { prompt: forced, .. },
    ) = (agent, &enforced)
    else {
        return Ok(());
    };
    if stored == forced || plan_files_match(stored, forced, Path::new(cwd)) {
        return Ok(());
    }
    Err(WorkpoolAdmissionError(
        "Pool agent no longer satisfies its spawn policy: the plan it names is not the plan the policy resolves."
            .into(),
    ))
}

fn plan_files_match(stored: &str, forced: &str, cwd: &Path) -> bool {
    let (Some(stored), Some(forced)) = (sole_plan_path(stored), sole_plan_path(forced)) else {
        return false;
    };
    match (
        std::fs::canonicalize(cwd.join(stored)),
        std::fs::canonicalize(cwd.join(forced)),
    ) {
        (Ok(stored), Ok(forced)) => stored == forced,
        _ => false,
    }
}

fn sole_plan_path(prompt: &str) -> Option<String> {
    let mut paths = extract_plan_paths(prompt);
    if paths.len() == 1 { paths.pop() } else { None }
}

/// `tools/workpool.ts` `setSpawnPolicy` (#10837): a pool's subagent answers to the spawn policy in
/// the working directory of the pool, for every turn it dispatches, resumed ones included.
pub struct SpawnPolicyAdmission {
    inner: Arc<dyn WorkpoolAdmission + Send + Sync>,
    policy: SharedSpawnPolicy,
    session_state: Option<Arc<SkillInvocationTracker>>,
}

impl SpawnPolicyAdmission {
    pub fn new(inner: Arc<dyn WorkpoolAdmission + Send + Sync>, policy: SharedSpawnPolicy) -> Self {
        Self {
            inner,
            policy,
            session_state: None,
        }
    }

    /// The tracker is the policy, and turns of pools whose agent reads its session state wait
    /// until the tracker has replayed that session.
    pub fn with_tracker(
        inner: Arc<dyn WorkpoolAdmission + Send + Sync>,
        tracker: Arc<SkillInvocationTracker>,
    ) -> Self {
        Self {
            inner,
            policy: tracker.clone(),
            session_state: Some(tracker),
        }
    }

    fn awaiting_replay(&self, pool: &WorkpoolRecord) -> bool {
        let Some(tracker) = &self.session_state else {
            return false;
        };
        let WorkpoolAgent::SubagentType { subagent_type, .. } = &pool.agent else {
            return false;
        };
        reads_session_state(subagent_type) && !tracker.has_replayed(&pool.parent_session_id)
    }
}

struct PolicyRequest {
    inner: Box<dyn WorkpoolRequest>,
    policy: SharedSpawnPolicy,
}

impl WorkpoolRequest for PolicyRequest {
    fn pool(&self) -> &WorkpoolRecord {
        self.inner.pool()
    }
    fn item(&self) -> &WorkpoolItem {
        self.inner.item()
    }
    fn worker(&self) -> Option<&WorkpoolWorker> {
        self.inner.worker()
    }
    fn current(&self) -> bool {
        self.inner.current()
    }
    fn authorize(&self) -> Result<(), WorkpoolAdmissionError> {
        let pool = self.inner.pool();
        recheck_stored_agent(
            self.policy.as_ref(),
            &pool.agent,
            &pool.parent_session_id,
            pool.worker_spec.start.cwd.as_deref().unwrap_or_default(),
        )?;
        self.inner.authorize()
    }
    fn bind(&mut self, task_id: &str, epoch: u32) -> bool {
        self.inner.bind(task_id, epoch)
    }
    fn event(&self, event: WorkpoolEvent) {
        self.inner.event(event)
    }
    fn resume_credential(&self) -> Option<ResumeCredential> {
        self.inner.resume_credential()
    }
}

impl WorkpoolAdmission for SpawnPolicyAdmission {
    fn tasks(&self) -> &TaskRecordStore {
        self.inner.tasks()
    }
    fn bind_pool_kernel_tools(
        &self,
        pool_id: &str,
        tools: Vec<ChildToolRef>,
    ) -> Result<(), WorkpoolAdmissionError> {
        self.inner.bind_pool_kernel_tools(pool_id, tools)
    }
    fn unbind_pool_kernel_tools(&self, pool_id: &str) {
        self.inner.unbind_pool_kernel_tools(pool_id)
    }
    fn resolve(
        &self,
        caller: &WorkpoolCaller,
        agent: &WorkpoolAgent,
    ) -> Result<WorkpoolSpec, WorkpoolAdmissionError> {
        self.inner.resolve(caller, agent)
    }
    fn authorize_spawn(
        &self,
        agent: &WorkpoolAgent,
        parent_session_id: &str,
    ) -> Result<(), WorkpoolAdmissionError> {
        self.inner.authorize_spawn(agent, parent_session_id)
    }
    fn spawn_policy(&self) -> Option<SharedSpawnPolicy> {
        Some(self.policy.clone())
    }
    fn has_free_slot(&self, model: &str) -> bool {
        self.inner.has_free_slot(model)
    }
    fn local_child_slots(
        &self,
        parent_session_id: &str,
        pending: &[Option<String>],
    ) -> Option<usize> {
        self.inner.local_child_slots(parent_session_id, pending)
    }
    /// A recovered pool can reach dispatch before the tracker has replayed its session, when the
    /// state the policy reads is still empty. Holding the turn leaves the item queued; the
    /// session's attach after the replay schedules the pool again and the policy then decides on
    /// the restored state instead of failing the item for good.
    fn request(&self, input: Box<dyn WorkpoolRequest>) -> WorkpoolRequestHandle {
        let pool = input.pool();
        if self.awaiting_replay(pool) {
            input.event(WorkpoolEvent {
                pool_id: pool.pool_id.clone(),
                kind: WorkpoolEventKind::Waiting,
                item_id: Some(input.item().item_id.clone()),
                task_id: None,
                run_epoch: None,
                error: None,
            });
            return WorkpoolRequestHandle::held(HeldStart {
                kind: HELD_START_KIND,
                pause_seq: 0,
                root_session_id: pool.root_session_id.clone(),
                task_id: String::new(),
            });
        }
        self.inner.request(Box::new(PolicyRequest {
            inner: input,
            policy: self.policy.clone(),
        }))
    }
    fn delivery_held(&self, root_session_id: &str) -> bool {
        self.inner.delivery_held(root_session_id)
    }
    fn drain(&self) {
        self.inner.drain()
    }
    fn get(&self, task_id: &str) -> Option<TaskRecord> {
        self.inner.get(task_id)
    }
    fn task_run_epoch(&self, task_id: &str) -> Option<u32> {
        self.inner.task_run_epoch(task_id)
    }
    fn pending(&self, task_id: &str) -> bool {
        self.inner.pending(task_id)
    }
    fn cancel<'a>(
        &'a self,
        task_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), WorkpoolAdmissionError>> + Send + 'a>> {
        self.inner.cancel(task_id)
    }
    fn wait_for<'a>(
        &'a self,
        task_id: &'a str,
        cancel: &'a mut watch::Receiver<bool>,
    ) -> Pin<Box<dyn Future<Output = Result<TaskRecord, WorkpoolAdmissionError>> + Send + 'a>> {
        self.inner.wait_for(task_id, cancel)
    }
}
