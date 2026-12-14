//! Port of senpi packages/coding-agent/src/core/provider-failure.ts.
//!
//! Structured failure of a turn that ended with a provider error. Built only from the adapter-minted
//! `ProviderDiagnostic` and the runtime's typed served-credential mark; message text is never read. Every category, `unknown` included, carries a
//! reason and an action.

use maho_agent::types::AgentMessage;
use maho_ai::types::{
    AssistantFailureSource, Message, ProviderDiagnostic, ProviderDiagnosticCategory as Category,
    StopReason, sanitize_provider_diagnostic,
};

/// senpi `ProviderFailureCategory`: a diagnostic category, `request_refused` — an `auth` failure on a
/// credential that served a response moments before, so the provider refused this request rather than the
/// key (senpi#2491) — or `sign_in_required`, a local sign-in the provider needs before any key can work
/// (senpi#7214).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProviderFailureCategory {
    Diagnostic(Category),
    PolicyRefusal,
    RequestRefused,
    /// A local sign-in the provider needs before any key can work (senpi#7214).
    SignInRequired,
    #[default]
    #[allow(dead_code)]
    Unclassified,
}

impl ProviderFailureCategory {
    /// The `agent_end.failure.category` wire value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Diagnostic(category) => category.as_str(),
            Self::PolicyRefusal => "policy_refusal",
            Self::RequestRefused => "request_refused",
            Self::SignInRequired => "sign_in_required",
            Self::Unclassified => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderFailure {
    pub category: ProviderFailureCategory,
    /// Provider id of the failing request.
    pub provider: String,
    /// Local account labels requiring a new sign-in (`sign_in_required` only, senpi#7214).
    pub account_names: Option<Vec<String>>,
    /// Model id of the failing request (senpi#4328).
    pub model: Option<String>,
    /// The provider and model the user selected, present (both) only when the failing request ran on another
    /// one: a fallback rung, or the route a virtual model picked (senpi#4328).
    pub selected_provider: Option<String>,
    pub selected_model: Option<String>,
    pub http_status: Option<u16>,
    pub code: Option<String>,
    /// When the limit lifts (epoch ms), for a `quota` or `rate_limit` failure whose provider named it.
    pub resets_at: Option<i64>,
    pub reason: String,
    pub action: String,
}

fn known_detail(category: ProviderFailureCategory) -> Option<(&'static str, &'static str)> {
    let category = match category {
        ProviderFailureCategory::PolicyRefusal => {
            return Some((
                "the model declined this request under its provider's usage policy",
                "rephrase the request; it is left out of later requests, so the conversation can continue",
            ));
        }
        ProviderFailureCategory::RequestRefused => {
            return Some((
                "the provider refused this request, but the same key worked moments ago, so it may still be valid",
                "send the message again or choose another model; if it keeps failing, re-authenticate",
            ));
        }
        ProviderFailureCategory::SignInRequired => {
            return Some((
                "the provider requires a new sign-in",
                "sign in again with the provider",
            ));
        }
        ProviderFailureCategory::Diagnostic(category) => category,
        ProviderFailureCategory::Unclassified => return None,
    };
    Some(match category {
        Category::Auth => (
            "the provider rejected the credentials",
            "re-authenticate the provider",
        ),
        Category::RateLimit => (
            "the provider is rate limiting requests",
            "retry later or set a fallback model",
        ),
        Category::Quota => (
            "the provider account is out of quota",
            "check the plan or credits",
        ),
        Category::ContextLimit => (
            "the conversation is larger than the model's context",
            "compact or shorten the conversation",
        ),
        Category::InvalidRequest => (
            "the provider rejected the request as invalid",
            "report it with the code",
        ),
        Category::ProviderUnavailable => {
            ("the provider is unavailable", "retry or switch provider")
        }
        Category::Network => (
            "the connection to the provider failed",
            "check connectivity",
        ),
        Category::Unknown => return None,
    })
}

fn identifier(diagnostic: Option<&ProviderDiagnostic>) -> String {
    if let Some(code) = diagnostic.and_then(|diagnostic| diagnostic.code.as_deref()) {
        return format!("code {code}");
    }
    if let Some(status) = diagnostic.and_then(|diagnostic| diagnostic.http_status) {
        return format!("status {status}");
    }
    "no code".to_owned()
}

/// `toISOString()` of an epoch-ms instant; `None` outside the representable range.
fn iso_string(epoch_ms: i64) -> Option<String> {
    let instant = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(epoch_ms)?;
    Some(instant.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
}

/// senpi `refusesProvider`: an `auth` failure rules out its provider for the rest of the fallback walk: every
/// other model of that provider goes through the same credential (senpi#7832), and a request-level refusal of a
/// key that served moments ago (senpi#2491) is no better. A fallback to another provider can still help.
pub fn refuses_provider(message: &maho_ai::types::AssistantMessage) -> bool {
    message
        .provider_diagnostic
        .as_ref()
        .and_then(sanitize_provider_diagnostic)
        .is_some_and(|diagnostic| diagnostic.category == Category::Auth)
}

/// An `auth` failure on a credential that served a response moments before: the request was refused, not the key.
pub fn is_request_level_refusal(message: &maho_ai::types::AssistantMessage) -> bool {
    message.credential_served_recently == Some(true) && refuses_provider(message)
}

/// The provider and model a turn was meant to run on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedModel {
    pub provider: String,
    pub model: String,
}

/// The model the user selected for this turn: the original of an active fallback chain, else the session
/// model (which stays the virtual model when one routes the request).
pub fn selected_model_of(
    original_selector: Option<&str>,
    models: &[maho_ai::types::Model],
    session_model: Option<&maho_ai::types::Model>,
) -> Option<SelectedModel> {
    if let Some(original) = original_selector
        .and_then(|raw| crate::retry_fallback::chains::parse_fallback_selector(raw, models))
    {
        return Some(SelectedModel {
            provider: original.provider,
            model: original.id,
        });
    }
    session_model.map(|model| SelectedModel {
        provider: model.provider.clone(),
        model: model.id.clone(),
    })
}

/// senpi `describeProviderFailure(diagnostic, provider, { model, requestRefused })`.
#[derive(Debug, Clone, Copy, Default)]
pub struct DescribeOptions<'a> {
    pub model: Option<&'a str>,
    pub request_refused: bool,
}

