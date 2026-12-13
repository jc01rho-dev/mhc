//! Port of senpi mcp/elicitation.ts: legacy (2025-11-25) `elicitation/create`.
//!
//! Forms and URL-mode consent use the same collectors as modern MRTR (`modern/elicitation.rs`,
//! `modern/url_elicitation.rs`): every prompt names the requesting server, and the user can Decline as well as
//! Cancel. Prompts go through sequential ui primitives (input/select; never custom UI). Without a UI the request
//! fails with a processing error, never a user refusal. Each request is bounded by a timeout that resolves to
//! cancel.
use crate::modern::url_elicitation::collect_url_consent;
use crate::{
    form_types::{
        McpFormInput, McpFormOutcomeKind, McpFormServer, McpFormServerSource, private_mcp_forms,
    },
    modern::form_schema::validate_mrtr_form,
    request_origin::{LegacyMcpOperationLookup, legacy_mcp_operation},
    transport_sdk::McpClient,
};
use maho_ext_api::{AbortSignal, ExtensionUi};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

/// Upstream `UrlConsent`: answers one `-32042` URL request by showing the consent dialog. `None` means no human
/// can answer, so the caller keeps the original error.
pub type LegacyUrlConsent = Arc<
    dyn Fn(String, url::Url) -> Pin<Box<dyn Future<Output = Option<bool>> + Send>> + Send + Sync,
>;

/// Upstream `registerLegacyUrlConsent`: store the consenter on the physical client so a `-32042` tool error can
/// reach it (`answer_url_elicitation_required`). Hosts without elicitation never register one.
pub fn register_legacy_url_consent(client: &McpClient, consent: LegacyUrlConsent) {
    *client
        .protocol
        .legacy_url_consent
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(consent);
}

