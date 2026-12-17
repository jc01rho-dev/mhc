//! `runners/rpc/model-scope.ts`: apply a per-child process's model scope over its RPC pipe.

use serde_json::{Value, json};

use crate::child_model_scope::{ChildModelScopePort, ChildScopedModel, apply_child_model_scope};
use crate::host::HostError;
use crate::runners::in_process::child_handle::RunnerFailureKind;
use crate::runners::in_process::runner_error::RunnerError;
use crate::runners::rpc::protocol_client::RpcClientPort;
use crate::runners::types::RpcRunnerSpec;

struct ProcessScopePort<'a> {
    client: &'a dyn RpcClientPort,
}

impl ChildModelScopePort for ProcessScopePort<'_> {
    fn set(&self, models: &[ChildScopedModel]) -> Result<(), String> {
        let response = self
            .client
            .send(json!({
                "type": "set_scoped_models",
                "models": models.iter().map(ChildScopedModel::to_wire).collect::<Vec<_>>(),
            }))
            .map_err(|error| error.to_string())?;
        if response.get("success").and_then(Value::as_bool) == Some(true) {
            Ok(())
        } else {
            Err(format!(
                "refused: {}",
                response
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error")
            ))
        }
    }

    fn read(&self) -> Result<Value, String> {
        let response = self
            .client
            .send(json!({ "type": "get_state" }))
            .map_err(|error| error.to_string())?;
        if response.get("success").and_then(Value::as_bool) == Some(true)
            && response.get("command").and_then(Value::as_str) == Some("get_state")
        {
            Ok(response
                .pointer("/data/scopedModels")
                .cloned()
                .unwrap_or(Value::Null))
        } else {
            Err(format!(
                "get_state failed: {}",
                response
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error")
            ))
        }
    }
}

/// A per-child process takes its `task.allowedProviders` scope over its own RPC pipe, after a
/// resumed session is switched in and before its first input.
pub fn apply_process_model_scope(
    client: &dyn RpcClientPort,
    spec: &RpcRunnerSpec,
) -> Result<(), RunnerError> {
    let Some(scope) = spec.scoped_models.as_deref() else {
        return Ok(());
    };
    apply_child_model_scope(&spec.task_id, scope, &ProcessScopePort { client }).map_err(|error| {
        let message = error.to_string();
        RunnerError::caused_by(
            RunnerFailureKind::ModelUnavailable,
            message,
            HostError {
                message: format!("ChildModelScopeNotAppliedError: {error}"),
            },
        )
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::manager::child_handle::Unsubscribe;
    use crate::runners::rpc::protocol_client::{RpcClientError, RpcEventListener, RpcExitListener};
    use crate::runners::types::TerminateOptions;

    struct FakeClient {
        commands: Mutex<Vec<Value>>,
        refuse: bool,
        reported: Value,
    }

    impl RpcClientPort for FakeClient {
        fn pid(&self) -> Option<u32> {
            None
        }
        fn send(&self, command: Value) -> Result<Value, RpcClientError> {
            let kind = command["type"].as_str().unwrap_or_default().to_string();
            self.commands.lock().expect("commands").push(command);
            match kind.as_str() {
                "set_scoped_models" if self.refuse => Ok(json!({
                    "success": false, "error": "not granted",
                })),
                "set_scoped_models" => Ok(json!({ "success": true })),
                "get_state" => Ok(json!({
                    "success": true,
                    "command": "get_state",
                    "data": { "scopedModels": self.reported.clone() },
                })),
                other => Err(RpcClientError::Write {
                    message: format!("unexpected command {other}"),
                }),
            }
        }
        fn on_event(&self, _: RpcEventListener) -> Unsubscribe {
            Box::new(|| {})
        }
        fn on_exit(&self, _: RpcExitListener) -> Unsubscribe {
            Box::new(|| {})
        }
        fn stderr_tail(&self) -> String {
            String::new()
        }
        fn detach(&self) {}
        fn terminate(&self, _: TerminateOptions) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn scope() -> Vec<ChildScopedModel> {
        vec![ChildScopedModel {
            model: json!({ "provider": "opencodex", "id": "gpt-6" }),
        }]
    }

    fn spec(scope: Option<Vec<ChildScopedModel>>) -> RpcRunnerSpec {
        RpcRunnerSpec {
            task_id: "st_scope".to_string(),
            scoped_models: scope,
            ..RpcRunnerSpec::default()
        }
    }

    fn reported(scope: &[ChildScopedModel]) -> Value {
        Value::Array(scope.iter().map(ChildScopedModel::to_wire).collect())
    }

    #[test]
    fn scope_is_sent_and_read_back_before_input_and_refused_or_dropped_fails_closed() {
        let held = scope();
        let client = FakeClient {
            commands: Mutex::new(Vec::new()),
            refuse: false,
            reported: reported(&held),
        };
        apply_process_model_scope(&client, &spec(Some(held.clone()))).expect("applied");
        let commands = client.commands.lock().expect("commands");
        let kinds: Vec<&str> = commands
            .iter()
            .filter_map(|command| command["type"].as_str())
            .collect();
        assert_eq!(kinds, vec!["set_scoped_models", "get_state"]);
        assert_eq!(commands[0]["models"], reported(&held));
        let unset = FakeClient {
            commands: Mutex::new(Vec::new()),
            refuse: false,
            reported: Value::Null,
        };
        apply_process_model_scope(&unset, &spec(None)).expect("no scope");
        assert!(unset.commands.lock().expect("commands").is_empty());
        for (refuse, reported) in [
            (true, reported(&held)),
            (false, Value::Array(Vec::new())),
            (false, Value::Null),
        ] {
            let client = FakeClient {
                commands: Mutex::new(Vec::new()),
                refuse,
                reported,
            };
            let error = apply_process_model_scope(&client, &spec(Some(held.clone())))
                .err()
                .expect("refused");
            assert_eq!(error.kind(), RunnerFailureKind::ModelUnavailable);
        }
    }
}