pub fn describe_provider_failure(
    diagnostic: Option<&ProviderDiagnostic>,
    provider: &str,
    options: DescribeOptions<'_>,
) -> ProviderFailure {
    let category = if options.request_refused {
        ProviderFailureCategory::RequestRefused
    } else {
        ProviderFailureCategory::Diagnostic(
            diagnostic.map_or(Category::Unknown, |diagnostic| diagnostic.category),
        )
    };
    let (mut reason, mut action) = match known_detail(category) {
        Some((reason, action)) => (reason.to_owned(), action.to_owned()),
        None => (
            format!(
                "the provider returned an error that could not be classified ({provider}, {})",
                identifier(diagnostic)
            ),
            "retry once; if it repeats, switch the model or report the code".to_owned(),
        ),
    };
    let resets_at = diagnostic.and_then(|diagnostic| diagnostic.resets_at);
    if category == ProviderFailureCategory::RequestRefused {
        action = format!("{action} {provider}");
    }
    if let Some(iso) = resets_at.and_then(iso_string) {
        reason = format!("{reason} until {iso}");
    }
    ProviderFailure {
        category,
        provider: provider.to_owned(),
        account_names: None,
        model: options.model.map(str::to_owned),
        selected_provider: None,
        selected_model: None,
        http_status: diagnostic.and_then(|diagnostic| diagnostic.http_status),
        code: diagnostic.and_then(|diagnostic| diagnostic.code.clone()),
        resets_at,
        reason,
        action,
    }
}

/// The failure of a turn that could not start because the provider needs a new sign-in from the named local
/// accounts (senpi#7214): the cause the adapter minted, never the message text.
pub fn sign_in_required_failure(
    cause: &maho_ai::types::AssistantErrorCause,
    provider: &str,
    model: Option<&str>,
) -> Option<ProviderFailure> {
    let maho_ai::types::AssistantErrorCause::SignInRequired { account_names } = cause else {
        return None;
    };
    let (reason, action) = known_detail(ProviderFailureCategory::SignInRequired)?;
    Some(ProviderFailure {
        category: ProviderFailureCategory::SignInRequired,
        provider: provider.to_owned(),
        account_names: Some(account_names.clone()),
        model: model.map(str::to_owned),
        selected_provider: None,
        selected_model: None,
        http_status: None,
        code: None,
        resets_at: None,
        reason: reason.to_owned(),
        action: action.to_owned(),
    })
}

