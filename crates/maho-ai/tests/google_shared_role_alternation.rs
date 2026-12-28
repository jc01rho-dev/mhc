//! Port of senpi packages/ai/test/google-shared-role-alternation.test.ts.

use crate::google_fixtures;

use google_fixtures::{
    assistant, context, image, image_model, text, tool_call_with_signature, tool_result, user_text,
};
use maho_ai::api::google_shared::{ConvertMessagesOptions, convert_messages};
use maho_ai::types::{ContentBlock, Context, Message, Model, StopReason, UserContent, UserMessage};
use serde_json::{Value, json};

const VALID_SIG: &str = "AAAAAAAAAAAAAAAAAAAAAA==";

fn convert(model: &Model, context: &Context) -> Value {
    serde_json::to_value(convert_messages(
        model,
        context,
        ConvertMessagesOptions::default(),
    ))
    .expect("contents serialize")
}

fn user_blocks(blocks: Vec<ContentBlock>) -> Message {
    Message::User(UserMessage {
        content: UserContent::Blocks(blocks),
        timestamp: 0,
        client_message_id: None,
        client_turn_id: None,
        details: None,
        prompt_cache_breakpoint: None,
    })
}

#[test]
fn folds_the_environment_context_user_message_and_the_prompt_into_one_user_turn() {
    let model = image_model("google-generative-ai", "google", "gemini-3-pro-preview");
    let context = context(vec![
        user_text("<environment_context>cwd: /repo</environment_context>"),
        user_blocks(vec![text("Fix the bug"), image("aGVsbG8=", "image/png")]),
    ]);

    let contents = convert(&model, &context);

    assert_eq!(
        contents,
        json!([
            {
                "role": "user",
                "parts": [
                    { "text": "<environment_context>cwd: /repo</environment_context>" },
                    { "text": "Fix the bug" },
                    { "inlineData": { "mimeType": "image/png", "data": "aGVsbG8=" } }
                ]
            }
        ])
    );
}

#[test]
fn orders_a_user_prompt_that_follows_tool_results_for_gemini_4() {
    // senpi#3633: Gemini 3+ rejects functionResponse parts followed by text.
    let model = image_model("google-generative-ai", "google", "gemini-4-neon");
    let context = context(vec![
        user_text("Read the file"),
        assistant(
            &model,
            vec![tool_call_with_signature(
                "call_a",
                "read",
                json!({ "path": "a.txt" }),
                VALID_SIG,
            )],
            StopReason::ToolUse,
        ),
        tool_result("call_a", "read", vec![text("alpha")], false),
        user_text("Now summarize it"),
    ]);

    let contents = convert(&model, &context);

    let roles: Vec<&str> = contents
        .as_array()
        .expect("contents")
        .iter()
        .filter_map(|content| content["role"].as_str())
        .collect();
    assert_eq!(roles, vec!["user", "model", "user"]);
    let parts = contents[2]["parts"].as_array().expect("parts");
    assert_eq!(parts.len(), 2);
    let order: Vec<&str> = parts
        .iter()
        .map(|part| {
            if part.get("functionResponse").is_some() {
                "functionResponse"
            } else {
                "text"
            }
        })
        .collect();
    assert_eq!(order, vec!["text", "functionResponse"]);
    assert_eq!(parts[0], json!({ "text": "Now summarize it" }));
    assert_eq!(
        parts[1]["functionResponse"]["response"],
        json!({ "output": "alpha" })
    );
}

#[test]
fn keeps_legacy_order_for_gemini_2() {
    let model = image_model("google-generative-ai", "google", "gemini-2.5-pro");
    let context = context(vec![
        user_text("Read the file"),
        assistant(
            &model,
            vec![tool_call_with_signature(
                "call_a",
                "read",
                json!({ "path": "a.txt" }),
                VALID_SIG,
            )],
            StopReason::ToolUse,
        ),
        tool_result("call_a", "read", vec![text("alpha")], false),
        user_text("Now summarize it"),
    ]);

    let contents = convert(&model, &context);

    let parts = contents[2]["parts"].as_array().expect("parts");
    assert_eq!(parts.len(), 2);
    let order: Vec<&str> = parts
        .iter()
        .map(|part| {
            if part.get("functionResponse").is_some() {
                "functionResponse"
            } else {
                "text"
            }
        })
        .collect();
    assert_eq!(order, vec!["functionResponse", "text"]);
    assert_eq!(
        parts[0]["functionResponse"]["response"],
        json!({ "output": "alpha" })
    );
    assert_eq!(parts[1], json!({ "text": "Now summarize it" }));
}

#[test]
fn leaves_an_already_alternating_conversation_unchanged() {
    let model = image_model("google-generative-ai", "google", "gemini-3-pro-preview");
    let context = context(vec![
        user_text("Hi"),
        assistant(&model, vec![text("Hello")], StopReason::Stop),
        user_text("Bye"),
    ]);

    let contents = convert(&model, &context);

    assert_eq!(
        contents,
        json!([
            { "role": "user", "parts": [{ "text": "Hi" }] },
            { "role": "model", "parts": [{ "text": "Hello" }] },
            { "role": "user", "parts": [{ "text": "Bye" }] }
        ])
    );
}
