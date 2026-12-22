//! The thread tools: what a model calls to reach another session.
//!
//! Upstream counterpart: `thread/tools.ts`. Every failure is data (`{ kind: "error", error }`), and a
//! session op's tool is its own namespace (`ext_<extension>_<toolName>`).

pub mod parentage;

pub type ExecuteCallback = Arc<dyn Fn(&str, Value) -> BoxFuture<Value> + Send + Sync>;
pub type ThreadSendAs = Arc<dyn Fn(String, Value) -> BoxFuture<Value> + Send + Sync>;
pub type ReadFailureLogger = Arc<dyn Fn(&str) + Send + Sync>;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Value, json};

use super::adapter::BoxFuture;
use super::addressing::{ResolveOptions, resolve_target, to_thread_address_entries};
use super::contracts_create_params::{THREAD_MESSAGE_MAX_BYTES, oversized_message_failure};
use super::control::locate::{RemoteControlLocator, send_address_book};
use super::engine::{GatewayDeliverRequest, GatewayEngine};
use super::errors::{ThreadToolFailure, thread_tool_failure};
use super::host_view::ThreadHost;
use super::operation_errors::thread_operation_failure;
use super::reply_permission::{ReplySender, consumed_senders_of};
use super::reply_target::reply_target_mismatch;
use super::send_book::{SendClass, deliver_through_book};
use super::store_api::GatewayStoreApi;
use super::store_extensions::{DeclaredSessionOp, SessionCaller, StoreExtensionResult};
use super::types::{GatewayDeliveryMode, GatewayDeliveryResult, GatewaySender};

#[derive(Clone)]
pub struct ThreadTool {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub execute: ExecuteCallback,
}

impl std::fmt::Debug for ThreadTool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ThreadTool")
            .field("name", &self.name)
            .finish()
    }
}

pub struct ThreadToolsOptions {
    pub store: Arc<dyn GatewayStoreApi>,
    pub engine: GatewayEngine,
    /// The calling session's durable id, resolved by the engine, never taken from a tool argument.
    pub caller_session_id: Arc<dyn Fn() -> String + Send + Sync>,
    pub caller_name: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>,
    /// The caller's own provenance, resolved in its runtime.
    pub caller_provenance: Arc<dyn Fn() -> super::types::Provenance + Send + Sync>,
    /// The host surface the session-control tools read (`control_tools.rs`); without one they answer
    /// `device_unavailable` as data.
    pub host: Option<Arc<dyn ThreadHost>>,
    /// The caller's workspace root: the default scope of every address.
    pub caller_workspace_root: Arc<dyn Fn() -> String + Send + Sync>,
    /// `<agentDir>/sessions`: threads no endpoint lists are listed and read from their session files.
    pub sessions_directory: Option<PathBuf>,
    /// The account's other devices, asked for an address this device's book does not name.
    pub remote: Option<Arc<dyn RemoteControlLocator>>,
    /// The agent sessions whose deliveries the caller's current run took in: a `thread_send` back to one is a reply
    /// the run may always answer (#12886). Empty when no delivery was consumed.
    pub caller_reply_targets: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    /// The senders of those deliveries, as each delivery stated them (decision 0027 section 6): the reply is approved
    /// from that evidence alone and must resolve to that sender on `device` (amendment A4.3.1 of #13037).
    pub caller_reply_senders: Arc<dyn Fn() -> Vec<ReplySender> + Send + Sync>,
    /// The newest engine version installed on this device (#15901); absent, or answering `None`, no version is
    /// known and no `engine_outdated` is claimed.
    pub installed_engine_version: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>,
    /// Receives one diagnostic line per failed local read (upstream `ThreadToolSurfaceOptions.onReadFailure`).
    pub on_read_failure: Option<ReadFailureLogger>,
    /// Where an unexpected failure goes (security ruling B8, #14951): the engine's local log; never into a tool answer.
    /// Absent, nowhere.
    pub on_unexpected: Option<super::errors::UnexpectedPort>,
}

impl ThreadToolsOptions {
    /// The installed engine version this surface claims against, when it knows one.
    pub fn installed_engine(&self) -> Option<String> {
        self.installed_engine_version
            .as_ref()
            .and_then(|read| read())
    }
}

fn error_result(error: impl serde::Serialize) -> Value {
    json!({ "kind": "error", "error": error })
}

fn ok_result(value: Value) -> Value {
    let mut result = value;
    if let Some(object) = result.as_object_mut() {
        object.insert("kind".into(), Value::String("ok".into()));
    }
    result
}

fn invalid_send_arg(message: impl Into<String>) -> Box<ThreadToolFailure> {
    Box::new(thread_operation_failure(
        "invalid_arguments",
        message,
        "Fix the arguments and call again.",
        None,
    ))
}

pub(crate) struct ParsedSendArgs {
    pub thread: String,
    pub message: String,
    pub mode: Option<GatewayDeliveryMode>,
    pub expected_turn_id: Option<i64>,
    pub all_scope: bool,
    pub idempotency_key: Option<String>,
    pub collapse_key: Option<String>,
}

