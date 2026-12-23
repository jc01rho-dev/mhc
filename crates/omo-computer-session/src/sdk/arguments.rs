//! Port of `packages/omo-computer-tool/src/arguments.ts`: the eval tool argument parsers for
//! `computer` calls and `computer_actions` batches.

use serde_json::{Map, Value};

use super::error::SdkError;
use super::steps::{
    AxRefStepParams, CaptureStepParams, ClickButton, ClickStepParams, ComputerStep,
    EmptyStepParams, ObserveStepParams, TypeTextStepParams,
};

fn invalid_arguments(reason: impl Into<String>) -> SdkError {
    SdkError::invalid_arguments(reason)
}

fn only(record: &Map<String, Value>, fields: &[&str]) -> Result<(), SdkError> {
    if record.keys().any(|key| !fields.contains(&key.as_str())) {
        return Err(invalid_arguments("Unexpected field"));
    }
    Ok(())
}

fn target(value: Option<&Value>) -> Result<String, SdkError> {
    match value.and_then(Value::as_str) {
        Some(text) if !text.trim().is_empty() => Ok(text.to_owned()),
        _ => Err(invalid_arguments("Expected target")),
    }
}

fn step(method: &str, args: &[Value]) -> Result<ComputerStep, SdkError> {
    let id = args.first();
    let first = args.get(1);
    let second = args.get(2);
    let button = args.get(3);
    match method {
        "displays" | "capabilities" if args.is_empty() => {
            let params = EmptyStepParams {};
            Ok(if method == "displays" {
                ComputerStep::Displays { params }
            } else {
                ComputerStep::Capabilities { params }
            })
        }
        "capture" | "screenshot" if args.len() <= 1 => {
            let target = if args.is_empty() {
                "desktop".to_owned()
            } else {
                target(id)?
            };
            Ok(ComputerStep::Capture {
                params: CaptureStepParams { target },
            })
        }
        "observe" if args.len() == 1 => Ok(ComputerStep::Observe {
            params: ObserveStepParams {
                target: target(id)?,
                screenshot: None,
            },
        }),
        "ax.node" | "ax.children" | "ax.drill" if args.len() == 1 => {
            let reference = target(id)?;
            let params = AxRefStepParams { reference };
            Ok(match method {
                "ax.node" => ComputerStep::AxNode { params },
                "ax.children" => ComputerStep::AxChildren { params },
                _ => ComputerStep::AxDrill { params },
            })
        }
        "typeText" | "type" if args.len() == 2 && first.and_then(Value::as_str).is_some() => {
            let text = first.and_then(Value::as_str).unwrap_or_default();
            Ok(ComputerStep::TypeText {
                params: TypeTextStepParams {
                    target: target(id)?,
                    text: text.to_owned(),
                },
            })
        }
        "click" | "doubleClick" => {
            if args.len() > 4 {
                return Err(invalid_arguments("Unsupported helper or invalid arguments"));
            }
            let (Some(x), Some(y)) = (
                first.and_then(Value::as_f64),
                second.and_then(Value::as_f64),
            ) else {
                return Err(invalid_arguments("Unsupported helper or invalid arguments"));
            };
            let button = match button {
                None => ClickButton::Left,
                Some(Value::String(name)) => match name.as_str() {
                    "left" => ClickButton::Left,
                    "right" => ClickButton::Right,
                    "middle" => ClickButton::Middle,
                    _ => return Err(invalid_arguments("Unsupported helper or invalid arguments")),
                },
                Some(_) => {
                    return Err(invalid_arguments("Unsupported helper or invalid arguments"));
                }
            };
            Ok(ComputerStep::Click {
                params: ClickStepParams {
                    target: target(id)?,
                    x,
                    y,
                    count: Some(if method == "click" { 1 } else { 2 }),
                    button: Some(button),
                },
            })
        }
        _ => Err(invalid_arguments("Unsupported helper or invalid arguments")),
    }
}

fn has_target(step: &ComputerStep) -> bool {
    matches!(
        step,
        ComputerStep::Capture { .. }
            | ComputerStep::Observe { .. }
            | ComputerStep::TypeText { .. }
            | ComputerStep::Click { .. }
    )
}

