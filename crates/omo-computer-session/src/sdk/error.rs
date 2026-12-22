//! Errors of the v3 SDK and its eval tools: a code, a message, and the evidence a failed step
//! already produced.

use std::fmt;

use omo_computer_core::report::ActionReport;

/// `COMPUTER_INVALID_ARGUMENTS`: a call, batch, or chain that does not fit the schema.
pub const INVALID_ARGUMENTS: &str = "COMPUTER_INVALID_ARGUMENTS";
/// `COMPUTER_CALL_BUDGET_EXCEEDED`: the session's remaining call budget is below the plan.
pub const CALL_BUDGET_EXCEEDED: &str = "COMPUTER_CALL_BUDGET_EXCEEDED";
/// `COMPUTER_STEP_FAILED`: the engine failed or refused a step after earlier evidence.
pub const STEP_FAILED: &str = "COMPUTER_STEP_FAILED";
/// `COMPUTER_ARGUMENTS_TOO_LARGE`: the eval call's JSON arguments exceed 1 MiB.
pub const ARGUMENTS_TOO_LARGE: &str = "COMPUTER_ARGUMENTS_TOO_LARGE";
/// `COMPUTER_RESULT_TOO_LARGE`: the call's JSON result exceeds 8 MiB.
pub const RESULT_TOO_LARGE: &str = "COMPUTER_RESULT_TOO_LARGE";

/// A failure the fake engine reported: its error name and message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineFailure {
    pub name: String,
    pub message: String,
}

impl EngineFailure {
    pub fn new(name: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for EngineFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.name, self.message)
    }
}

impl std::error::Error for EngineFailure {}

/// The receipt evidence a failed call carries, boxed inside [`SdkError`] so the error stays small.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SdkErrorDetails {
    pub tool_call_id: Option<String>,
    pub step: Option<usize>,
    pub cause: Option<EngineFailure>,
    pub report: Option<ActionReport>,
    pub reports: Vec<ActionReport>,
    pub audit_ids: Vec<String>,
}

/// What a v3 SDK call or eval tool failed with; the receipt fields survive a failed step.
#[derive(Debug, Clone, PartialEq)]
pub struct SdkError {
    pub code: &'static str,
    pub message: String,
    details: Option<Box<SdkErrorDetails>>,
}

impl SdkError {
    #[must_use]
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: None,
        }
    }

    #[must_use]
    pub fn with_details(
        code: &'static str,
        message: impl Into<String>,
        details: Box<SdkErrorDetails>,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            details: Some(details),
        }
    }

    #[must_use]
    pub fn invalid_arguments(reason: impl Into<String>) -> Self {
        Self::new(INVALID_ARGUMENTS, reason)
    }

    #[must_use]
    pub fn with_tool_call_id(mut self, tool_call_id: &str) -> Self {
        self.details
            .get_or_insert_with(|| Box::new(SdkErrorDetails::default()))
            .tool_call_id = Some(tool_call_id.to_owned());
        self
    }

    #[must_use]
    pub fn tool_call_id(&self) -> Option<&str> {
        self.details
            .as_ref()
            .and_then(|details| details.tool_call_id.as_deref())
    }

    #[must_use]
    pub fn step(&self) -> Option<usize> {
        self.details.as_ref().and_then(|details| details.step)
    }

    #[must_use]
    pub fn cause(&self) -> Option<&EngineFailure> {
        self.details
            .as_ref()
            .and_then(|details| details.cause.as_ref())
    }

    #[must_use]
    pub fn report(&self) -> Option<&ActionReport> {
        self.details
            .as_ref()
            .and_then(|details| details.report.as_ref())
    }

    #[must_use]
    pub fn reports(&self) -> &[ActionReport] {
        match self.details.as_deref() {
            Some(details) => details.reports.as_slice(),
            None => &[],
        }
    }

    #[must_use]
    pub fn audit_ids(&self) -> &[String] {
        match self.details.as_deref() {
            Some(details) => details.audit_ids.as_slice(),
            None => &[],
        }
    }
}

impl fmt::Display for SdkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for SdkError {}
