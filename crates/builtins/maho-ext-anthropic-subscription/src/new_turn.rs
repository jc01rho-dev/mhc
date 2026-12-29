//! Port of senpi `anthropic-subscription/new-turn.ts` (senpi#9756).

/// How many leading messages are history. The rest is the new turn: every user message after the last answer or tool
/// result, not only the last one. Hidden messages are added beside the user's own, and a request left in the history
/// would look answered. A context that ends on anything but a user message has no new turn.
pub fn history_length<'a>(roles: impl Iterator<Item = &'a str>) -> usize {
    let roles: Vec<&str> = roles.collect();
    if roles.last() != Some(&"user") {
        return roles.len();
    }
    roles
        .iter()
        .rposition(|role| matches!(*role, "assistant" | "toolResult"))
        .map_or(0, |index| index + 1)
}

#[cfg(test)]
mod tests {
    use super::history_length;

    #[test]
    fn the_new_turn_is_every_user_message_after_the_last_answer_or_tool_result() {
        for (roles, expected) in [
            ("", 0),
            ("user", 0),
            ("user user user", 0),
            ("system user configurationUpdate user", 0),
            ("user assistant user user", 2),
            ("user assistant toolResult user user", 3),
            ("user assistant toolResult", 3),
            ("user assistant", 2),
        ] {
            assert_eq!(
                history_length(roles.split_whitespace()),
                expected,
                "{roles}"
            );
        }
    }
}
