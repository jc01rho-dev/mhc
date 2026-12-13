//! Port of senpi `tool/nested-tool-deadline.ts` (senpi#8099, fixes senpi#6189): a host tool a cell
//! calls (`await tool.x(args)`) settles by its own deadline even when the tool never does. An
//! explicit `timeout` (seconds) or `timeoutMs`/`timeout_ms` argument sets the deadline plus a grace
//! for the tool's cooperative cleanup; any other call gets the default safety deadline. On expiry
//! the call's signal aborts and the cell receives a typed `NestedToolTimeoutError`.

use maho_ai::utils::abort::{AbortController, AbortReason, AbortSignal};
use serde_json::Value;
use std::future::Future;

pub const DEFAULT_NESTED_TOOL_TIMEOUT_MS: u64 = 1_800_000;
const MAX_TIMEOUT_MS: u64 = 2_147_483_647;
const EXPLICIT_DEADLINE_GRACE_MS: f64 = 500.0;
/// bash kills its process group on its own timeout and then flushes; give that room.
const BASH_DEADLINE_GRACE_MS: f64 = 6_000.0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NestedToolTimeoutError {
    pub tool_name: String,
    pub timeout_ms: u64,
}

impl std::fmt::Display for NestedToolTimeoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "tool.{}() timed out after {}",
            self.tool_name,
            format_deadline(self.timeout_ms)
        )
    }
}

impl std::error::Error for NestedToolTimeoutError {}

impl NestedToolTimeoutError {
    pub const NAME: &'static str = "NestedToolTimeoutError";
    pub const CODE: &'static str = "nested_tool_timeout";
}

fn format_deadline(ms: u64) -> String {
    if ms.is_multiple_of(1_000) {
        format!("{}s", ms / 1_000)
    } else {
        format!("{:.1}s", ms as f64 / 1_000.0)
    }
}

fn positive_finite(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
}

fn clamp_timeout_ms(ms: f64) -> u64 {
    ms.floor().clamp(1.0, MAX_TIMEOUT_MS as f64) as u64
}

fn explicit_deadline_ms(tool_name: &str, args: &Value) -> Option<u64> {
    let args = args.as_object()?;
    // monitor's timeout_ms bounds its watch, not the call; a background bash returns at once.
    if tool_name == "monitor" {
        return None;
    }
    if tool_name == "bash" && args.get("run_in_background") == Some(&Value::Bool(true)) {
        return None;
    }
    let grace = if tool_name == "bash" {
        BASH_DEADLINE_GRACE_MS
    } else {
        EXPLICIT_DEADLINE_GRACE_MS
    };
    if let Some(seconds) = positive_finite(args.get("timeout")) {
        return Some(clamp_timeout_ms(seconds * 1_000.0 + grace));
    }
    positive_finite(args.get("timeoutMs"))
        .or_else(|| positive_finite(args.get("timeout_ms")))
        .map(|ms| clamp_timeout_ms(ms + grace))
}

/// The deadline a nested call to `tool_name` with `args` gets.
pub fn resolve_nested_tool_deadline_ms(tool_name: &str, args: &Value, default_ms: u64) -> u64 {
    explicit_deadline_ms(tool_name, args).unwrap_or_else(|| default_ms.clamp(1, MAX_TIMEOUT_MS))
}

/// Runs `run` with a signal that aborts when `parent` does or when the call's deadline passes; on
/// the deadline the call is abandoned and a [`NestedToolTimeoutError`] is returned.
pub async fn with_nested_tool_deadline<T, F, Fut>(
    tool_name: &str,
    args: &Value,
    parent: &AbortSignal,
    run: F,
    default_timeout_ms: u64,
) -> Result<T, NestedToolTimeoutError>
where
    F: FnOnce(AbortSignal) -> Fut,
    Fut: Future<Output = T>,
{
    let deadline_ms = resolve_nested_tool_deadline_ms(tool_name, args, default_timeout_ms);
    let call = AbortController::new();
    let listener = {
        let call = call.clone();
        parent.add_abort_listener(move |reason| call.abort(Some(reason.clone())))
    };
    if let Some(reason) = parent.reason() {
        call.abort(Some(reason));
    }
    let pending = run(call.signal());
    let outcome = tokio::select! {
        value = pending => Ok(value),
        () = tokio::time::sleep(std::time::Duration::from_millis(deadline_ms)) => {
            let error = NestedToolTimeoutError {
                tool_name: tool_name.to_owned(),
                timeout_ms: deadline_ms,
            };
            call.abort(Some(
                AbortReason::new(NestedToolTimeoutError::NAME, error.to_string())
                    .with_payload(error.clone()),
            ));
            Err(error)
        }
    };
    parent.remove_abort_listener(listener);
    outcome
}
