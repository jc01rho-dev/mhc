//! The in-process runner (`runners/in-process.ts`).

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::Arc;

use serde_json::Value;

use crate::child_model_scope::{
    AllowedProvidersGetter, ChildModelScopeRegistry, ChildScopedModel, child_model_scope,
    refuse_unlisted_child_model,
};
use crate::host::HostError;
use crate::runners::in_process::child_handle::{
    ChildCompletionPolicy, ChildSession, InProcessChildHandle, RunnerFailureKind,
};
use crate::runners::in_process::child_loader::{
    ChildResourceLoaderOptions, create_child_resource_loader,
};
use crate::runners::in_process::child_options::{
    ChildSessionOptions, HostHandle, build_child_session_options, create_child_session_manager,
    require_child_session_dir, resolve_member_scoped_tool_names,
};
use crate::runners::in_process::runner_error::RunnerError;
use crate::runners::in_process::runtime_fallback_settings::ChildRetryOverride;
use crate::runners::in_process::session_manager::ChildSessionManager;
use crate::runners::in_process::shared_tool_filter::ChildToolRef;
use crate::runners::in_process::subagent_prompt::{SubagentPromptInput, build_subagent_prompt};
use crate::state::ResolvedModelRecord;

pub const DEFAULT_MAX_CHILD_DEPTH: u32 = 4;

/// How a child's `prompt` is delivered (`ChildSpec.promptEnvelope` in `runners/in-process.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildPromptEnvelope {
    /// `"subagent"`: wrap `prompt` in the task ancestry envelope. The default.
    Subagent,
    /// `"bare"`: deliver `prompt` VERBATIM as the initial user message.
    Bare,
}

#[derive(Clone, Default)]
pub struct ChildSpec {
    pub task_id: String,
    pub cwd: String,
    pub workpool_run_epoch: Option<u32>,
    pub state_dir: String,
    pub workpool_state_dir: Option<String>,
    /// Mandatory in practice; `None` models a legacy persisted spec.
    pub session_dir: Option<String>,
    /// A background child that keeps no transcript (senpi#8850): it runs on an in-memory session,
    /// so it leaves no session record of its own. Such a child is never revived. `false` keeps the
    /// persisted session every existing caller uses (`ChildSpec.ephemeralSession`).
    pub ephemeral_session: bool,
    pub agent_dir: Option<String>,
    pub auth_storage: Option<HostHandle>,
    pub model_registry: Option<HostHandle>,
    pub model_scope_source: Option<Arc<dyn ChildModelScopeRegistry>>,
    pub model_runtime: Option<HostHandle>,
    pub model: Option<HostHandle>,
    pub thinking_level: Option<String>,
    pub selected_model: Option<String>,
    pub requested_model: Option<ResolvedModelRecord>,
    pub fallback_models: Option<Vec<ResolvedModelRecord>>,
    pub resolved_model: Option<ResolvedModelRecord>,
    /// Same-model retry budget merged over the engine defaults; `None` keeps the engine default for
    /// every existing caller (`ChildSpec.retry` in `runners/in-process.ts`).
    pub retry: Option<ChildRetryOverride>,
    pub tool_allowlist: Option<Vec<String>>,
    pub tool_denylist: Option<Vec<String>>,
    pub member_scoped_tool_names: Option<Vec<String>>,
    pub member_scoped_tools: Option<Vec<ChildToolRef>>,
    pub depth: u32,
    pub parent_session_id: String,
    pub root_session_id: String,
    pub agent_type: Option<String>,
    pub instructions: Option<String>,
    pub prompt: String,
    /// System prompt that REPLACES the engine default for this child: the minimal child loader
    /// returns it from `getSystemPrompt()`, so the host uses it INSTEAD of its dynamic default.
    /// Absent keeps the engine default for every existing caller (`ChildSpec.systemPrompt` in
    /// `runners/in-process.ts`).
    pub system_prompt: Option<String>,
    /// How `prompt` is delivered. `None` and `Subagent` both wrap it in the task ancestry envelope
    /// (`build_subagent_prompt`); `Bare` passes it VERBATIM as the initial user message - for
    /// children whose prompt is a self-contained data block that must not be prefixed with
    /// "You are running as an omo senpi-task child" lines (`ChildSpec.promptEnvelope` in
    /// `runners/in-process.ts`).
    pub prompt_envelope: Option<ChildPromptEnvelope>,
    /// How the settled turn is judged: `None` and `FinalText` require assistant text (the default);
    /// `Turn` accepts any normally settled turn, even with no assistant text
    /// (`ChildSpec.completion` in `runners/in-process.ts`).
    pub completion: Option<ChildCompletionPolicy>,
}