pub(crate) fn parse_send_args(args: &Value) -> Result<ParsedSendArgs, Box<ThreadToolFailure>> {
    let Some(thread) = args
        .get("thread")
        .and_then(Value::as_str)
        .filter(|thread| !thread.is_empty())
    else {
        return Err(invalid_send_arg("thread must be a non-empty string"));
    };
    let Some(message) = args
        .get("message")
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
    else {
        return Err(invalid_send_arg("message must be a non-empty string"));
    };
    let mode = match args.get("delivery") {
        None | Some(Value::Null) => None,
        Some(Value::String(mode)) => match GatewayDeliveryMode::parse(mode) {
            Some(mode) => Some(mode),
            None => {
                return Err(invalid_send_arg(
                    "delivery must be auto, steer or follow_up",
                ));
            }
        },
        Some(_) => {
            return Err(invalid_send_arg(
                "delivery must be auto, steer or follow_up",
            ));
        }
    };
    let expected_turn_id = match args.get("expected_turn_id") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_i64() {
            Some(turn_id) => Some(turn_id),
            None => return Err(invalid_send_arg("expected_turn_id must be an integer")),
        },
    };
    let all_scope = match args.get("all_scope") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(invalid_send_arg("all_scope must be a boolean")),
    };
    let idempotency_key = match args.get("idempotency_key") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.clone()),
        Some(_) => return Err(invalid_send_arg("idempotency_key must be a string")),
    };
    let collapse_key = match args.get("collapse_key") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if (1..=200).contains(&value.chars().count()) => {
            Some(value.clone())
        }
        Some(_) => {
            return Err(invalid_send_arg(
                "collapse_key must be a string of 1 to 200 characters",
            ));
        }
    };
    if message.len() > THREAD_MESSAGE_MAX_BYTES {
        return Err(Box::new(oversized_message_failure(
            "message",
            message.len(),
        )));
    }
    Ok(ParsedSendArgs {
        thread: thread.to_owned(),
        message: message.to_owned(),
        mode,
        expected_turn_id,
        all_scope,
        idempotency_key,
        collapse_key,
    })
}

fn delivery_result(result: GatewayDeliveryResult, link: String) -> Value {
    match result {
        GatewayDeliveryResult::Ok {
            thread_id,
            delivery_id,
            message_seq,
            delivery,
            effective_mode,
            endpoint_kind: _,
            deduplicated,
            collapsed,
            outcome,
        } => {
            let mut result = json!({
                "thread": thread_id,
                "link": link,
                "delivery": delivery,
                "message_seq": message_seq,
                "deduplicated": deduplicated,
                "delivery_id": delivery_id,
                "effective_mode": effective_mode,
            });
            // A collapse-key repeat the target already held an earlier message for: this text was not delivered
            // (omo#14431).
            if collapsed && let Some(object) = result.as_object_mut() {
                object.insert("collapsed".into(), Value::Bool(true));
            }
            // What became of the delivery, answered on a retry of an earlier send (omo#14623).
            if let Some(outcome) = outcome
                && let Some(object) = result.as_object_mut()
            {
                object.insert(
                    "outcome".into(),
                    serde_json::to_value(outcome).unwrap_or(Value::Null),
                );
            }
            ok_result(result)
        }
        GatewayDeliveryResult::Error { error } => error_result(error),
    }
}

fn thread_link(thread_id: &str, title: &str) -> String {
    super::contracts_results::thread_link(thread_id, title)
}

/// `CollapseKey` (omo#14428, #14431): the caller-chosen key a repeating message is sent under.
fn collapse_key_parameter() -> Value {
    json!({
        "type": "string",
        "minLength": 1,
        "maxLength": 200,
        "description": "Caller-chosen key for a repeating message (an alert re-sent each minute): a send replaces this sender's earlier message with the same key that the target has not taken yet, and is answered deduplicated and collapsed: true with the earlier delivery_id when the target already holds that one (this text is then not delivered), so one key never leaves more than one undelivered message. Reaches sessions on this device only.",
    })
}

