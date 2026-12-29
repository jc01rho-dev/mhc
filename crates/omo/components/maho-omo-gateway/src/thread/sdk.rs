//! The gateway SDK: sends over one store, for a CLI.
//!
//! Upstream counterpart: `thread/sdk.ts`. A send resolves sender provenance in the sender's own runtime, and a send
//! that queued for a parked session wakes it as an agent's `thread_send` does.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{Value, json};

use super::adapter::BoxFuture;
use super::engine::{GatewayDeliverRequest, GatewayEngine};
use super::ledger_change::{LedgerAnswer, LedgerChange, apply_ledger_change};
use super::provenance_resolver::{ProvenanceRuntime, ProvenanceWorkspace, resolve_provenance};
use super::same_device_wake::SameDeviceWake;
use super::send_book::{SendClass, deliver_through_book};
use super::store_api::GatewayStoreApi;
use super::store_extensions::{
    DeclaredSessionOp, SessionCaller, StoreExtensionRegistration, StoreExtensionResult,
};
use super::types::{GatewayDeliveryMode, GatewayDeliveryResult, GatewaySender, Provenance};

pub struct ThreadSdkOptions {
    pub agent_dir: String,
    pub cwd: String,
    pub env: BTreeMap<String, String>,
    pub uid: i64,
    pub user: String,
    pub store: Arc<dyn GatewayStoreApi>,
    pub engine: GatewayEngine,
    pub workspaces: Option<Vec<ProvenanceWorkspace>>,
    /// The local transport's same-device wake (omo#14972): the CLI and the gateway's seat sends wake a parked
    /// session through it, as an agent's `thread_send` does. `None` answers a queued send as it queued.
    pub same_device_wake: Option<SameDeviceWake>,
    /// The thread surface a hand-over or metadata change locates its threads on and spreads to the other devices
    /// it touches through (#15221 row 25, `control/ledger_ops.rs`). `None` records the change in this device's
    /// store only, and names no other device.
    pub control: Option<Arc<super::tools::ThreadToolsOptions>>,
}

/// The sender's own provenance, resolved once per send in the sender's runtime.
pub fn sdk_provenance(
    cwd: &str,
    env: &BTreeMap<String, String>,
    workspaces: Option<Vec<ProvenanceWorkspace>>,
) -> Provenance {
    let mut runtime = ProvenanceRuntime {
        cwd: std::path::PathBuf::from(cwd),
        env: env.clone(),
        workspaces,
        ..Default::default()
    };
    if runtime.env.is_empty() {
        runtime.env = maho_support::env_vars().collect();
    }
    resolve_provenance(&runtime)
}

#[derive(Clone)]
pub struct ThreadSdk {
    options: Arc<ThreadSdkOptions>,
    /// The SDK's own logger port (upstream `ThreadSdkOptions.onUnexpected`, B8 #14951); absent, the thread surface's.
    on_unexpected: Option<super::errors::UnexpectedPort>,
}

impl ThreadSdk {
    pub fn new(options: ThreadSdkOptions) -> Self {
        Self {
            options: Arc::new(options),
            on_unexpected: None,
        }
    }

    /// This SDK with `port` as where an unexpected failure's text goes (B8): an answer names only the file the port
    /// says it wrote, never the text.
    pub fn with_unexpected_port(mut self, port: super::errors::UnexpectedPort) -> Self {
        self.on_unexpected = Some(port);
        self
    }

    fn unexpected_port(&self) -> Option<super::errors::UnexpectedPort> {
        self.on_unexpected.clone().or_else(|| {
            self.options
                .control
                .as_ref()
                .and_then(|control| control.on_unexpected.clone())
        })
    }

    fn sender(&self) -> GatewaySender {
        GatewaySender::Cli {
            uid: self.options.uid,
            user: self.options.user.clone(),
        }
    }

    /// `thread_send` through the SDK: the same engine path a session tool takes.
    pub fn send(
        &self,
        thread: &str,
        text: &str,
        mode: Option<GatewayDeliveryMode>,
    ) -> BoxFuture<GatewayDeliveryResult> {
        self.send_keyed(thread, text, mode, None)
    }