/// Parses the `computer` tool input: `{action:"capabilities"}`, or `{action:"call", chain}` with a
/// window prefix allowed only as the first of exactly two helpers.
///
/// # Errors
/// `COMPUTER_INVALID_ARGUMENTS` for an unsupported action, helper, or positional argument.
pub fn parse_call(data: &Value) -> Result<Vec<ComputerStep>, SdkError> {
    let record = data
        .as_object()
        .ok_or_else(|| invalid_arguments("Expected call"))?;
    if record.get("action").and_then(Value::as_str) == Some("capabilities") {
        only(record, &["action"])?;
        return Ok(vec![step("capabilities", &[])?]);
    }
    only(record, &["action", "chain"])?;
    if record.get("action").and_then(Value::as_str) != Some("call") {
        return Err(invalid_arguments("Expected call chain"));
    }
    let chain = record
        .get("chain")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_arguments("Expected call chain"))?;
    let mut steps: Vec<ComputerStep> = Vec::new();
    let mut window_id: Option<String> = None;
    for item in chain {
        let helper = item
            .as_object()
            .ok_or_else(|| invalid_arguments("Expected helper"))?;
        only(helper, &["method", "args"])?;
        let method = helper.get("method").and_then(Value::as_str).unwrap_or("");
        let args: &[Value] = match helper.get("args") {
            None => &[],
            Some(Value::Array(values)) => values.as_slice(),
            Some(_) => return Err(invalid_arguments("Expected positional arguments")),
        };
        if method == "window" {
            if args.len() != 1 || !steps.is_empty() || window_id.is_some() || chain.len() != 2 {
                return Err(invalid_arguments("Expected window and one helper"));
            }
            window_id = Some(target(args.first())?);
            continue;
        }
        let call = match &window_id {
            Some(id) => {
                let mut call_args = Vec::with_capacity(args.len() + 1);
                call_args.push(Value::String(id.clone()));
                call_args.extend(args.iter().cloned());
                let call = step(method, &call_args)?;
                if !has_target(&call) {
                    return Err(invalid_arguments("Expected window helper"));
                }
                call
            }
            None => step(method, args)?,
        };
        steps.push(call);
    }
    Ok(steps)
}

fn batch_action(record: &Map<String, Value>, id: &str) -> Result<Vec<ComputerStep>, SdkError> {
    let capture = match record.get("include_screenshot") {
        None => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(invalid_arguments("Expected screenshot flag")),
    };
    let mut steps = Vec::new();
    let action_name = record.get("action").and_then(Value::as_str);
    match action_name {
        Some("screenshot") => {
            only(record, &["action"])?;
            steps.push(step("capture", &[Value::String(id.to_owned())])?);
            return Ok(steps);
        }
        Some("type") => {
            only(record, &["action", "include_screenshot", "text"])?;
            let text = record.get("text").cloned().unwrap_or(Value::Null);
            steps.push(step("type", &[Value::String(id.to_owned()), text])?);
        }
        Some("click") | Some("double_click") => {
            only(
                record,
                &["action", "include_screenshot", "x", "y", "button"],
            )?;
            let method = if action_name == Some("click") {
                "click"
            } else {
                "doubleClick"
            };
            let mut args = vec![
                Value::String(id.to_owned()),
                record.get("x").cloned().unwrap_or(Value::Null),
                record.get("y").cloned().unwrap_or(Value::Null),
            ];
            if let Some(button) = record.get("button") {
                args.push(button.clone());
            }
            steps.push(step(method, &args)?);
        }
        _ => return Err(invalid_arguments("Unsupported batch action")),
    }
    if capture {
        steps.push(step("capture", &[Value::String(id.to_owned())])?);
    }
    Ok(steps)
}

/// Parses the `computer_actions` tool input: one action or `{action:"batch", actions}` against a
/// target (`desktop` when absent).
///
/// # Errors
/// `COMPUTER_INVALID_ARGUMENTS` for an unsupported action or field.
pub fn parse_actions(data: &Value) -> Result<Vec<ComputerStep>, SdkError> {
    let record = data
        .as_object()
        .ok_or_else(|| invalid_arguments("Expected actions"))?;
    let id = match record.get("target") {
        None => "desktop".to_owned(),
        Some(Value::String(name)) if !name.trim().is_empty() => name.clone(),
        Some(_) => return Err(invalid_arguments("Expected target")),
    };
    let mut request = record.clone();
    let _ = request.remove("target");
    if request.get("action").and_then(Value::as_str) != Some("batch") {
        return batch_action(&request, &id);
    }
    only(&request, &["action", "actions"])?;
    let actions = request
        .get("actions")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_arguments("Expected batch"))?;
    let mut steps = Vec::new();
    for item in actions {
        let action = item
            .as_object()
            .ok_or_else(|| invalid_arguments("Expected action"))?;
        steps.extend(batch_action(action, &id)?);
    }
    Ok(steps)
}