/// The consenter stored for a client (upstream `consents.get(physicalMcpClient(client))`).
pub fn legacy_url_consent(client: &McpClient) -> Option<LegacyUrlConsent> {
    client
        .protocol
        .legacy_url_consent
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

pub const MCP_ELICITATION_TIMEOUT_MS: u64 = 300000;
/// JSON-RPC `ErrorCode.InternalError`.
pub const INTERNAL_ERROR: i64 = -32603;
/// Declared empty on purpose: maximum server compatibility (form mode; private presenters show forms only).
pub fn mcp_client_elicitation_capability() -> Value {
    json!({"elicitation":{}})
}
/// Private presenters show forms only; host UIs also show URL-mode consent.
pub fn mcp_client_capabilities(elicitation_enabled: bool, url_mode: bool) -> Value {
    if !elicitation_enabled {
        return json!({});
    }
    if url_mode {
        crate::modern::url_elicitation::mcp_elicitation_form_and_url_capability()
    } else {
        mcp_client_elicitation_capability()
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ElicitationAction {
    Accept,
    Decline,
    Cancel,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElicitationResponse {
    pub action: ElicitationAction,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<Map<String, Value>>,
}
/// A JSON-RPC error reply; never echoes the server's form body (`data` is always absent).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ElicitationRejection {
    pub code: i64,
    pub message: String,
}
impl ElicitationRejection {
    pub fn to_json(&self) -> Value {
        json!({"code": self.code, "message": self.message})
    }
}
fn reject() -> ElicitationRejection {
    ElicitationRejection {
        code: INTERNAL_ERROR,
        message: "Elicitation cannot be processed".into(),
    }
}
fn reject_private() -> ElicitationRejection {
    ElicitationRejection {
        code: INTERNAL_ERROR,
        message: "Elicitation processing unavailable".into(),
    }
}
fn response(action: ElicitationAction) -> ElicitationResponse {
    ElicitationResponse {
        action,
        content: None,
    }
}

/// The readiness half of upstream `McpElicitationUiProvider` (`enforced`, `eligible`, `subscribe`). A pooled
/// connection installs an aggregate over its leases (shared-connection.ts); otherwise readiness is read from
/// the connection's own UI.
pub type McpFormReadinessSubscribe =
    Arc<dyn Fn(Arc<dyn Fn() + Send + Sync>) -> crate::form_types::McpFormUnsubscribe + Send + Sync>;

#[derive(Clone)]
pub struct McpFormReadiness {
    pub enforced: Arc<dyn Fn() -> bool + Send + Sync>,
    pub eligible: Arc<dyn Fn() -> bool + Send + Sync>,
    pub subscribe: McpFormReadinessSubscribe,
}
/// Upstream `uiProvider?.enforced?.()`, falling back to the UI's own private binding.
pub fn mcp_forms_enforced(
    readiness: Option<&McpFormReadiness>,
    ui: Option<&Arc<dyn ExtensionUi>>,
) -> bool {
    match readiness {
        Some(readiness) => (readiness.enforced)(),
        None => ui.is_some_and(|ui| private_mcp_forms(ui).is_some()),
    }
}
/// Upstream `legacyMcpFormEligible(provider, enabled)`: a provider's `eligible` wins over the UI's binding.
pub fn legacy_mcp_form_eligible_with(
    readiness: Option<&McpFormReadiness>,
    ui: Option<&Arc<dyn ExtensionUi>>,
    enabled: bool,
) -> bool {
    if !enabled {
        return false;
    }
    match readiness {
        Some(readiness) => (readiness.eligible)(),
        None => legacy_mcp_form_eligible(ui, enabled),
    }
}

/// Whether legacy forms may be advertised: a host-enforced private binding must have a ready presenter.
pub fn legacy_mcp_form_eligible(ui: Option<&Arc<dyn ExtensionUi>>, enabled: bool) -> bool {
    if !enabled {
        return false;
    }
    match ui.and_then(private_mcp_forms) {
        None => true,
        Some(binding) => (binding.capture)().is_some_and(|presenter| (presenter.ready)()),
    }
}

async fn private_elicitation(
    client: &McpClient,
    params: &Value,
    request_id: &Value,
    timeout: Duration,
) -> Result<Value, ElicitationRejection> {
    let (origin, signal) = match legacy_mcp_operation(client) {
        LegacyMcpOperationLookup::One { origin, signal } => (origin, signal),
        LegacyMcpOperationLookup::None | LegacyMcpOperationLookup::Ambiguous => {
            return Err(reject_private());
        }
    };
    let Some(presenter) = origin
        .private_form
        .clone()
        .filter(|presenter| (presenter.ready)())
    else {
        return Err(reject_private());
    };
    let message = params.get("message").and_then(Value::as_str);
    let mode_ok = params
        .get("mode")
        .is_none_or(|mode| mode.as_str() == Some("form"));
    let schema = params
        .get("requestedSchema")
        .cloned()
        .unwrap_or(Value::Null);
    let (Some(message), true, true, Some(schema)) = (
        message,
        mode_ok,
        validate_mrtr_form(&schema),
        schema.as_object().cloned(),
    ) else {
        return Err(reject_private());
    };
    let id = request_id
        .as_str()
        .map_or_else(|| request_id.to_string(), str::to_owned);
    let operation = crate::wrap::McpHostSignal::follow(&signal);
    let outcome = (presenter.present)(McpFormInput {
        operation_id: id.clone(),
        input_id: id,
        round: 0,
        server: McpFormServer {
            label: origin.server_label.clone(),
            source: origin.server_source.unwrap_or(McpFormServerSource::User),
        },
        message: message.into(),
        schema: Value::Object(schema),
        operation_signal: operation.signal.clone(),
        operation_current: None,
        presentation_signal: presenter.signal.clone(),
        deadline_ms: timeout.as_secs_f64() * 1000.0,
    })
    .await;
    match outcome.kind {
        // The presenter answers with a validated `MrtrInputResponse` as JSON; re-validate before the server sees it.
        McpFormOutcomeKind::Result(result) if !signal.is_aborted() && origin.current() => {
            serde_json::from_value::<crate::modern::elicitation::MrtrInputResponse>(result)
                .and_then(serde_json::to_value)
                .map_err(|_| reject_private())
        }
        _ => Err(reject_private()),
    }
}

/// The client's `elicitation/create` handler (upstream `configureMcpElicitation`).
/// JSON-RPC code of a sender demanding URL-mode consent before the call runs (upstream
/// `URL_ELICITATION_REQUIRED`).
pub const URL_ELICITATION_REQUIRED: i64 = -32042;

pub async fn handle_client_elicitation(
    client: &Arc<McpClient>,
    ui: Option<&Arc<dyn ExtensionUi>>,
    params: &Value,
    request_id: &Value,
    timeout: Duration,
) -> Result<Value, ElicitationRejection> {
    let enforced = client
        .protocol
        .private_forms
        .load(std::sync::atomic::Ordering::Acquire)
        || ui.is_some_and(|ui| private_mcp_forms(ui).is_some());
    // Unsolicited requests without an advertised capability never claim UI support.
    if client.protocol.legacy_form_eligible() == Some(false) {
        return Err(if enforced { reject_private() } else { reject() });
    }
    if enforced {
        // Private validation prevents error data from echoing malformed form bodies.
        return private_elicitation(client, params, request_id, timeout).await;
    }
    let result = handle_mcp_elicitation(ui, params, timeout, &client.server).await?;
    serde_json::to_value(result).map_err(|_| reject())
}

pub async fn handle_mcp_elicitation(
    ui: Option<&Arc<dyn ExtensionUi>>,
    params: &Value,
    timeout: Duration,
    server_label: &str,
) -> Result<ElicitationResponse, ElicitationRejection> {
    let Some(ui) = ui else {
        return Err(reject());
    };
    handle_mcp_elicitation_with_browser(
        ui,
        params,
        timeout,
        server_label,
        &crate::auth::challenge_login::system_browser_opener(),
    )
    .await
}

/// One legacy `elicitation/create`: URL mode asks for consent and opens the browser only on Open; a form goes
/// through the shared modern collector. A schema the collector cannot show faithfully is a processing error.
pub async fn handle_mcp_elicitation_with_browser(
    ui: &Arc<dyn ExtensionUi>,
    params: &Value,
    timeout: Duration,
    server_label: &str,
    open: &crate::auth::challenge_login::BrowserOpener,
) -> Result<ElicitationResponse, ElicitationRejection> {
    let message = params.get("message").and_then(Value::as_str).unwrap_or("");
    match params.get("mode").and_then(Value::as_str) {
        Some("url") => {
            let Some(url) = params
                .get("url")
                .and_then(crate::modern::url_elicitation::parse_elicitation_url)
            else {
                return Err(ElicitationRejection {
                    code: -32602,
                    message: "Elicitation URL is not allowed".into(),
                });
            };
            let presentation = crate::modern::url_elicitation::presentation_for_ui(ui);
            return run_mcp_elicitation_with_timeout(timeout, move |signal| async move {
                collect_url_consent(&presentation, server_label, message, &url, &signal, open).await
            })
            .await;
        }
        None | Some("form") => {}
        Some(_) => return Err(reject()),
    }
    let Some(schema) = params.get("requestedSchema") else {
        return Err(reject());
    };
    run_elicitation_form(ui, server_label, message, schema, timeout).await
}

/// Runs one collector under the elicitation timeout: on expiry the collector's signal aborts and it resolves to
/// cancel, so a wedged dialog can never wedge the pipeline.
async fn run_mcp_elicitation_with_timeout<F, Fut>(
    timeout: Duration,
    collect: F,
) -> Result<ElicitationResponse, ElicitationRejection>
where
    F: FnOnce(AbortSignal) -> Fut,
    Fut: std::future::Future<Output = crate::modern::elicitation::MrtrInputResponse>,
{
    let abort = AbortSignal::default();
    let result = tokio::time::timeout(timeout, collect(abort.clone())).await;
    abort.abort();
    match result {
        // URL-mode consent: an accept carries no content.
        Ok(answer) => Ok(match answer {
            crate::modern::elicitation::MrtrInputResponse::Accept { .. } => ElicitationResponse {
                action: ElicitationAction::Accept,
                content: None,
            },
            crate::modern::elicitation::MrtrInputResponse::Decline => {
                response(ElicitationAction::Decline)
            }
            crate::modern::elicitation::MrtrInputResponse::Cancel => {
                response(ElicitationAction::Cancel)
            }
        }),
        Err(_) => Ok(response(ElicitationAction::Cancel)),
    }
}

/// Answer a legacy `-32042` through a registered consenter (upstream `answerUrlElicitationRequired` with the
/// client's consent): a malformed payload, or a consenter that cannot answer, yields `None` so the caller
/// keeps the original error. `server_label`/`open` are unused here — the consenter already bound them.
pub async fn answer_url_elicitation_required_with(
    consent: &LegacyUrlConsent,
    error: &Value,
    entries: &[Value],
    server_label: &str,
    open: &crate::auth::challenge_login::BrowserOpener,
) -> Option<Value> {
    if error.get("code").and_then(Value::as_i64) != Some(URL_ELICITATION_REQUIRED) {
        return None;
    }
    let _ = (server_label, open);
    let mut requests = Vec::new();
    for entry in entries {
        let url = (entry.get("mode").and_then(Value::as_str) == Some("url"))
            .then(|| {
                entry
                    .get("url")
                    .and_then(crate::modern::url_elicitation::parse_elicitation_url)
            })
            .flatten()?;
        let message = entry.get("message")?.as_str()?;
        requests.push((message.to_owned(), url));
    }
    let mut opened = false;
    for (message, url) in requests {
        let accepted = consent(message, url).await?;
        if !accepted {
            let text = if opened {
                "The MCP server needs the user to complete a step in the browser before this tool can run. "
                    .to_owned()
                    + "The user completed an earlier step, then did not continue. The tool call did not run."
            } else {
                "The MCP server needs the user to complete a step in the browser before this tool can run, and the user did not continue. The tool call did not run.".to_owned()
            };
            return Some(json!({"content":[{"type":"text","text":text}],"isError":true}));
        }
        opened = true;
    }
    Some(
        json!({"content":[{"type":"text","text":"The MCP server needs the user to complete a step in the browser before this tool can run. The user was sent to complete it. Retry this tool call after the user confirms the step is done."}],"isError":true}),
    )
}

/// Answer a legacy `-32042` tool-call error: show each requested URL through the consent dialog, then tell the
/// model the call needs a retry. `None` when the error is not a well-formed `-32042` or no human can answer, so
/// the caller keeps the original error.
pub async fn answer_url_elicitation_required(
    ui: Option<&Arc<dyn ExtensionUi>>,
    error: &Value,
    server_label: &str,
    open: &crate::auth::challenge_login::BrowserOpener,
    timeout: Duration,
) -> Option<Value> {
    if error.get("code").and_then(Value::as_i64) != Some(URL_ELICITATION_REQUIRED) {
        return None;
    }
    let entries = error.get("data")?.get("elicitations")?.as_array()?;
    if entries.is_empty() {
        return None;
    }
    let mut requests = Vec::new();
    for entry in entries {
        let url = (entry.get("mode").and_then(Value::as_str) == Some("url"))
            .then(|| {
                entry
                    .get("url")
                    .and_then(crate::modern::url_elicitation::parse_elicitation_url)
            })
            .flatten()?;
        let message = entry.get("message")?.as_str()?;
        requests.push((message.to_owned(), url));
    }
    let ui = ui?;
    if private_mcp_forms(ui).is_some() {
        return None;
    }
    let mut opened = false;
    for (message, url) in &requests {
        let presentation = crate::modern::url_elicitation::presentation_for_ui(ui);
        let signal = AbortSignal::default();
        let collected = tokio::time::timeout(timeout, async {
            collect_url_consent(&presentation, server_label, message, url, &signal, open).await
        })
        .await;
        signal.abort();
        // A timeout is a non-accept (the user did not continue), never the raw error: the guidance still
        // tells the model the call did not run.
        let answer = match collected {
            Ok(answer) => answer,
            Err(_) => crate::modern::elicitation::MrtrInputResponse::Cancel,
        };
        if !answer.accepted() {
            let text = if opened {
                "The MCP server needs the user to complete a step in the browser before this tool can run. "
                    .to_owned()
                    + "The user completed an earlier step, then did not continue. The tool call did not run."
            } else {
                "The MCP server needs the user to complete a step in the browser before this tool can run, and the user did not continue. The tool call did not run.".to_owned()
            };
            return Some(json!({"content":[{"type":"text","text":text}],"isError":true}));
        }
        opened = true;
    }
    Some(
        json!({"content":[{"type":"text","text":"The MCP server needs the user to complete a step in the browser before this tool can run. The user was sent to complete it. Retry this tool call after the user confirms the step is done."}],"isError":true}),
    )
}
async fn collect_mrtr_form_timed(
    presentation: &maho_core::mcp_mrtr_presentations::McpMrtrPresentation,
    server_label: &str,
    message: &str,
    schema: &Value,
    signal: &AbortSignal,
) -> Result<crate::modern::elicitation::MrtrInputResponse, crate::modern::errors::McpMrtrError> {
    crate::modern::elicitation::collect_mrtr_form(
        presentation,
        server_label,
        message,
        schema,
        signal,
    )
    .await
}

pub async fn run_elicitation_form(
    ui: &Arc<dyn ExtensionUi>,
    server_label: &str,
    message: &str,
    schema: &Value,
    timeout: Duration,
) -> Result<ElicitationResponse, ElicitationRejection> {
    if !validate_mrtr_form(schema) {
        return Err(reject());
    }
    let presentation = crate::modern::url_elicitation::presentation_for_ui(ui);
    // The timeout owns this signal: on expiry it aborts the collector (which then resolves to cancel) instead of
    // abandoning a live future that still holds the presented binding (review MEDIUM).
    let signal = AbortSignal::default();
    let collected = tokio::time::timeout(
        timeout,
        collect_mrtr_form_timed(&presentation, server_label, message, schema, &signal),
    )
    .await;
    signal.abort();
    match collected {
        Ok(collected) => match collected {
            Ok(answer) => Ok(match answer {
                crate::modern::elicitation::MrtrInputResponse::Accept { content } => {
                    ElicitationResponse {
                        action: ElicitationAction::Accept,
                        content: Some(content),
                    }
                }
                crate::modern::elicitation::MrtrInputResponse::Decline => {
                    response(ElicitationAction::Decline)
                }
                crate::modern::elicitation::MrtrInputResponse::Cancel => {
                    response(ElicitationAction::Cancel)
                }
            }),
            Err(_) => Err(reject()),
        },
        Err(_) => Ok(response(ElicitationAction::Cancel)),
    }
}
