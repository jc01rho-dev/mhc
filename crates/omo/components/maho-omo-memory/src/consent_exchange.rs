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
        let branch = [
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
    /// The nudge wiring checks a memory write's claim against the recent conversation, or against
    /// nothing when the claim is not about the user's words.
    #[tokio::test]
    async fn a_memory_write_carries_the_claim_the_whole_branch_gives() {
        let root = tempfile::tempdir().unwrap();
        let identity = crate::context::MemoryIdentityContext::new(
            "agent".into(),
            memory_core::identity::layout::build_identity_paths(root.path(), "agent"),
            crate::binding::create_memory_binding("agent", "repo", 0.0),
        );
        let mut wiring = crate::nudge_wiring::MemoryNudgeWiring::default();
        wiring.session_start("session", &[]);
        let mut api = maho_ext_api::ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("memory", Default::default(), Default::default()),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        crate::nudge_wiring::MemoryNudgeWiring::register(
            std::sync::Arc::new(std::sync::Mutex::new(wiring)),
            &mut api,
            std::sync::Arc::new(move |_| Some(identity.clone())),
        );
        let handler = api.registered.handlers[&maho_ext_api::EventKind::ToolCall][0].clone();
        let say = |role: &str, content: Value| json!({"type":"message","message":{"role":role,"content":content}});
        let call = |id: &str| say("assistant", json!([{"type":"toolCall","id":id}]));
        let approval = || {
            vec![
                say("assistant", json!("Delete X?")),
                say("user", json!("ok")),
            ]
        };
        let approved = [approval(), vec![call("current")]].concat();
        let approved_two_calls_ago = [
            approval(),
            vec![
                call("one"),
                say("toolResult", json!("out")),
                call("two"),
                say("toolResult", json!("out")),
                call("current"),
            ],
        ]
        .concat();
        let approved_a_turn_ago = [
            approval(),
            vec![
                say("assistant", json!("Deleted. Y too?")),
                say("user", json!("no")),
                call("current"),
            ],
        ]
        .concat();
        for (branch, source, claimed) in [
            (&approved, "user", "user"),
            (&approved_two_calls_ago, "user", "agent"),
            (&approved_a_turn_ago, "user", "agent"),
            (&approved, "agent", "agent"),
            (&approved, "inferred", "inferred"),
        ] {
            let mut context = crate::commands::test_support::extension_context(Default::default());
            context.session_manager = std::sync::Arc::new(Branch(branch.clone()));
            let mut event = maho_ext_api::ExtensionEvent::ToolCall(maho_ext_api::ToolCallEvent {
                tool_call_id: "current".into(),
                tool_name: crate::tool_metadata::MEMORY_TOOL_NAME.into(),
                input: json!({"source":source,"user_quote":"ok"}),
                parent_tool_call_id: None,
            });
            handler(&mut event, &context).await.unwrap();
            let maho_ext_api::ExtensionEvent::ToolCall(write) = event else {
                panic!("tool call")
            };
            let claim = &write.input["provenance"]["claim"];
            assert_eq!(claim["source"], claimed, "{source} over {branch:?}");
            let whole = crate::memory_tool_provenance::resolve_claim_receipt(
                source,
                Some("ok"),
                branch,
                Some("current"),
            );
            assert_eq!(
                *claim,
                serde_json::to_value(whole).unwrap(),
                "{source} over {branch:?}"
            );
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