/// The host's `createAgentSession`; senpi-task never links the host, so the caller supplies it.
pub type CreateChildSession =
    Arc<dyn Fn(ChildSessionOptions) -> Result<Arc<dyn ChildSession>, HostError> + Send + Sync>;

pub struct InProcessRunnerOptions {
    pub shared_parent_tools: Vec<ChildToolRef>,
    pub ui_only_tool_names: Vec<String>,
    pub max_depth: Option<u32>,
    pub create_session: CreateChildSession,
    pub allowed_providers: Option<AllowedProvidersGetter>,
}

pub struct StagedChild {
    pub handle: Arc<InProcessChildHandle>,
    pub prompt: String,
}
impl StagedChild {
    pub fn begin(self) -> Result<Arc<InProcessChildHandle>, RunnerError> {
        InProcessRunner::begin_staged(self.handle, self.prompt)
    }
}

pub struct InProcessRunner {
    shared_parent_tools: Vec<ChildToolRef>,
    ui_only_tool_names: Vec<String>,
    max_depth: u32,
    create_session: CreateChildSession,
    allowed_providers: Option<AllowedProvidersGetter>,
    engine_refuses_provider_requests: Option<crate::provider_request_gate::EngineRefusalProbe>,
}

impl InProcessRunner {
    pub fn new(options: InProcessRunnerOptions) -> Self {
        Self {
            shared_parent_tools: options.shared_parent_tools,
            ui_only_tool_names: options.ui_only_tool_names,
            max_depth: options.max_depth.unwrap_or(DEFAULT_MAX_CHILD_DEPTH),
            create_session: options.create_session,
            allowed_providers: options.allowed_providers,
            engine_refuses_provider_requests: None,
        }
    }

    pub fn with_engine_refuses_provider_requests(
        mut self,
        probe: crate::provider_request_gate::EngineRefusalProbe,
    ) -> Self {
        self.engine_refuses_provider_requests = Some(probe);
        self
    }

    pub fn start_staged(&self, spec: &ChildSpec) -> Result<StagedChild, RunnerError> {
        let (handle, prompt) = self.create(spec)?;
        Ok(StagedChild { handle, prompt })
    }

    pub fn start(&self, spec: &ChildSpec) -> Result<Arc<InProcessChildHandle>, RunnerError> {
        let staged = self.start_staged(spec)?;
        staged.begin()
    }

    fn begin_staged(
        handle: Arc<InProcessChildHandle>,
        prompt: String,
    ) -> Result<Arc<InProcessChildHandle>, RunnerError> {
        handle.follow_up_turn(&prompt).map_err(|error| {
            RunnerError::caused_by(
                RunnerFailureKind::ChildPromptFailed,
                error.message.clone(),
                error,
            )
        })?;
        Ok(handle)
    }

