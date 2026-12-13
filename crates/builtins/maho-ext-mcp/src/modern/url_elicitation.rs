//! Port of senpi mcp/modern/url-elicitation.ts (senpi#7854): URL-mode elicitation consent for both eras.
//!
//! The only URLs offered are https, or http on a loopback host, without userinfo and at most 2,048 characters. The
//! URL opens in the system browser only after the user chooses Open; it is never fetched and never handed to the model.
use super::elicitation::{MrtrInputResponse, inert};
use crate::wrap::McpLinkedSignal;
use maho_core::mcp_mrtr_presentations::McpMrtrPresentation;
use maho_ext_api::{AbortSignal, ExtensionUi, ExtensionUiDialogOptions};
use serde_json::Value;
use std::sync::Arc;

/// A presentation over a bare `ExtensionUi` (a legacy caller UI), for the shared collectors. The presentation shares
/// the caller's UI handle; only `select`/`input` are ever used through it.
pub fn presentation_for_ui(ui: &Arc<dyn ExtensionUi>) -> McpMrtrPresentation {
    McpMrtrPresentation {
        ui: Arc::clone(ui),
        signal: maho_ai::utils::abort::AbortController::new().signal(),
        admit: None,
        presented: None,
        private_forms: None,
    }
}

pub const MCP_ELICITATION_URL_MAX_LENGTH: usize = 2048;
const LOOPBACK_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "[::1]"];

/// Host UIs show both the form and the URL consent dialogs; private presenters show forms only.
pub fn mcp_elicitation_form_and_url_capability() -> Value {
    serde_json::json!({"elicitation": {"form": {}, "url": {}}})
}

/// The only elicitation URLs offered; the parsed URL's ASCII `href` (punycode host) is what the user sees and what
/// opens.
pub fn parse_elicitation_url(value: &Value) -> Option<url::Url> {
    let text = value.as_str()?;
    let url = url::Url::parse(text).ok()?;
    if url.as_str().len() > MCP_ELICITATION_URL_MAX_LENGTH {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let allowed = url.scheme() == "https"
        || (url.scheme() == "http"
            && url
                .host_str()
                .is_some_and(|host| LOOPBACK_HOSTS.contains(&host)));
    allowed.then_some(url)
}

/// A presented binding that unbinds on drop, so a dropped or panicked collector never leaves a stale callback
/// registered for its dialog key (review MEDIUM).
struct PresentedGuard(std::sync::Arc<dyn std::any::Any + Send + Sync>);
impl Drop for PresentedGuard {
    fn drop(&mut self) {
        crate::form_types::bind_mcp_form_presented(&self.0, None);
    }
}

fn bind_presented(
    presentation: &McpMrtrPresentation,
    presented_key: &std::sync::Arc<dyn std::any::Any + Send + Sync>,
) -> Option<PresentedGuard> {
    presentation.presented.clone().map(|presented| {
        crate::form_types::bind_mcp_form_presented(
            presented_key,
            Some(Box::new(move || presented())),
        );
        PresentedGuard(presented_key.clone())
    })
}

/// URL-mode consent: shows the requesting server, its message, the full URL and its host, and opens the URL in the
/// system browser only after the user chooses Open.
pub async fn collect_url_consent(
    presentation: &McpMrtrPresentation,
    server_label: &str,
    message: &str,
    url: &url::Url,
    signal: &AbortSignal,
    open: &crate::auth::challenge_login::BrowserOpener,
) -> MrtrInputResponse {
    let local = AbortSignal::default();
    let combined = McpLinkedSignal::with_host(
        vec![signal.clone(), local.clone()],
        vec![presentation.signal.clone()],
    );
    let presented_key: std::sync::Arc<dyn std::any::Any + Send + Sync> = std::sync::Arc::new(());
    let _presented_guard = bind_presented(presentation, &presented_key);
    let prompt = format!(
        "MCP server: {}\n{}\nOpen this URL in your browser: {}\nHost: {}",
        inert(server_label),
        inert(message),
        url.as_str(),
        url.host_str().unwrap_or_default()
    );
    let chosen = if combined.signal.is_aborted() {
        None
    } else {
        presentation
            .ui
            .select(
                &prompt,
                &["Open".to_owned(), "Decline".to_owned(), "Cancel".to_owned()],
                ExtensionUiDialogOptions {
                    ephemeral: true,
                    signal: Some(combined.signal.clone()),
                    presented: Some(maho_ext_api::DialogPresentedKey(presented_key.clone())),
                    ..Default::default()
                },
            )
            .await
    };
    local.abort();
    if combined.signal.is_aborted() || chosen.as_deref() == Some("Cancel") || chosen.is_none() {
        return MrtrInputResponse::Cancel;
    }
    if let Some(admit) = &presentation.admit {
        admit();
    }
    match chosen.as_deref() {
        Some("Decline") => MrtrInputResponse::Decline,
        Some("Open") => {
            // A launch failure answers Cancel so the user can retry instead of accepting into the void: the
            // prompt is ephemeral, so the URL is gone once the dialog closes.
            match open(url) {
                Ok(()) => MrtrInputResponse::Accept {
                    content: Default::default(),
                },
                Err(_) => MrtrInputResponse::Cancel,
            }
        }
        _ => MrtrInputResponse::Cancel,
    }
}
