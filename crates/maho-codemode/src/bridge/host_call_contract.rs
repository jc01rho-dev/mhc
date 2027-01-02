//! Port of senpi `bridge/host-call-contract.ts` (senpi#9093): a cell's calls to a standalone eval binding. The
//! kernel sends a name, an input and the opaque token of the run it came from; the scope, the deadline and
//! the size limits are the host's.

use crate::tool::{
    image::validate_display_image,
    image_integrity::validate_encoded_image_bytes,
    nested_tool_deadline::{NestedToolTimeoutError, with_nested_tool_deadline},
};
use base64::Engine;
use maho_ai::utils::{
    abort::{AbortController, AbortReason, AbortSignal, race_with_abort_signal},
    abort_signals::combine_abort_signals,
};
use maho_ext_api::{
    EvalBindingInfo, EvalBindingScope, ExtensionFailure, ExtensionFuture, ExtensionRuntime,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, PoisonError};

pub const BINDING_CALL: &str = "__eval_binding__";
const JSON_BYTES: usize = 1024 * 1024;
const IMAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_JSON_DEPTH: usize = 64;
const TIMEOUT_MS: u64 = 55_000;

/// The extension runtime a cell's binding calls reach.
pub trait BindingHost: Send + Sync {
    fn bindings(&self) -> Result<Vec<EvalBindingInfo>, ExtensionFailure>;
    fn dispatch(
        &self,
        name: String,
        input: Value,
        scope: EvalBindingScope,
    ) -> ExtensionFuture<'static, Value>;
}
impl BindingHost for ExtensionRuntime {
    fn bindings(&self) -> Result<Vec<EvalBindingInfo>, ExtensionFailure> {
        self.get_eval_bindings()
    }
    fn dispatch(
        &self,
        name: String,
        input: Value,
        scope: EvalBindingScope,
    ) -> ExtensionFuture<'static, Value> {
        let runtime = self.clone();
        Box::pin(async move { runtime.dispatch_eval_binding(&name, input, scope).await })
    }
}

