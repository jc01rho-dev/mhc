use maho_ai::types::{ContentBlock, Message, StopReason};
use maho_ext_compaction::{repair_tool_pairs::*, summarization_turn_order::*};
use serde_json::json;
fn assistant(id: &str, stop: &str, incomplete: bool) -> Message {
    serde_json::from_value(json!({"role":"assistant","content":[{"type":"toolCall","id":id,"name":"bash","arguments":{},"incomplete":incomplete}],"api":"anthropic-messages","provider":"anthropic","model":"model","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},"stopReason":stop,"timestamp":2})).expect("assistant fixture")
}
fn result(id: &str) -> Message {
    serde_json::from_value(json!({"role":"toolResult","toolCallId":id,"toolName":"bash","content":[{"type":"text","text":"actual"}],"isError":false,"timestamp":3})).expect("tool result fixture")
}
fn user() -> Message {
    serde_json::from_value(json!({"role":"user","content":"continue","timestamp":1}))
        .expect("user fixture")
}
#[test]
fn valid_pairs_are_unchanged() {
    let input = [user(), assistant("call", "toolUse", false), result("call")];
    assert_eq!(repair_orphaned_tool_results(&input, 9), input);
}
#[test]
fn orphan_result_gets_placeholder() {
    let output = repair_orphaned_tool_results(&[result("orphan")], 9);
    let Message::ToolResult(result) = &output[0] else {
        panic!("result")
    };
    assert_eq!(
        result.content,
        vec![ContentBlock::text(TOOL_RESULT_PLACEHOLDER)]
    );
}
#[test]
fn dangling_call_gets_synthetic_result() {
    let output = repair_orphaned_tool_results(&[assistant("call", "toolUse", false)], 9);
    let Message::ToolResult(result) = &output[1] else {
        panic!("result")
    };
    assert_eq!(result.tool_call_id, "call");
    assert_eq!(result.timestamp, 3);
    assert!(!result.is_error);
}
#[test]
fn incomplete_call_gets_error_result() {
    let output = repair_orphaned_tool_results(&[assistant("call", "toolUse", true)], 9);
    let Message::ToolResult(result) = &output[1] else {
        panic!("result")
    };
    assert!(result.is_error);
}
#[test]
fn errored_assistant_does_not_get_synthetic_result() {
    assert_eq!(
        repair_orphaned_tool_results(&[assistant("call", "error", false)], 9).len(),
        1
    );
}
#[test]
fn aborted_assistant_does_not_get_synthetic_result() {
    assert_eq!(
        repair_orphaned_tool_results(&[assistant("call", "aborted", false)], 9).len(),
        1
    );
}
#[test]
fn duplicate_dangling_ids_get_one_result() {
    assert_eq!(
        repair_orphaned_tool_results(
            &[
                assistant("call", "toolUse", false),
                assistant("call", "toolUse", false)
            ],
            9
        )
        .len(),
        3
    );
}
#[test]
fn zero_timestamp_uses_supplied_clock() {
    let mut input = assistant("call", "toolUse", false);
    if let Message::Assistant(assistant) = &mut input {
        std::sync::Arc::make_mut(assistant).timestamp = 0;
    }
    let output = repair_orphaned_tool_results(&[input], 99);
    let Message::ToolResult(result) = &output[1] else {
        panic!("result")
    };
    assert_eq!(result.timestamp, 99);
}
#[test]
fn adjacent_assistants_merge_content() {
    let input = [
        user(),
        assistant("a", "toolUse", false),
        assistant("b", "toolUse", false),
        user(),
    ];
    let output = normalize_summarization_turn_order(&input);
    assert_eq!(output.len(), 3);
    let Message::Assistant(assistant) = &output[1] else {
        panic!("assistant")
    };
    assert_eq!(assistant.content.len(), 2);
}
// senpi#9716: nothing is dropped for the turn order; a short user turn goes in front instead.
#[test]
fn a_history_that_starts_with_an_assistant_gets_a_leading_user_turn() {
    let output = normalize_summarization_turn_order(&[
        assistant("a", "toolUse", false),
        user(),
        assistant("b", "toolUse", false),
    ]);
    assert_eq!(output.len(), 4);
    let Message::User(leading) = &output[0] else {
        panic!("user")
    };
    assert_eq!(
        leading.content,
        maho_ai::types::UserContent::Text("[Earlier messages are not included here.]".into())
    );
    assert_eq!(output[0].role(), "user");
    let Message::Assistant(first) = &output[1] else {
        panic!("assistant")
    };
    assert_eq!(first.content.len(), 1, "the tool call stays");
}
#[test]
fn a_history_with_only_a_trailing_user_keeps_the_assistant_behind_a_leading_user_turn() {
    let input = [assistant("a", "toolUse", false), user()];
    let output = normalize_summarization_turn_order(&input);
    assert_eq!(output.len(), 3);
    assert_eq!(output[0].role(), "user");
    assert_eq!(output[2], input[1]);
}
#[test]
fn a_history_with_no_user_keeps_its_result_behind_a_leading_user_turn() {
    let input = [result("orphan")];
    let output = normalize_summarization_turn_order(&input);
    assert_eq!(output.len(), 2);
    assert_eq!(output[0].role(), "user");
    assert_eq!(output[1], input[0]);
}
#[test]
fn failed_assistants_are_not_merged() {
    let input = [
        user(),
        assistant("a", "error", false),
        assistant("b", "toolUse", false),
    ];
    let output = normalize_summarization_turn_order(&input);
    assert_eq!(output.len(), 3);
    let Message::Assistant(assistant) = &output[1] else {
        panic!("assistant")
    };
    assert_eq!(assistant.stop_reason, StopReason::Error);
}
#[test]
fn pair_repair_is_idempotent() {
    let once = repair_orphaned_tool_results(&[assistant("call", "toolUse", true)], 99);
    assert_eq!(repair_orphaned_tool_results(&once, 100), once);
}
#[test]
fn incomplete_call_with_real_result_is_preserved() {
    let input = [assistant("call", "toolUse", true), result("call")];
    assert_eq!(repair_orphaned_tool_results(&input, 99), input);
}
#[test]
fn custom_incomplete_error_is_preserved() {
    let mut input = assistant("call", "toolUse", true);
    if let Message::Assistant(message) = &mut input
        && let ContentBlock::ToolCall(call) = &mut std::sync::Arc::make_mut(message).content[0]
    {
        call.error_message = Some("custom reason".into());
    }
    let output = repair_orphaned_tool_results(&[input], 99);
    let Message::ToolResult(result) = &output[1] else {
        panic!("result")
    };
    assert!(result.is_error);
    let ContentBlock::Text(text) = &result.content[0] else {
        panic!("text")
    };
    assert!(text.text.starts_with("custom reason."));
}
#[tokio::test]
async fn faux_provider_accepts_repaired_messages() {
    use maho_ai::providers::faux::{
        FauxAssistantMessageOptions, RegisterFauxProviderOptions, faux_assistant_message,
    };
    let registration = maho_ai::compat::register_faux_provider(RegisterFauxProviderOptions {
        scheduler_hook: Some(std::sync::Arc::new(|| Box::pin(async {}))),
        ..Default::default()
    })
    .expect("register faux API provider");
    registration.set_responses(vec![
        faux_assistant_message("acknowledged", FauxAssistantMessageOptions::default()).into(),
    ]);
    let messages = repair_orphaned_tool_results(
        &[
            user(),
            assistant("call", "toolUse", false),
            result("orphan"),
        ],
        99,
    );
    let context = maho_ai::types::Context {
        active_tool_names: None,
        system_prompt: Some("test-system".into()),
        messages: messages.clone(),
        tools: None,
    };
    let response = maho_ai::compat::complete(
        &registration.get_model(None).expect("faux model"),
        &context,
        None,
    )
    .await
    .expect("faux response");
    assert_eq!(response.stop_reason, StopReason::Stop);
    assert!(response.error_message.is_none());
    let calls = registration.get_call_log();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].context.messages, messages);
    registration.unregister().expect("unregister faux provider");
}
