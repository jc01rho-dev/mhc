//! Port of senpi packages/ai/test/model-switch-legacy-replay.test.ts.

use crate::google_fixtures;

use google_fixtures::{
    assistant, context, text, text_model, text_with_signature, tool_call, tool_call_with_signature,
    tool_result, user_text,
};
use maho_ai::api::anthropic_messages::{
    AnthropicMessageParamsOptions, to_anthropic_message_params,
};
use maho_ai::api::google_shared::{ConvertMessagesOptions, convert_messages};
use maho_ai::api::openai_responses_shared::{
    ConvertResponsesMessagesOptions, convert_responses_messages,
};
use maho_ai::types::{Message, Model, StopReason};
use maho_ai::utils::replay_header::describe_replay_history;
use serde_json::{Value, json};
use std::collections::BTreeSet;

const LEAK: &str = "[Tool Call: read (id: toolu_old)]\nArguments: {\"path\":\"old.txt\"}";

fn google() -> Model {
    text_model("google-generative-ai", "google", "gemini-4-neon")
}

fn fixture_message_model() -> Model {
    text_model("anthropic-messages", "anthropic", "claude-test")
}

fn leaked() -> Message {
    assistant(
        &fixture_message_model(),
        vec![text(&format!("Checking.\n{LEAK}"))],
        StopReason::Stop,
    )
}

fn live_call() -> Value {
    json!({ "path": "live.txt" })
}

#[test]
fn leaves_history_without_a_replay_marker_untouched() {
    // The TS cases feed incomplete blocks ({type:"text"} without text, text:42, null);
    // Rust's typed ContentBlock cannot carry any of them, so the equivalent input is
    // ordinary text without the marker.
    let plain = assistant(
        &fixture_message_model(),
        vec![
            text("Checking."),
            tool_call("toolu_live", "read", live_call()),
        ],
        StopReason::Stop,
    );
    let Message::Assistant(saved) = &plain else {
        panic!("expected an assistant message")
    };
    let described = describe_replay_history(saved);
    assert_eq!(&described, saved.as_ref());
}

#[test]
fn rewrites_only_the_saved_action_without_changing_the_original_history() {
    let signed = text_with_signature(LEAK, "old");
    let plain = text_with_signature("Checking.", "keep");
    let call = tool_call("toolu_live", "read", live_call());
    let saved = assistant(
        &fixture_message_model(),
        vec![signed, plain.clone(), call.clone()],
        StopReason::Stop,
    );
    let Message::Assistant(saved) = &saved else {
        panic!("expected an assistant message")
    };
    let described = describe_replay_history(saved);
    assert_eq!(
        described.content[0],
        text("The read call did not run. Proposed input: {\"path\":\"old.txt\"}")
    );
    assert_eq!(described.content[1], plain);
    assert_eq!(described.content[2], call);
    assert_eq!(saved.content[0], text_with_signature(LEAK, "old"));
}

#[test]
fn preserves_code_fence_examples_but_neutralizes_a_subsequent_saved_action() {
    for fence in ["```", "~~~"] {
        let example = format!("{fence}text\n{LEAK}\n{fence}");
        let saved = assistant(
            &fixture_message_model(),
            vec![text(&format!("{example}\n{LEAK}"))],
            StopReason::Stop,
        );
        let wire = serde_json::to_value(convert_messages(
            &google(),
            &context(vec![user_text("Continue"), saved]),
            ConvertMessagesOptions::default(),
        ))
        .expect("contents serialize");
        let wire_text = wire[1]["parts"][0]["text"]
            .as_str()
            .expect("the model turn text");
        assert_eq!(&wire_text[..example.len()], example.as_str(), "{fence}");
        assert!(
            !wire_text[example.len()..].contains("[Tool Call:"),
            "{fence}"
        );
    }
}

