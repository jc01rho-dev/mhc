//! The typed computer-use v3 eval SDK: typed fake-engine steps (`steps.ts`), the chain and batch
//! session with its receipts and cell stop (`session.ts`), the eval call/batch argument parsers
//! (`arguments.ts`), and their bounded host bindings (`eval-tools.ts`).

pub mod arguments;
pub mod error;
pub mod eval_tools;
pub mod session;
pub mod steps;

#[cfg(test)]
mod tests;

pub use arguments::{parse_actions, parse_call};
pub use error::{
    ARGUMENTS_TOO_LARGE, CALL_BUDGET_EXCEEDED, EngineFailure, INVALID_ARGUMENTS, RESULT_TOO_LARGE,
    STEP_FAILED, SdkError, SdkErrorDetails,
};
pub use eval_tools::{ComputerTools, MAX_ARGUMENT_BYTES, MAX_RESULT_BYTES, create_computer_tools};
pub use session::{
    CellStop, ComputerSdk, DEFAULT_CALL_BUDGET, FakeEngine, Receipt, SessionOptions,
    create_computer_sdk,
};
pub use steps::{
    AxRefStepParams, CaptureStepParams, ChainVerdict, ClickButton, ClickStepParams, ComputerStep,
    EmptyStepParams, ObserveStepParams, Tier, TypeTextStepParams, classify_call_chain, prepare,
};
