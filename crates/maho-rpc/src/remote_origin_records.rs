//! senpi#4324: check records from a declared remote origin before the host can intercept them.
//! mhc has no delegated connections. Only an accepted connection-level `set_client_info` can
//! opt in; a field on an individual command cannot grant a delegation or clear the origin.
use crate::host_handoff_admission::{
    ADMIT_HANDOFF_COMMAND, DRAIN_FOR_HANDOFF_COMMAND, parse_wire_engine,
};
use crate::rpc_input_validation as input;
use crate::rpc_types::{ResponseRecordType, RpcInboundRecord, RpcResponse, RpcResponseResult};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::Mutex;

const REMOTE_RECORD_INVALID: &str = "remote_record_invalid";

#[derive(Default)]
pub(crate) struct RemoteOrigins(Mutex<HashSet<String>>);

impl RemoteOrigins {
    pub(crate) fn declare(&self, connection: &str) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(connection.to_owned());
    }

    pub(crate) fn release(&self, connection: &str) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(connection);
    }

    pub(crate) fn refusal(
        &self,
        connection: &str,
        record: &Value,
        line: &str,
    ) -> Option<RpcResponse> {
        // begin_handover is private to the handover gate, which parses it on every connection.
        if record["type"] == crate::host_handover_wire::BEGIN_HANDOVER_COMMAND
            || !self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(connection)
        {
            return None;
        }
        let reason = validation_error(record, line)?;
        Some(RpcResponse {
            id: record["id"].as_str().map(str::to_owned),
            record_type: ResponseRecordType::Response,
            command: record["type"].as_str().unwrap_or("parse").to_owned(),
            session_id: None,
            result: RpcResponseResult::Error {
                error: format!("{REMOTE_RECORD_INVALID}: {reason}"),
                error_code: Some(REMOTE_RECORD_INVALID.to_owned()),
                error_data: None,
            },
        })
    }
}

fn validation_error(record: &Value, line: &str) -> Option<String> {
    if let Some(error) = input::rpc_command_shape_error(record) {
        return Some(error.to_owned());
    }
    let limit = crate::jsonl::MAX_RPC_LINE_CHARACTERS;
    if line.len() > limit && line.encode_utf16().count() > limit {
        return Some(format!("the record exceeds {limit} characters of JSON."));
    }
    let Some(kind) = record["type"].as_str() else {
        return Some("type must be a string.".to_owned());
    };
    // The host intercepts these commands outside RpcInboundRecord. Check their wire fields
    // here, without running the operation or echoing a deserializer's input in a refusal.
    let matches_schema = match kind {
        crate::host_conditional_drain::DRAIN_IF_IDLE_COMMAND => record["instanceId"].is_string(),
        ADMIT_HANDOFF_COMMAND => {
            record.get("allow_downgrade").is_none_or(Value::is_boolean)
                && parse_wire_engine(record.get("successor_engine")).is_ok()
        }
        DRAIN_FOR_HANDOFF_COMMAND => record["admission_id"].is_string(),
        "move_session" => crate::session_move_commands::validate_move_request(record).is_ok(),
        "find_session" => record["durableSessionId"]
            .as_str()
            .is_some_and(|id| !id.trim().is_empty()),
        _ => RpcInboundRecord::deserialize(record).is_ok(),
    };
    if !matches_schema
        || ["id", "sessionId", "admissionId"]
            .iter()
            .any(|key| record.get(*key).is_some_and(|v| !v.is_string()))
    {
        let name: String = kind.chars().take(64).collect();
        return Some(format!("{name}: does not match its schema."));
    }
    field_bounds_error(kind, record).map(|reason| format!("{kind}: {reason}"))
}

fn field_bounds_error(kind: &str, record: &Value) -> Option<String> {
    if let Some(error) = input::rpc_command_payload_error(record)
        .map(str::to_owned)
        .or_else(|| input::rpc_message_length_error(record))
    {
        return Some(error);
    }
    if matches!(
        kind,
        "open_session" | "warm" | "park_session" | "claim_session"
    ) && let Some(error) = input::session_context_error(record.get("context"))
    {
        return Some(error);
    }
    let telemetry = || {
        record
            .get("telemetry")
            .and_then(input::session_telemetry_consent_error)
            .map(str::to_owned)
    };
    match kind {
        "open_session" | "claim_session" => {
            input::retry_fallback_error(record.get("retryFallback"))
                .or_else(|| crate::session_caller_env::session_env_shape_error(record.get("env")))
                .or_else(telemetry)
        }
        "attach_session" => telemetry(),
        "set_retry_fallback" => input::retry_fallback_error(record.get("retryFallback")),
        _ => None,
    }
}