/// One run's authority to call bindings: the host's scope and the token that names it.
pub struct BindingCell {
    pub scope: EvalBindingScope,
    pub token: String,
    host: Arc<dyn BindingHost>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum HostCallContractError {
    #[error("host_call_unknown")]
    Unknown,
    #[error("host_call_stale_scope")]
    StaleScope,
    #[error("host_call_cancelled")]
    Cancelled,
    #[error("host_call_invalid_json")]
    InvalidJson,
    #[error("host_call_result_too_large")]
    ResultTooLarge,
    #[error("host_call_invalid_image")]
    InvalidImage,
}
impl HostCallContractError {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Unknown => "host_call_unknown",
            Self::StaleScope => "host_call_stale_scope",
            Self::Cancelled => "host_call_cancelled",
            Self::InvalidJson => "host_call_invalid_json",
            Self::ResultTooLarge => "host_call_result_too_large",
            Self::InvalidImage => "host_call_invalid_image",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BindingDispatchError {
    #[error(transparent)]
    Contract(#[from] HostCallContractError),
    #[error(transparent)]
    Timeout(#[from] NestedToolTimeoutError),
    /// The binding's own failure, or the runtime refusing the call.
    #[error(transparent)]
    Binding(ExtensionFailure),
}
impl BindingDispatchError {
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Contract(error) => Some(error.code()),
            Self::Timeout(_) => Some(NestedToolTimeoutError::CODE),
            Self::Binding(failure) => failure.code.as_deref(),
        }
    }
}

#[derive(Default)]
struct BindingEpoch {
    session_id: String,
    generation: u64,
    turn_index: u64,
    turn: AbortController,
}

/// An epoch, not just a numeric turn: a later prompt can start at turn zero again.
pub struct BindingSession {
    host: Arc<dyn BindingHost>,
    epoch: Mutex<BindingEpoch>,
}
impl BindingSession {
    pub fn new(host: Arc<dyn BindingHost>) -> Self {
        Self {
            host,
            epoch: Mutex::default(),
        }
    }
    pub fn start(&self, session_id: &str, generation: u64) {
        self.replace_turn(|epoch| {
            epoch.session_id = session_id.into();
            epoch.generation = generation;
            epoch.turn_index = 0;
        });
    }
    /// Ends every call of the previous turn. Ignored while no session runs.
    pub fn begin_turn(&self, index: u64) {
        if self.lock().session_id.is_empty() {
            return;
        }
        self.replace_turn(|epoch| epoch.turn_index = index);
    }
    pub fn close(&self) {
        self.replace_turn(|epoch| epoch.session_id.clear());
    }
    pub fn bind(&self, cell_id: &str, signal: &AbortSignal) -> BindingCell {
        let epoch = self.lock();
        BindingCell {
            host: Arc::clone(&self.host),
            token: uuid::Uuid::new_v4().to_string(),
            scope: EvalBindingScope {
                session_id: epoch.session_id.clone(),
                generation: epoch.generation,
                cell_id: cell_id.into(),
                turn_index: epoch.turn_index,
                scope_id: uuid::Uuid::new_v4().to_string(),
                signal: any_signal(&epoch.turn.signal(), signal),
            },
        }
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, BindingEpoch> {
        self.epoch.lock().unwrap_or_else(PoisonError::into_inner)
    }
    /// Aborts the replaced turn after the lock is released: its listeners run the bindings' own code.
    fn replace_turn(&self, update: impl FnOnce(&mut BindingEpoch)) {
        let ended = {
            let mut epoch = self.lock();
            update(&mut epoch);
            std::mem::take(&mut epoch.turn)
        };
        let stale = HostCallContractError::StaleScope;
        ended.abort(Some(
            AbortReason::new("HostCallContractError", stale.code()).with_payload(stale),
        ));
    }
}

/// `AbortSignal.any` for two signals that live no longer than the cell.
fn any_signal(first: &AbortSignal, second: &AbortSignal) -> AbortSignal {
    combine_abort_signals(&[Some(first.clone()), Some(second.clone())])
        .signal
        .unwrap_or_else(|| first.clone())
}

/// Bounds the traversal before serializing: nested or oversized values stop early.
fn checked_json(
    value: &Value,
    overflow: HostCallContractError,
) -> Result<(), HostCallContractError> {
    fn visit(
        item: &Value,
        depth: usize,
        remaining: &mut usize,
        overflow: HostCallContractError,
    ) -> Result<(), HostCallContractError> {
        let cost = match item {
            Value::String(text) => text.encode_utf16().count() + 2,
            _ => 1,
        };
        *remaining = remaining.checked_sub(cost).ok_or(overflow)?;
        if depth > MAX_JSON_DEPTH {
            return Err(HostCallContractError::InvalidJson);
        }
        match item {
            Value::Array(items) => {
                for child in items {
                    visit(child, depth + 1, remaining, overflow)?;
                }
            }
            Value::Object(fields) => {
                for (key, child) in fields {
                    *remaining = remaining
                        .checked_sub(key.encode_utf16().count() + 3)
                        .ok_or(overflow)?;
                    visit(child, depth + 1, remaining, overflow)?;
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
        }
        Ok(())
    }
    let mut remaining = JSON_BYTES;
    visit(value, 0, &mut remaining, overflow)?;
    let encoded = serde_json::to_vec(value).map_err(|_| HostCallContractError::InvalidJson)?;
    if encoded.len() > JSON_BYTES {
        return Err(overflow);
    }
    Ok(())
}

fn bounded(value: Value) -> Result<Value, HostCallContractError> {
    if value["type"] != "image" {
        checked_json(&value, HostCallContractError::ResultTooLarge)?;
        return Ok(value);
    }
    let (Some(data), Some(mime_type)) = (value["data"].as_str(), value["mimeType"].as_str()) else {
        return Err(HostCallContractError::InvalidImage);
    };
    if data.len() > IMAGE_BYTES {
        return Err(HostCallContractError::ResultTooLarge);
    }
    let (data, detected) =
        validate_display_image(data).ok_or(HostCallContractError::InvalidImage)?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&data)
        .map_err(|_| HostCallContractError::InvalidImage)?;
    if detected.is_empty()
        || detected != mime_type
        || validate_encoded_image_bytes(&bytes, &detected).is_some()
    {
        return Err(HostCallContractError::InvalidImage);
    }
    Ok(json!({"type":"image","data":data,"mimeType":detected}))
}

/// The transport carries only the opaque run token. Never merge kernel input into the host-issued scope.
pub async fn dispatch_binding(
    cell: Option<&BindingCell>,
    token: Option<&str>,
    args: &Value,
    transport: Option<&AbortSignal>,
) -> Result<Value, BindingDispatchError> {
    let cell = cell
        .filter(|cell| {
            !cell.scope.session_id.is_empty()
                && !cell.scope.cell_id.is_empty()
                && cell.scope.generation >= 1
                && token == Some(cell.token.as_str())
        })
        .ok_or(HostCallContractError::StaleScope)?;
    let parent = &transport.map_or_else(
        || cell.scope.signal.clone(),
        |transport| any_signal(&cell.scope.signal, transport),
    );
    if parent.aborted() {
        return Err(cancellation(parent).into());
    }
    let name = args["name"]
        .as_str()
        .ok_or(HostCallContractError::Unknown)?;
    if !cell
        .host
        .bindings()
        .map_err(BindingDispatchError::Binding)?
        .iter()
        .any(|binding| binding.name == name)
    {
        return Err(HostCallContractError::Unknown.into());
    }
    let input = args
        .get("input")
        .ok_or(HostCallContractError::InvalidJson)?
        .clone();
    checked_json(&input, HostCallContractError::InvalidJson)?;
    // Only the host sets the deadline. A binding may ignore abort, so stop waiting independently.
    with_nested_tool_deadline(
        BINDING_CALL,
        &Value::Null,
        parent,
        |deadline| call_binding(cell, name, input, parent, deadline),
        TIMEOUT_MS,
    )
    .await?
}

async fn call_binding(
    cell: &BindingCell,
    name: &str,
    input: Value,
    parent: &AbortSignal,
    deadline: AbortSignal,
) -> Result<Value, BindingDispatchError> {
    // The deadline's own signal leaves its parent when the call settles; the binding may keep this one.
    let signal = any_signal(parent, &deadline);
    let call = cell.host.dispatch(
        name.to_owned(),
        input,
        EvalBindingScope {
            signal: signal.clone(),
            ..cell.scope.clone()
        },
    );
    let result = race_with_abort_signal(call, &signal)
        .await
        .map_err(|_| cancellation(&signal))?
        .map_err(BindingDispatchError::Binding)?;
    if signal.aborted() {
        return Err(cancellation(&signal).into());
    }
    Ok(bounded(result)?)
}

fn cancellation(signal: &AbortSignal) -> HostCallContractError {
    signal
        .reason()
        .and_then(|reason| reason.payload::<HostCallContractError>().copied())
        .unwrap_or(HostCallContractError::Cancelled)
}
