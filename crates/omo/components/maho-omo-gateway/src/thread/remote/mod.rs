//! Cross-device thread addressing (omo `thread/remote/`, `remote/`; omo#12709, #13038, #14237,
//! #14305, #14318, #14320, #14333, #14428, senpi#7014): a `<device>/<session>` address names a
//! session on another of the account's devices, reached through this device's device service over
//! the local API.

pub mod address_book;
pub mod agentd;
pub mod attach_pool;
pub mod closed_rows;
pub mod context_tail;
pub mod cross_device;
pub mod device_service;
pub mod far_request;
pub mod lookup_gate;
pub mod monitor_source;
pub mod outcome;
pub mod parked_times;
pub mod ports;
pub mod receipt;
pub mod remote_ops;
pub mod remote_watch;
pub mod session_state;
pub mod watch_queue;

use std::sync::Arc;

use maho_thread_address_core::{HERE, ParsedAddress, parse_address};
use serde_json::{Value, json};

use super::adapter::BoxFuture;
use super::contracts_create_params::{THREAD_MESSAGE_MAX_BYTES, oversized_message_failure};
use super::control::operations::error_json;
use super::errors::{
    UNEXPECTED_FAILURE_MESSAGE, UnexpectedPort, report_unexpected, thread_tool_failure,
    with_unexpected_log,
};
use super::store_api::GatewayStoreApi;
use super::store_ops::hash_args;
use super::store_tool_receipts::{
    REMOTE_SEND_OPERATION, ToolReceiptBegin, ToolReceiptBeginRequest, ToolReceiptScope,
    ToolReceiptSettleRequest, ToolReceiptSettlement,
};
use super::tools::ThreadTool;
use super::types::GatewayDeliveryMode;

pub use device_service::{DeviceServicePort, device_service_available};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteAddress {
    pub device: String,
    pub session: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteSendOptions {
    pub mode: Option<GatewayDeliveryMode>,
    pub expected_turn_id: Option<i64>,
    pub collapse_key: Option<String>,
    /// A sub-session notice (#15221 row 25): the outside send's delivery id, carried on the relay frame
    /// (`notice`) so the receiving device keeps it on its row and passes the notice on. Set only by the notice
    /// walk, never from a tool argument.
    pub notice: Option<String>,
    /// Caller-chosen idempotency key for a keyed send to another device (#15021, #14951).
    pub idempotency_key: Option<String>,
}

pub fn parse_remote_address(address: &str) -> Option<RemoteAddress> {
    let (device, session) = address.trim().split_once('/')?;
    let plain = |part: &str| {
        !part.is_empty()
            && !part.contains('/')
            && !part.starts_with('.')
            && !part.chars().any(char::is_whitespace)
    };
    (plain(device) && plain(session)).then(|| RemoteAddress {
        device: device.to_owned(),
        session: session.to_owned(),
    })
}

pub trait RemoteThreadPort: Send + Sync {
    fn send(
        &self,
        address: RemoteAddress,
        message: String,
        mode: Option<GatewayDeliveryMode>,
    ) -> BoxFuture<Value>;

    fn send_with_options(
        &self,
        address: RemoteAddress,
        message: String,
        options: RemoteSendOptions,
    ) -> BoxFuture<Value> {
        if options.collapse_key.is_some() {
            let device = address.device;
            return Box::pin(async move {
                remote_failure(
                    "unsupported",
                    format!(
                        "collapse_key reaches sessions on this device only; the delivery to device {device} was not sent."
                    ),
                    "Send without collapse_key, or send from the device that holds the thread.",
                    Some(json!({ "device": device, "field": "collapse_key" })),
                )
            });
        }
        // A port that only implements `send` has no frame to carry a notice on; the text still arrives.
        self.send(address, message, options.mode)
    }
}

pub fn remote_failure(
    code: &str,
    message: impl Into<String>,
    next_action: impl Into<String>,
    details: Option<Value>,
) -> Value {
    json!({
        "kind": "error",
        "error": thread_tool_failure(code, message, next_action, details),
    })
}

/// The other device a `<device>/<session>` address names (never `here/...`), as `thread_send` routes it.
pub(crate) fn route_address(address: &str) -> Option<RemoteAddress> {
    match parse_address(address) {
        ParsedAddress::Device { device, thread, .. } if device != HERE => Some(RemoteAddress {
            device,
            session: thread,
        }),
        _ => None,
    }
}

/// Routes `<device>/<session>` (excluding `here/...`) on `thread_send` and `thread_handoff` to `port`.
pub fn with_remote_thread_tools(
    tools: Vec<ThreadTool>,
    port: Arc<dyn RemoteThreadPort>,
) -> Vec<ThreadTool> {
    tools
        .into_iter()
        .map(|tool| {
            if tool.name != "thread_send" && tool.name != "thread_handoff" {
                return tool;
            }
            let local = Arc::clone(&tool.execute);
            let port = Arc::clone(&port);
            ThreadTool {
                execute: Arc::new(move |call_id: &str, args: Value| {
                    let address = args
                        .get("thread")
                        .and_then(Value::as_str)
                        .and_then(route_address);
                    let Some(address) = address else {
                        return local(call_id, args);
                    };
                    let Some(message_str) = args
                        .get("message")
                        .and_then(Value::as_str)
                        .filter(|message| !message.is_empty())
                    else {
                        return Box::pin(async move {
                            remote_failure(
                                "invalid_arguments",
                                "message must be a non-empty string",
                                "Fix the arguments and call again.",
                                None,
                            )
                        });
                    };
                    let mode = match args.get("delivery") {
                        Some(Value::String(raw_mode)) => {
                            match GatewayDeliveryMode::parse(raw_mode) {
                                Some(parsed) => Some(parsed),
                                None => {
                                    return Box::pin(async move {
                                        remote_failure(
                                            "invalid_arguments",
                                            "delivery must be auto, steer or follow_up",
                                            "Fix the arguments and call again.",
                                            None,
                                        )
                                    });
                                }
                            }
                        }
                        Some(Value::Null) | None => None,
                        Some(_) => {
                            return Box::pin(async move {
                                remote_failure(
                                    "invalid_arguments",
                                    "delivery must be auto, steer or follow_up",
                                    "Fix the arguments and call again.",
                                    None,
                                )
                            });
                        }
                    };
                    if message_str.len() > THREAD_MESSAGE_MAX_BYTES {
                        let failure = oversized_message_failure("message", message_str.len());
                        return Box::pin(async move { error_json(failure) });
                    }
                    let message = message_str.to_owned();
                    let expected_turn_id = args.get("expected_turn_id").and_then(Value::as_i64);
                    let collapse_key = args
                        .get("collapse_key")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let idempotency_key = args
                        .get("idempotency_key")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|key| !key.is_empty())
                        .map(str::to_owned);
                    port.send_with_options(
                        address,
                        message,
                        RemoteSendOptions {
                            mode,
                            expected_turn_id,
                            collapse_key,
                            notice: None,
                            idempotency_key,
                        },
                    )
                }),
                ..tool
            }
        })
        .collect()
}

