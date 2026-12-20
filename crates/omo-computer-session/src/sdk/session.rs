//! Port of `packages/omo-computer-sdk/src/session.ts`: the fake v3 chain and batch wrapper with
//! its call budget, per-call receipts and cell stop.

use std::sync::{Mutex, PoisonError};

use omo_computer_core::report::{ActionReport, Effect};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::error::{CALL_BUDGET_EXCEEDED, EngineFailure, STEP_FAILED, SdkError, SdkErrorDetails};
use super::steps::{ComputerStep, prepare};

/// The default per-session call budget.
pub const DEFAULT_CALL_BUDGET: u64 = 20_000;
/// `Number.MAX_SAFE_INTEGER`: a budget above it is not a safe integer.
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// The first action whose effect did not hold; the cell sends nothing after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CellStop {
    pub step: usize,
    pub effect: Effect,
}

/// `unverifiable` is what every send reports until read-backs exist, so it does not stop a cell.
const NOT_HELD: [Effect; 3] = [Effect::Partial, Effect::SuspectedNoop, Effect::Refused];

/// The host-owned fake engine a v3 session drives.
pub trait FakeEngine: Send + Sync {
    /// The backend identifier; only `"fake"` can open a session.
    fn backend(&self) -> &str;
    /// One step's reply: a method result, or an `ActionReport` for `click` and `typeText`.
    fn request(&self, step: &ComputerStep) -> Result<Value, EngineFailure>;
}

/// Options of `create_computer_sdk`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionOptions {
    pub call_budget: u64,
    pub read_only: bool,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            call_budget: DEFAULT_CALL_BUDGET,
            read_only: false,
        }
    }
}

/// The receipt of one chain or batch call: the value, the cell stop, and the action evidence.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Receipt<V> {
    pub value: V,
    pub stop: Option<CellStop>,
    pub tool_call_id: String,
    pub report: Option<Box<ActionReport>>,
    pub reports: Vec<ActionReport>,
    pub audit_ids: Vec<String>,
}

struct Execution {
    values: Vec<Value>,
    reports: Vec<ActionReport>,
    stop: Option<CellStop>,
}

/// One fake v3 session: a shared engine, the remaining call budget, and the read-only flag.
pub struct ComputerSdk<E: FakeEngine> {
    engine: E,
    remaining: Mutex<u64>,
    read_only: bool,
}

/// Opens a fake v3 session over `engine`.
///
/// # Errors
/// `COMPUTER_INVALID_ARGUMENTS` when the backend is not `"fake"` or the budget is not a safe
/// integer.
pub fn create_computer_sdk<E: FakeEngine>(
    engine: E,
    options: SessionOptions,
) -> Result<ComputerSdk<E>, SdkError> {
    if engine.backend() != "fake" {
        return Err(SdkError::invalid_arguments("A fake engine is required"));
    }
    if options.call_budget > MAX_SAFE_INTEGER {
        return Err(SdkError::invalid_arguments("Invalid call budget"));
    }
    Ok(ComputerSdk {
        engine,
        remaining: Mutex::new(options.call_budget),
        read_only: options.read_only,
    })
}

impl<E: FakeEngine> ComputerSdk<E> {
    /// Runs a chain and answers its last value with the call's evidence.
    ///
    /// # Errors
    /// `COMPUTER_INVALID_ARGUMENTS`, `COMPUTER_CALL_BUDGET_EXCEEDED`, or
    /// `COMPUTER_STEP_FAILED` with the earlier evidence.
    pub fn chain(
        &self,
        tool_call_id: &str,
        steps: &[ComputerStep],
    ) -> Result<Receipt<Value>, SdkError> {
        let execution = self.execute(tool_call_id, steps)?;
        let value = execution.values.last().cloned().unwrap_or(Value::Null);
        let report = execution.reports.last().cloned().map(Box::new);
        let audit_ids = collect_audit_ids(&execution.reports);
        Ok(Receipt {
            value,
            stop: execution.stop,
            tool_call_id: tool_call_id.to_owned(),
            report,
            reports: execution.reports,
            audit_ids,
        })
    }