/// One `thread_send`. `notice` marks a sub-session notice (#15221 row 25): only the notice walk passes one, never a
/// tool argument, so no caller can forge the marker a receiving drain passes on.
pub(crate) async fn deliver_thread_send(
    options: &ThreadToolsOptions,
    caller_id: String,
    caller_name: Option<String>,
    call_id: &str,
    args: Value,
    notice: Option<String>,
) -> Value {
    let parsed = match parse_send_args(&args) {
        Ok(parsed) => parsed,
        Err(failure) => return error_result(*failure),
    };
    let thread = parsed.thread.as_str();
    let message = parsed.message.as_str();
    let mode = parsed.mode;
    let expected_turn_id = parsed.expected_turn_id;
    let all_scope = parsed.all_scope;
    let explicit_idempotency_key = parsed.idempotency_key;
    let collapse_key = parsed.collapse_key;
    // Decision 0027 section 6 / A4.3.1: a send approved as a reply to a consumed delivery's sender is delivered only
    // when the address resolves to that sender, on that sender's device; otherwise it is refused by name, unsent.
    let (target, all_scope) = match reply_delivery_target(options, thread, all_scope).await {
        Ok(Some(resolved)) => resolved,
        Ok(None) => (thread.to_owned(), all_scope),
        Err(result) => return result,
    };
    let sender = GatewaySender::Session {
        durable_id: caller_id,
        name: caller_name,
        turn_id: None,
        cause_delivery_id: None,
    };
    let provenance = (options.caller_provenance)();
    let provenance = Arc::new(provenance);
    let engine = GatewayEngine::new(super::engine::GatewayEngineOptions {
        sender_provenance: Some(Arc::new(move || (*provenance).clone())),
        store: options.store.clone(),
        endpoints: options.engine.options().endpoints.clone(),
        resolve: options.engine.options().resolve.clone(),
        now: options.engine.options().now.clone(),
    })
    .with_unexpected_port(options.engine.unexpected_port());
    let mut request = GatewayDeliverRequest::new(sender, target.as_str(), message);
    request.mode = mode;
    request.expected_turn_id = expected_turn_id;
    request.all_scope = all_scope;
    request.idempotency_key = Some(
        explicit_idempotency_key
            .as_deref()
            .unwrap_or(call_id)
            .to_owned(),
    );
    request.collapse_key = collapse_key;
    request.notice = notice.filter(|notice| !notice.is_empty());
    // #15901: the target engine version is read from the view this send resolves in, before the delivery, so a
    // session restarted during the send cannot move the claim to the new holder or lose it. Upstream's
    // `withTargetEngineOutdated(answer, target, current, installed)` reads that same pre-send view and claims
    // nothing for a target that is not local; a fresh post-delivery scan here named a holder the delivery may
    // not have reached. The reply-target resolution above already scanned when it applied; without it this is
    // the one scan the send itself needs, and only when an installed version could make a claim.
    let installed = options.installed_engine();
    let local_engine = if installed.is_some() {
        match super::control_tools::thread_call(options).await {
            Ok(call) => call
                .view
                .sessions
                .iter()
                .find(|session| session.thread_id() == target)
                .and_then(|session| session.engine_version.clone()),
            Err(_) => None,
        }
    } else {
        None
    };
    // A key the caller named admits through the one send book before any transport (#15021); a call's own id is no
    // key a repeat could name, so a send without one goes straight to the engine.
    let named = explicit_idempotency_key
        .as_deref()
        .is_some_and(|key| !key.trim().is_empty());
    let result = if named {
        deliver_through_book(&engine, request, SendClass::Local).await
    } else {
        engine.deliver(request).await
    };
    let answered = delivery_result(result, thread_link(&target, thread));
    let answer_is_ok = answered.get("kind").and_then(Value::as_str) == Some("ok");
    crate::thread::engine_outdated::with_target_engine_outdated(
        answered,
        (answer_is_ok).then_some(local_engine.as_deref()).flatten(),
        &target,
        installed.as_deref(),
    )
}

/// Decision 0027 section 6, enforcement half (amendment A4.3.1 of #13037): `Some(thread id, all_scope)` when the send
/// is an approved reply to a consumed delivery's sender and the address resolves to that sender, `None` when it is no
/// reply, or the typed refusal when the address resolves elsewhere.
///
/// The reply allowance grants the sender's scope (a send to it is answered without `all_scope` even from another
/// workspace), and only that: a scoped refusal is widened only when the widened hit is the sender itself. A stated
/// name no session carries any more is answered through the sender's recorded id, so a renamed sender still answers.
async fn reply_delivery_target(
    options: &ThreadToolsOptions,
    thread: &str,
    all_scope: bool,
) -> Result<Option<(String, bool)>, Value> {
    let targets = (options.caller_reply_targets)();
    let senders = (options.caller_reply_senders)();
    let consumed = consumed_senders_of(&targets, &senders, thread);
    if consumed.is_empty() {
        return Ok(None);
    }
    let here = if senders.iter().any(|sender| sender.device.is_some()) {
        match options
            .remote
            .as_deref()
            .and_then(RemoteControlLocator::remote_surface)
        {
            Some(surface) => match surface.sessions.this_device().await {
                Some(here) => Some(here),
                // A reply to a sender named by its device cannot be routed without this device's id: fail closed.
                None => {
                    let devices: Vec<&str> = senders
                        .iter()
                        .filter_map(|sender| sender.device.as_deref())
                        .collect();
                    return Err(error_result(thread_tool_failure(
                        "device_unavailable",
                        "This device's id could not be read, so a reply to a sender named by its device cannot be routed; nothing was sent.",
                        "Retry when the device service is reachable.",
                        Some(json!({ "devices": devices, "reason": "device_id_unavailable" })),
                    )));
                }
            },
            None => None,
        }
    } else {
        None
    };
    let here = here.as_deref();
    let call = match super::control_tools::thread_call(options).await {
        Ok(call) => call,
        Err(mut result) => {
            if let Some(object) = result.as_object_mut() {
                object.remove(super::tool_receipts::THROWN_KEY);
            }
            return Err(result);
        }
    };
    let resolve_in = |scope: bool| {
        let entries = to_thread_address_entries(&send_address_book(&call, thread, scope));
        resolve_target(
            &entries,
            thread,
            &ResolveOptions {
                all_scope: scope,
                caller_workspace_root: &call.caller_workspace_root,
                ..ResolveOptions::default()
            },
        )
    };
    let mut resolved = resolve_in(all_scope);
    // The reply grant widens a scoped refusal for the consumed sender: the widened hit must still be that sender.
    let mut widened = false;
    if matches!(&resolved, Err(failure) if failure.code.as_str() == "scope_denied")
        && consumed.iter().any(|sender| sender.device.is_none())
    {
        resolved = resolve_in(true);
        widened = true;
    }
    // A stated name no session on this device carries any more (the sender renamed itself): answer through its id.
    if let Err(failure) = &resolved
        && failure.code.as_str() == "not_found"
        && let Some(sender) = consumed.first()
        && sender.session_id != thread
    {
        let by_id = |scope: bool| {
            let entries =
                to_thread_address_entries(&send_address_book(&call, &sender.session_id, scope));
            resolve_target(
                &entries,
                &sender.session_id,
                &ResolveOptions {
                    all_scope: scope,
                    caller_workspace_root: &call.caller_workspace_root,
                    ..ResolveOptions::default()
                },
            )
        };
        if let Ok((entry, _)) = by_id(true) {
            resolved = Ok((entry, super::addressing::TargetResolution::Id));
            widened = true;
        }
    }
    match resolved {
        Ok((entry, _)) => match reply_target_mismatch(&targets, &senders, thread, &entry, here) {
            // The widened scope is what delivers: the engine re-resolves the target and would refuse it again.
            Some(failure) => Err(error_result(failure)),
            None => Ok(Some((entry.thread_id, all_scope || widened))),
        },
        Err(failure) => Err(error_result(*failure)),
    }
}

