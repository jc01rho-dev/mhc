//! Port of senpi `packages/coding-agent/src/core/retry-fallback/forced-tool-choice.ts` (senpi#9386).
//!
//! A forced `tool_choice` request that fails inside its stream after partial non-tool content is
//! retried once on the same model without the forced choice instead of walking the fallback chain.

use maho_ai::types::{
    AssistantErrorCause, AssistantMessage, ContentBlock, Model, ProviderDiagnosticCategory,
    StopReason,
};
use maho_ai::utils::tool_choice_fallback::{
    ForcedToolChoiceTarget, has_forced_tool_choice_stream_error, is_forced_tool_choice,
    relax_forced_tool_choice, remember_forced_tool_choice_refusal_target,
};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForcedToolChoiceRecoveryDecision {
    Recover,
    NotForcedToolChoice,
}

static RATE_LIMIT_ERROR_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)rate.?limit|(?:^429\s+\{|(?:\bHTTP/1\.[01]\s+|\bHTTP\s+|\bstatus(?:\s+code)?\s+|\berror\s+|\bcode\s+)429\b)|too many requests|resource.?exhausted",
    )
    .unwrap_or_else(|error| panic!("{error}"))
});

static AUTH_ERROR_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:authentication_error|invalid_api_key|permission_error|unauthorized)\b|invalid\s+api\s+key|(?:^40[13]\s+\{|(?:\bHTTP/1\.[01]\s+|\bHTTP\s+|\bstatus(?:\s+code)?\s+|\berror\s+|\bcode\s+)40[13]\b)",
    )
    .unwrap_or_else(|error| panic!("{error}"))
});

fn is_excluded_diagnostic_category(message: &AssistantMessage) -> bool {
    let Some(diagnostic) = message.provider_diagnostic.as_ref() else {
        return false;
    };
    matches!(
        diagnostic.category,
        ProviderDiagnosticCategory::Network
            | ProviderDiagnosticCategory::Auth
            | ProviderDiagnosticCategory::Quota
            | ProviderDiagnosticCategory::RateLimit
            | ProviderDiagnosticCategory::ContextLimit
    )
}

#[derive(Debug)]
pub struct ForcedToolChoiceRecovery {
    attempted: bool,
    pending_target: Option<ForcedToolChoiceTarget>,
    remember_on_success: bool,
}

impl Default for ForcedToolChoiceRecovery {
    fn default() -> Self {
        Self {
            attempted: false,
            pending_target: None,
            remember_on_success: true,
        }
    }
}

