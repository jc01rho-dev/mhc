//! Extension host: loads the statically registered extensions, runs their hooks and tools against a
//! session (`runner`, `loader`, `wrapper`), and provides the UI, exec and OAuth contexts they use.

pub mod runner;
pub use runner::*;
pub mod exec;
pub mod extension_handle_ledger;
/// History folds the session runs while it loads (senpi `foldAtLoad`), for extensions that do not depend on
/// `maho-core` directly.
pub mod history_load_folds {
    pub use maho_core::session_history_reduce::{
        fold_at_load, fold_branch_at_load_json, fold_reducer_at_load, register_load_folds,
    };
}
pub mod kernel_tools_context;
pub mod loader;
pub mod notice;
pub mod oauth;
pub mod session_start_turn_gate;
pub mod tool_call_work;
pub mod ui;
pub mod wrapper;
