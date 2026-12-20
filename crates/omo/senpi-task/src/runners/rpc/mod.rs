//! RPC child-process runner pieces (`runners/rpc/`).

pub mod errors;
pub mod exit_mapping;
pub mod handle;
pub mod heartbeat;
pub mod model_admission;
pub mod model_scope;
pub mod native_run_pause;
pub mod parent_extensions;
pub mod park_descendants;
pub mod process;
pub mod protocol_client;
pub mod spawn;
pub mod start_cleanup;
pub mod terminate;
pub mod turn_async_work;
pub mod turn_claim;
pub mod turn_outcome;
pub mod ui_auto_answer;

#[cfg(test)]
mod rpc_tests;
