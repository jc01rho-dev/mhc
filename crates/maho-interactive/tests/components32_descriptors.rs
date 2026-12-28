use std::collections::BTreeMap;

use maho_ai::types::{AssistantErrorCause, UsageLimitScope};
use maho_interactive::components::assistant_render_descriptors::{
    AssistantRenderDescriptorOptions, DescriptorKind, create_assistant_render_descriptors,
};
use maho_interactive::theme::{ColorMode, Theme};
use serde_json::Value;

fn theme() -> Theme {
    Theme::builtin("dark", ColorMode::Color256).expect("builtin theme")
}

fn overrides_of(value: &Value) -> BTreeMap<usize, bool> {
    value
        .as_array()
        .expect("overrides")
        .iter()
        .map(|pair| {
            let pair = pair.as_array().expect("pair");
            (
                pair[0].as_u64().expect("index") as usize,
                pair[1].as_bool().expect("open"),
            )
        })
        .collect()
}

fn fixtures() -> Vec<Value> {
    serde_json::from_str(include_str!("golden/components32-descriptors.json"))
        .expect("pinned fixture")
}

fn kind_name(kind: DescriptorKind) -> &'static str {
    match kind {
        DescriptorKind::Spacer => "spacer",
        DescriptorKind::TextMarkdown => "text-md",
        DescriptorKind::ThinkingMarkdown => "thinking-md",
        DescriptorKind::ThinkingLabel => "thinking-label",
        DescriptorKind::ProviderNativeSummary => "provider-native-summary",
        DescriptorKind::ProviderNativeBody => "provider-native-body",
        DescriptorKind::ErrorText => "error-text",
        DescriptorKind::NoticeText => "notice-text",
        DescriptorKind::HandoffLine => "handoff-line",
        DescriptorKind::HandoffBody => "handoff-body",
    }
}

#[test]
fn assistant_render_descriptors_match_pinned_senpi_for_every_branch() {
    let theme = theme();
    for case in fixtures() {
        let name = case["name"].as_str().expect("name");
        let message = &case["message"];
        let options = &case["options"];
        let overrides: BTreeMap<usize, bool> =
            overrides_of(&options["thinkingVisibilityOverrides"]);
        let handoff_overrides: BTreeMap<usize, bool> =
            overrides_of(&options["handoffOpenOverrides"]);
        let descriptors = create_assistant_render_descriptors(
            message,
            &AssistantRenderDescriptorOptions {
                expanded: options["expanded"].as_bool().expect("expanded"),
                provider_error_owned: options["providerErrorOwned"]
                    .as_bool()
                    .expect("providerErrorOwned"),
                hidden_thinking_label: options["hiddenThinkingLabel"]
                    .as_str()
                    .expect("hiddenThinkingLabel"),
                hide_thinking_block: options["hideThinkingBlock"]
                    .as_bool()
                    .expect("hideThinkingBlock"),
                thinking_visibility_overrides: &overrides,
                handoff_open_overrides: &handoff_overrides,
                has_tool_calls: options["hasToolCalls"].as_bool().expect("hasToolCalls"),
                owns_turn_notice: options["ownsTurnNotice"].as_bool().unwrap_or(false),
            },
            &theme,
        );
        let actual: Vec<Value> = descriptors
            .iter()
            .map(|descriptor| {
                let mut value = serde_json::json!({ "kind": kind_name(descriptor.kind), "text": descriptor.text });
                if let Some(run) = descriptor.thinking_run {
                    value["thinkingRun"] = serde_json::json!(run);
                }
                if let Some(block) = descriptor.handoff_block {
                    value["handoffBlock"] = serde_json::json!(block);
                }
                value
            })
            .collect();
        let expected = case["descriptors"].as_array().expect("descriptors").clone();
        assert_eq!(actual, expected, "descriptors for {name}");
    }
}

fn render_turn(message: &Value) -> Vec<(DescriptorKind, String)> {
    let none: BTreeMap<usize, bool> = BTreeMap::new();
    create_assistant_render_descriptors(
        message,
        &AssistantRenderDescriptorOptions {
            expanded: false,
            provider_error_owned: false,
            hidden_thinking_label: "",
            hide_thinking_block: false,
            thinking_visibility_overrides: &none,
            handoff_open_overrides: &none,
            has_tool_calls: false,
            owns_turn_notice: false,
        },
        &theme(),
    )
    .into_iter()
    .map(|descriptor| (descriptor.kind, descriptor.text))
    .collect()
}

#[test]
fn the_sessions_own_stop_renders_as_a_notice_and_any_other_abort_as_an_error() {
    let kinds = |source: Option<&str>| {
        let mut turn = serde_json::json!({
            "role": "assistant",
            "content": [],
            "stopReason": "aborted",
            "errorMessage": "Output interrupted by the collapse-repetition stream rule",
        });
        if let Some(source) = source {
            turn["abortSource"] = source.into();
        }
        render_turn(&turn)
            .into_iter()
            .map(|(kind, _)| kind)
            .filter(|kind| matches!(kind, DescriptorKind::NoticeText | DescriptorKind::ErrorText))
            .collect::<Vec<_>>()
    };
    assert_eq!(kinds(Some("compaction")), [DescriptorKind::NoticeText]);
    assert_eq!(kinds(Some("stream_rule")), [DescriptorKind::NoticeText]);
    assert_eq!(kinds(None), [DescriptorKind::ErrorText]);
}