    /// Construct and subscribe the session without starting the first model turn.
    pub fn create(
        &self,
        spec: &ChildSpec,
    ) -> Result<(Arc<InProcessChildHandle>, String), RunnerError> {
        if spec.depth > self.max_depth {
            return Err(RunnerError::new(
                RunnerFailureKind::DepthExceeded,
                format!(
                    "Child depth {} exceeds max depth {}.",
                    spec.depth, self.max_depth
                ),
            ));
        }
        let allowed = self.allowed_providers.as_ref().and_then(|getter| getter());
        crate::provider_request_gate::refuse_child_when_engine_cannot_enforce(
            allowed.as_deref(),
            self.engine_refuses_provider_requests.as_ref(),
        )?;
        let session_dir = require_child_session_dir(spec)?;
        // Refused before the session file exists, so a refusal leaves nothing on disk.
        let (allowed_spec, scoped_models) = self.allowed_child(spec)?;
        let spec = &allowed_spec;
        let create_failed = |error: HostError| {
            RunnerError::caused_by(
                RunnerFailureKind::SessionCreateFailed,
                format!(
                    "Failed to create in-process child session: {}",
                    error.message
                ),
                error,
            )
        };
        let spawned_by = crate::runners::child_ancestry::SpawnedBy {
            parent_session_id: spec.parent_session_id.clone(),
            root_session_id: spec.root_session_id.clone(),
            task_id: spec.task_id.clone(),
        };
        let mut session_manager = create_child_session_manager(spec, session_dir, Some(spawned_by))
            .map_err(|error| {
                create_failed(HostError {
                    message: error.to_string(),
                })
            })?;
        if self.allowed_providers.is_some() {
            session_manager = session_manager.with_provider_request_gate(
                create_child_resource_loader(ChildResourceLoaderOptions {
                    allowed_providers: self.allowed_providers.clone(),
                    engine_refuses_provider_requests: self.engine_refuses_provider_requests.clone(),
                    ..Default::default()
                }),
            );
        }
        let options = build_child_session_options(
            spec,
            session_manager,
            &self.shared_parent_tools,
            &self.ui_only_tool_names,
            scoped_models,
        )?;
        let session = (self.create_session)(options).map_err(create_failed)?;
        if let Err(error) = super::pin_check::assert_pinned_model_honoured(spec, session.as_ref()) {
            // A failed shutdown of a refused session is its own failure (#11104): reporting it as
            // model_unavailable made the Kibitzer ladder blame and skip an innocent model.
            return Err(
                match super::child_handle::dispose_rejected_session(session.as_ref()) {
                    Ok(()) => error,
                    Err(shutdown) => RunnerError::new(
                        RunnerFailureKind::SessionTeardownFailed,
                        format!(
                            "{}; shutting down its session failed: {shutdown}",
                            error.failure.message
                        ),
                    ),
                },
            );
        }
        // `"bare"` is the opt-out from the subagent ancestry wrapper: the spec's prompt is the whole
        // user message, byte-identical. Every other value (including absent) wraps it, which is what
        // all existing callers rely on.
        let prompt_text = match spec.prompt_envelope {
            Some(ChildPromptEnvelope::Bare) => spec.prompt.clone(),
            Some(ChildPromptEnvelope::Subagent) | None => {
                build_subagent_prompt(&SubagentPromptInput {
                    task_id: &spec.task_id,
                    parent_session_id: &spec.parent_session_id,
                    root_session_id: &spec.root_session_id,
                    depth: spec.depth,
                    agent_type: spec.agent_type.as_deref(),
                    instructions: spec.instructions.as_deref(),
                    prompt: &spec.prompt,
                })
            }
        };
        Ok((
            InProcessChildHandle::create_staged_child_handle(
                &spec.task_id,
                session,
                spec.completion.unwrap_or_default(),
            ),
            prompt_text,
        ))
    }

    /// The live `task.allowedProviders` over a child (omo#16403 / #16715): its fixed model must
    /// route to a listed provider, unlisted fallbacks are dropped, and it gets its model scope.
    fn allowed_child(
        &self,
        spec: &ChildSpec,
    ) -> Result<(ChildSpec, Option<Vec<ChildScopedModel>>), RunnerError> {
        let allowed = self.allowed_providers.as_ref().and_then(|getter| getter());
        let Some(allowed) = allowed.as_deref() else {
            return Ok((spec.clone(), None));
        };
        refuse_unlisted_child_model(&spec.task_id, spec.selected_model.as_deref(), Some(allowed))?;
        let scoped_models = child_model_scope(spec.model_scope_source.as_deref(), Some(allowed))?;
        let fallback_models = spec.fallback_models.as_ref().map(|chain| {
            chain
                .iter()
                .filter(|model| {
                    omo_config_core::is_provider_allowed(
                        &format!("{}/{}", model.provider, model.model_id),
                        Some(allowed),
                    )
                })
                .cloned()
                .collect()
        });
        Ok((
            ChildSpec {
                fallback_models,
                ..spec.clone()
            },
            scoped_models,
        ))
    }