pub fn create_thread_send_as(options: Arc<ThreadToolsOptions>) -> ThreadSendAs {
    Arc::new(move |caller_id: String, args: Value| {
        let options = options.clone();
        Box::pin(async move {
            let key = args
                .get("idempotency_key")
                .and_then(Value::as_str)
                .unwrap_or(&caller_id);
            let call_id = format!("send-as:{key}");
            let caller_name = if caller_id == (options.caller_session_id)() {
                options.caller_name.as_ref().and_then(|name| name())
            } else {
                None
            };
            let mut forwarded = args;
            if let Some(obj) = forwarded.as_object_mut() {
                obj.insert("idempotency_key".into(), Value::String(call_id.clone()));
            }
            deliver_thread_send(&options, caller_id, caller_name, &call_id, forwarded, None).await
        })
    })
}

/// Every thread tool this component owns. `thread_list` and `thread_read` read the address book and a
/// transcript; they are registered by the component that owns those modules.
pub fn create_thread_tools(options: Arc<ThreadToolsOptions>) -> Vec<ThreadTool> {
    let mut tools = Vec::new();

    for (name, description) in [
        (
            "thread_send",
            "Send a message to another thread and report how it was delivered.",
        ),
        (
            "thread_handoff",
            "Hand work to another thread, resolving its address first.",
        ),
    ] {
        let options = options.clone();
        let mut parameters = json!({
            "type": "object",
            "properties": {
                "thread": { "type": "string", "minLength": 1 },
                "message": { "type": "string", "minLength": 1, "maxLength": THREAD_MESSAGE_MAX_BYTES },
                "delivery": { "type": "string", "enum": ["auto", "steer", "follow_up"] },
                "expected_turn_id": { "type": "integer" },
                "all_scope": { "type": "boolean" },
                "idempotency_key": { "type": "string" },
            },
            "required": ["thread", "message"],
            "additionalProperties": false,
        });
        // omo#14428: only thread_send takes a collapse key.
        if name == "thread_send"
            && let Some(properties) = parameters
                .get_mut("properties")
                .and_then(Value::as_object_mut)
        {
            properties.insert("collapse_key".into(), collapse_key_parameter());
        }
        tools.push(ThreadTool {
            name: name.to_owned(),
            description: description.to_owned(),
            parameters,
            execute: Arc::new(move |call_id: &str, args: Value| {
                let options = options.clone();
                let call_id = call_id.to_owned();
                Box::pin(async move {
                    let caller_id = (options.caller_session_id)();
                    let caller_name = options.caller_name.as_ref().and_then(|name| name());
                    deliver_thread_send(&options, caller_id, caller_name, &call_id, args, None)
                        .await
                })
            }),
        });
    }

    tools.extend(super::control_tools::create_control_tools(&options));
    tools.push(super::create_tool::thread_create_tool(&options));
    receipted(tools, &options)
}

