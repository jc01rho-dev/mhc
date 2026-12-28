//! Port of senpi packages/coding-agent/src/core/skill-read-paths.ts (senpi#6107).
//!
//! The subscription lane advertises a loaded skill whose Claude-form path is missing or selects another copy under a
//! session-scoped opaque `skill://` location. The built-in read's argument preparation turns such a location back into
//! the exact loaded file before validation and before the `tool_call` / permission preflight, so every hook and the
//! filesystem policy judge the real path.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use serde_json::Value;
use sha2::Digest;

use crate::skills::Skill;

pub const SKILL_LOCATION_SCHEME: &str = "skill://";

/// The current session id with the skills it loaded (senpi `sessionManager.getSessionId()` and
/// `resourceLoader.getSkills().skills`); `None` once the session is gone.
pub type SkillReadInventory = Arc<dyn Fn() -> Option<(String, Vec<Skill>)> + Send + Sync>;

/// `skillDisplayRoot`: stable within a session, without disclosing a filesystem root or a session id.
pub fn skill_display_root(root: &str, session_id: &str) -> String {
    let key = sha2::Sha256::digest(serde_json::json!([session_id, root]).to_string().as_bytes());
    format!("{SKILL_LOCATION_SCHEME}{}", hex::encode(key))
}

/// `skillDisplayPath`: `<opaque root of the skill's parent directory>/<skill directory>/<file>`.
pub fn skill_display_path(path: &str, session_id: &str) -> String {
    let directory = dirname(path);
    format!(
        "{}/{}/{}",
        skill_display_root(&dirname(&directory), session_id),
        basename(&directory),
        basename(path)
    )
}

/// node `path.dirname`.
fn dirname(path: &str) -> String {
    match Path::new(path).parent() {
        Some(parent) if parent.as_os_str().is_empty() => ".".to_owned(),
        Some(parent) => parent.to_string_lossy().into_owned(),
        None => path.to_owned(),
    }
}

/// node `path.basename`.
fn basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `prepareSkillReadArguments`: only exact files in this session's loaded skill inventory resolve; this is neither a
/// directory mount nor a general path rewrite. Any other `skill://` path is refused.
pub fn prepare_skill_read_arguments(
    mut args: Value,
    session_id: &str,
    skills: &[Skill],
) -> Result<Value, String> {
    let Some(location) = args
        .get("path")
        .and_then(Value::as_str)
        .filter(|path| path.starts_with(SKILL_LOCATION_SCHEME))
    else {
        return Ok(args);
    };
    let resolved = skills
        .iter()
        .find(|skill| {
            !skill.disable_model_invocation
                && skill_display_path(&skill.file_path, session_id) == location
        })
        .map(|skill| skill.file_path.clone());
    match resolved {
        Some(file_path) => {
            args["path"] = Value::String(file_path);
            Ok(args)
        }
        None => Err("Unknown skill location for this session".to_owned()),
    }
}

