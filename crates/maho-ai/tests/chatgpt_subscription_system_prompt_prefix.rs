//! senpi#8569: the Codex system prompt is the leading developer input item, so GPT-6.2 models such
//! as gpt-6.2-astra reuse the cached prompt prefix instead of re-reading top-level `instructions`
//! every turn. Port of packages/ai/test/chatgpt-subscription-system-prompt-prefix.test.ts.

use maho_ai::api::openai_codex_responses::{CodexResponsesOptions, build_request_body};
use maho_ai::models_generated::get_builtin_model;
use maho_ai::types::{AssistantMessage, Context, Message, Model};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

const SYSTEM_PROMPT: &str = "Stable rules. ";

fn codex_model(id: &str) -> Model {
    let model = get_builtin_model("chatgpt-subscription", id)
        .unwrap_or_else(|error| panic!("fixture model {id}: {error}"))
        .clone();
    assert_eq!(
        model.api, "openai-codex-responses",
        "fixture model {id} is not on the Codex route"
    );
    model
}

fn assistant_reply(text: &str) -> Message {
    let message: AssistantMessage = serde_json::from_value(json!({
        "role": "assistant",
        "content": [{"type": "text", "text": text}],
        "api": "openai-codex-responses",
        "provider": "chatgpt-subscription",
        "model": "gpt-6.2-astra",
        "usage": {
            "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}
        },
        "stopReason": "stop",
        "timestamp": 2
    }))
    .expect("assistant reply");
    Message::Assistant(Arc::new(message))
}

fn system_prompt() -> String {
    SYSTEM_PROMPT.repeat(400)
}

fn body(model: &Model, context: &Context) -> Map<String, Value> {
    build_request_body(
        model,
        context,
        &CodexResponsesOptions::default(),
        None,
        &BTreeMap::new(),
        None,
    )
    .expect("codex request body")
}

fn turn1() -> Context {
    serde_json::from_value(json!({
        "systemPrompt": system_prompt(),
        "messages": [{"role":"user", "content":"first question", "timestamp":1}]
    }))
    .expect("turn one")
}

fn turn2() -> Context {
    let mut messages = turn1().messages;
    messages.push(assistant_reply("first answer"));
    messages.push(
        serde_json::from_value(json!({"role":"user", "content":"second question", "timestamp":3}))
            .expect("second question"),
    );
    Context {
        system_prompt: Some(system_prompt()),
        messages,
        tools: None,
        active_tool_names: None,
    }
}

#[test]
fn sends_the_system_prompt_as_the_leading_developer_input_item() {
    for id in ["gpt-6.2-astra", "gpt-6.1-sol"] {
        let body = body(&codex_model(id), &turn1());
        assert_eq!(
            body["input"][0],
            json!({"role": "developer", "content": system_prompt()}),
            "{id}"
        );
        assert_eq!(body["instructions"], json!(""), "{id}");
    }
}

#[test]
fn keeps_the_previous_turn_input_as_a_byte_identical_prefix() {
    for id in ["gpt-6.2-astra", "gpt-6.1-sol"] {
        let model = codex_model(id);
        let first = body(&model, &turn1());
        let second = body(&model, &turn2());
        let first_input = first["input"].as_array().expect("first input");
        let second_input = second["input"].as_array().expect("second input");
        assert!(
            second_input.len() > first_input.len(),
            "{id}: the second turn appends"
        );
        assert_eq!(
            Value::Array(second_input[..first_input.len()].to_vec()),
            Value::Array(first_input.clone()),
            "{id}"
        );
    }
}

#[test]
fn keeps_the_default_instructions_without_a_system_prompt() {
    let context: Context = serde_json::from_value(json!({
        "messages": [{"role":"user", "content":"hi", "timestamp":1}]
    }))
    .expect("context");
    let body = body(&codex_model("gpt-6.2-astra"), &context);
    assert_eq!(body["instructions"], json!("You are a helpful assistant."));
    assert_eq!(body["input"][0]["role"], json!("user"));
}
