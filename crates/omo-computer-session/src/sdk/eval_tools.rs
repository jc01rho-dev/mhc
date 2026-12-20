//! Port of `packages/omo-computer-tool/src/eval-tools.ts`: the host bindings the eval kernel
//! calls with its own tool call ID, bounded to 1 MiB of JSON arguments and 8 MiB of JSON result.

use serde::Serialize;
use serde_json::Value;

use super::arguments::{parse_actions, parse_call};
use super::error::{SdkError, SdkErrorDetails, ARGUMENTS_TOO_LARGE, RESULT_TOO_LARGE};
use super::session::{create_computer_sdk, ComputerSdk, FakeEngine, Receipt, SessionOptions};

const MIB: usize = 1024 * 1024;
/// Most JSON bytes an eval call's arguments may carry.
pub const MAX_ARGUMENT_BYTES: usize = MIB;
/// Most JSON bytes an eval call's result may carry.
pub const MAX_RESULT_BYTES: usize = 8 * MIB;

fn bytes<T: Serialize + ?Sized>(data: &T) -> Result<usize, SdkError> {
    serde_json::to_string(data)
        .map(|json| json.len())
        .map_err(|_| SdkError::invalid_arguments("Expected JSON data"))
}

fn check_input(input: &Value) -> Result<(), SdkError> {
    if bytes(input)? > MAX_ARGUMENT_BYTES {
        return Err(SdkError::new(ARGUMENTS_TOO_LARGE, "Arguments exceed 1 MiB"));
    }
    Ok(())
}

fn check_result<V: Serialize>(result: Receipt<V>) -> Result<Receipt<V>, SdkError> {
    if bytes(&result)? > MAX_RESULT_BYTES {
        let Receipt {
            value: _,
            stop: _,
            tool_call_id,
            report,
            reports,
            audit_ids,
        } = result;
        return Err(SdkError::with_details(
            RESULT_TOO_LARGE,
            "Result exceeds 8 MiB",
            Box::new(SdkErrorDetails {
                tool_call_id: Some(tool_call_id),
                step: None,
                cause: None,
                report: report.map(|report| *report),
                reports,
                audit_ids,
            }),
        ));
    }
    Ok(result)
}

/// The host bindings for the eval kernel's `computer` and `computer_actions` tools.
pub struct ComputerTools<E: FakeEngine> {
    sdk: ComputerSdk<E>,
}

impl<E: FakeEngine> ComputerTools<E> {
    /// Runs one `computer` eval call (`capabilities` or one `call` chain).
    ///
    /// # Errors
    /// `COMPUTER_ARGUMENTS_TOO_LARGE`, `COMPUTER_INVALID_ARGUMENTS`, `COMPUTER_RESULT_TOO_LARGE`,
    /// or the SDK's budget or step failures.
    pub fn computer(&self, tool_call_id: &str, input: &Value) -> Result<Receipt<Value>, SdkError> {
        check_input(input)?;
        let steps = parse_call(input)?;
        check_result(self.sdk.chain(tool_call_id, &steps)?)
    }

    /// Runs one `computer_actions` eval call (one action or a batch).
    ///
    /// # Errors
    /// `COMPUTER_ARGUMENTS_TOO_LARGE`, `COMPUTER_INVALID_ARGUMENTS`, `COMPUTER_RESULT_TOO_LARGE`,
    /// or the SDK's budget or step failures.
    pub fn computer_actions(
        &self,
        tool_call_id: &str,
        input: &Value,
    ) -> Result<Receipt<Vec<Value>>, SdkError> {
        check_input(input)?;
        let steps = parse_actions(input)?;
        check_result(self.sdk.batch(tool_call_id, &steps)?)
    }
}

/// Creates the host bindings over a fake engine.
///
/// # Errors
/// `COMPUTER_INVALID_ARGUMENTS` when the engine is not `"fake"` or the budget is invalid.
pub fn create_computer_tools<E: FakeEngine>(
    engine: E,
    options: SessionOptions,
) -> Result<ComputerTools<E>, SdkError> {
    let sdk = create_computer_sdk(engine, options)?;
    Ok(ComputerTools { sdk })
}