#[test]
fn keeps_foreign_unsigned_steps_paired_without_teaching_an_action_or_inventing_execution() {
    let leaked = leaked();
    let messages = vec![
        user_text("Continue"),
        assistant(
            &google(),
            vec![tool_call("toolu_live", "read", live_call())],
            StopReason::ToolUse,
        ),
        tool_result("toolu_live", "read", vec![text("file data")], false),
        leaked.clone(),
        user_text("Continue"),
    ];
    let wire = serde_json::to_value(convert_messages(
        &google(),
        &context(messages),
        ConvertMessagesOptions::default(),
    ))
    .expect("contents serialize");
    assert_eq!(
        wire.as_array()
            .expect("contents")
            .iter()
            .map(|turn| turn["role"].clone())
            .collect::<Vec<_>>(),
        vec![json!("user"), json!("model"), json!("user")]
    );
    assert_eq!(
        wire[0]["parts"][1]["text"],
        json!(
            "[Tool Result: read (id: toolu_live)]\nInput: {\"path\":\"live.txt\"}\nOutput:\nfile data"
        )
    );
    let parts: Vec<Value> = wire
        .as_array()
        .expect("contents is an array")
        .iter()
        .flat_map(|turn| turn["parts"].as_array().cloned().unwrap_or_default())
        .collect();
    assert!(
        parts.iter().all(
            |part| part.get("functionCall").is_none() && part.get("functionResponse").is_none()
        )
    );
    let wire_json = serde_json::to_string(&wire).expect("wire JSON");
    assert!(!wire_json.contains("[Tool Call:"));
    assert!(wire_json.contains("Checking."));
    let Message::Assistant(message) = &leaked else {
        panic!("expected an assistant message")
    };
    assert_eq!(message.content, vec![text(&format!("Checking.\n{LEAK}"))]);
}

#[test]
fn keeps_signed_calls_native_at_home_and_replays_the_same_pair_on_both_foreign_protocols() {
    let google = google();
    let signed = assistant(
        &google,
        vec![tool_call_with_signature(
            "toolu_live",
            "read",
            live_call(),
            "c2ln",
        )],
        StopReason::ToolUse,
    );
    let messages = vec![
        user_text("Continue"),
        signed,
        tool_result("toolu_live", "read", vec![text("file data")], false),
        leaked(),
    ];
    let ctx = context(messages.clone());
    let home = serde_json::to_value(convert_messages(
        &google,
        &ctx,
        ConvertMessagesOptions::default(),
    ))
    .expect("contents serialize");
    assert_eq!(
        home[1]["parts"][0]["functionCall"]["id"],
        json!("toolu_live")
    );
    assert_eq!(home[1]["parts"][0]["thoughtSignature"], json!("c2ln"));
    assert_eq!(
        home[2]["parts"][0]["functionResponse"]["id"],
        json!("toolu_live")
    );

    let claude = text_model("anthropic-messages", "anthropic", "claude-sonnet-4-5");
    let anthropic = to_anthropic_message_params(
        &messages,
        &claude,
        &AnthropicMessageParamsOptions {
            preserve_thinking: None,
            unsigned_thinking_replay: None,
        },
    )
    .messages;
    assert_eq!(anthropic[1]["content"][0]["type"], json!("tool_use"));
    assert_eq!(anthropic[1]["content"][0]["id"], json!("toolu_live"));
    assert_eq!(anthropic[1]["content"][0]["input"], live_call());
    assert_eq!(anthropic[2]["content"][0]["type"], json!("tool_result"));
    assert_eq!(
        anthropic[2]["content"][0]["tool_use_id"],
        json!("toolu_live")
    );

    let mut responses_model = google.clone();
    responses_model.provider = "openai".into();
    responses_model.api = "openai-responses".into();
    responses_model.compat = None;
    let responses = convert_responses_messages(
        &responses_model,
        &ctx,
        &BTreeSet::new(),
        &ConvertResponsesMessagesOptions::default(),
    )
    .expect("responses conversion");
    assert_eq!(responses[1]["type"], json!("function_call"));
    assert_eq!(responses[1]["call_id"], json!("toolu_live"));
    assert_eq!(responses[2]["type"], json!("function_call_output"));
    assert_eq!(responses[2]["call_id"], json!("toolu_live"));

    let wires = [
        serde_json::to_string(&home).expect("google wire JSON"),
        serde_json::to_string(&anthropic).expect("anthropic wire JSON"),
        serde_json::to_string(&responses).expect("responses wire JSON"),
    ];
    for wire in wires {
        assert!(!wire.contains("[Tool Call:"));
    }
}
