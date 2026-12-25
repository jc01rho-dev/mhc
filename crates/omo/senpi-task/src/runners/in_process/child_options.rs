//! Child session option assembly (`runners/in-process/child-options.ts`).

use std::any::Any;
use std::sync::Arc;

use crate::agents::curated_readonly_agent_names;
use crate::child_model_scope::ChildScopedModel;
use crate::runners::in_process::child_handle::RunnerFailureKind;
use crate::runners::in_process::curated_readonly_bash::CuratedReadonlyBashTool;
use crate::runners::in_process::runner::ChildSpec;
use crate::runners::in_process::runner_error::RunnerError;
use crate::runners::in_process::runtime_fallback_settings::{
    RetryFallbackSettings, create_runtime_fallback_settings,
};
use crate::runners::in_process::session_manager::ChildSessionManager;
use crate::runners::in_process::shared_tool_filter::{
    ChildToolRef, is_provider_safe_tool_name, merge_child_custom_tools,
};

/// An opaque host object (auth storage, model registry, model runtime, model) passed through
/// to the host untouched; identity is preserved.
pub type HostHandle = Arc<dyn Any + Send + Sync>;

/// The host's minimal extension-free resource loader (`createChildResourceLoader`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildResourceLoader {
    Minimal,
}

impl ChildResourceLoader {
    pub fn extension_count(self) -> usize {
        match self {
            Self::Minimal => 0,
        }
    }
}

/// The host's `CreateAgentSessionOptions` subset the runner fills.
#[derive(Clone)]
pub struct ChildSessionOptions {
    pub cwd: String,
    pub session_manager: Arc<ChildSessionManager>,
    pub workpool_identity: Option<WorkpoolChildIdentity>,
    pub resource_loader: ChildResourceLoader,
    /// The minimal child loader's `getSystemPrompt()` value; `None` leaves the host's own default
    /// in place. Set from `ChildSpec.system_prompt` (upstream passes `systemPrompt` into
    /// `createChildResourceLoader`).
    pub system_prompt: Option<String>,
    pub custom_tools: Vec<ChildToolRef>,
    pub agent_dir: Option<String>,
    pub auth_storage: Option<HostHandle>,
    pub model_registry: Option<HostHandle>,
    pub model_runtime: Option<HostHandle>,
    pub model: Option<HostHandle>,
    pub thinking_level: Option<String>,
    pub scoped_models: Option<Vec<ChildScopedModel>>,
    pub settings: RetryFallbackSettings,
    /// The allowlist; `tools` alone does not deny.
    pub tools: Option<Vec<String>>,
    /// The denylist on the host's real deny field.
    pub exclude_tools: Option<Vec<String>>,
}

impl ChildSessionOptions {
    pub fn before_provider_request_gate(
        &self,
    ) -> Option<&crate::runners::in_process::child_loader::ChildResourceLoaderConfig> {
        self.session_manager.provider_request_gate()
    }

    pub fn check_before_provider_request(
        &self,
        model: Option<crate::provider_request_gate::ProviderRequestModel<'_>>,
    ) -> Result<(), crate::provider_request_gate::ProviderRequestGateError> {
        match self.session_manager.provider_request_gate() {
            Some(gate) => gate.check_before_provider_request(model),
            None => Ok(()),
        }
    }

    pub fn check_before_provider_request_with_abort(
        &self,
        model: Option<crate::provider_request_gate::ProviderRequestModel<'_>>,
        on_abort_turn: Option<&dyn Fn()>,
    ) -> Result<(), crate::provider_request_gate::ProviderRequestGateError> {
        match self.session_manager.provider_request_gate() {
            Some(gate) => gate.check_before_provider_request_with_abort(model, on_abort_turn),
            None => Ok(()),
        }
    }