fn is_uncertain_answer(answer: &Value) -> bool {
    let Some(error) = answer.get("error") else {
        return false;
    };
    if error.get("uncertain").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    error
        .get("code")
        .and_then(Value::as_str)
        .is_some_and(|code| code.ends_with("_uncertain") || code == "delivered_unconfirmed")
}

fn remote_store_error(
    error: &super::store_ops::StoreError,
    on_unexpected: Option<&UnexpectedPort>,
) -> Value {
    if let Some(refusal) = super::tool_receipts::schema_refusal(error) {
        return json!({ "kind": "error", "error": refusal });
    }
    if error.is_lock_wait_exceeded() {
        return remote_failure(
            "overloaded",
            "The gateway store is locked by another process; nothing ran.",
            "Wait a few seconds, then retry the call.",
            None,
        );
    }
    let logged = report_unexpected(on_unexpected, &error.message());
    remote_failure(
        "internal_error",
        with_unexpected_log(UNEXPECTED_FAILURE_MESSAGE, &logged),
        "Retry the call; if it keeps failing, check the gateway store.",
        None,
    )
}

/// Routes `<device>/<session>` (excluding `here/...`) on `thread_send` and `thread_handoff` to `port`, admitting a
/// caller-named `idempotency_key` through the relay transport's own receipt (`REMOTE_SEND_OPERATION`, one hand-off per
/// sender) so repeats answer from [`receipt::reconcile_remote_receipt`] (#15021, #14951, omo 033ea2e5fb).
pub fn with_remote_thread_tools_receipted(
    tools: Vec<ThreadTool>,
    port: Arc<dyn RemoteThreadPort>,
    store: Arc<dyn GatewayStoreApi>,
    caller_session_id: Arc<dyn Fn() -> String + Send + Sync>,
    on_unexpected: Option<UnexpectedPort>,
) -> Vec<ThreadTool> {
    tools
        .into_iter()
        .map(|tool| {
            if tool.name != "thread_send" && tool.name != "thread_handoff" {
                return tool;
            }
            let local = Arc::clone(&tool.execute);
            let port = Arc::clone(&port);
            let store = Arc::clone(&store);
            let caller_session_id = Arc::clone(&caller_session_id);
            let on_unexpected = on_unexpected.clone();
            ThreadTool {
                execute: Arc::new(move |call_id: &str, args: Value| {
                    let address = args
                        .get("thread")
                        .and_then(Value::as_str)
                        .and_then(route_address);
                    let Some(address) = address else {
                        return local(call_id, args);
                    };
                    let message = args
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let mode = args
                        .get("delivery")
                        .and_then(Value::as_str)
                        .and_then(GatewayDeliveryMode::parse);
                    let expected_turn_id = args.get("expected_turn_id").and_then(Value::as_i64);
                    let collapse_key = args
                        .get("collapse_key")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let idempotency_key = args
                        .get("idempotency_key")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|key| !key.is_empty())
                        .map(str::to_owned);
                    let options = RemoteSendOptions {
                        mode,
                        expected_turn_id,
                        collapse_key: collapse_key.clone(),
                        notice: None,
                        idempotency_key: idempotency_key.clone(),
                    };
                    let Some(key) = idempotency_key else {
                        return port.send_with_options(address, message, options);
                    };
                    let port = Arc::clone(&port);
                    let store = Arc::clone(&store);
                    let caller = caller_session_id();
                    let on_unexpected = on_unexpected.clone();
                    Box::pin(async move {
                        let scope = ToolReceiptScope {
                            principal: format!("session:{caller}"),
                            operation: REMOTE_SEND_OPERATION.to_owned(),
                            idempotency_key: key.clone(),
                        };
                        let args_hash = hash_args(&json!({
                            "device": address.device,
                            "session": address.session,
                            "message": message,
                            "delivery": mode.map(GatewayDeliveryMode::as_str),
                            "expected_turn_id": expected_turn_id,
                            "collapse_key": collapse_key,
                        }));
                        match store.tool_receipt_begin(&ToolReceiptBeginRequest {
                            scope: scope.clone(),
                            now: store.now(),
                            args_hash,
                            retry_uncertain: false,
                        }) {
                            Err(error) => return remote_store_error(&error, on_unexpected.as_ref()),
                            Ok(ToolReceiptBegin::Replay { result }) => {
                                if result.get("kind").and_then(Value::as_str) == Some("ok") {
                                    return match receipt::reconcile_remote_receipt(
                                        store.as_ref(),
                                        &caller,
                                        &key,
                                        &result,
                                    ) {
                                        Ok(answer) => answer,
                                        Err(error) => {
                                            remote_store_error(&error, on_unexpected.as_ref())
                                        }
                                    };
                                }
                                return super::thread_row::current_result(result);
                            }
                            Ok(ToolReceiptBegin::Conflict) => {
                                return remote_failure(
                                    "idempotency_conflict",
                                    "The idempotency key was already used with different arguments.",
                                    "Retry with a new idempotency_key.",
                                    None,
                                );
                            }
                            Ok(ToolReceiptBegin::InProgress { .. }) => {
                                return remote_failure(
                                    "idempotency_in_progress",
                                    "The same operation is already in progress.",
                                    "Wait for the earlier call to settle, then retry.",
                                    None,
                                );
                            }
                            Ok(
                                ToolReceiptBegin::Uncertain { .. } | ToolReceiptBegin::Retry { .. },
                            ) => {
                                return remote_failure(
                                    "idempotency_uncertain",
                                    "The earlier operation may have been delivered.",
                                    "Read the target transcript before deciding whether to retry.",
                                    None,
                                );
                            }
                            Ok(ToolReceiptBegin::Accepted) => {}
                        }
                        let answer = port.send_with_options(address, message, options).await;
                        let refused = answer.get("kind").and_then(Value::as_str) == Some("error")
                            && !is_uncertain_answer(&answer);
                        let settlement = if refused {
                            if matches!(store.tool_receipt_release(&scope), Ok(true)) {
                                return answer;
                            }
                            ToolReceiptSettlement::Uncertain {
                                error_note: "the refused remote send's receipt could not be released"
                                    .to_owned(),
                            }
                        } else {
                            ToolReceiptSettlement::Completed {
                                result: answer.clone(),
                            }
                        };
                        let _ = store.tool_receipt_settle(&ToolReceiptSettleRequest {
                            scope,
                            now: store.now(),
                            settlement,
                        });
                        answer
                    })
                }),
                ..tool
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread::errors::UnexpectedLogged;
    use crate::thread::store_ops::StoreError;
    use std::sync::Mutex;

    #[test]
    fn remote_store_error_routes_unexpected_message_to_port_without_leaking() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let port: UnexpectedPort = Arc::new(move |error: &str| {
            sink.lock().expect("lock").push(error.to_owned());
            UnexpectedLogged::Written("/home/u/.maho/logs/remote.log".to_owned())
        });
        let answer = remote_store_error(
            &StoreError::Message("sqlite /secret/gateway.db failed".to_owned()),
            Some(&port),
        );
        assert_eq!(answer["error"]["code"], "internal_error", "{answer}");
        assert!(!answer.to_string().contains("/secret"), "{answer}");
        assert!(
            answer["error"]["message"]
                .as_str()
                .is_some_and(|msg| msg.contains("/home/u/.maho/logs/remote.log")),
            "{answer}"
        );
        assert_eq!(
            *seen.lock().expect("lock"),
            vec!["sqlite /secret/gateway.db failed".to_owned()]
        );
    }
}
