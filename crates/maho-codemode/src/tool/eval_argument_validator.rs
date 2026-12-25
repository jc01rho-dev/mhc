use super::eval_request::{EvalRunField, eval_run_field_required_message, normalize_eval_summary};
use maho_ai::utils::tool_argument_validator::{
    ToolArgumentValidationError, register_tool_argument_validator,
};
use serde_json::{Map, Value, json};
use std::sync::Arc;

const RUN_FIELDS: [EvalRunField; 3] = [
    EvalRunField::Language,
    EvalRunField::Code,
    EvalRunField::Summary,
];

pub fn register_eval_argument_validator(schema: &Value) {
    let mut generic = schema.clone();
    if let Some(object) = generic.as_object_mut() {
        object.insert("x-eval-generic".into(), Value::Bool(true));
    }
    register_tool_argument_validator(
        schema,
        Arc::new(move |value: &Value| {
            // senpi#9334: a run call is repaired first (an empty cell_id dropped); a repair stands only for a
            // call that validates.
            let repaired = drop_empty_run_cell_id(value);
            let candidate = repaired.as_ref().unwrap_or(value);
            let missing = missing_run_field_errors(candidate);
            if !missing.is_empty() {
                return Err(missing);
            }
            let errors = maho_ai::utils::validation::strict_issues(&generic, candidate);
            if errors.is_empty() {
                return Ok(());
            }
            // A repair stands only for a call that validates; otherwise report what the caller sent.
            if repaired.is_some() {
                let caller = maho_ai::utils::validation::strict_issues(&generic, value);
                if !caller.is_empty() {
                    return Err(caller);
                }
            }
            Err(errors)
        }),
    );
}

pub fn missing_run_field_errors(value: &Value) -> Vec<ToolArgumentValidationError> {
    let Some(record) = value.as_object() else {
        return Vec::new();
    };
    if !is_run_call(record) {
        return Vec::new();
    }
    RUN_FIELDS
        .into_iter()
        .filter(|field| is_missing(*field, record.get(field.as_str())))
        .map(|field| {
            let mut params = Map::new();
            params.insert("missingProperty".into(), json!(field.as_str()));
            ToolArgumentValidationError {
                instance_path: String::new(),
                keyword: "required".into(),
                message: Some(eval_run_field_required_message(field)),
                params,
            }
        })
        .collect()
}

fn is_missing(field: EvalRunField, value: Option<&Value>) -> bool {
    let Some(value) = value else {
        return true;
    };
    if value.is_null() {
        return true;
    }
    field == EvalRunField::Summary && value.is_string() && normalize_eval_summary(value).is_none()
}

/// Drops an empty cell_id from a run call (senpi#9334). cell_id addresses a cell for peek and stop and a run
/// never reads it, so an empty one says nothing about the run; peek and stop keep theirs and still fail on it.
fn drop_empty_run_cell_id(value: &Value) -> Option<Value> {
    let record = value.as_object()?;
    if !is_run_call(record) || record.get("cell_id").and_then(Value::as_str) != Some("") {
        return None;
    }
    let mut dropped = record.clone();
    dropped.remove("cell_id");
    Some(Value::Object(dropped))
}

/// A run call: an arguments object whose action is omitted or "run".
fn is_run_call(record: &Map<String, Value>) -> bool {
    match record.get("action") {
        None => true,
        Some(action) => action.as_str() == Some("run"),
    }
}