    /// `send` under a caller-named idempotency key: a key to a thread on this device admits through the one send
    /// book (`send_book.rs`), so the same key sent through the tools delivers once (#15021).
    pub fn send_keyed(
        &self,
        thread: &str,
        text: &str,
        mode: Option<GatewayDeliveryMode>,
        idempotency_key: Option<&str>,
    ) -> BoxFuture<GatewayDeliveryResult> {
        let bytes = text.len();
        if bytes > super::contracts_create_params::THREAD_MESSAGE_MAX_BYTES {
            let error = super::contracts_create_params::oversized_message_failure("message", bytes);
            return Box::pin(async move { GatewayDeliveryResult::Error { error } });
        }
        let provenance = sdk_provenance(
            &self.options.cwd,
            &self.options.env,
            self.options.workspaces.clone(),
        );
        let provenance = Arc::new(provenance);
        let options = self.options.clone();
        let port = self
            .unexpected_port()
            .or_else(|| options.engine.unexpected_port());
        let request = GatewayDeliverRequest {
            mode,
            idempotency_key: idempotency_key.map(str::to_owned),
            ..GatewayDeliverRequest::new(self.sender(), thread, text)
        };
        Box::pin(async move {
            let engine = GatewayEngine::new(super::engine::GatewayEngineOptions {
                sender_provenance: Some(Arc::new(move || (*provenance).clone())),
                store: options.store.clone(),
                endpoints: options.engine.options().endpoints.clone(),
                resolve: options.engine.options().resolve.clone(),
                now: options.engine.options().now.clone(),
            })
            .with_unexpected_port(port);
            let result = deliver_through_book(&engine, request, SendClass::Local).await;
            match &options.same_device_wake {
                Some(wake) => wake.after_send(result),
                None => result,
            }
        })
    }

    pub fn register_store_extension(
        &self,
        descriptor: &StoreExtensionRegistration,
    ) -> StoreExtensionResult<i64> {
        self.options
            .store
            .register_store_extension(descriptor, self.options.store.now(), None)
    }

    pub fn extension_call(
        &self,
        name: &str,
        op: &str,
        args: &Value,
    ) -> StoreExtensionResult<Value> {
        self.options
            .store
            .extension_call(name, op, args, self.options.store.now())
    }

    pub fn session_callable_ops(&self) -> Vec<DeclaredSessionOp> {
        self.options.store.session_callable_ops()
    }

    pub fn extension_session_await(
        &self,
        name: &str,
        op: &str,
        args: &Value,
        caller: &SessionCaller,
    ) -> StoreExtensionResult<Value> {
        self.options
            .store
            .extension_session_await(name, op, args, caller, self.options.store.now())
    }

    /// `handOver` (#15221 row 25): `to` becomes `thread`'s opener, recorded on the old opener's device, the new
    /// opener's and the thread's own, any it did not reach named in `not_recorded` (`hand_over_thread_op`).
    ///
    /// Without a thread surface (`control: None`) the change is this device's store's alone. The SDK acts for the
    /// account, not for a session, so it hands over from whoever this store records as the opener; a thread this
    /// store records no opener for gets `to` as its opener, exactly as a device answering `omo.thread.ledger`
    /// does (both apply the change as a replica through `hand_over_thread`).
    pub fn hand_over(
        &self,
        thread: &str,
        to: &str,
        to_device: Option<&str>,
        all_scope: bool,
    ) -> BoxFuture<Value> {
        let options = self.options.clone();
        let port = self.unexpected_port();
        let (thread, to, to_device) = (
            thread.to_owned(),
            to.to_owned(),
            to_device.map(str::to_owned),
        );
        Box::pin(async move {
            if let Some(control) = &options.control {
                let call = match super::control_tools::thread_call_with_port(control, port.as_ref())
                    .await
                {
                    Ok(call) => call,
                    Err(answer) => return without_thrown(answer),
                };
                return super::control::ledger_ops::hand_over_thread_op(
                    control, &call, &thread, &to, all_scope,
                )
                .await;
            }
            let from = match options.store.thread_opener(&thread) {
                Ok(opener) => opener.map(|opener| opener.creator_durable_id),
                Err(error) => return store_unreadable(&thread, &error, port.as_ref()),
            };
            let change = LedgerChange::HandOver {
                created: thread.clone(),
                from: from.clone().unwrap_or_default(),
                to: to.clone(),
                to_device: to_device.clone(),
            };
            match apply_ledger_change(options.store.as_ref(), &change) {
                LedgerAnswer::Ok => {
                    let mut created_by = json!({ "thread": to });
                    if let Some(device) = &to_device {
                        created_by["device"] = json!(device);
                    }
                    json!({
                        "kind": "ok",
                        "thread": thread,
                        "created_by": created_by,
                        "handed_over_from": from,
                        "recorded_on": ["here"],
                        "not_recorded": [],
                    })
                }
                refused => local_refusal(&refused, &thread),
            }
        })
    }

