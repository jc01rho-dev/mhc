//! Port of senpi `packages/coding-agent/src/core/turn-epochs.ts` (senpi#7890, omo#15871).
//!
//! The turn numbers a session issues (`turn_epoch`, the turn id peers name). A run takes the next
//! number when it begins. A gateway that promised a queued follow-up its own turn id reserves that
//! number ahead of time (`reserve_through`) and later starts the follow-up at exactly that number
//! (`start_at`); every other run skips the reserved numbers, so a reserved id is never issued to
//! anyone else. A restarted engine is told the highest number its session already issued
//! (`restore`), so ids are never issued twice across restarts.

use std::collections::HashSet;

/// senpi `TurnEpochs`.
#[derive(Debug, Clone, Default)]
pub struct TurnEpochs {
    current: u64,
    high_water: u64,
    reserved_through: u64,
    explicit_start: Option<u64>,
    begun: u64,
    restored_through: u64,
    begun_at: HashSet<u64>,
}

impl TurnEpochs {
    /// The latest run's number; `0` before the first.
    pub fn current(&self) -> u64 {
        self.current
    }

    /// How many runs began in this process: a change says a run began, whatever number it took.
    pub fn begun(&self) -> u64 {
        self.begun
    }

    /// Whether a run already took `epoch`: every number up to what a restart restored, each number a run
    /// here began at, and the number a reserved follow-up is about to begin at.
    pub fn taken(&self, epoch: u64) -> bool {
        epoch <= self.restored_through
            || self.begun_at.contains(&epoch)
            || self.explicit_start == Some(epoch)
    }

    /// The number the next run will take.
    pub fn next(&self) -> u64 {
        self.explicit_start
            .unwrap_or_else(|| self.high_water.max(self.reserved_through).saturating_add(1))
    }

    /// The next run begins at `epoch`, a number reserved for it.
    pub fn start_at(&mut self, epoch: u64) {
        self.explicit_start = Some(epoch);
    }

    /// Forgets a reserved start that never ran (its delivery was refused), so the number is free again.
    pub fn clear_start_at(&mut self) {
        self.explicit_start = None;
    }

    /// A run begins: it takes `next()`.
    pub fn begin(&mut self) {
        let epoch = self.next();
        self.explicit_start = None;
        self.current = epoch;
        self.high_water = self.high_water.max(epoch);
        self.begun_at.insert(epoch);
        self.begun += 1;
    }

    /// Numbers up to `epoch` are promised to queued follow-ups: no other run takes them.
    pub fn reserve_through(&mut self, epoch: u64) {
        self.reserved_through = self.reserved_through.max(epoch);
    }

    /// The session already issued numbers up to `epoch` before this engine started.
    pub fn restore(&mut self, epoch: u64) {
        self.restored_through = self.restored_through.max(epoch);
        self.high_water = self.high_water.max(epoch);
        self.current = self.current.max(epoch);
    }
}

/// senpi `turnEpochArgument`: a positive turn number, or an error naming what was passed.
pub fn turn_epoch_argument(name: &str, value: &serde_json::Value) -> Result<u64, String> {
    let number = value
        .as_u64()
        .filter(|number| *number >= 1)
        .ok_or_else(|| {
            format!(
                "{name} must be a positive integer turn number, got {}",
                json_text(value)
            )
        })?;
    Ok(number)
}

fn json_text(value: &serde_json::Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "<unprintable>".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn epochs() -> TurnEpochs {
        TurnEpochs::default()
    }

    #[test]
    fn the_first_run_takes_number_one() {
        let mut epochs = epochs();
        assert_eq!(epochs.current(), 0);
        assert_eq!(epochs.next(), 1);
        epochs.begin();
        assert_eq!(epochs.current(), 1);
        assert_eq!(epochs.begun(), 1);
    }

    /// senpi test `turn-epochs.test.ts`: a reserved number is skipped by ordinary runs and taken by the
    /// follow-up it was promised to.
    #[test]
    fn ordinary_runs_skip_reserved_numbers() {
        let mut epochs = epochs();
        epochs.begin();
        epochs.reserve_through(5);
        assert_eq!(epochs.next(), 6);
        epochs.begin();
        assert_eq!(epochs.current(), 6);

        epochs.start_at(2);
        epochs.begin();
        assert_eq!(epochs.current(), 2, "the promised follow-up starts at 2");
        assert_eq!(
            epochs.begun(),
            3,
            "a start is a run whatever number it took"
        );
    }

    #[test]
    fn a_number_a_run_took_cannot_be_taken_again() {
        let mut epochs = epochs();
        epochs.begin();
        assert!(epochs.taken(1));
        assert!(!epochs.taken(2), "a skipped number below the mark is free");
        epochs.start_at(4);
        epochs.begin();
        assert!(epochs.taken(4));
    }

    /// senpi#7890 review (LOW): a reservation at the top of the range saturates instead of overflowing.
    #[test]
    fn a_reservation_at_the_top_of_the_range_does_not_overflow() {
        let mut epochs = epochs();
        epochs.reserve_through(u64::MAX);
        assert_eq!(epochs.next(), u64::MAX, "a saturated next stays in range");
    }

    /// senpi#7890 review: two admits for the same reserved number before either begins conflict, so a
    /// promised id cannot be issued twice.
    #[test]
    fn a_number_already_reserved_for_a_start_is_taken() {
        let mut epochs = epochs();
        epochs.start_at(3);
        assert!(epochs.taken(3), "the reserved start claims the number");
        assert!(!epochs.taken(4));
    }

    #[test]
    fn a_restored_high_water_is_never_reissued() {
        let mut epochs = epochs();
        epochs.restore(9);
        assert_eq!(epochs.current(), 9);
        assert_eq!(epochs.next(), 10);
        assert!(epochs.taken(9), "a number the session already issued");
        assert!(epochs.taken(3), "every number up to the restored mark");
        epochs.begin();
        assert_eq!(epochs.current(), 10);
    }

    #[test]
    fn a_turn_number_argument_names_what_it_refused() {
        assert_eq!(
            turn_epoch_argument("epoch", &json!(3)).expect("accepted"),
            3
        );
        let refused = turn_epoch_argument("epoch", &json!(0)).expect_err("zero is refused");
        assert!(
            refused.contains("epoch must be a positive integer turn number"),
            "{refused}"
        );
        assert!(refused.contains('0'), "{refused}");
        let text = turn_epoch_argument("epoch", &json!("3")).expect_err("a string is refused");
        assert!(text.contains("\"3\""), "{text}");
    }
}