    pub fn resume(
        &self,
        spec: &ChildSpec,
        session_path: &Path,
    ) -> Result<Arc<InProcessChildHandle>, RunnerError> {
        let allowed = self.allowed_providers.as_ref().and_then(|getter| getter());
        crate::provider_request_gate::refuse_child_when_engine_cannot_enforce(
            allowed.as_deref(),
            self.engine_refuses_provider_requests.as_ref(),
        )?;
        let member_scoped_tools = resolve_member_scoped_tool_names(
            spec.member_scoped_tool_names.as_deref().unwrap_or_default(),
            &self.shared_parent_tools,
        )?;
        assert_usable_session_file(session_path)?;
        let session_dir = require_child_session_dir(spec)?;
        let (spec, scoped_models) = self.allowed_child(&ChildSpec {
            member_scoped_tools: Some(member_scoped_tools),
            ..spec.clone()
        })?;
        let mut session_manager = ChildSessionManager::open(session_path, session_dir, &spec.cwd);
        if self.allowed_providers.is_some() {
            session_manager = session_manager.with_provider_request_gate(
                create_child_resource_loader(ChildResourceLoaderOptions {
                    allowed_providers: self.allowed_providers.clone(),
                    engine_refuses_provider_requests: self.engine_refuses_provider_requests.clone(),
                    ..Default::default()
                }),
            );
        }
        let options = build_child_session_options(
            &spec,
            session_manager,
            &self.shared_parent_tools,
            &self.ui_only_tool_names,
            scoped_models,
        )?;
        let session = (self.create_session)(options).map_err(|error| {
            RunnerError::caused_by(
                RunnerFailureKind::SessionUnavailable,
                format!(
                    "Failed to resume in-process child session: {}",
                    error.message
                ),
                error,
            )
        })?;
        // omo#10487: the file's own lifecycle records decide whether its last answer was a held note.
        let evidence = crate::manager::interrupted_turn::session_tail_work_evidence(session_path);
        Ok(InProcessChildHandle::restored_with_evidence(
            &spec.task_id,
            session,
            spec.completion.unwrap_or_default(),
            evidence,
        ))
    }
}

fn is_session_header(entry: &Value) -> bool {
    entry.get("type").and_then(Value::as_str) == Some("session")
        && entry.get("id").is_some_and(Value::is_string)
}

/// The first parseable line must be a session header; unparseable lines are skipped.
fn assert_usable_session_file(session_path: &Path) -> Result<(), RunnerError> {
    let unreadable = |error: std::io::Error| {
        RunnerError::caused_by(
            RunnerFailureKind::SessionUnavailable,
            format!(
                "Child session file is unreadable: {}",
                session_path.display()
            ),
            HostError {
                message: error.to_string(),
            },
        )
    };
    // Stream lines: only the first parseable entry matters, so a long transcript is not
    // read into memory whole.
    let reader = BufReader::new(fs::File::open(session_path).map_err(unreadable)?);
    let mut first_entry = None;
    for line in reader.lines() {
        let line = line.map_err(unreadable)?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(entry) = serde_json::from_str::<Value>(line) {
            first_entry = Some(entry);
            break;
        }
    }
    match first_entry {
        Some(entry) if is_session_header(&entry) => Ok(()),
        _ => Err(RunnerError::new(
            RunnerFailureKind::SessionUnavailable,
            format!(
                "Child session file has no session header: {}",
                session_path.display()
            ),
        )),
    }
}