/// senpi `bootstrapRuntime`: `baseToolDefinitions.read.prepareArguments = (args) => prepareSkillReadArguments(...)`.
/// The definition's preparation runs on the detached call arguments before schema validation and before the
/// session's `tool_call` and permission preflight.
pub fn attach_skill_read_preparation(
    definitions: &mut BTreeMap<String, maho_tools::ToolDefinition>,
    inventory: SkillReadInventory,
) {
    let Some(read) = definitions.get_mut("read") else {
        return;
    };
    let previous = read.prepare_arguments.clone();
    read.prepare_arguments = Some(Arc::new(move |args| {
        let args = match &previous {
            Some(prepare) => prepare(args)?,
            None => args,
        };
        let is_skill_location = args
            .get("path")
            .and_then(Value::as_str)
            .is_some_and(|path| path.starts_with(SKILL_LOCATION_SCHEME));
        if !is_skill_location {
            return Ok(args);
        }
        let (session_id, skills) = inventory().unwrap_or_default();
        prepare_skill_read_arguments(args, &session_id, &skills)
            .map_err(maho_tools::ToolError::Message)
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn skill(file_path: &str) -> Skill {
        Skill {
            name: "duplicate".into(),
            file_path: file_path.into(),
            ..Default::default()
        }
    }

    #[test]
    fn display_location_is_session_scoped_and_hides_the_root() {
        let path = "/private/agent/skills/team/duplicate/SKILL.md";
        let display = skill_display_path(path, "session-a");
        let root = skill_display_root("/private/agent/skills/team", "session-a");
        assert_eq!(display, format!("{root}/duplicate/SKILL.md"));
        assert!(!display.contains("/private/agent"));
        assert_eq!(root.len(), SKILL_LOCATION_SCHEME.len() + 64);
        assert_ne!(display, skill_display_path(path, "session-b"));
    }

    #[test]
    fn opaque_location_resolves_only_to_an_exact_loaded_skill_file() {
        let skills = [
            skill("/agent/skills/duplicate/SKILL.md"),
            skill("/agent/skills/team/duplicate/SKILL.md"),
        ];
        for loaded in &skills {
            let location = skill_display_path(&loaded.file_path, "s");
            let prepared = prepare_skill_read_arguments(
                serde_json::json!({"path": location, "offset": 3}),
                "s",
                &skills,
            )
            .expect("loaded skill resolves");
            assert_eq!(
                prepared,
                serde_json::json!({"path": loaded.file_path, "offset": 3})
            );
        }
        let sibling = skill_display_path("/agent/skills/duplicate/unadvertised.md", "s");
        let traversal = format!(
            "{}/../../outside",
            skill_display_path(&skills[0].file_path, "s")
        );
        let other_session = skill_display_path(&skills[0].file_path, "other");
        for refused in [
            sibling,
            traversal,
            other_session,
            "skill://anything".to_owned(),
        ] {
            assert_eq!(
                prepare_skill_read_arguments(serde_json::json!({"path": refused}), "s", &skills),
                Err("Unknown skill location for this session".to_owned())
            );
        }
        let mut hidden = skill("/agent/skills/hidden/SKILL.md");
        hidden.disable_model_invocation = true;
        let location = skill_display_path(&hidden.file_path, "s");
        assert!(
            prepare_skill_read_arguments(serde_json::json!({"path": location}), "s", &[hidden])
                .is_err()
        );
        let plain = serde_json::json!({"path": "/etc/hosts"});
        assert_eq!(
            prepare_skill_read_arguments(plain.clone(), "s", &skills),
            Ok(plain)
        );
    }

    fn read_tool(inventory: SkillReadInventory) -> maho_agent::AgentTool {
        let cwd = std::env::temp_dir();
        let mut definitions = maho_tools::index::create_all_tool_definitions(
            &cwd,
            maho_tools::index::ToolsOptions::default(),
        );
        attach_skill_read_preparation(&mut definitions, inventory);
        let read = definitions.remove("read").expect("built-in read");
        maho_tools::tool_definition_wrapper::wrap_tool_definition(read, None, None)
    }

    async fn run_read(
        tool: maho_agent::AgentTool,
        path: &str,
        admitted: Arc<Mutex<Vec<Value>>>,
    ) -> maho_agent::types::AgentToolCallOutcome {
        let before: maho_agent::types::BeforeToolCall = Arc::new(move |context, _| {
            admitted
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(context.args["path"].clone());
            Box::pin(async {
                Some(maho_agent::types::BeforeToolCallResult {
                    block: Some(true),
                    reason: Some("permission-sentinel".into()),
                    ..Default::default()
                })
            })
        });
        let mut arguments = serde_json::Map::new();
        arguments.insert("path".into(), Value::String(path.to_owned()));
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            maho_agent::agent_loop::run_tool_call(
                maho_agent::AgentToolCall {
                    id: "read-skill".into(),
                    name: "read".into(),
                    arguments,
                    ..Default::default()
                },
                maho_agent::agent_loop::RunToolCallOptions {
                    on_stage: None,
                    assistant_message: serde_json::from_value(serde_json::json!({
                        "content": [], "api": "openai-completions", "provider": "test", "model": "test",
                        "usage": maho_ai::types::Usage::default(), "stopReason": "toolUse", "timestamp": 0
                    }))
                    .expect("assistant fixture"),
                    context: Arc::new(maho_agent::AgentContext::default()),
                    tools: vec![tool],
                    before_tool_call: Some(before),
                    after_tool_call: None,
                    signal: None,
                    on_update: None,
                },
            ),
        )
        .await
        .expect("bounded read call")
    }

    #[tokio::test]
    async fn built_in_read_preparation_runs_before_permission_admission() {
        let loaded = skill("/agent/skills/duplicate/SKILL.md");
        let inventory_skills = vec![loaded.clone()];
        let inventory: SkillReadInventory =
            Arc::new(move || Some(("session-a".to_owned(), inventory_skills.clone())));
        let admitted = Arc::new(Mutex::new(Vec::new()));

        let location = skill_display_path(&loaded.file_path, "session-a");
        let outcome = run_read(read_tool(inventory.clone()), &location, admitted.clone()).await;
        assert!(outcome.is_error);
        assert_eq!(
            maho_ai::utils::text::content_text(&outcome.result.content, ""),
            "permission-sentinel"
        );
        assert_eq!(
            *admitted
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec![Value::String(loaded.file_path.clone())]
        );

        let unknown = format!("{}/../../outside", location);
        let outcome = run_read(read_tool(inventory), &unknown, admitted.clone()).await;
        assert!(outcome.is_error);
        assert_eq!(
            maho_ai::utils::text::content_text(&outcome.result.content, ""),
            "Unknown skill location for this session"
        );
        assert_eq!(
            admitted
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn a_departed_session_resolves_no_skill_location() {
        let location = skill_display_path("/agent/skills/duplicate/SKILL.md", "");
        let admitted = Arc::new(Mutex::new(Vec::new()));
        let outcome = run_read(read_tool(Arc::new(|| None)), &location, admitted.clone()).await;
        assert!(outcome.is_error);
        assert!(
            admitted
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
    }
}
