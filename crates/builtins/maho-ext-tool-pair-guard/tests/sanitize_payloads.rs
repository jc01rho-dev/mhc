use maho_ext_tool_pair_guard::sanitize_openai_chat_completions_payload::sanitize_openai_chat_completions_payload as chat;
use maho_ext_tool_pair_guard::sanitize_openai_responses_payload::sanitize_openai_responses_payload as responses;
use serde_json::{Value, json};

fn assistant(ids: &[&str]) -> Value {
    json!({"role":"assistant", "content":null, "tool_calls":ids.iter().map(|id| json!({"id":id,"type":"function","function":{"name":"bash","arguments":"{}"}})).collect::<Vec<_>>()})
}
fn output(id: &str) -> Value {
    json!({"role":"tool","tool_call_id":id,"content":"ok"})
}

#[test]
fn chat_without_messages_when_unrelated_payload() {
    let payload = json!({});
    assert_eq!(chat(&payload), payload);
}
#[test]
fn chat_nonobjects_when_no_message_array() {
    for payload in [Value::Null, json!("text"), json!(42)] {
        assert_eq!(chat(&payload), payload);
    }
}
#[test]
fn chat_valid_pairs_when_complete() {
    let payload = json!({"messages":[assistant(&["a"]),output("a")]});
    assert_eq!(chat(&payload), payload);
}
#[test]
fn chat_orphan_when_no_call() {
    let payload = json!({"messages":[output("missing")]});
    assert_eq!(chat(&payload)["messages"], json!([]));
}
#[test]
fn chat_missing_result_when_orphan_follows() {
    let payload = json!({"messages":[assistant(&["a"]),output("orphan")]});
    let result = chat(&payload);
    assert_eq!(result["messages"][1]["tool_call_id"], "a");
    assert_eq!(result["messages"].as_array().unwrap().len(), 2);
}
#[test]
fn chat_keeps_paired_when_orphan_present() {
    let payload = json!({"messages":[assistant(&["a"]),output("a"),output("b")]});
    assert_eq!(
        chat(&payload)["messages"],
        json!([assistant(&["a"]), output("a")])
    );
}
#[test]
fn chat_synthesizes_remaining_when_partial_results() {
    let payload = json!({"messages":[assistant(&["a","b"]),output("a")]});
    let result = chat(&payload);
    assert_eq!(result["messages"][2]["tool_call_id"], "b");
    assert_eq!(result["messages"][2]["role"], "tool");
}
#[test]
fn chat_flushes_when_transcript_advances() {
    let payload = json!({"messages":[assistant(&["a"]),{"role":"user","content":"hello"}]});
    let result = chat(&payload);
    assert_eq!(result["messages"][1]["tool_call_id"], "a");
    assert_eq!(result["messages"][2]["role"], "user");
}
#[test]
fn chat_removes_duplicates_when_result_repeated() {
    let payload = json!({"messages":[assistant(&["a"]),output("a"),output("a")]});
    assert_eq!(
        chat(&payload)["messages"],
        json!([assistant(&["a"]), output("a")])
    );
}
#[test]
fn chat_removes_invalid_ids_when_missing_or_empty() {
    let payload = json!({"messages":[assistant(&["a"]),{"role":"tool","content":"missing"},output(""),output("a")]});
    assert_eq!(
        chat(&payload)["messages"],
        json!([assistant(&["a"]), output("a")])
    );
}
#[test]
fn chat_preserves_input_when_changed() {
    let payload = json!({"messages":[assistant(&["a"]),output("a"),output("orphan")]});
    let before = payload.clone();
    let result = chat(&payload);
    assert_ne!(result, before);
    assert_eq!(payload, before);
}
/// The Mistral adapter hands hooks its pre-wire payload with `toolCalls` and `toolCallId`, and serializes them
/// as `tool_calls` and `tool_call_id`, a present camelCase key replacing the snake_case one (senpi 11c1a7f1cc).
fn mistral_read(id: &str) -> Value {
    json!({"id":id,"type":"function","function":{"name":"read","arguments":"{}"}})
}
#[test]
fn chat_keeps_a_camel_case_result_paired_with_its_camel_case_call() {
    let payload = json!({"messages":[
        {"role":"user","content":"count the lines"},
        {"role":"assistant","content":"","toolCalls":[mistral_read("abc123def")]},
        {"role":"tool","toolCallId":"abc123def","name":"read","content":[{"type":"text","text":"45"}]}
    ]});
    assert_eq!(chat(&payload), payload);
}
#[test]
fn chat_answers_a_camel_case_call_without_a_result_in_the_camel_case_form() {
    let call = json!({"role":"assistant","content":"","toolCalls":[mistral_read("abc123def")]});
    let user = json!({"role":"user","content":"continue"});
    let payload = json!({"messages":[call.clone(), user.clone()]});
    assert_eq!(
        chat(&payload)["messages"],
        json!([
            call,
            {"role":"tool","toolCallId":"abc123def","content":"Tool output unavailable (interrupted before result)"},
            user
        ])
    );
}
/// A replayed history can declare the same id twice in one assistant message.
#[test]
fn chat_keeps_one_result_per_declaration_when_a_call_id_repeats() {
    let payload = json!({"messages":[
        {"role":"assistant","content":"","toolCalls":[mistral_read("abc123def"),mistral_read("abc123def")]},
        {"role":"tool","toolCallId":"abc123def","content":"first"},
        {"role":"tool","toolCallId":"abc123def","content":"second"}
    ]});
    assert_eq!(chat(&payload), payload);
}
#[test]
fn chat_pairs_against_the_camel_case_calls_when_a_message_carries_both_spellings() {
    let payload = json!({"messages":[
        {"role":"assistant","content":"","tool_calls":[mistral_read("aaa111aaa")],"toolCalls":[mistral_read("bbb222bbb")]},
        {"role":"tool","toolCallId":"bbb222bbb","content":"45"}
    ]});
    assert_eq!(chat(&payload), payload);
}
#[test]
fn chat_reads_the_camel_case_id_of_a_result_that_carries_both_spellings() {
    let call = json!({"role":"assistant","content":"","toolCalls":[mistral_read("abc123def")]});
    let payload = json!({"messages":[
        call.clone(),
        {"role":"tool","tool_call_id":"abc123def","toolCallId":null,"content":"45"}
    ]});
    assert_eq!(
        chat(&payload)["messages"],
        json!([
            call,
            {"role":"tool","toolCallId":"abc123def","content":"Tool output unavailable (interrupted before result)"}
        ])
    );
}
/// The guard runs whatever the session model's api: compaction can send a session's history to a Mistral model.
#[test]
fn the_guard_keeps_mistral_tool_results_and_drops_only_the_orphan() {
    let call = json!({"role":"assistant","content":"","toolCalls":[mistral_read("abc123def")]});
    let result = json!({"role":"tool","toolCallId":"abc123def","content":"45"});
    let payload = json!({"messages":[
        call.clone(),
        result.clone(),
        {"role":"tool","toolCallId":"orphan0000","content":"stale"}
    ]});
    assert_eq!(
        maho_ext_tool_pair_guard::sanitize_payload(&payload)["messages"],
        json!([call, result])
    );
}
#[test]
fn responses_without_input_when_chat_payload() {
    let payload = json!({"messages":[]});
    assert_eq!(responses(&payload), payload);
}
#[test]
fn responses_orphan_function_when_missing_call() {
    let payload = json!({"input":[{"role":"user","content":[]},{"type":"function_call_output","call_id":"missing","output":"stale"}]});
    assert_eq!(
        responses(&payload)["input"],
        json!([{"role":"user","content":[]}])
    );
    assert_eq!(payload["input"].as_array().unwrap().len(), 2);
}
#[test]
fn responses_orphan_custom_when_missing_call() {
    let payload =
        json!({"input":[{"type":"custom_tool_call_output","call_id":"missing","output":"stale"}]});
    assert_eq!(responses(&payload)["input"], json!([]));
}
#[test]
fn responses_synthetic_function_when_missing_output() {
    let payload =
        json!({"input":[{"type":"function_call","call_id":"a","name":"bash","arguments":"{}"}]});
    let result = responses(&payload);
    assert_eq!(result["input"][1]["type"], "function_call_output");
    assert_eq!(result["input"][1]["call_id"], "a");
}
#[test]
fn responses_synthetic_custom_when_missing_output() {
    let payload = json!({"input":[{"type":"custom_tool_call","call_id":"a","name":"apply_patch"}]});
    let result = responses(&payload);
    assert_eq!(result["input"][1]["type"], "custom_tool_call_output");
    assert_eq!(result["input"][1]["name"], "apply_patch");
}
#[test]
fn responses_valid_pairs_when_complete() {
    let payload = json!({"input":[{"type":"function_call","call_id":"a"},{"type":"function_call_output","call_id":"a","output":"ok"},{"type":"custom_tool_call","call_id":"b"},{"type":"custom_tool_call_output","call_id":"b","output":"ok"}]});
    assert_eq!(responses(&payload), payload);
}
#[test]
fn responses_continuation_when_output_only_delta() {
    let payload = json!({"previous_response_id":"resp_1","input":[{"type":"function_call_output","call_id":"a","output":"ok"}]});
    assert_eq!(responses(&payload), payload);
}
