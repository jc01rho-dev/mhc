//! The newest proposal/reply on the active branch, excluding only this tool-call assistant.
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsentExchange {
    pub proposal: String,
    pub reply: String,
}

pub fn pending_consent_exchange(
    entries: &[Value],
    tool_call_id: Option<&str>,
) -> Vec<ConsentExchange> {
    let mut messages: Vec<_> = entries.iter().filter_map(conversation_message).collect();
    if messages.last().is_some_and(|(role, _, ids)| {
        role == "assistant"
            && tool_call_id.is_some_and(|id| ids.iter().any(|candidate| candidate == id))
    }) {
        messages.pop();
    }
    let [.., (proposal_role, proposal, _), (reply_role, reply, _)] = messages.as_slice() else {
        return Vec::new();
    };
    if proposal_role != "assistant" || reply_role != "user" || proposal.trim().is_empty() {
        return Vec::new();
    }
    vec![ConsentExchange {
        proposal: proposal.clone(),
        reply: reply.clone(),
    }]
}

/// The newest branch entries `pending_consent_exchange` can read: a proposal, its reply and the
/// assistant message that carries the current tool call.
// PERF-DIVERGENCE(omo consent exchange): upstream filters the live branch objects; the port copied the
// whole branch for these messages.
pub fn recent_conversation(session: &dyn maho_ext_api::SessionManager) -> Vec<Value> {
    let mut messages = 0;
    session
        .get_branch_tail_where(&is_conversation_entry, &mut |_| {
            messages += 1;
            messages >= 3
        })
        .into_iter()
        .map(|entry| entry.data)
        .collect()
}

/// Whether `conversation_message` answers for the entry, from its short fields.
fn is_conversation_entry(entry: &Value) -> bool {
    let message = if entry.get("type").and_then(Value::as_str) == Some("message") {
        entry.get("message")
    } else {
        Some(entry)
    };
    message
        .and_then(|message| message.get("role"))
        .and_then(Value::as_str)
        .is_some_and(|role| matches!(role, "user" | "assistant"))
}

fn conversation_message(entry: &Value) -> Option<(String, String, Vec<String>)> {
    let message = if entry.get("type").and_then(Value::as_str) == Some("message") {
        entry.get("message")?
    } else {
        entry
    };
    let role = message.get("role")?.as_str()?;
    if !matches!(role, "user" | "assistant") {
        return None;
    }
    let content = message.get("content").or_else(|| message.get("text"));
    let mut ids = Vec::new();
    let text = match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|block| {
                if block.get("type").and_then(Value::as_str) == Some("toolCall")
                    && let Some(id) = block.get("id").and_then(Value::as_str)
                {
                    ids.push(id.to_owned());
                }
                (block.get("type").and_then(Value::as_str) == Some("text"))
                    .then(|| block.get("text").and_then(Value::as_str))
                    .flatten()
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };
    Some((role.to_owned(), text, ids))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn only_current_tool_call_assistant_is_excluded() {
        let mut entries = vec![
            json!({"type":"message","message":{"role":"assistant","content":"Delete X?"}}),
            json!({"type":"message","message":{"role":"user","content":"ok"}}),
            json!({"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","id":"current"}]}}),
        ];
        assert_eq!(
            pending_consent_exchange(&entries, Some("current"))[0].proposal,
            "Delete X?"
        );
        assert!(pending_consent_exchange(&entries, Some("earlier")).is_empty());
        entries.pop();
        entries
            .push(json!({"type":"message","message":{"role":"user","content":[{"type":"image"}]}}));
        assert!(pending_consent_exchange(&entries, None).is_empty());
    }
    struct Branch(Vec<Value>);
    impl maho_ext_api::ToolSessionManager for Branch {
        fn session_id(&self) -> &str {
            "session"
        }
        fn session_file(&self) -> Option<&std::path::Path> {
            None
        }
    }
    impl maho_ext_api::SessionManager for Branch {
        fn get_entries(&self) -> Vec<maho_ext_api::SessionEntry> {
            self.get_branch()
        }
        fn get_branch(&self) -> Vec<maho_ext_api::SessionEntry> {
            self.0
                .iter()
                .map(|data| maho_ext_api::SessionEntry {
                    id: String::new(),
                    parent_id: None,
                    timestamp: String::new(),
                    kind: data["type"].as_str().unwrap_or_default().to_owned(),
                    data: data.clone(),
                })
                .collect()
        }
        fn get_leaf_id(&self) -> Option<String> {
            None
        }
        fn get_session_name(&self) -> Option<String> {
            None
        }
    }
    #[test]
    fn the_recent_conversation_answers_like_the_whole_branch() {
        let say = |role: &str, content: Value| json!({"type":"message","message":{"role":role,"content":content}});
        let call = || say("assistant", json!([{"type":"toolCall","id":"current"}]));
        let branch = vec![
            say("assistant", json!("Old?")),
            say("user", json!("no")),
            say("assistant", json!("Delete X?")),
            json!({"type":"custom","customType":"note","data":{"role":"user"}}),
            say("user", json!("ok")),
            call(),
            say("toolResult", json!("out")),
        ];
        for end in 0..=branch.len() {
            let whole = &branch[..end];
            let recent = recent_conversation(&Branch(whole.to_vec()));
            assert!(recent.len() <= 3);
            for id in [None, Some("current"), Some("earlier")] {
                assert_eq!(
                    pending_consent_exchange(&recent, id),
                    pending_consent_exchange(whole, id),
                    "first {end} entries, call {id:?}"
                );
            }
        }
    }
    #[test]
    fn newer_proposals_do_not_reuse_earlier_ok() {
        let entries = vec![
            json!({"role":"assistant","text":"Old?"}),
            json!({"role":"user","text":"ok"}),
            json!({"role":"assistant","text":"New?"}),
        ];
        assert!(pending_consent_exchange(&entries, None).is_empty());
    }
}