    pub fn check_session_before_compact(
        &self,
    ) -> Option<crate::provider_request_gate::CompactionCancellation> {
        self.session_manager
            .provider_request_gate()
            .and_then(
                crate::runners::in_process::child_loader::ChildResourceLoaderConfig::check_session_before_compact,
            )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkpoolChildIdentity {
    pub task_id: String,
    pub state_dir: String,
    pub run_epoch: u32,
}

/// Without a session dir the transcript would land outside `stateDir/children/<taskId>/`,
/// so a legacy spec fails typed instead of falling back to a default location.
pub fn require_child_session_dir(spec: &ChildSpec) -> Result<&str, RunnerError> {
    spec.session_dir
        .as_deref()
        .filter(|dir| !dir.is_empty())
        .ok_or_else(|| {
            RunnerError::new(
                RunnerFailureKind::SessionCreateFailed,
                format!(
                    "Child {} has no sessionDir; refusing to fall back to a default session location.",
                    spec.task_id
                ),
            )
        })
}

/// A start's session: persisted under the child's own dir, or in memory for an ephemeral child
/// (senpi#8850).
pub fn create_child_session_manager(
    spec: &ChildSpec,
    session_dir: &str,
    spawned_by: Option<crate::runners::child_ancestry::SpawnedBy>,
) -> std::io::Result<ChildSessionManager> {
    if spec.ephemeral_session {
        Ok(ChildSessionManager::in_memory(&spec.cwd))
    } else {
        ChildSessionManager::create_with_spawned_by(&spec.cwd, session_dir, spawned_by)
    }
}

/// Re-resolve persisted member-scoped tool names against the raw live shared tools; a
/// duplicate, missing, or ambiguous name is a typed `tools_unavailable` failure.
pub fn resolve_member_scoped_tool_names(
    names: &[String],
    shared_parent_tools: &[ChildToolRef],
) -> Result<Vec<ChildToolRef>, RunnerError> {
    let mut resolved: Vec<ChildToolRef> = Vec::new();
    for (index, name) in names.iter().enumerate() {
        if names[..index].contains(name) {
            return Err(RunnerError::new(
                RunnerFailureKind::ToolsUnavailable,
                format!("Member-scoped tool name \"{name}\" is duplicated in the persisted spec."),
            ));
        }
        let matches: Vec<&ChildToolRef> = shared_parent_tools
            .iter()
            .filter(|tool| tool.name() == name)
            .collect();
        match matches.as_slice() {
            [tool] => resolved.push(Arc::clone(tool)),
            [] => {
                return Err(RunnerError::new(
                    RunnerFailureKind::ToolsUnavailable,
                    format!(
                        "Member-scoped tool \"{name}\" is not available in the live parent tools."
                    ),
                ));
            }
            many => {
                return Err(RunnerError::new(
                    RunnerFailureKind::ToolsUnavailable,
                    format!(
                        "Member-scoped tool \"{name}\" matches {} live parent tools.",
                        many.len()
                    ),
                ));
            }
        }
    }
    Ok(resolved)
}

/// `floor`: a curated read-only agent never gets a tool outside its builtin allowlist, whatever its session's
/// own extensions register. Member-scoped tools are the sanctioned bypass.
fn curated_tool_allowlist(spec: &ChildSpec) -> Vec<String> {
    let floor: Vec<&str> = spec
        .agent_type
        .as_deref()
        .and_then(crate::agents::builtin_agent)
        .and_then(|agent| agent.tools.as_deref())
        .unwrap_or_default()
        .iter()
        .filter(|rule| rule.allow)
        .map(|rule| rule.pattern.as_str())
        .collect();
    let member_scoped = spec.member_scoped_tools.as_deref().unwrap_or_default();
    match &spec.tool_allowlist {
        None => floor
            .into_iter()
            .chain(member_scoped.iter().map(|tool| tool.name()))
            .map(str::to_string)
            .collect(),
        Some(allowed) => allowed
            .iter()
            .filter(|name| {
                floor.contains(&name.as_str())
                    || member_scoped
                        .iter()
                        .any(|tool| tool.name() == name.as_str())
            })
            .cloned()
            .collect(),
    }
}

pub fn build_child_session_options(
    spec: &ChildSpec,
    session_manager: ChildSessionManager,
    shared_parent_tools: &[ChildToolRef],
    ui_only_tool_names: &[String],
    scoped_models: Option<Vec<ChildScopedModel>>,
) -> Result<ChildSessionOptions, RunnerError> {
    let merged = merge_child_custom_tools(
        shared_parent_tools,
        spec.member_scoped_tools.as_deref(),
        ui_only_tool_names,
    );
    let curated = spec
        .agent_type
        .as_deref()
        .is_some_and(|agent| curated_readonly_agent_names().contains(agent));
    let mut custom_tools: Vec<ChildToolRef> = merged
        .into_iter()
        .filter(|tool| is_provider_safe_tool_name(tool.name()))
        .filter(|tool| !curated || tool.name() != CuratedReadonlyBashTool::NAME)
        .collect();
    if curated {
        custom_tools.push(Arc::new(CuratedReadonlyBashTool::new(&spec.cwd, None)));
    }
    let tools = if curated {
        Some(curated_tool_allowlist(spec))
    } else {
        spec.tool_allowlist.clone()
    };
    Ok(ChildSessionOptions {
        cwd: spec.cwd.clone(),
        session_manager: Arc::new(session_manager),
        workpool_identity: spec
            .workpool_run_epoch
            .map(|run_epoch| WorkpoolChildIdentity {
                task_id: spec.task_id.clone(),
                state_dir: spec
                    .workpool_state_dir
                    .clone()
                    .unwrap_or_else(|| spec.state_dir.clone()),
                run_epoch,
            }),
        resource_loader: ChildResourceLoader::Minimal,
        system_prompt: spec.system_prompt.clone(),
        custom_tools,
        agent_dir: spec.agent_dir.clone(),
        auth_storage: spec.auth_storage.clone(),
        model_registry: spec.model_registry.clone(),
        model_runtime: spec.model_runtime.clone(),
        model: spec.model.clone(),
        thinking_level: spec.thinking_level.clone(),
        scoped_models,
        settings: create_runtime_fallback_settings(
            spec.selected_model.as_deref(),
            spec.fallback_models.as_deref(),
            spec.retry.as_ref(),
        ),
        tools,
        exclude_tools: spec.tool_denylist.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // in-process.ts / child-options.ts (senpi#8850): an ephemeral child runs on an in-memory
    // session from its cwd; every other child keeps its persisted session under its own dir.
    #[test]
    fn given_an_ephemeral_child_when_its_session_is_created_then_it_runs_in_memory_from_its_cwd() {
        let dir = tempfile::tempdir().expect("dir");
        let session_dir = dir.path().join("sessions");
        let spec = ChildSpec {
            task_id: "facts-run".into(),
            cwd: dir.path().join("child-work").to_string_lossy().into_owned(),
            session_dir: Some(session_dir.to_string_lossy().into_owned()),
            ephemeral_session: true,
            ..ChildSpec::default()
        };
        let manager = create_child_session_manager(&spec, &session_dir.to_string_lossy(), None)
            .expect("session");
        assert!(!manager.is_persisted());
        assert_eq!(manager.cwd(), spec.cwd);
        manager
            .append_message(&serde_json::json!({"role": "user"}))
            .expect("append");
        assert!(!session_dir.exists());
    }

    #[test]
    fn given_a_regular_child_when_its_session_is_created_then_it_persists_under_its_session_dir() {
        let dir = tempfile::tempdir().expect("dir");
        let session_dir = dir.path().join("sessions");
        let spec = ChildSpec {
            task_id: "task".into(),
            cwd: dir.path().to_string_lossy().into_owned(),
            session_dir: Some(session_dir.to_string_lossy().into_owned()),
            ..ChildSpec::default()
        };
        let manager = create_child_session_manager(&spec, &session_dir.to_string_lossy(), None)
            .expect("session");
        assert!(manager.is_persisted());
        assert_eq!(manager.session_dir(), session_dir.to_string_lossy());
    }
}
