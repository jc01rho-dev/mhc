//! Port of senpi packages/ai/test/google-shared-signed-empty-blocks.test.ts.

use crate::google_fixtures;

use google_fixtures::{
    assistant, context, text, text_model, text_with_signature, thinking, thinking_with_signature,
    tool_call, user_text,
};
use maho_ai::api::google_shared::{ConvertMessagesOptions, convert_messages};
use maho_ai::types::{ContentBlock, Model, StopReason};
use serde_json::{Value, json};

const VALID_SIG: &str = "AAAAAAAAAAAAAAAAAAAAAA==";

fn model(id: &str) -> Model {
    text_model("google-generative-ai", "google", id)
}

fn contents_for(model: &Model, assistant_model_id: &str, content: Vec<ContentBlock>) -> Value {
    let mut assistant_model = model.clone();
    assistant_model.id = assistant_model_id.to_owned();
    serde_json::to_value(convert_messages(
        model,
        &context(vec![
            user_text("Hi"),
            assistant(&assistant_model, content, StopReason::ToolUse),
        ]),
        ConvertMessagesOptions::default(),
    ))
    .expect("contents serialize")
}

fn model_turn(contents: &Value) -> Value {
    contents
        .as_array()
        .expect("contents is an array")
        .iter()
        .find(|content| content["role"] == json!("model"))
        .cloned()
        .expect("a model turn")
}

fn signed_parts(turn: &Value) -> Vec<Value> {
    signed_parts_with(turn, VALID_SIG)
}

fn signed_parts_with(turn: &Value, signature: &str) -> Vec<Value> {
    turn["parts"]
        .as_array()
        .expect("parts is an array")
        .iter()
        .filter(|part| part["thoughtSignature"] == json!(signature))
        .cloned()
        .collect()
}

// senpi#8813: foreign thinking must not become a visible reply, even with a valid-looking signature.
#[test]
fn keeps_only_the_visible_claude_reply_on_google_targets() {
    let claude = text_model("anthropic-messages", "anthropic", "claude");
    for api in ["google-generative-ai", "google-vertex"] {
        let target = text_model(api, "google", "gemini-3-pro-preview");
        let contents = serde_json::to_value(convert_messages(
            &target,
            &context(vec![
                user_text("Hi"),
                assistant(
                    &claude,
                    vec![
                        thinking_with_signature("private plan", VALID_SIG),
                        thinking("unsigned plan"),
                        text_with_signature("Answer", VALID_SIG),
                    ],
                    StopReason::Stop,
                ),
            ]),
            ConvertMessagesOptions::default(),
        ))
        .expect("contents serialize");

        assert_eq!(
            contents[1],
            json!({ "role": "model", "parts": [{ "text": "Answer" }] }),
            "{api}"
        );
    }
}

#[test]
fn echoes_the_same_models_signed_empty_thinking_block() {
    // senpi#8813: URL-safe base64 signatures are valid Google bytes too.
    for signature in [VALID_SIG, "-_8="] {
        let model = model("gemini-3-pro-preview");
        let contents = contents_for(
            &model,
            "gemini-3-pro-preview",
            vec![
                thinking_with_signature("", signature),
                tool_call("call_1", "bash", json!({ "command": "ls" })),
            ],
        );

        let signed = signed_parts_with(&model_turn(&contents), signature);
        assert_eq!(signed.len(), 1, "{signature}");
        assert_eq!(signed[0]["thought"], json!(true), "{signature}");
    }
}

#[test]
fn keeps_a_signed_empty_text_block_the_same_way() {
    let model = model("gemini-3-pro-preview");
    let contents = contents_for(
        &model,
        "gemini-3-pro-preview",
        vec![
            text_with_signature("", VALID_SIG),
            tool_call("call_1", "bash", json!({ "command": "ls" })),
        ],
    );

    assert_eq!(signed_parts(&model_turn(&contents)).len(), 1);
}

#[test]
fn still_drops_unsigned_empty_blocks() {
    let model = model("gemini-3-pro-preview");
    let contents = contents_for(
        &model,
        "gemini-3-pro-preview",
        vec![
            thinking(""),
            text("   "),
            tool_call("call_1", "bash", json!({ "command": "ls" })),
        ],
    );

    let model_turn = contents
        .as_array()
        .expect("contents is an array")
        .iter()
        .find(|content| content["role"] == json!("model"));
    assert!(model_turn.is_none());
    assert!(
        contents
            .as_array()
            .expect("contents is an array")
            .iter()
            .flat_map(|content| content["parts"].as_array().cloned().unwrap_or_default())
            .any(|part| part["text"]
                .as_str()
                .is_some_and(|text| text.contains("Input: {\"command\":\"ls\"}")))
    );
}

#[test]
fn still_drops_signed_empty_blocks_from_a_different_provider_or_model() {
    let model = model("gemini-3-pro-preview");
    let contents = contents_for(
        &model,
        "other-model",
        vec![
            thinking_with_signature("", VALID_SIG),
            text_with_signature("", VALID_SIG),
            tool_call("call_1", "bash", json!({ "command": "ls" })),
        ],
    );

    let model_turn = contents
        .as_array()
        .expect("contents is an array")
        .iter()
        .find(|content| content["role"] == json!("model"));
    assert!(model_turn.is_none());
    assert!(
        contents
            .as_array()
            .expect("contents is an array")
            .iter()
            .flat_map(|content| content["parts"].as_array().cloned().unwrap_or_default())
            .any(|part| part["text"]
                .as_str()
                .is_some_and(|text| text.contains("Input: {\"command\":\"ls\"}")))
    );
    assert!(!contents.to_string().contains(VALID_SIG));
}
