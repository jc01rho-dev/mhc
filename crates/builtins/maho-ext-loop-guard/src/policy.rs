pub const TRACK_WINDOW: usize = 64;
pub const IDENTICAL_RUN_THRESHOLD: usize = 3;

/** Exact repeats of each discovery scope before the first two-scope reminder. */
pub const DISCOVERY_VARIANT_REPEAT_THRESHOLD: usize = 3;

/** Admitted escalation reminders before the next matching call is blocked. */
pub const BLOCK_NOTICE_THRESHOLD: usize = 2;

/** Loop-guard-owned blocked calls before the active turn is interrupted. */
pub const HARD_STOP_BLOCK_THRESHOLD: usize = 3;
pub const SIMILAR_RUN_THRESHOLD: usize = 5;
pub const SIMILARITY_THRESHOLD: f64 = 0.85;
pub const CYCLE_MIN_PERIOD: usize = 2;
pub const CYCLE_MAX_PERIOD: usize = 6;
pub const CYCLE_REPETITION_THRESHOLD: usize = 3;
pub const ESCALATION_FACTOR: usize = 2;
