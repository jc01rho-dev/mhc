use std::time::Duration;

/// Deadline of one session request, measured from submission (queue wait
/// included).
pub const OPERATION_TIMEOUT: Duration = Duration::from_secs(60);
/// Deadline of `close`: the session thread must release the backend within it.
pub const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
/// What each character of `typeText` adds to its deadline. macOS types one in
/// about 16 ms, so a flat deadline would cut long text off.
const TYPE_TEXT_PER_CHAR: Duration = Duration::from_millis(25);

/// Deadlines injected at construction, so timeout tests never wait real
/// minutes (the engine reads `SENPI_DESKTOP_OPERATION_TIMEOUT_MS` /
/// `SENPI_DESKTOP_CLOSE_TIMEOUT_MS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionTimeouts {
    pub operation: Duration,
    pub close: Duration,
}

impl SessionTimeouts {
    /// A valid hold gets its requested duration plus the ordinary operation
    /// margin for queueing, delivery, and restoration. Long text gets time for
    /// every character it types.
    pub(crate) fn budget_for(self, op: &crate::request::Op) -> Duration {
        match op {
            crate::request::Op::TypeText(params) => {
                let chars = u32::try_from(params.text.chars().count()).unwrap_or(u32::MAX);
                self.operation
                    .saturating_add(TYPE_TEXT_PER_CHAR.saturating_mul(chars))
            }
            crate::request::Op::HoldKeys(params) => self.hold_budget(params.duration),
            crate::request::Op::HoldMouse(params) => self.hold_budget(params.duration),
            _ => self.operation,
        }
    }

    fn hold_budget(self, seconds: f64) -> Duration {
        if seconds.is_finite() && (0.0..=100.0).contains(&seconds) {
            self.operation + Duration::from_secs_f64(seconds)
        } else {
            self.operation
        }
    }
}

impl Default for SessionTimeouts {
    fn default() -> Self {
        Self {
            operation: OPERATION_TIMEOUT,
            close: CLOSE_TIMEOUT,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::Op;
    use senpi_desktop_core::protocol_params::{HoldKeysParams, HoldMouseParams, TypeTextParams};

    fn typing(text: String) -> Op {
        Op::TypeText(TypeTextParams {
            target: "desktop".to_owned(),
            text,
            opts: None,
        })
    }

    #[test]
    fn long_text_gets_time_for_every_character() {
        let timeouts = SessionTimeouts::default();
        // Characters, not bytes: each of these is three bytes long.
        let deadline = timeouts.budget_for(&typing("\u{D55C}".repeat(5_000)));
        assert_eq!(deadline, OPERATION_TIMEOUT + Duration::from_secs(125));
    }

    #[test]
    fn other_requests_and_empty_text_keep_the_operation_deadline() {
        let timeouts = SessionTimeouts::default();
        for op in [Op::Displays, Op::Windows, typing(String::new())] {
            assert_eq!(timeouts.budget_for(&op), OPERATION_TIMEOUT, "{op:?}");
        }
    }

    #[test]
    fn holds_get_their_duration_plus_the_injected_operation_margin() {
        let timeouts = SessionTimeouts {
            operation: Duration::from_secs(3),
            close: CLOSE_TIMEOUT,
        };
        for seconds in [0.0, 61.0, 100.0] {
            let keys = Op::HoldKeys(HoldKeysParams {
                target: "101".into(),
                keys: vec!["shift".into()],
                duration: seconds,
                opts: None,
            });
            let mouse = Op::HoldMouse(HoldMouseParams {
                target: "101".into(),
                x: 0.0,
                y: 0.0,
                duration: seconds,
                button: None,
                keys: None,
                frame_id: None,
                opts: None,
            });
            let expected = Duration::from_secs_f64(seconds) + timeouts.operation;
            assert_eq!(timeouts.budget_for(&keys), expected);
            assert_eq!(timeouts.budget_for(&mouse), expected);
        }
        assert_eq!(timeouts.budget_for(&Op::Displays), timeouts.operation);
    }
}
