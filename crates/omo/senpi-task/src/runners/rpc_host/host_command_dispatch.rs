//! Commands always target the current routing handle (`host-command-dispatch.ts`).
use crate::host::HostError;
use crate::runners::message_text::{MessageTextOptions, slash_text_options};
use serde_json::Value;
pub trait HostRpcClient: Send + Sync {
    fn wait_for_outcome(&self) -> Option<crate::runners::RunnerOutcome> {
        None
    }
    fn transport_lost(&self, _message: String) {}
    fn get_available_models(
        &self,
    ) -> Result<Vec<crate::runners::pinned_model_equivalence::CatalogModelIdentity>, HostError>
    {
        Err(HostError {
            message: "host model catalog unsupported".into(),
        })
    }
    fn command(&self, command: Value) -> Result<(), HostError>;
    fn get_state(&self) -> Result<Value, HostError> {
        Err(HostError {
            message: "host get_state unsupported".into(),
        })
    }
    fn on_event(
        &self,
        listener: crate::manager::child_handle::ManagedChildListener,
    ) -> crate::manager::child_handle::Unsubscribe;
    fn close(&self, _routing_id: &str) -> Result<(), HostError> {
        Err(HostError {
            message: "host close unsupported".into(),
        })
    }
    fn detach(&self, _routing_id: &str) -> Result<(), HostError> {
        Err(HostError {
            message: "host detach unsupported".into(),
        })
    }
    /// `getPendingInputs?`: absent on an engine before senpi#3549 (`Ok(None)`).
    fn get_pending_inputs(
        &self,
        _known_client_message_ids: &[String],
    ) -> Result<Option<Value>, HostError> {
        Ok(None)
    }
    /// `listSessions?({include_workers: true})`: the host's live session ids; `Ok(None)` when
    /// the engine client has no listing.
    fn list_sessions(&self) -> Result<Option<Vec<String>>, HostError> {
        Ok(None)
    }
}
fn apply_text_options(command: &mut Value, options: &MessageTextOptions) {
    if let Some(expand) = options.expand_prompt_templates {
        command["expandPromptTemplates"] = serde_json::json!(expand);
    }
    if options.unknown_command_as_text {
        command["unknownCommandAsText"] = serde_json::json!(true);
    }
}

fn apply_slash_text_options(command: &mut Value) {
    if let Some(options) = command["message"].as_str().and_then(slash_text_options) {
        apply_text_options(command, &options);
    }
}