/// Every tool but the two sends records its call under an idempotency key before it runs (`tool_receipts.rs`); a send owns
/// its idempotency in the gateway engine's receipt, written in the delivery's own transaction.
fn receipted(tools: Vec<ThreadTool>, options: &Arc<ThreadToolsOptions>) -> Vec<ThreadTool> {
    let store: Arc<dyn super::tool_receipts::ToolReceiptStore> = Arc::new(options.store.clone());
    let receipts = super::tool_receipts::ToolReceipts::new(store);
    let caller = options.caller_session_id.clone();
    let create_options = options.clone();
    tools
        .into_iter()
        .map(|tool| {
            if tool.name == "thread_send" || tool.name == "thread_handoff" {
                return tool;
            }
            let receipts = receipts.clone();
            let caller = caller.clone();
            let name = tool.name.clone();
            if name == "thread_create" {
                let create_options = create_options.clone();
                return ThreadTool {
                    execute: Arc::new(move |call_id: &str, args: Value| {
                        let receipts = receipts.clone();
                        let caller = caller.clone();
                        let create_options = create_options.clone();
                        let call_id = call_id.to_owned();
                        Box::pin(async move {
                            let input =
                                match super::contracts_create_params::ThreadCreateInput::parse(
                                    &args,
                                ) {
                                    Ok(input) => input,
                                    Err(failure) => return error_result(*failure),
                                };
                            let caller_id = (caller)();
                            let key = call_id.clone();
                            receipts
                                .execute("thread_create", &key, &caller_id, args, move |retrying| {
                                    let options = create_options.clone();
                                    let call_id = call_id.clone();
                                    Box::pin(async move {
                                        super::create_tool::create_body_parsed(
                                            options, call_id, input, retrying,
                                        )
                                        .await
                                    })
                                })
                                .await
                        })
                    }),
                    ..tool
                };
            }
            let inner = tool.execute.clone();
            ThreadTool {
                execute: Arc::new(move |call_id: &str, args: Value| {
                    let receipts = receipts.clone();
                    let inner = inner.clone();
                    let caller = caller.clone();
                    let name = name.clone();
                    let call_id = call_id.to_owned();
                    Box::pin(async move {
                        let caller_id = (caller)();
                        let key = call_id.clone();
                        let passed = args.clone();
                        receipts
                            .execute(&name, &key, &caller_id, args, move |_retrying| {
                                let inner = inner.clone();
                                let call_id = call_id.clone();
                                let args = passed.clone();
                                Box::pin(async move { (inner)(call_id.as_str(), args).await })
                            })
                            .await
                    })
                }),
                ..tool
            }
        })
        .collect()
}

/// The tools a session's registered extension ops add: `ext_<extension>_<toolName>`, each waiting on
/// its declared await.
pub type CallerResolver = Arc<dyn Fn(String) -> BoxFuture<Option<String>> + Send + Sync>;

/// Resolve only an exact durable address-book entry. A name/routing alias must never become a caller.
pub async fn resolve_caller_durable_id(
    resolve: &super::engine::GatewayResolve,
    runtime_id: &str,
) -> Option<String> {
    if runtime_id.is_empty() || runtime_id == "unknown" {
        return None;
    }
    match resolve(runtime_id, true).await {
        super::engine::GatewayResolution::Ok(target) if target.durable_id == runtime_id => {
            Some(target.durable_id)
        }
        _ => None,
    }
}

/// Compatibility surface without an address book fails closed; production uses the resolver below.
pub fn register_extension_tools(
    store: Arc<dyn GatewayStoreApi>,
    caller: Arc<dyn Fn() -> String + Send + Sync>,
) -> Vec<ThreadTool> {
    build_extension_tools(store, caller, Arc::new(|_| Box::pin(async { None })))
}

pub fn build_extension_tools(
    store: Arc<dyn GatewayStoreApi>,
    caller: Arc<dyn Fn() -> String + Send + Sync>,
    resolve: CallerResolver,
) -> Vec<ThreadTool> {
    build_extension_tools_with_originate(store, caller, resolve, None, Arc::new(|_| {}))
}

/// Tells an outbound op's committed send up the caller's openers; injected so the extension-tool adapter
/// does not reach the notice walk itself.
pub type OriginateNotice = Arc<
    dyn Fn(super::subsession_notice::OutsideSend) -> BoxFuture<Result<(), String>> + Send + Sync,
>;

pub fn build_extension_tools_with_originate(
    store: Arc<dyn GatewayStoreApi>,
    caller: Arc<dyn Fn() -> String + Send + Sync>,
    resolve: CallerResolver,
    notices: Option<Arc<super::subsession_notice::SubsessionNoticeDeps>>,
    log: Arc<dyn Fn(&str) + Send + Sync>,
) -> Vec<ThreadTool> {
    let originate: OriginateNotice = Arc::new(move |outside| {
        let notices = notices.clone();
        Box::pin(async move {
            match &notices {
                Some(deps) => {
                    super::subsession_notice::originate_subsession_notice(deps, &outside).await
                }
                None => Ok(()),
            }
        })
    });
    store
        .session_callable_ops()
        .into_iter()
        .map(|declared| {
            extension_tool(
                store.clone(),
                caller.clone(),
                resolve.clone(),
                declared,
                originate.clone(),
                log.clone(),
            )
        })
        .collect()
}

/// The outside send an outbound op answered with (`{ delivery_id, destination }`), or none when it
/// answered otherwise.
fn outside_send_of(
    result: &StoreExtensionResult<Value>,
    child: &str,
) -> Option<super::subsession_notice::OutsideSend> {
    let StoreExtensionResult::Ok { value } = result else {
        return None;
    };
    let delivery_id = value.get("delivery_id")?.as_str()?;
    if delivery_id.is_empty() {
        return None;
    }
    let destination = value.get("destination")?.as_str()?;
    Some(super::subsession_notice::OutsideSend {
        delivery_id: delivery_id.to_owned(),
        child: child.to_owned(),
        destination: destination.to_owned(),
    })
}