    /// `setMetadata` (#15221 row 25): `thread`'s one JSON metadata value (at most 4 KB, refused
    /// `metadata_too_large` above, never cut), set here and on the device that holds the thread
    /// (`set_thread_metadata_op`); without a thread surface, in this device's store only.
    pub fn set_metadata(&self, thread: &str, value: &Value, all_scope: bool) -> BoxFuture<Value> {
        let options = self.options.clone();
        let port = self.unexpected_port();
        let (thread, value) = (thread.to_owned(), value.clone());
        Box::pin(async move {
            if let Some(control) = &options.control {
                let call = match super::control_tools::thread_call_with_port(control, port.as_ref())
                    .await
                {
                    Ok(call) => call,
                    Err(answer) => return without_thrown(answer),
                };
                return super::control::ledger_ops::set_thread_metadata_op(
                    control, &call, &thread, &value, all_scope,
                )
                .await;
            }
            let change = LedgerChange::SetMetadata {
                thread: thread.clone(),
                value,
                updated_by: None,
            };
            match apply_ledger_change(options.store.as_ref(), &change) {
                LedgerAnswer::Ok => json!({
                    "kind": "ok",
                    "thread": thread,
                    "recorded_on": ["here"],
                    "not_recorded": [],
                }),
                refused => local_refusal(&refused, &thread),
            }
        })
    }

    /// The opener this device's store knows for `thread`, as `threads.list`'s `created_by` (#15221 row 25).
    pub fn created_by(
        &self,
        thread: &str,
    ) -> Result<Option<super::contracts_results::ThreadCreatedBy>, super::store_ops::StoreError>
    {
        Ok(self.options.store.thread_opener(thread)?.map(|opener| {
            super::contracts_results::ThreadCreatedBy {
                thread: opener.creator_durable_id,
                device: opener.creator_device,
            }
        }))
    }
}

/// A thread call's failure as the SDK's answer: the message it was thrown with stays with the tools' receipts and never
/// reaches a script (B8).
fn without_thrown(mut answer: Value) -> Value {
    if let Some(object) = answer.as_object_mut() {
        object.remove(super::tool_receipts::THROWN_KEY);
    }
    answer
}

/// The store's own text reaches only the SDK's logger port (B8); the answer names the file it wrote, if it did.
fn store_unreadable(
    thread: &str,
    error: &super::store_ops::StoreError,
    port: Option<&super::errors::UnexpectedPort>,
) -> Value {
    let logged = super::errors::report_unexpected(port, &error.message());
    json!({
        "kind": "error",
        "error": super::errors::thread_tool_failure(
            "device_unavailable",
            super::errors::with_unexpected_log(
                &format!(
                    "A hand-over needs this device's record of who opened {thread}, and it could not be read."
                ),
                &logged,
            ),
            "Retry the hand-over once the gateway store answers; nothing was changed.",
            Some(json!({ "thread": thread })),
        ),
    })
}

fn local_refusal(answer: &LedgerAnswer, thread: &str) -> Value {
    let LedgerAnswer::Refused {
        code,
        message,
        bytes,
        limit,
    } = answer
    else {
        return json!({ "kind": "ok", "thread": thread });
    };
    let code = if code == "metadata_too_large" || code == "not_creator" {
        code.as_str()
    } else {
        "invalid_arguments"
    };
    let mut details = serde_json::Map::new();
    details.insert("thread".to_owned(), json!(thread));
    if let (Some(bytes), Some(limit)) = (bytes, limit) {
        details.insert("bytes".to_owned(), json!(bytes));
        details.insert("limit".to_owned(), json!(limit));
    }
    json!({
        "kind": "error",
        "error": super::errors::thread_tool_failure(
            code,
            message.clone(),
            "Fix the request and retry.",
            Some(Value::Object(details)),
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_environment_labels_reach_the_sender_provenance() {
        let env = BTreeMap::from([
            (
                "OMO_PROVENANCE_WORKSPACE".to_owned(),
                "Runtime workspace".to_owned(),
            ),
            (
                "OMO_PROVENANCE_PROJECT".to_owned(),
                "runtime-project".to_owned(),
            ),
            ("OMO_PROVENANCE_LANE".to_owned(), "review".to_owned()),
        ]);
        let provenance = sdk_provenance("/tmp/whatever", &env, None);
        assert_eq!(provenance.workspace, "Runtime workspace");
        assert_eq!(provenance.project, "runtime-project");
        assert_eq!(provenance.lane.as_deref(), Some("review"));
        assert!(provenance.session.is_none());
    }
}