pub fn dispatch_host_command(
    client: &dyn HostRpcClient,
    routing_id: Option<&str>,
    mut command: Value,
) -> Result<(), HostError> {
    match command["type"].as_str() {
        Some("prompt") => {
            // A prompt that steers or follows up is a parent's message; a task's first prompt carries no
            // streaming behavior and keeps the engine's defaults (skills and saved prompts stay expanded).
            if matches!(
                command["streamingBehavior"].as_str(),
                Some("steer" | "followUp")
            ) {
                apply_slash_text_options(&mut command);
            }
            client.command(command)
        }
        Some("steer") => {
            // A steer cannot be told to read `/text` as text; a prompt that steers can, and it starts or joins a run the same way.
            if let Some(options) = command["message"].as_str().and_then(slash_text_options) {
                command["type"] = serde_json::json!("prompt");
                command["streamingBehavior"] = serde_json::json!("steer");
                apply_text_options(&mut command, &options);
            } else {
                // A steer to a child that runs no turn starts one (omo fa3820adfe).
                command["whenIdle"] = serde_json::json!("start");
            }
            client.command(command)
        }
        Some("followUp") => {
            // A follow-up command cannot be told to read `/text` as text; a prompt that follows up can.
            if let Some(options) = command["message"].as_str().and_then(slash_text_options) {
                command["type"] = serde_json::json!("prompt");
                command["streamingBehavior"] = serde_json::json!("followUp");
                apply_text_options(&mut command, &options);
            }
            client.command(command)
        }
        Some("abort") => client.command(command),
        Some("set_session_context") => {
            if let Some(id) = routing_id {
                command["sessionId"] = serde_json::json!(id);
            }
            client.command(command)
        }
        Some("set_scoped_models") => client.command(command),
        _ => Err(HostError {
            message: format!("unhandled host session command: {command}"),
        }),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    struct Client(std::sync::Mutex<Option<Value>>);
    impl HostRpcClient for Client {
        fn on_event(
            &self,
            _: crate::manager::child_handle::ManagedChildListener,
        ) -> crate::manager::child_handle::Unsubscribe {
            Box::new(|| {})
        }
        fn command(&self, value: Value) -> Result<(), HostError> {
            *self.0.lock().unwrap() = Some(value);
            Ok(())
        }
    }
    #[test]
    fn context_patch_carries_current_routing_id() {
        let client = Client(Default::default());
        dispatch_host_command(
            &client,
            Some("new-route"),
            serde_json::json!({"type":"set_session_context","patch":{"task_status":"completed"}}),
        )
        .unwrap();
        assert_eq!(
            client.0.lock().unwrap().as_ref().unwrap()["sessionId"],
            "new-route"
        );
    }

    #[test]
    fn a_slash_message_is_sent_as_text_for_the_child() {
        // omo 98849868d2: a parent's message never runs a command of the child's own session.
        for behavior in ["followUp", "steer"] {
            let client = Client(Default::default());
            dispatch_host_command(
                &client,
                None,
                serde_json::json!({"type":"prompt","message":"/goal pause","streamingBehavior":behavior}),
            )
            .unwrap();
            let sent = client.0.lock().unwrap().clone().expect("command");
            assert_eq!(sent["type"], "prompt");
            assert_eq!(sent["expandPromptTemplates"], false);
            assert!(sent.get("unknownCommandAsText").is_none());
        }

        // A task's first prompt carries no streaming behavior and keeps the engine's defaults.
        let client = Client(Default::default());
        dispatch_host_command(
            &client,
            None,
            serde_json::json!({"type":"prompt","message":"/skill:ulw-loop"}),
        )
        .unwrap();
        let sent = client.0.lock().unwrap().clone().expect("command");
        assert_eq!(sent["type"], "prompt");
        assert!(sent.get("expandPromptTemplates").is_none());
        assert!(sent.get("unknownCommandAsText").is_none());

        let client = Client(Default::default());
        dispatch_host_command(
            &client,
            None,
            serde_json::json!({"type":"followUp","message":"/goal pause"}),
        )
        .unwrap();
        let sent = client.0.lock().unwrap().clone().expect("command");
        assert_eq!(sent["type"], "prompt");
        assert_eq!(sent["streamingBehavior"], "followUp");
        assert_eq!(sent["expandPromptTemplates"], false);

        let client = Client(Default::default());
        dispatch_host_command(
            &client,
            None,
            serde_json::json!({"type":"steer","message":"/goal pause"}),
        )
        .unwrap();
        let sent = client.0.lock().unwrap().clone().expect("command");
        assert_eq!(sent["type"], "prompt");
        assert_eq!(sent["streamingBehavior"], "steer");
        assert_eq!(sent["expandPromptTemplates"], false);

        let client = Client(Default::default());
        dispatch_host_command(
            &client,
            None,
            serde_json::json!({"type":"steer","message":"/skill:ulw-loop"}),
        )
        .unwrap();
        let sent = client.0.lock().unwrap().clone().expect("command");
        assert_eq!(sent["type"], "prompt");
        assert_eq!(sent["unknownCommandAsText"], true);
        assert!(sent.get("expandPromptTemplates").is_none());

        // Plain text and a task's first prompt keep the engine's defaults.
        let client = Client(Default::default());
        dispatch_host_command(
            &client,
            None,
            serde_json::json!({"type":"steer","message":"plain"}),
        )
        .unwrap();
        let sent = client.0.lock().unwrap().clone().expect("command");
        assert_eq!(sent["type"], "steer");
        assert_eq!(sent["whenIdle"], "start");
        assert!(sent.get("expandPromptTemplates").is_none());
    }

    #[test]
    fn scoped_models_command_reaches_the_client() {
        let client = Client(Default::default());
        dispatch_host_command(
            &client,
            Some("route"),
            serde_json::json!({
                "type": "set_scoped_models",
                "models": [{"model": {"provider": "opencodex", "id": "gpt-6"}}]
            }),
        )
        .unwrap();
        assert_eq!(
            client.0.lock().unwrap().as_ref().unwrap()["type"],
            "set_scoped_models"
        );
    }
}
