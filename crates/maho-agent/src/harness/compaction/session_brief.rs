//! Port of senpi packages/agent/src/harness/compaction/session-brief.ts.

use crate::harness::session::types::{Entry, EntryKind};
use crate::types::AgentMessage;
use maho_ai::types::Message;

/// The session's first user message (its brief), which every compaction keeps verbatim (senpi#8307): the newest
/// compaction's pinned copy, else the path's first user message.
pub fn find_session_brief(path_entries: &[Entry]) -> Option<AgentMessage> {
    for entry in path_entries.iter().rev() {
        if let EntryKind::Compaction {
            first_user_message: Some(brief),
            ..
        } = &entry.kind
        {
            return Some((**brief).clone());
        }
    }
    path_entries.iter().find_map(|entry| match &entry.kind {
        EntryKind::Message {
            message: message @ AgentMessage::Llm(Message::User(_)),
            ..
        } => Some(message.clone()),
        _ => None,
    })
}

/// The same message, compared by value: retained tails and durable preparations hold copies.
pub fn same_message(left: &AgentMessage, right: &AgentMessage) -> bool {
    left == right
}
