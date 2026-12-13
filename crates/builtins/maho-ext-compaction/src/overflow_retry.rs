//! The summarization-input bound lives in maho-core's `compaction::overflow_retry`
//! (senpi moved it there in #4079); this module re-exports it so the builtin's own
//! speculative and emergency-prune paths keep calling it exactly as before.

pub use maho_core::compaction::overflow_retry::{
    MAX_SUMMARIZATION_OVERFLOW_RETRIES, SUMMARIZATION_INPUT_BUDGET_RATIO,
    SUMMARIZATION_OVERFLOW_TOTAL_BUDGET_MS, SummarizationOverflowExhaustedError,
    allow_overflow_retry, bound_summarization_input, estimate_serialized_tokens,
    estimate_total_tokens, prune_old_messages_to_budget,
    shrink_summarization_input_for_overflow_retry, summarization_history_budget,
};
