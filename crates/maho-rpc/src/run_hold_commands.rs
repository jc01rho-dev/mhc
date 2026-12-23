use maho_core::agent_session::AgentSession;
use serde_json::{Value, json};

const NOT_TASK_PARENT: &str = "task_parent_required: only the connection that owns this task child may pause or resume it for a run";

pub async fn run_pause_for_run(
    session: &AgentSession,
    command: &Value,
    task_parent: bool,
) -> Result<Value, String> {
    if !task_parent {
        return Err(NOT_TASK_PARENT.into());
    }
    let run =
        serde_json::from_value(command["runRef"].clone()).map_err(|error| error.to_string())?;
    let parent = command["parentSessionId"].as_str().unwrap_or_default();
    let parent_seq = command["parentPauseSeq"]
        .as_u64()
        .or_else(|| command["parentPauseSeq"].as_i64().map(|v| v as u64))
        .unwrap_or_default();
    let result = session.pause_for_run(parent, parent_seq, run).await?;
    match result {
        maho_core::run_holds::InheritResult::Inherited { child_seq } => {
            Ok(json!({"held":true,"childSeq":child_seq}))
        }
        maho_core::run_holds::InheritResult::WrongParent => {
            Err("wrong_parent: this child is paused for another parent session".into())
        }
    }
}

pub async fn run_cancel_for_run(
    session: &AgentSession,
    command: &Value,
    task_parent: bool,
) -> Result<Value, String> {
    if !task_parent {
        return Err("task_parent_required: only the task parent may cancel its run hold".into());
    }
    let run: maho_core::run_holds::RunRef =
        serde_json::from_value(command["runRef"].clone()).map_err(|error| error.to_string())?;
    let parent = command["parentSessionId"].as_str().unwrap_or_default();
    let parent_seq = command["parentPauseSeq"]
        .as_u64()
        .or_else(|| command["parentPauseSeq"].as_i64().map(|v| v as u64))
        .unwrap_or_default();
    let result = session.cancel_for_run(parent, parent_seq, &run).await?;
    use maho_core::run_holds::CancelInheritedResult;
    match result {
        CancelInheritedResult::Released => Ok(json!({"released": true})),
        CancelInheritedResult::WrongParent => {
            Err("wrong_parent: this child is paused for another parent session".into())
        }
        CancelInheritedResult::Stale => Ok(json!({"released": false, "reason": "stale"})),
        CancelInheritedResult::NotHeld => Ok(json!({"released": false, "reason": "not_held"})),
    }
}