/// #15221 row 25: an outbound op's committed send is told up the caller's openers. A notice that cannot go is
/// logged and never turns the committed op into a failure; an op that is not outbound, refused, or run for no
/// resolved caller tells nobody.
async fn notice_outbound(
    outbound: bool,
    caller: Option<&str>,
    result: &StoreExtensionResult<Value>,
    originate: &OriginateNotice,
    log: &(dyn Fn(&str) + Send + Sync),
) {
    if !outbound {
        return;
    }
    let Some(outside) = caller.and_then(|caller| outside_send_of(result, caller)) else {
        return;
    };
    let delivery_id = outside.delivery_id.clone();
    if let Err(error) = originate(outside).await {
        log(&format!(
            "thread gateway: the sub-session notice of delivery {} stopped: {error}",
            super::remote::ports::escape_for_display(&delivery_id)
        ));
    }
}

fn extension_tool(
    store: Arc<dyn GatewayStoreApi>,
    caller: Arc<dyn Fn() -> String + Send + Sync>,
    resolve: CallerResolver,
    declared: DeclaredSessionOp,
    originate: OriginateNotice,
    log: Arc<dyn Fn(&str) + Send + Sync>,
) -> ThreadTool {
    let outbound = declared.entry.outbound == Some(true);
    ThreadTool {
        name: declared.registered_name,
        description: declared.entry.description.unwrap_or_default(),
        parameters: declared.entry.parameters,
        execute: Arc::new(move |_call_id: &str, args: Value| {
            let (store, caller, resolve, extension, op, originate, log) = (
                store.clone(),
                caller.clone(),
                resolve.clone(),
                declared.extension.clone(),
                declared.entry.op.clone(),
                originate.clone(),
                log.clone(),
            );
            Box::pin(async move {
                let caller_durable_id = resolve(caller()).await;
                let result = match &caller_durable_id {
                    Some(caller_durable_id) => store.extension_session_await(
                        &extension,
                        &op,
                        &args,
                        &SessionCaller {
                            caller_durable_id: caller_durable_id.clone(),
                        },
                        store.now(),
                    ),
                    None => StoreExtensionResult::refused(
                        super::store_extensions::StoreExtensionRefusalCode::CallerContextMissing,
                        "The calling session's durable id is not in the thread address book; the op was not run.",
                    ),
                };
                notice_outbound(
                    outbound,
                    caller_durable_id.as_deref(),
                    &result,
                    &originate,
                    log.as_ref(),
                )
                .await;
                match result {
                    StoreExtensionResult::Ok { value } => json!({"kind":"ok", "value":value}),
                    StoreExtensionResult::Refused { code, message } => {
                        json!({"kind":"refused", "code":code.as_str(), "message":message})
                    }
                }
            })
        }),
    }
}

pub async fn record_thread_creator(
    store: &dyn GatewayStoreApi,
    resolve: &super::engine::GatewayResolve,
    runtime_id: &str,
    created: &Value,
) -> Result<(), super::store_ops::StoreError> {
    if created["kind"] != "ok" {
        return Ok(());
    }
    let Some(created_id) = created["thread"]["thread_id"].as_str() else {
        return Ok(());
    };
    let creator = resolve_caller_durable_id(resolve, runtime_id).await;
    if let Some(creator) = &creator
        && creator != created_id
    {
        store.record_thread_creation(
            &super::store_extension_facade::ThreadCreationRecord {
                creator_durable_id: creator.clone(),
                created_durable_id: created_id.to_owned(),
                creator_device: None,
                created_device: None,
            },
            store.now(),
        )?;
    }
    Ok(())
}

/// This device's account id as the remote surface reads it now, `None` without one.
pub(crate) async fn this_device_of(options: &ThreadToolsOptions) -> Option<String> {
    let surface = options
        .remote
        .as_deref()
        .and_then(RemoteControlLocator::remote_surface)?;
    surface.sessions.this_device().await
}

