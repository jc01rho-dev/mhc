//! senpi#3839: a resumed session restores the selected model's own thinking level, never the level the branch last
//! ran at for another model.
use maho_ai::types::{Model, ModelThinkingLevel, ThinkingSelectionSource};
use maho_core::{
    sdk::{CreateAgentSessionOptions, create_agent_session},
    session_manager::SessionManager,
};

fn faux_model(id: &str) -> Model {
    serde_json::from_value(serde_json::json!({
        "id":id, "name":id, "api":"faux", "provider":"faux",
        "baseUrl":"", "reasoning":true, "input":[], "contextWindow":128000, "maxTokens":4096,
        "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0}
    }))
    .expect("model")
}

async fn resumed_level(
    stored_for_target: Option<&str>,
) -> (ModelThinkingLevel, Option<(ModelThinkingLevel, bool)>) {
    let dir = tempfile::tempdir().expect("isolated session");
    let cwd = dir.path().to_string_lossy().into_owned();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir(&agent_dir).expect("agent directory");
    std::fs::write(
        agent_dir.join("settings.json"),
        r#"{"modelThinkingLevels":{"faux/target":"medium"}}"#,
    )
    .expect("settings");
    let (target, last) = (faux_model("target"), faux_model("last"));
    let mut manager = SessionManager::in_memory(&cwd, None, None);
    manager.append_message(serde_json::json!({"role":"user","content":"resume","timestamp":1}));
    if let Some(level) = stored_for_target {
        manager.append_thinking_level_change_with_context(
            level,
            Some(serde_json::json!({"level":level,"source":"explicit"})),
            None,
            Some(&target),
        );
    }
    manager.append_model_change("faux", "last", None, None);
    manager.append_thinking_level_change_with_context(
        "low",
        Some(serde_json::json!({"level":"low","source":"explicit"})),
        None,
        Some(&last),
    );
    let session = create_agent_session(CreateAgentSessionOptions {
        cwd: Some(cwd),
        agent_dir: Some(agent_dir.to_string_lossy().into_owned()),
        model: Some(target),
        session_manager: Some(manager),
        tools: Some(Vec::new()),
        ..Default::default()
    })
    .await
    .expect("session")
    .session;
    let level = session.thinking_level();
    let selection = session.thinking_selection().map(|selection| {
        (
            selection.level,
            matches!(selection.source, ThinkingSelectionSource::Explicit),
        )
    });
    session.dispose().await;
    (level, selection)
}

/// A journal written before thinking entries carried a model: one untagged "high" entry after the
/// saved model's model_change. The resumed session asks for faux/target, configured at medium.
async fn resumed_untagged_level(
    saved_model: &str,
) -> (ModelThinkingLevel, Option<(ModelThinkingLevel, bool)>) {
    let dir = tempfile::tempdir().expect("isolated session");
    let cwd = dir.path().to_string_lossy().into_owned();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir(&agent_dir).expect("agent directory");
    std::fs::write(
        agent_dir.join("settings.json"),
        r#"{"modelThinkingLevels":{"faux/target":"medium"}}"#,
    )
    .expect("settings");
    let mut manager = SessionManager::in_memory(&cwd, None, None);
    manager.append_message(serde_json::json!({"role":"user","content":"resume","timestamp":1}));
    manager.append_model_change("faux", saved_model, None, None);
    manager.append_thinking_level_change(
        "high",
        Some(serde_json::json!({"level":"high","source":"explicit"})),
    );
    let session = create_agent_session(CreateAgentSessionOptions {
        cwd: Some(cwd),
        agent_dir: Some(agent_dir.to_string_lossy().into_owned()),
        model: Some(faux_model("target")),
        session_manager: Some(manager),
        tools: Some(Vec::new()),
        ..Default::default()
    })
    .await
    .expect("session")
    .session;
    let level = session.thinking_level();
    let selection = session.thinking_selection().map(|selection| {
        (
            selection.level,
            matches!(selection.source, ThinkingSelectionSource::Explicit),
        )
    });
    session.dispose().await;
    (level, selection)
}

#[tokio::test]
async fn resume_restores_the_selected_models_own_level_even_though_the_branch_last_ran_at_low() {
    let (level, selection) = resumed_level(Some("high")).await;
    assert_eq!(level, ModelThinkingLevel::High);
    assert_eq!(selection, Some((ModelThinkingLevel::High, true)));
}

#[tokio::test]
async fn resume_keeps_an_untagged_level_written_for_the_saved_model() {
    // senpi#3839: entries written before thinking entries carried a model keep their projection for
    // the saved model only.
    let (level, selection) = resumed_untagged_level("target").await;
    assert_eq!(level, ModelThinkingLevel::High);
    assert_eq!(selection, Some((ModelThinkingLevel::High, true)));
}

#[tokio::test]
async fn resume_ignores_an_untagged_level_when_another_model_was_saved_last() {
    let (level, selection) = resumed_untagged_level("last").await;
    assert_eq!(level, ModelThinkingLevel::Medium);
    assert_eq!(selection, Some((ModelThinkingLevel::Medium, true)));
}

#[tokio::test]
async fn resume_without_a_remembered_level_uses_the_models_configured_level_not_the_last_models() {
    let (level, selection) = resumed_level(None).await;
    assert_eq!(level, ModelThinkingLevel::Medium);
    assert_eq!(selection, Some((ModelThinkingLevel::Medium, true)));
}
