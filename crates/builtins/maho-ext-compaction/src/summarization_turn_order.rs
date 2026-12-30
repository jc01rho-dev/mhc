use maho_ai::types::{Message, StopReason, UserContent, UserMessage};

/// The user turn put in front of a history that does not start with one.
const LEADING_USER_TURN: &str = "[Earlier messages are not included here.]";

fn timestamp(message: &Message) -> i64 {
    match message {
        Message::System(message) => message.timestamp,
        Message::User(message) => message.timestamp,
        Message::Assistant(message) => message.timestamp,
        Message::ToolResult(message) => message.timestamp,
        Message::ConfigurationUpdate(message) => message.timestamp,
    }
}

pub fn normalize_summarization_turn_order(messages: &[Message]) -> Vec<Message> {
    let mut merged = Vec::new();
    for message in messages {
        if let Some(Message::Assistant(previous)) = merged.last_mut()
            && let Message::Assistant(current) = message
            && !matches!(
                previous.stop_reason,
                StopReason::Error | StopReason::Aborted
            )
            && !matches!(current.stop_reason, StopReason::Error | StopReason::Aborted)
        {
            std::sync::Arc::make_mut(previous)
                .content
                .extend(current.content.iter().cloned());
            continue;
        }
        merged.push(message.clone());
    }
    // Nothing is dropped for a history that does not start with a user turn: after a compaction
    // inside a run, the part it kept starts with an assistant message, and no summary holds that
    // part yet. A short user turn in front makes the turn order one a provider accepts.
    let start = merged
        .iter()
        .position(|message| !matches!(message, Message::System(_)))
        .unwrap_or(merged.len());
    let conversation = merged.split_off(start);
    let Some(first) = conversation.first() else {
        return conversation;
    };
    if matches!(first, Message::User(_)) {
        return conversation;
    }
    let leading = Message::User(UserMessage {
        content: UserContent::Text(LEADING_USER_TURN.to_owned()),
        timestamp: timestamp(first),
        client_message_id: None,
        client_turn_id: None,
        details: None,
        prompt_cache_breakpoint: None,
    });
    std::iter::once(leading).chain(conversation).collect()
}