    /// Runs a batch and answers every value in order with the call's evidence.
    ///
    /// # Errors
    /// `COMPUTER_INVALID_ARGUMENTS`, `COMPUTER_CALL_BUDGET_EXCEEDED`, or
    /// `COMPUTER_STEP_FAILED` with the earlier evidence.
    pub fn batch(
        &self,
        tool_call_id: &str,
        steps: &[ComputerStep],
    ) -> Result<Receipt<Vec<Value>>, SdkError> {
        let Execution {
            values,
            reports,
            stop,
        } = self.execute(tool_call_id, steps)?;
        let report = reports.last().cloned().map(Box::new);
        let audit_ids = collect_audit_ids(&reports);
        Ok(Receipt {
            value: values,
            stop,
            tool_call_id: tool_call_id.to_owned(),
            report,
            reports,
            audit_ids,
        })
    }

    fn execute(&self, tool_call_id: &str, steps: &[ComputerStep]) -> Result<Execution, SdkError> {
        if tool_call_id.trim().is_empty() {
            return Err(SdkError::invalid_arguments("Missing tool call ID"));
        }
        let plan = prepare(steps, self.read_only)?;
        let needed = plan.len() as u64;
        {
            let mut remaining = self
                .remaining
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if needed > *remaining {
                return Err(
                    SdkError::new(CALL_BUDGET_EXCEEDED, "Session call budget exceeded")
                        .with_tool_call_id(tool_call_id),
                );
            }
            // Reserve before yielding so concurrent calls cannot both spend the same slot.
            *remaining -= needed;
        }
        let mut sent = 0usize;
        let result = self.run_plan(tool_call_id, &plan, &mut sent);
        let unsent = plan.len().saturating_sub(sent) as u64;
        if unsent > 0 {
            let mut remaining = self
                .remaining
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *remaining += unsent;
        }
        result
    }

    fn run_plan(
        &self,
        tool_call_id: &str,
        plan: &[ComputerStep],
        sent: &mut usize,
    ) -> Result<Execution, SdkError> {
        let mut reports: Vec<ActionReport> = Vec::new();
        let mut values: Vec<Value> = Vec::new();
        let mut stop: Option<CellStop> = None;
        for step in plan {
            *sent += 1;
            let value = match self.engine.request(step) {
                Ok(value) => value,
                Err(cause) => return Err(step_failed(tool_call_id, *sent, &reports, cause)),
            };
            values.push(value.clone());
            if matches!(
                step,
                ComputerStep::Click { .. } | ComputerStep::TypeText { .. }
            ) {
                let report = match action_report(&value) {
                    Ok(report) => report,
                    Err(cause) => return Err(step_failed(tool_call_id, *sent, &reports, cause)),
                };
                let effect = report.effect();
                reports.push(report);
                if NOT_HELD.contains(&effect) {
                    stop = Some(CellStop {
                        step: *sent,
                        effect,
                    });
                    break;
                }
            }
        }
        Ok(Execution {
            values,
            reports,
            stop,
        })
    }
}

fn action_report(value: &Value) -> Result<ActionReport, EngineFailure> {
    let has_disposition = value
        .as_object()
        .is_some_and(|object| object.contains_key("disposition"));
    if !has_disposition {
        return Err(EngineFailure::new("TypeError", "Missing action report"));
    }
    serde_json::from_value(value.clone())
        .map_err(|error| EngineFailure::new("TypeError", error.to_string()))
}

fn collect_audit_ids(reports: &[ActionReport]) -> Vec<String> {
    reports
        .iter()
        .flat_map(|report| report.audit_ids().iter().cloned())
        .collect()
}

fn step_failed(
    tool_call_id: &str,
    sent: usize,
    reports: &[ActionReport],
    cause: EngineFailure,
) -> SdkError {
    let reason = if cause.name.trim().is_empty() {
        "Engine refusal".to_owned()
    } else {
        cause.name.clone()
    };
    let audit_ids = collect_audit_ids(reports);
    SdkError::with_details(
        STEP_FAILED,
        format!("{reason} at step {sent}"),
        Box::new(SdkErrorDetails {
            tool_call_id: Some(tool_call_id.to_owned()),
            step: Some(sent),
            cause: Some(cause),
            report: reports.last().cloned(),
            reports: reports.to_vec(),
            audit_ids,
        }),
    )
}
