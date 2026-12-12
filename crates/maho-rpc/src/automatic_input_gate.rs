use crate::custom_capability::{INTERACTIVE_USER_CAPABILITY, PERSON_INPUTS_CAPABILITY};
use maho_core::agent_session::AgentSession;

pub const ORIGIN_NOT_PERMITTED_CODE: &str = "origin_not_permitted";
pub const ORIGIN_NOT_PERMITTED: &str = "origin_not_permitted: declare person_inputs with set_client_info before marking input origin \"person\"";

/// Whether one `prompt` / `steer` / `follow_up` is a person's (senpi `personInput`, senpi#7850): all input of an
/// `interactive_user` connection, and input a `person_inputs` connection marks `origin: "person"`. `None` when the
/// connection may not mark it: the command is refused, never quietly treated as automatic.
pub fn person_input(marked_person: bool, has_role: impl Fn(&str) -> bool) -> Option<bool> {
    if has_role(INTERACTIVE_USER_CAPABILITY) {
        return Some(true);
    }
    if !marked_person {
        return Some(false);
    }
    has_role(PERSON_INPUTS_CAPABILITY).then_some(true)
}
pub fn hold_automatic_input(session: &AgentSession, message: &str, interactive_user: bool) -> bool {
    !interactive_user && session.note_automatic_input(message)
}

/// Whether `hold_automatic_input` would keep this connection's input as a notice right now, without storing anything.
pub fn automatic_input_would_be_held(session: &AgentSession, interactive_user: bool) -> bool {
    !interactive_user && session.automatic_input_hold_live()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// senpi#7850 `personInput`: an interactive_user connection's input is always a person's; a person_inputs
    /// connection's input is a person's only when marked; any other connection may not mark it.
    #[test]
    fn a_marked_input_is_a_persons_only_on_a_person_inputs_or_interactive_connection() {
        let roles = |held: &'static [&'static str]| move |role: &str| held.contains(&role);
        assert_eq!(
            person_input(false, roles(&[INTERACTIVE_USER_CAPABILITY])),
            Some(true)
        );
        assert_eq!(
            person_input(true, roles(&[INTERACTIVE_USER_CAPABILITY])),
            Some(true)
        );
        assert_eq!(
            person_input(false, roles(&[PERSON_INPUTS_CAPABILITY])),
            Some(false)
        );
        assert_eq!(
            person_input(true, roles(&[PERSON_INPUTS_CAPABILITY])),
            Some(true)
        );
        assert_eq!(person_input(false, roles(&["task_parent"])), Some(false));
        assert_eq!(person_input(true, roles(&["task_parent"])), None);
        assert_eq!(person_input(true, roles(&[])), None);
    }
}