/// The deps a sub-session notice walk runs on (#15221 row 25): each notice is a `thread_send` as the session
/// whose engine walks, queued behind its target's turn (never a steer), under its own key with the
/// `notice=` marker in the envelope header; a refused send stops the walk with its refusal as the error.
///
/// This device's id is read when each walk starts, from the remote surface. A notice to `<device>/<session>`
/// travels as `thread_send` to such an address does: through `remote` (the device service port
/// `with_remote_thread_tools` routes over), with the notice on its relay frame.
pub fn notice_deps(
    options: &Arc<ThreadToolsOptions>,
    remote: Option<Arc<dyn super::remote::RemoteThreadPort>>,
) -> super::subsession_notice::SubsessionNoticeDeps {
    let store = options.store.clone();
    let options_for_device = options.clone();
    let options_for_send = options.clone();
    super::subsession_notice::SubsessionNoticeDeps {
        store,
        this_device: Arc::new(move || {
            let options = options_for_device.clone();
            Box::pin(async move { this_device_of(&options).await })
        }),
        send: Arc::new(move |notice| {
            let options = options_for_send.clone();
            let remote = remote.clone();
            Box::pin(async move {
                let answered = match super::remote::route_address(&notice.address) {
                    Some(address) => match &remote {
                        Some(port) => {
                            port.send_with_options(
                                address,
                                notice.text.clone(),
                                super::remote::RemoteSendOptions {
                                    mode: Some(GatewayDeliveryMode::FollowUp),
                                    notice: Some(notice.notice.clone()),
                                    ..super::remote::RemoteSendOptions::default()
                                },
                            )
                            .await
                        }
                        None => error_result(thread_tool_failure(
                            "device_unavailable",
                            format!(
                                "No device service reaches device {}, so the notice to {} was not sent.",
                                address.device, address.session
                            ),
                            "Start this device's device service (mhc remote daemon) and retry.",
                            None,
                        )),
                    },
                    None => {
                        let mut args = serde_json::Map::new();
                        args.insert("thread".to_owned(), json!(notice.address));
                        args.insert("message".to_owned(), json!(notice.text));
                        args.insert("delivery".to_owned(), json!("follow_up"));
                        args.insert("idempotency_key".to_owned(), json!(notice.idempotency_key));
                        deliver_thread_send(
                            &options,
                            notice.from.clone(),
                            None,
                            &format!("notice:{}", notice.idempotency_key),
                            Value::Object(args),
                            Some(notice.notice.clone()),
                        )
                        .await
                    }
                };
                if answered.get("kind").and_then(Value::as_str) == Some("ok") {
                    return Ok(());
                }
                let code = answered
                    .get("error")
                    .and_then(|error| error.get("code"))
                    .and_then(Value::as_str)
                    .unwrap_or("error");
                let message = answered
                    .get("error")
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                Err(format!("{code}: {message}"))
            })
        }),
    }
}