impl ForcedToolChoiceRecovery {
    pub fn decide(
        &self,
        message: &AssistantMessage,
        model: Option<&Model>,
        manual_switch_awaiting_request: bool,
    ) -> ForcedToolChoiceRecoveryDecision {
        let Some(model) = model else {
            return ForcedToolChoiceRecoveryDecision::NotForcedToolChoice;
        };
        if self.attempted || manual_switch_awaiting_request {
            return ForcedToolChoiceRecoveryDecision::NotForcedToolChoice;
        }
        if message.stop_reason != StopReason::Error
            || message.failure_source == Some(maho_ai::types::AssistantFailureSource::Local)
        {
            return ForcedToolChoiceRecoveryDecision::NotForcedToolChoice;
        }
        if !has_forced_tool_choice_stream_error(message) {
            return ForcedToolChoiceRecoveryDecision::NotForcedToolChoice;
        }
        if message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolCall(_)))
        {
            return ForcedToolChoiceRecoveryDecision::NotForcedToolChoice;
        }
        if message.error_message.as_deref().is_some_and(|error| {
            error.starts_with(
                maho_ai::utils::provider_failure_description::TURN_RETRY_SUPPRESSION_PREFIX,
            )
        }) {
            return ForcedToolChoiceRecoveryDecision::NotForcedToolChoice;
        }
        let classified = super::classification_text::fallback_classification_text(
            message.error_message.as_deref(),
        );
        let text = classified.as_deref().unwrap_or("");
        if is_excluded_diagnostic_category(message)
            || matches!(
                message.error_cause,
                Some(AssistantErrorCause::UsageLimit { .. })
            )
            || super::usage_limit::usage_limit_scope(message).is_some()
            || RATE_LIMIT_ERROR_PATTERN.is_match(text)
            || AUTH_ERROR_PATTERN.is_match(text)
            || super::model_config_error::is_model_config_failure(message)
            || maho_ai::utils::overflow::is_context_overflow(message, Some(model.context_window))
            || maho_ai::utils::stop_details::is_classifier_refusal(message)
            || maho_ai::utils::retry::is_provider_timeout_error(message)
            || super::billing::is_billing_error_message(message.error_message.as_deref())
            || super::circuit_probes::is_quota_exhaustion_message(message.error_message.as_deref())
        {
            return ForcedToolChoiceRecoveryDecision::NotForcedToolChoice;
        }
        ForcedToolChoiceRecoveryDecision::Recover
    }

    pub fn begin(&mut self, model: &Model, error_message: Option<&str>) {
        self.attempted = true;
        self.remember_on_success = !error_message
            .unwrap_or_default()
            .to_ascii_lowercase()
            .contains("thinking");
        self.pending_target = Some(ForcedToolChoiceTarget::from_model(model));
    }

    pub fn is_recovering(&self, model: Option<&Model>) -> bool {
        let Some(target) = self.pending_target.as_ref() else {
            return false;
        };
        let Some(model) = model else {
            return false;
        };
        *target == ForcedToolChoiceTarget::from_model(model)
    }

    pub fn strip_payload(&self, mut payload: Value, model: Option<&Model>) -> Value {
        if self.is_recovering(model)
            && let Some(params) = payload.as_object_mut()
            && is_forced_tool_choice(params.get("tool_choice"))
        {
            relax_forced_tool_choice(params);
        }
        payload
    }

    pub fn record_success(&mut self, model: Option<&Model>) -> bool {
        let Some(target) = self.pending_target.clone() else {
            self.reset();
            return false;
        };
        if !self.is_recovering(model) {
            self.reset();
            return false;
        }
        let should_remember = self.remember_on_success;
        self.reset();
        if should_remember {
            remember_forced_tool_choice_refusal_target(&target);
        }
        should_remember
    }

    pub fn clear_pending(&mut self) {
        self.pending_target = None;
        self.remember_on_success = true;
    }

    pub fn reset(&mut self) {
        self.attempted = false;
        self.pending_target = None;
        self.remember_on_success = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_ai::types::{ProviderDiagnostic, ProviderDiagnosticEvidence, Usage};
    use maho_ai::utils::tool_choice_fallback::FORCED_TOOL_CHOICE_STREAM_ERROR_DIAGNOSTIC;

    /// A refusal is remembered for the whole process, so no shipped model may be its target here.
    fn model(id: &str) -> Model {
        let mut model = maho_ai::providers::all::get_builtin_models("openai").remove(0);
        model.id = id.into();
        model.base_url = "https://forced-tool-choice-recovery.test".into();
        model
    }

    fn failure_message(error: Option<&str>) -> AssistantMessage {
        AssistantMessage {
            error_cause: None,
            prompt_cache_breakpoint: None,
            prompt_cache_diagnostics: None,
            thinking_level: None,
            provider_diagnostic: None,
            content: vec![ContentBlock::text("partial answer")],
            api: "openai-responses".into(),
            provider: "openai".into(),
            model: "gpt-5".into(),
            response_model: None,
            response_id: None,
            provider_thinking_level: None,
            diagnostics: Some(vec![
                maho_ai::utils::diagnostics::AssistantMessageDiagnostic {
                    kind: FORCED_TOOL_CHOICE_STREAM_ERROR_DIAGNOSTIC.into(),
                    timestamp: 0,
                    error: None,
                    details: None,
                },
            ]),
            usage: Usage::default(),
            stop_reason: StopReason::Error,
            stop_details: None,
            deferred: None,
            error_message: error.map(str::to_owned),
            abort_source: None,
            raw_stop_reason: Some("error".into()),
            end_turn: None,
            timestamp: 0,
            failure_source: None,
            credential_served_recently: None,
            timing: None,
        }
    }

    #[test]
    fn recovers_once_and_strips_only_the_pending_forced_choice() {
        let other = model("gpt-5-mini");
        let model = model("gpt-5");
        let message = failure_message(Some("The stream was interrupted"));
        let mut recovery = ForcedToolChoiceRecovery::default();
        assert_eq!(
            recovery.decide(&message, Some(&model), false),
            ForcedToolChoiceRecoveryDecision::Recover
        );
        recovery.begin(&model, message.error_message.as_deref());
        let payload = serde_json::json!({"tool_choice":"required","model":"gpt-5"});
        assert_eq!(
            recovery.strip_payload(payload.clone(), Some(&other)),
            payload
        );
        let stripped = recovery.strip_payload(payload, Some(&model));
        assert!(
            !stripped
                .as_object()
                .expect("object")
                .contains_key("tool_choice")
        );
        assert_eq!(
            recovery.decide(&message, Some(&model), false),
            ForcedToolChoiceRecoveryDecision::NotForcedToolChoice
        );
        assert!(recovery.record_success(Some(&model)));
        assert!(!recovery.record_success(Some(&model)));
    }

    #[test]
    fn recovery_keeps_the_allowed_tools_list_and_only_stops_requiring_a_call() {
        let model = model("gpt-5-allowed-tools");
        let mut recovery = ForcedToolChoiceRecovery::default();
        recovery.begin(&model, None);
        let payload = |mode: &str| {
            serde_json::json!({
                "tool_choice": {"type": "allowed_tools", "mode": mode, "tools": [{"type": "function", "name": "read"}]},
                "model": "gpt-5",
            })
        };
        for mode in ["required", "auto"] {
            assert_eq!(
                recovery.strip_payload(payload(mode), Some(&model)),
                payload("auto"),
                "{mode}"
            );
        }
    }

    #[test]
    fn recovery_excludes_local_tool_call_usage_and_auth_failures() {
        let model = model("gpt-5");
        let recovery = ForcedToolChoiceRecovery::default();
        let mut local = failure_message(None);
        local.failure_source = Some(maho_ai::types::AssistantFailureSource::Local);
        assert_eq!(
            recovery.decide(&local, Some(&model), false),
            ForcedToolChoiceRecoveryDecision::NotForcedToolChoice
        );
        let mut tool = failure_message(None);
        tool.content
            .push(ContentBlock::ToolCall(maho_ai::types::ToolCall::default()));
        assert_eq!(
            recovery.decide(&tool, Some(&model), false),
            ForcedToolChoiceRecoveryDecision::NotForcedToolChoice
        );
        assert_eq!(
            recovery.decide(
                &failure_message(Some("429 rate limit exceeded")),
                Some(&model),
                false
            ),
            ForcedToolChoiceRecoveryDecision::NotForcedToolChoice
        );
        let mut diagnostic = failure_message(None);
        diagnostic.provider_diagnostic = Some(ProviderDiagnostic {
            category: ProviderDiagnosticCategory::Auth,
            http_status: Some(401),
            code: None,
            evidence: ProviderDiagnosticEvidence::StructuredStatus,
            resets_at: None,
            account_pool: None,
        });
        assert_eq!(
            recovery.decide(&diagnostic, Some(&model), false),
            ForcedToolChoiceRecoveryDecision::NotForcedToolChoice
        );
        let mut usage = failure_message(None);
        usage.error_cause = Some(AssistantErrorCause::UsageLimit {
            scope: maho_ai::types::UsageLimitScope::Model,
        });
        assert_eq!(
            recovery.decide(&usage, Some(&model), false),
            ForcedToolChoiceRecoveryDecision::NotForcedToolChoice
        );
    }

    #[test]
    fn a_thinking_error_forgets_the_refusal_and_clearing_pending_keeps_the_attempt() {
        let model = model("gpt-5-thinking");
        let mut recovery = ForcedToolChoiceRecovery::default();
        recovery.begin(&model, Some("thinking cannot be enabled"));
        assert!(recovery.is_recovering(Some(&model)));
        assert!(!recovery.record_success(Some(&model)));

        let mut pending = ForcedToolChoiceRecovery::default();
        pending.begin(&model, None);
        pending.clear_pending();
        assert!(!pending.is_recovering(Some(&model)));
        assert_eq!(
            pending.decide(&failure_message(None), Some(&model), false),
            ForcedToolChoiceRecoveryDecision::NotForcedToolChoice
        );
        pending.reset();
        assert_eq!(
            pending.decide(&failure_message(None), Some(&model), false),
            ForcedToolChoiceRecoveryDecision::Recover
        );
    }

    #[test]
    fn a_leading_status_counts_only_before_a_json_body() {
        for text in ["429 {\"error\":{}}", "HTTP 429", "status code 429"] {
            assert!(RATE_LIMIT_ERROR_PATTERN.is_match(text), "{text}");
        }
        for text in ["401 {\"error\":{}}", "403 {}", "HTTP/1.1 403"] {
            assert!(AUTH_ERROR_PATTERN.is_match(text), "{text}");
        }
        for text in ["429 tokens were sent", "401 lines", "line 403"] {
            assert!(!RATE_LIMIT_ERROR_PATTERN.is_match(text), "{text}");
            assert!(!AUTH_ERROR_PATTERN.is_match(text), "{text}");
        }
    }
}
