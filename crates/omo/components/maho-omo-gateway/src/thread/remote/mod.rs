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
use super::errors::thread_tool_failure;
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
                    port.send_with_options(
                        address,
                        message,
                        RemoteSendOptions {
                            mode,
                            expected_turn_id,
                            collapse_key,
                            notice: None,
                        },
                    )
                }),
                ..tool
            }
        })
        .collect()
}
