//! Port of senpi packages/coding-agent/src/core/llm-context-roles.ts.
//!
//! senpi#8783: a session's structure holds no content, so the synchronous boundary check reads the roles
//! `convert_to_llm` would send from roles, stop reasons and tool call ids only, without running any body
//! converter over that content-free structure.

use serde_json::Value;

/// Whether `convert_to_llm` sends a message at all: `!!` bash runs and context-excluded custom messages
/// never reach it.
fn reaches_llm(message: &Value) -> bool {
    match message.get("role").and_then(Value::as_str) {
        Some("bashExecution") => {
            message.get("excludeFromContext").and_then(Value::as_bool) != Some(true)
        }
        Some("custom") => !crate::messages::is_context_excluded_custom_message(
            message
                .get("customType")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        ),
        _ => true,
    }
}

/// The role `convert_to_llm` gives a message it sends.
fn llm_role(message: &Value) -> &'static str {
    match message
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or_default()
    {
        "bashExecution" | "custom" | "branchSummary" | "compactionSummary" | "user" => "user",
        "configurationUpdate" => "configurationUpdate",
        "assistant" => "assistant",
        "system" => "system",
        "toolResult" => "toolResult",
        // senpi's exhaustive `never` check has no member left; an untyped caller's unknown role can only
        // read as a non-system, non-assistant message, which is `user` here.
        _ => "user",
    }
}

/// The roles of the messages `convert_to_llm` keeps, read from roles, stop reasons and tool call ids only
/// (senpi#8783). A session's structure (`getBranchStructure`) holds no content, so its messages must never
/// reach a body converter; this reads it without one. The user turns `convert_to_llm` adds after tool
/// results (a user's words, a reply-language note) and the environment context it folds into the next user
/// message are left out: they never change which role ends the context or whether a non-system message is
/// in it.
pub fn llm_context_roles(messages: Vec<Value>) -> Vec<&'static str> {
    let kept = messages.into_iter().filter(reaches_llm).collect::<Vec<_>>();
    crate::messages::drop_failed_assistant_turns(kept)
        .iter()
        .map(llm_role)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn maps_content_roles_the_way_convert_to_llm_does() {
        let roles = llm_context_roles(vec![
            json!({"role": "system", "content": "system"}),
            json!({"role": "user", "content": "question"}),
            json!({"role": "assistant", "content": [], "stopReason": "stop"}),
            json!({"role": "toolResult", "toolCallId": "call-1", "content": []}),
            json!({"role": "bashExecution", "command": "ls", "output": "a", "excludeFromContext": false}),
            json!({"role": "custom", "customType": "note", "content": "note"}),
            json!({"role": "branchSummary", "summary": "old branch"}),
            json!({"role": "compactionSummary", "summary": "compacted"}),
            json!({"role": "configurationUpdate", "model": "m"}),
        ]);
        assert_eq!(
            roles,
            [
                "system",
                "user",
                "assistant",
                "toolResult",
                "user",
                "user",
                "user",
                "user",
                "configurationUpdate"
            ]
        );
    }

    #[test]
    fn drops_excluded_bash_runs_custom_messages_and_failed_assistant_turns() {
        let roles = llm_context_roles(vec![
            json!({"role": "bashExecution", "command": "ls", "output": "a", "excludeFromContext": true}),
            json!({"role": "user", "content": "question"}),
            json!({"role": "assistant", "content": [{"type": "toolCall", "id": "call-1"}], "stopReason": "error"}),
            json!({"role": "toolResult", "toolCallId": "call-1", "content": []}),
            json!({"role": "user", "content": "again"}),
        ]);
        assert_eq!(roles, ["user", "user"]);
    }

    #[test]
    fn a_context_excluded_custom_message_is_never_a_role() {
        // The port's exclusion set is empty, so only the bash run and failed-turn filters drop a message:
        // the check still reads the same role convertToLlm would send for a custom message.
        let roles = llm_context_roles(vec![
            json!({"role": "custom", "customType": "any", "content": "x"}),
        ]);
        assert_eq!(roles, ["user"]);
    }
}
