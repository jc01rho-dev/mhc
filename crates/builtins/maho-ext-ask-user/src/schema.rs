pub use crate::params::{claude_params, codex_params};
use maho_ext_api::{Question, QuestionOption, QuestionRequest};
use serde_json::Value;
// owner, 2026-12-07: "30분씩 기다리지말고 10분으로" - 30 minutes was too long to hold a turn for an answer.
pub const DEFAULT_ASK_USER_TIMEOUT_MS: u64 = 600_000;
pub const WAIT_FLAG_STEER_TEXT: &str = "This call omitted wait_for_answer (or waitForAnswer). Set true to pause here until the user answers, false to keep working and receive the answer later as a user message.";
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AskUserVariant {
    Codex,
    Claude,
}
/// The parameter that says whether an action depends on the answer. It must not be named `required`:
/// Kimi reads a property of that name as the schema's own list and calls the tool with no arguments
/// (senpi#9850).
pub fn answer_required_name(variant: AskUserVariant) -> &'static str {
    if variant == AskUserVariant::Codex {
        "answer_required"
    } else {
        "answerRequired"
    }
}
/// A call's arguments under the tool's present parameter names. Calls recorded before senpi#9850, and a
/// model that copies one, say `required`; that keeps its meaning.
pub fn with_present_names(variant: AskUserVariant, args: &Value) -> Value {
    let Some(required) = args.get("required") else {
        return args.clone();
    };
    let mut renamed = args.clone();
    if let Some(object) = renamed.as_object_mut() {
        object.remove("required");
        let name = answer_required_name(variant);
        if !object.contains_key(name) {
            object.insert(name.into(), required.clone());
        }
    }
    renamed
}
/// Whether the call says that an action depends on the answer.
pub fn answer_required(variant: AskUserVariant, args: &Value) -> bool {
    with_present_names(variant, args)
        .get(answer_required_name(variant))
        .and_then(Value::as_bool)
        == Some(true)
}
fn text(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .into()
}
fn snake_case(id: &str) -> bool {
    id.split('_').all(|part| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
    }) && id.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
}
pub fn to_canonical(
    variant: AskUserVariant,
    args: &Value,
    request_id: String,
    timeout_ms: Option<u64>,
) -> Result<QuestionRequest, String> {
    canonical(variant, args, request_id, timeout_ms, true)
}
/// [`to_canonical`] for a call an earlier session stored: a Claude question could omit its options
/// then, and one still waiting for an answer is restored as it was asked.
pub fn restore_canonical(
    variant: AskUserVariant,
    args: &Value,
    request_id: String,
    timeout_ms: Option<u64>,
) -> Result<QuestionRequest, String> {
    canonical(
        variant,
        args,
        request_id,
        timeout_ms,
        variant == AskUserVariant::Codex,
    )
}
fn canonical(
    variant: AskUserVariant,
    args: &Value,
    request_id: String,
    timeout_ms: Option<u64>,
    options_required: bool,
) -> Result<QuestionRequest, String> {
    let args = with_present_names(variant, args);
    let required_name = answer_required_name(variant);
    if args
        .get(required_name)
        .is_some_and(|required| !required.is_boolean())
    {
        return Err(format!("{required_name} must be a boolean when present"));
    }
    let wait_key = if variant == AskUserVariant::Codex {
        "wait_for_answer"
    } else {
        "waitForAnswer"
    };
    let wait_for_answer = args
        .get(wait_key)
        .and_then(Value::as_bool)
        .ok_or(WAIT_FLAG_STEER_TEXT)?;
    let max = if variant == AskUserVariant::Codex {
        3
    } else {
        4
    };
    let raw = args
        .get("questions")
        .and_then(Value::as_array)
        .filter(|questions| !questions.is_empty() && questions.len() <= max)
        .ok_or_else(|| format!("questions must contain 1 to {max} items"))?;
    let mut questions: Vec<Question> = Vec::new();
    for (index, raw) in raw.iter().enumerate() {
        if !raw.is_object() {
            return Err("each question must be an object".into());
        }
        let header = text(raw, "header");
        if header.is_empty() {
            return Err("header must be non-empty".into());
        }
        if header.encode_utf16().count() > 12 {
            return Err("header must be 12 or fewer characters".into());
        }
        let question = text(raw, "question");
        if question.is_empty() {
            return Err("question must be non-empty".into());
        }
        let mut options = Vec::new();
        // SAFETY-DIVERGENCE(packages/coding-agent/src/core/extensions/builtin/ask-user/schema.ts): upstream LIMITS.claude.optionsRequired is false and omitted options yield a question with no choices; mhc requires 2-4 options for both variants (UX-11).
        let raw_options = match raw.get("options") {
            Some(raw_options) => {
                let raw_options = raw_options.as_array().ok_or("options must be an array")?;
                if raw_options.len() < 2 || raw_options.len() > max {
                    return Err(format!("options must contain 2 to {max} items"));
                }
                raw_options.as_slice()
            }
            None if options_required => {
                return Err(format!("options must contain 2 to {max} items"));
            }
            None => &[],
        };
        for option in raw_options {
            if !option.is_object() {
                return Err("each option must be an object".into());
            }
            let label = text(option, "label");
            if label.is_empty() {
                return Err("option label must be non-empty".into());
            }
            let description = text(option, "description");
            if variant == AskUserVariant::Codex && description.is_empty() {
                return Err("option description is required".into());
            }
            options.push(QuestionOption {
                label,
                description: (!description.is_empty()).then_some(description),
            });
        }
        let id = if variant == AskUserVariant::Claude {
            format!("q{}", index + 1)
        } else {
            let id = text(raw, "id");
            if !snake_case(&id) {
                return Err("id must be snake_case".into());
            }
            id
        };
        if questions.iter().any(|question| question.id == id) {
            return Err("question ids must be unique".into());
        }
        let multi_select = if variant == AskUserVariant::Claude {
            raw.get("multiSelect")
                .and_then(Value::as_bool)
                .ok_or("multiSelect is required")?
        } else {
            raw.get("multiSelect").and_then(Value::as_bool) == Some(true)
        };
        questions.push(Question {
            id,
            header,
            question,
            options,
            multi_select,
        });
    }
    Ok(QuestionRequest {
        request_id,
        questions,
        wait_for_answer,
        timeout_ms: timeout_ms.unwrap_or(DEFAULT_ASK_USER_TIMEOUT_MS),
        required: args.get(required_name).and_then(Value::as_bool) == Some(true),
    })
}
