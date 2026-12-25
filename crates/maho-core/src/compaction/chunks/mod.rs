//! Append-only six-slot compaction chunks (senpi#9268).
//!
//! Port of senpi `packages/coding-agent/src/core/compaction/chunks/*`. The reference implementation
//! lives in `packages/agent/src/harness/compaction/chunks/*`; this module is the coding-agent copy.

pub mod chunk_core;
pub mod chunk_log;
pub mod chunk_schema;

pub use chunk_core::{
    BudgetConfig, Chunk, ChunkKind, DEFAULT_ANCHOR_MAX_BYTES, Decision, Enforced, SlotDecision,
    Slots, Tagged, WorkInput, WorkItem, build_chunk, decision_for, enforce, resolve_work, rollup,
    truncate_utf8,
};
pub use chunk_log::{
    CHUNK_LOG_SCHEMA, ChunkLog, ChunkRecord, FileOpsLists, adopt_legacy_summary, append_chunk_log,
    create_chunk_log, hash_text, open_reference_index, read_chunk_log, render_chunk, render_log,
    resolve_previous_chunk_log,
};
pub use chunk_schema::{APPEND_ONLY_COMPACTION_PROMPT, ValidationResult, parse_chunk_answer};