/// The failure of a turn whose last assistant message ended with `stop_reason: error`. `None` on success
/// and on abort.
pub fn provider_failure_of(
    messages: &[AgentMessage],
    selected: Option<&SelectedModel>,
) -> Option<ProviderFailure> {
    let last = messages.iter().rev().find_map(|message| match message {
        AgentMessage::Llm(Message::Assistant(assistant)) => Some(assistant),
        _ => None,
    })?;
    if last.stop_reason != StopReason::Error {
        return None;
    }
    if last.failure_source == Some(AssistantFailureSource::Local) {
        return None;
    }
    let sanitized = last
        .provider_diagnostic
        .as_ref()
        .and_then(sanitize_provider_diagnostic);
    let mut failure = match last
        .error_cause
        .as_ref()
        .and_then(|cause| sign_in_required_failure(cause, &last.provider, Some(&last.model)))
    {
        // A local sign-in requirement is not the provider rejecting these credentials (senpi#7214).
        Some(failure) => failure,
        None => {
            if maho_ai::utils::stop_details::is_classifier_refusal(last) {
                // senpi#7989: a policy refusal is the model's answer, reported ahead of any diagnostic.
                let (reason, action) =
                    known_detail(ProviderFailureCategory::PolicyRefusal).unwrap_or(("", ""));
                ProviderFailure {
                    category: ProviderFailureCategory::PolicyRefusal,
                    provider: last.provider.clone(),
                    account_names: None,
                    model: Some(last.model.clone()),
                    selected_provider: None,
                    selected_model: None,
                    http_status: sanitized.as_ref().and_then(|d| d.http_status),
                    code: sanitized.as_ref().and_then(|d| d.code.clone()),
                    resets_at: sanitized.as_ref().and_then(|d| d.resets_at),
                    reason: reason.to_owned(),
                    action: action.to_owned(),
                }
            } else {
                describe_provider_failure(
                    sanitized.as_ref(),
                    &last.provider,
                    DescribeOptions {
                        model: Some(&last.model),
                        request_refused: is_request_level_refusal(last),
                    },
                )
            }
        }
    };
    if let Some(selected) = selected
        && (selected.provider != last.provider || selected.model != last.model)
    {
        failure.selected_provider = Some(selected.provider.clone());
        failure.selected_model = Some(selected.model.clone());
    }
    Some(failure)
}

