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
    EngineFailure, SdkError, SdkErrorDetails, ARGUMENTS_TOO_LARGE, CALL_BUDGET_EXCEEDED,
    INVALID_ARGUMENTS, RESULT_TOO_LARGE, STEP_FAILED,
};
pub use eval_tools::{create_computer_tools, ComputerTools, MAX_ARGUMENT_BYTES, MAX_RESULT_BYTES};
pub use session::{
    create_computer_sdk, CellStop, ComputerSdk, FakeEngine, Receipt, SessionOptions,
    DEFAULT_CALL_BUDGET,
};
pub use steps::{
    classify_call_chain, prepare, AxRefStepParams, CaptureStepParams, ChainVerdict, ClickButton,
    ClickStepParams, ComputerStep, EmptyStepParams, ObserveStepParams, Tier, TypeTextStepParams,
};