pub async fn run_resume_for_run(
    session: &AgentSession,
    command: &Value,
    task_parent: bool,
) -> Result<Value, String> {
    if !task_parent {
        return Err(NOT_TASK_PARENT.into());
    }
    let parent = command["parentSessionId"].as_str().unwrap_or_default();
    let parent_seq = command["parentPauseSeq"]
        .as_u64()
        .or_else(|| command["parentPauseSeq"].as_i64().map(|v| v as u64))
        .unwrap_or_default();
    let cutoff = command["childSeqCutoff"]
        .as_u64()
        .or_else(|| command["childSeqCutoff"].as_i64().map(|v| v as u64))
        .unwrap_or_default();
    let result = session.resume_for_run(parent, parent_seq, cutoff).await?;
    use maho_core::run_holds::ReleaseInheritedResult;
    match result {
        ReleaseInheritedResult::Released { other_hold_live } => {
            Ok(json!({"released":true,"otherHoldLive":other_hold_live}))
        }
        ReleaseInheritedResult::WrongParent => {
            Err("wrong_parent: this child is paused for another parent session".into())
        }
        ReleaseInheritedResult::Stale => Ok(json!({"released":false,"reason":"stale"})),
        ReleaseInheritedResult::NotHeld => Ok(json!({"released":false,"reason":"not_held"})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    async fn test_session() -> (AgentSession, tempfile::TempDir) {
        use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider};
        use maho_core::settings_manager::{InMemorySettingsStorage, SettingsManager};
        let dir = tempfile::tempdir().expect("tempdir");
        let cwd = dir.path().to_string_lossy().into_owned();
        let provider = faux_provider(RegisterFauxProviderOptions {
            api: Some("faux".to_owned()),
            ..Default::default()
        })
        .expect("faux provider");
        let model = provider.get_model(Some("faux-1")).expect("faux-1");
        let credentials = maho_core::auth_storage::AuthStorage::in_memory(Default::default());
        credentials
            .set(&model.provider, Some(json!({"type":"api_key","key":"k"})))
            .expect("cred");
        let mut models = maho_core::model_runtime::ModelRuntime::create_sync(
            maho_core::model_runtime::CreateModelRuntimeOptions {
                models_path: Some(dir.path().join("models.json")),
                auth_path: Some(dir.path().join("auth.json")),
                credentials: Some(Arc::new(credentials)),
                providers: Some(vec![provider.provider.clone()]),
                ..Default::default()
            },
        )
        .expect("models");
        models
            .register_provider(
                &model.provider,
                maho_core::provider_composer::ProviderConfigInput {
                    config: maho_core::model_config_schema::ModelsJsonProvider {
                        api_key: Some("k".into()),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .expect("register provider");
        let session =
            maho_core::sdk::create_agent_session(maho_core::sdk::CreateAgentSessionOptions {
                cwd: Some(cwd.clone()),
                agent_dir: Some(cwd.clone()),
                model_runtime: Some(models),
                model: Some(model),
                session_manager: Some(maho_core::session_manager::SessionManager::in_memory(
                    &cwd, None, None,
                )),
                settings_manager: Some(SettingsManager::from_storage(
                    Box::new(InMemorySettingsStorage::default()),
                    false,
                )),
                no_tools: Some(maho_core::sdk::NoToolsMode::All),
                auto_title_sessions: Some(false),
                ..Default::default()
            })
            .await
            .expect("session")
            .session;
        (session, dir)
    }

    #[tokio::test]
    async fn cancel_for_run_enforces_task_parent_and_maps_outcomes() {
        let (session, _dir) = test_session().await;
        let cmd = json!({
            "type": "cancel_for_run",
            "parentSessionId": "parent",
            "parentPauseSeq": 2,
            "runRef": { "kind": "task", "id": "child" }
        });
        let parsed: crate::rpc_types::RpcCommand =
            serde_json::from_value(cmd.clone()).expect("RpcCommand::CancelForRun deserializes");
        assert!(matches!(
            parsed.body,
            crate::rpc_types::RpcCommandBody::CancelForRun {
                parent_pause_seq: 2,
                ..
            }
        ));

        let denied = run_cancel_for_run(&session, &cmd, false)
            .await
            .expect_err("non-parent must be refused");
        assert!(denied.contains("task_parent_required"), "{denied}");

        assert_eq!(
            run_cancel_for_run(&session, &cmd, true)
                .await
                .expect("not held"),
            json!({"released": false, "reason": "not_held"})
        );

        run_pause_for_run(
            &session,
            &json!({
                "type": "pause_for_run",
                "parentSessionId": "parent",
                "parentPauseSeq": 2,
                "runRef": { "kind": "task", "id": "child" }
            }),
            true,
        )
        .await
        .expect("pause");

        let wrong = run_cancel_for_run(
            &session,
            &json!({
                "type": "cancel_for_run",
                "parentSessionId": "other",
                "parentPauseSeq": 2,
                "runRef": { "kind": "task", "id": "child" }
            }),
            true,
        )
        .await
        .expect_err("wrong parent refused");
        assert!(wrong.contains("wrong_parent"), "{wrong}");

        assert_eq!(
            run_cancel_for_run(
                &session,
                &json!({
                    "type": "cancel_for_run",
                    "parentSessionId": "parent",
                    "parentPauseSeq": 1,
                    "runRef": { "kind": "task", "id": "child" }
                }),
                true,
            )
            .await
            .expect("stale"),
            json!({"released": false, "reason": "stale"})
        );

        assert_eq!(
            run_cancel_for_run(&session, &cmd, true)
                .await
                .expect("released"),
            json!({"released": true})
        );
    }
}