#[test]
fn a_refused_account_pool_renders_a_calm_notice_and_an_invalid_pool_falls_back_to_the_error() {
    // senpi#8286: only a pool that passes the bounded parser reaches the terminal, and as a notice.
    let turn = |name: &str| {
        serde_json::json!({
            "role": "assistant",
            "content": [],
            "stopReason": "error",
            "errorMessage": "All Cursor CLI OAuth accounts are blocked until re-login.",
            "providerDiagnostic": {
                "category": "auth",
                "code": "account_pool_auth_blocked",
                "evidence": "structured_code",
                "accountPool": {
                    "accounts": [{ "name": name, "reason": "auth_error" }],
                    "nextStep": { "kind": "relogin", "accounts": [name] }
                }
            }
        })
    };
    let rendered = render_turn(&turn("work"));
    assert!(
        rendered
            .iter()
            .all(|(kind, _)| *kind != DescriptorKind::ErrorText)
    );
    let notice = rendered
        .iter()
        .find(|(kind, _)| *kind == DescriptorKind::NoticeText)
        .expect("notice descriptor");
    assert!(
        notice.1.contains("Sign in again with /login for work."),
        "{}",
        notice.1
    );

    let rendered = render_turn(&turn("work\u{1b}[31m"));
    assert!(
        rendered
            .iter()
            .all(|(kind, _)| *kind != DescriptorKind::NoticeText)
    );
    assert!(
        rendered
            .iter()
            .any(|(kind, _)| *kind == DescriptorKind::ErrorText)
    );
}

/// senpi#5518 coding-agent regression: a model-scoped out-of-credit refusal keeps its diagnostic
/// intact and renders as credit advice scoped to this model.
#[test]
fn a_model_scoped_out_of_credit_refusal_renders_credit_advice() {
    let raw = r#"400 {"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to use the claude-opus-5 model. Please go to Plans & Billing to purchase credits."}}"#;
    let mut message = maho_ai::providers::faux::faux_assistant_message(
        "",
        maho_ai::providers::faux::FauxAssistantMessageOptions {
            stop_reason: Some(maho_ai::types::StopReason::Error),
            error_message: Some(raw.into()),
            ..Default::default()
        },
    );
    message.provider = "anthropic".into();
    message.model = "claude-opus-5".into();
    let published = maho_core::retry_fallback::usage_limit::describe_usage_limit_message(&message);
    assert_eq!(
        published.error_cause,
        Some(AssistantErrorCause::UsageLimit {
            scope: UsageLimitScope::Model
        })
    );
    assert_eq!(published.error_message.as_deref(), Some(raw));
    let rendered = serde_json::to_value(&published).expect("assistant message");
    let error = render_turn(&rendered)
        .into_iter()
        .find(|(kind, _)| *kind == DescriptorKind::ErrorText)
        .map(|(_, text)| text)
        .expect("error descriptor");
    assert_eq!(
        maho_tui::utils::strip_terminal_sequences(&error),
        "The anthropic account is out of credit for this model. Add credit to it, or choose another configured provider."
    );
}

#[test]
fn a_compact_thought_inside_text_renders_the_text_once_after_the_thought() {
    // senpi#16798: an interrupted Markdown answer paints once, below the reasoning.
    let message = serde_json::json!({
        "role": "assistant",
        "content": [
            { "type": "text", "text": "**Final " },
            { "type": "thinking", "thinking": "Check", "startedAt": 1, "endedAt": 1 },
            { "type": "text", "text": "an" },
            { "type": "thinking", "thinking": "Confirm", "startedAt": 2, "endedAt": 1001 },
            { "type": "text", "text": "swer.**" }
        ],
        "stopReason": "stop"
    });
    assert_eq!(
        render_turn(&message),
        vec![
            (DescriptorKind::Spacer, String::new()),
            (DescriptorKind::ThinkingMarkdown, "Check".to_string()),
            (DescriptorKind::Spacer, String::new()),
            (DescriptorKind::ThinkingMarkdown, "Confirm".to_string()),
            (DescriptorKind::Spacer, String::new()),
            (
                DescriptorKind::TextMarkdown,
                "**Final answer.**".to_string()
            ),
        ]
    );
}

#[test]
fn an_empty_compact_thought_between_text_blocks_still_joins_them() {
    let message = serde_json::json!({
        "role": "assistant",
        "content": [
            { "type": "text", "text": "A" },
            { "type": "thinking", "thinking": "", "startedAt": 0, "endedAt": 10 },
            { "type": "text", "text": "B" }
        ],
        "stopReason": "stop"
    });
    assert_eq!(
        render_turn(&message),
        vec![
            (DescriptorKind::Spacer, String::new()),
            (DescriptorKind::TextMarkdown, "AB".to_string()),
        ]
    );
}