/// Registry state persists across session starts; duplicate composed names skip every declaration.
#[derive(Default)]
pub struct ExtensionToolRegistration {
    mine: std::collections::HashSet<String>,
    reported: std::collections::HashSet<String>,
}
impl ExtensionToolRegistration {
    pub fn session_start(
        &mut self,
        tools: Vec<ThreadTool>,
        present: &[String],
        log: &dyn Fn(&str),
    ) -> Vec<ThreadTool> {
        let mut counts = std::collections::HashMap::new();
        for tool in &tools {
            *counts.entry(tool.name.clone()).or_insert(0usize) += 1;
        }
        tools
            .into_iter()
            .filter(|tool| {
                let why = if counts[&tool.name] > 1 {
                    Some("more than one extension declares it")
                } else if present.contains(&tool.name) && !self.mine.contains(&tool.name) {
                    Some("the session already has a tool by that name")
                } else {
                    None
                };
                if let Some(why) = why {
                    if self.reported.insert(tool.name.clone()) {
                        log(&format!(
                            "thread gateway: extension session tool {} was not registered: {why}",
                            super::remote::ports::escape_for_display(&tool.name)
                        ));
                    }
                    false
                } else {
                    self.mine.insert(tool.name.clone());
                    true
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn caller_identity_must_equal_address_book_durable_id() {
        let resolver: super::super::engine::GatewayResolve = Arc::new(|_, _| {
            Box::pin(async {
                super::super::engine::GatewayResolution::Ok(super::super::engine::GatewayTarget {
                    durable_id: "durable".into(),
                    endpoint: None,
                    liveness: super::super::adapter::EndpointLiveness::Dead,
                })
            })
        });
        assert_eq!(
            resolve_caller_durable_id(&resolver, "durable")
                .await
                .as_deref(),
            Some("durable")
        );
        for id in ["", "unknown", "rpc-1", "alias"] {
            assert_eq!(resolve_caller_durable_id(&resolver, id).await, None);
        }
    }

    #[test]
    fn colliding_declarations_and_non_owned_tools_never_replace() {
        let tool = |name: &str| ThreadTool {
            name: name.into(),
            description: String::new(),
            parameters: json!({}),
            execute: Arc::new(|_, _| Box::pin(async { Value::Null })),
        };
        let mut registry = ExtensionToolRegistration::default();
        let logs = std::sync::Mutex::new(Vec::new());
        let log = |line: &str| logs.lock().unwrap().push(line.to_owned());
        for _ in 0..2 {
            let accepted = registry.session_start(
                vec![tool("same"), tool("same"), tool("builtin"), tool("ours")],
                &["builtin".into()],
                &log,
            );
            assert_eq!(
                accepted
                    .iter()
                    .map(|tool| tool.name.as_str())
                    .collect::<Vec<_>>(),
                vec!["ours"]
            );
        }
        assert_eq!(logs.lock().unwrap().len(), 2);
        assert_eq!(
            registry
                .session_start(vec![tool("ours")], &["ours".into()], &log)
                .len(),
            1
        );
    }

    #[test]
    fn a_skipped_extension_tool_is_logged_with_its_name_escaped() {
        let tool = |name: &str| ThreadTool {
            name: name.into(),
            description: String::new(),
            parameters: json!({}),
            execute: Arc::new(|_, _| Box::pin(async { Value::Null })),
        };
        let mut registry = ExtensionToolRegistration::default();
        let logs = std::sync::Mutex::new(Vec::new());
        let log = |line: &str| logs.lock().unwrap().push(line.to_owned());
        let unsafe_name = "ext_a\u{1b}[31m\u{202e}b";
        let accepted = registry.session_start(
            vec![
                tool(unsafe_name),
                tool(unsafe_name),
                tool("ext_plain_zz_open"),
            ],
            &["ext_plain_zz_open".into()],
            &log,
        );
        assert!(accepted.is_empty());
        let logs = logs.into_inner().unwrap();
        assert_eq!(logs.len(), 2);
        for line in &logs {
            assert!(
                !line
                    .chars()
                    .any(|character| character.is_control() || character == '\u{202e}'),
                "{line:?}"
            );
        }
        assert!(
            logs[0].contains("ext_a\\u001b[31m\\u202eb"),
            "{:?}",
            logs[0]
        );
        assert!(logs[1].contains("ext_plain_zz_open"), "{:?}", logs[1]);
    }

    fn recorder() -> (
        OriginateNotice,
        Arc<std::sync::Mutex<Vec<super::super::subsession_notice::OutsideSend>>>,
    ) {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = seen.clone();
        let originate: OriginateNotice = Arc::new(move |outside| {
            recorded.lock().expect("seen").push(outside);
            Box::pin(async { Ok(()) })
        });
        (originate, seen)
    }

    #[test]
    fn an_outside_send_is_read_only_from_an_ok_answer_naming_both_fields() {
        let ok = |value: Value| StoreExtensionResult::Ok { value };
        assert_eq!(
            outside_send_of(
                &ok(json!({ "delivery_id": "dlv-1", "destination": "chat:C1" })),
                "child"
            ),
            Some(super::super::subsession_notice::OutsideSend {
                delivery_id: "dlv-1".into(),
                child: "child".into(),
                destination: "chat:C1".into(),
            })
        );
        for value in [
            json!({ "delivery_id": "dlv-1" }),
            json!({ "destination": "chat:C1" }),
            json!({ "delivery_id": "", "destination": "chat:C1" }),
            json!({ "delivery_id": 7, "destination": "chat:C1" }),
        ] {
            assert_eq!(
                outside_send_of(&ok(value.clone()), "child"),
                None,
                "{value}"
            );
        }
        let refused: StoreExtensionResult<Value> = StoreExtensionResult::refused(
            super::super::store_extensions::StoreExtensionRefusalCode::InvalidArguments,
            "no",
        );
        assert_eq!(outside_send_of(&refused, "child"), None);
    }

    #[test]
    fn only_a_committed_outbound_send_of_a_resolved_caller_originates_a_notice() {
        let sent = StoreExtensionResult::Ok {
            value: json!({ "delivery_id": "dlv-1", "destination": "chat:C1" }),
        };
        let refused: StoreExtensionResult<Value> = StoreExtensionResult::refused(
            super::super::store_extensions::StoreExtensionRefusalCode::InvalidArguments,
            "no",
        );
        let silent = |_: &str| panic!("nothing to log");
        for (outbound, caller, result) in [
            (false, Some("child"), &sent),
            (true, None, &sent),
            (true, Some("child"), &refused),
        ] {
            let (originate, seen) = recorder();
            futures::executor::block_on(notice_outbound(
                outbound, caller, result, &originate, &silent,
            ));
            assert!(seen.lock().expect("seen").is_empty());
        }
        let (originate, seen) = recorder();
        futures::executor::block_on(notice_outbound(
            true,
            Some("child"),
            &sent,
            &originate,
            &silent,
        ));
        assert_eq!(
            *seen.lock().expect("seen"),
            vec![super::super::subsession_notice::OutsideSend {
                delivery_id: "dlv-1".into(),
                child: "child".into(),
                destination: "chat:C1".into(),
            }]
        );
    }

    #[test]
    fn a_notice_that_cannot_go_is_logged_with_its_delivery_id() {
        let originate: OriginateNotice =
            Arc::new(|_| Box::pin(async { Err("device_unavailable: no device".to_owned()) }));
        let logs = std::sync::Mutex::new(Vec::new());
        let log = |line: &str| logs.lock().expect("logs").push(line.to_owned());
        futures::executor::block_on(notice_outbound(
            true,
            Some("child"),
            &StoreExtensionResult::Ok {
                value: json!({ "delivery_id": "dlv-1", "destination": "chat:C1" }),
            },
            &originate,
            &log,
        ));
        let logs = logs.into_inner().expect("logs");
        assert_eq!(logs.len(), 1);
        assert!(
            logs[0].contains("dlv-1") && logs[0].contains("device_unavailable"),
            "{logs:?}"
        );
    }

    #[test]
    fn an_extension_tool_is_named_in_its_own_namespace() {
        let declared = DeclaredSessionOp {
            entry: super::super::store_extensions::SessionCallableOp {
                op: "open".into(),
                parameters: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
                target_arg: None,
                internal: None,
                tool_name: Some("open".into()),
                description: Some("Open.".into()),
                await_spec: None,
                wake: None,
                outbound: None,
            },
            extension: "alpha".into(),
            registered_name: "ext_alpha_open".into(),
        };
        assert_eq!(
            super::super::extension_registrations::registered_tool_name(
                &declared.extension,
                "open"
            ),
            declared.registered_name
        );
    }
}