pub fn format_provider_failure(failure: &ProviderFailure) -> String {
    let route = match &failure.model {
        Some(model) => format!("{model} on {}", failure.provider),
        None => failure.provider.clone(),
    };
    let selected = match (&failure.selected_provider, &failure.selected_model) {
        (Some(provider), Some(model)) => format!(" (selected: {model} on {provider})"),
        _ => String::new(),
    };
    format!(
        "{route}{selected} failed: {}. Action: {}.",
        failure.reason, failure.action
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_ai::types::ProviderDiagnosticEvidence;

    fn diagnostic(category: Category, resets_at: Option<i64>) -> ProviderDiagnostic {
        ProviderDiagnostic {
            category,
            http_status: Some(429),
            code: None,
            evidence: ProviderDiagnosticEvidence::StructuredStatus,
            resets_at,
            account_pool: None,
        }
    }

    /// senpi `refusesProvider` (senpi#7832): any `auth` diagnostic rules out its provider for the rest
    /// of the fallback walk, whether the key served moments ago or not; a rate limit or no diagnostic
    /// leaves the provider usable.
    #[test]
    fn an_auth_diagnostic_refuses_the_provider_rate_limit_and_absence_do_not() {
        // A sanitizer-valid auth diagnostic: a bare 429/structured-status Auth is contradictory
        // evidence the sanitizer drops, so the fixture mints one the adapter could really mint.
        let auth = ProviderDiagnostic {
            category: Category::Auth,
            http_status: Some(401),
            code: None,
            evidence: ProviderDiagnosticEvidence::StructuredStatus,
            resets_at: None,
            account_pool: None,
        };
        fn message(
            diagnostic: Option<ProviderDiagnostic>,
            served_recently: Option<bool>,
        ) -> maho_ai::types::AssistantMessage {
            let mut message = maho_ai::providers::faux::faux_assistant_message(
                "",
                maho_ai::providers::faux::FauxAssistantMessageOptions {
                    stop_reason: Some(maho_ai::types::StopReason::Error),
                    ..Default::default()
                },
            );
            message.provider_diagnostic = diagnostic;
            message.credential_served_recently = served_recently;
            message
        }
        assert!(refuses_provider(&message(Some(auth.clone()), None)));
        assert!(refuses_provider(&message(Some(auth.clone()), Some(true))));
        assert!(!refuses_provider(&message(
            Some(diagnostic(Category::RateLimit, None)),
            None
        )));
        assert!(!refuses_provider(&message(None, None)));
        // The request-level refinement still needs the served-recently mark.
        assert!(is_request_level_refusal(&message(
            Some(auth.clone()),
            Some(true)
        )));
        assert!(!is_request_level_refusal(&message(Some(auth), None)));
    }

    #[test]
    fn a_named_reset_extends_the_reason_with_an_iso_instant() {
        let failure = describe_provider_failure(
            Some(&diagnostic(Category::Quota, Some(1_700_000_000_000))),
            "anthropic",
            DescribeOptions::default(),
        );
        assert_eq!(
            failure.reason,
            "the provider account is out of quota until 2023-11-14T22:13:20.000Z"
        );
        assert_eq!(failure.resets_at, Some(1_700_000_000_000));
    }

    #[test]
    fn an_unclassified_failure_names_the_provider_and_identifier() {
        let failure = describe_provider_failure(None, "x", DescribeOptions::default());
        assert_eq!(
            failure.reason,
            "the provider returned an error that could not be classified (x, no code)"
        );
        assert_eq!(
            format_provider_failure(&describe_provider_failure(
                Some(&diagnostic(Category::Auth, None)),
                "x",
                DescribeOptions::default(),
            )),
            "x failed: the provider rejected the credentials. Action: re-authenticate the provider."
        );
    }

    /// senpi test/suite/regressions/4328-provider-failure-route.test.ts: the failing route and, when it
    /// differs, the selected model are named.
    #[test]
    fn the_failure_names_the_failing_route_and_the_selected_model() {
        let mut failure = describe_provider_failure(
            Some(&diagnostic(Category::RateLimit, None)),
            "openrouter",
            DescribeOptions {
                model: Some("gpt-x"),
                request_refused: false,
            },
        );
        failure.selected_provider = Some("anthropic".into());
        failure.selected_model = Some("claude".into());
        assert_eq!(
            format_provider_failure(&failure),
            "gpt-x on openrouter (selected: claude on anthropic) failed: the provider is rate limiting requests. Action: retry later or set a fallback model."
        );
    }

    /// senpi test/suite/regressions/2491-request-refused.test.ts: a refusal names the provider in its action.
    #[test]
    fn a_request_refusal_keeps_the_key_and_names_the_provider() {
        let failure = describe_provider_failure(
            Some(&diagnostic(Category::Auth, None)),
            "gw",
            DescribeOptions {
                model: None,
                request_refused: true,
            },
        );
        assert_eq!(failure.category, ProviderFailureCategory::RequestRefused);
        assert_eq!(
            failure.action,
            "send the message again or choose another model; if it keeps failing, re-authenticate gw"
        );
    }

    /// senpi#7989: a policy refusal is reported ahead of any diagnostic, as `policy_refusal`, and its
    /// action says the refused exchange is left out so the conversation can go on.
    #[test]
    fn a_policy_refusal_is_reported_ahead_of_the_diagnostic() {
        let refused = maho_ai::providers::faux::faux_assistant_message(
            "",
            maho_ai::providers::faux::FauxAssistantMessageOptions {
                stop_reason: Some(maho_ai::types::StopReason::Error),
                error_message: Some("The model refused to complete the request".to_owned()),
                stop_details: Some(maho_ai::types::AssistantStopDetails::Refusal {
                    explanation: None,
                }),
                ..Default::default()
            },
        );
        let failure = provider_failure_of(
            &[maho_agent::types::AgentMessage::Llm(
                maho_ai::types::Message::Assistant(std::sync::Arc::new(refused)),
            )],
            None,
        )
        .expect("failure");
        assert_eq!(failure.category.as_str(), "policy_refusal");
        assert_eq!(
            failure.reason,
            "the model declined this request under its provider's usage policy"
        );
        assert!(
            failure.action.starts_with("rephrase the request"),
            "{}",
            failure.action
        );
    }
}
