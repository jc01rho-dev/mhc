//! Port of senpi packages/coding-agent/src/core/policy-refusal-streak.ts.
//!
//! Whether a session's history, not its newest input, is what a provider's policy classifier refuses
//! (senpi#8003). A refused turn already leaves model context, so the request after it carries the earlier history
//! plus the new input. When that request is refused too, on the same model, for a different input, with no answered
//! turn in between, the history is the likely cause: the session is blocked by its history. No time window applies.

/// How many consecutive refusals mean the history is refused.
const BLOCKED_BY_HISTORY_REFUSALS: usize = 2;

/// The `session_hold` key that holds automatic turns while the history is refused.
pub const BLOCKED_BY_HISTORY_HOLD_KEY: &str = "blocked-by-history";

/// A turn a policy refusal ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedTurn {
    /// `provider/model` of the request the provider refused.
    pub model: String,
    /// The user input that started the refused turn.
    pub input: String,
    /// When the refusal ended the turn (ISO).
    pub at: String,
}

/// `{ model, refusals, since }`: the history the model's provider refuses.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BlockedByHistory {
    pub model: String,
    pub refusals: usize,
    /// When the first refusal of the streak ended its turn (ISO).
    pub since: String,
}

/// How a refusal was reported: `input` still names the newest input, `context` the history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyRefusalScope {
    Input,
    Context,
}

#[derive(Debug, Clone, Default)]
pub struct PolicyRefusalStreak {
    model: Option<String>,
    last_input: Option<String>,
    refusals: usize,
    since: Option<String>,
}

impl PolicyRefusalStreak {
    /// A turn a policy refusal ended; returns the scope that refusal is reported with.
    pub fn refused(&mut self, turn: RefusedTurn) -> PolicyRefusalScope {
        if self.model.as_deref() != Some(turn.model.as_str()) || self.refusals == 0 {
            self.model = Some(turn.model);
            self.refusals = 1;
            self.since = Some(turn.at);
        } else if self.last_input.as_deref() != Some(turn.input.as_str()) {
            self.refusals += 1;
        }
        self.last_input = Some(turn.input);
        if self.blocked().is_some() {
            PolicyRefusalScope::Context
        } else {
            PolicyRefusalScope::Input
        }
    }

    /// An answered turn, a model change or a fresh session ends the streak.
    pub fn reset(&mut self) {
        self.model = None;
        self.last_input = None;
        self.refusals = 0;
        self.since = None;
    }

    pub fn blocked(&self) -> Option<BlockedByHistory> {
        let (Some(model), Some(since)) = (self.model.as_ref(), self.since.as_ref()) else {
            return None;
        };
        if self.refusals < BLOCKED_BY_HISTORY_REFUSALS {
            return None;
        }
        Some(BlockedByHistory {
            model: model.clone(),
            refusals: self.refusals,
            since: since.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(model: &str, input: &str, at: &str) -> RefusedTurn {
        RefusedTurn {
            model: model.into(),
            input: input.into(),
            at: at.into(),
        }
    }

    // senpi 8003-policy-refusal-streak.test.ts, assertion for assertion.
    #[test]
    fn the_first_refusal_is_the_inputs_and_the_second_for_another_input_is_the_contexts() {
        let mut streak = PolicyRefusalStreak::default();
        assert_eq!(
            streak.refused(refused("a/m", "one", "t1")),
            PolicyRefusalScope::Input
        );
        assert_eq!(streak.blocked(), None);
        assert_eq!(
            streak.refused(refused("a/m", "two", "t2")),
            PolicyRefusalScope::Context
        );
        assert_eq!(
            streak.blocked(),
            Some(BlockedByHistory {
                model: "a/m".into(),
                refusals: 2,
                since: "t1".into()
            })
        );
    }

    #[test]
    fn the_same_input_refused_twice_is_not_counted_twice() {
        let mut streak = PolicyRefusalStreak::default();
        streak.refused(refused("a/m", "one", "t1"));
        assert_eq!(
            streak.refused(refused("a/m", "one", "t2")),
            PolicyRefusalScope::Input
        );
        assert_eq!(streak.blocked(), None);
    }

    #[test]
    fn another_model_starts_over() {
        let mut streak = PolicyRefusalStreak::default();
        streak.refused(refused("a/m", "one", "t1"));
        assert_eq!(
            streak.refused(refused("b/m", "two", "t3")),
            PolicyRefusalScope::Input
        );
        assert_eq!(streak.blocked(), None);
    }

    #[test]
    fn an_answered_turn_or_a_model_change_clears_it() {
        let mut streak = PolicyRefusalStreak::default();
        streak.refused(refused("a/m", "one", "t1"));
        streak.refused(refused("a/m", "two", "t2"));
        streak.reset();
        assert_eq!(streak.blocked(), None);
        assert_eq!(
            streak.refused(refused("a/m", "three", "t3")),
            PolicyRefusalScope::Input
        );
    }
}
