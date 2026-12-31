use crate::schema::AskUserVariant;
use maho_ext_api::{
    Question, QuestionAnswer, QuestionResolvedBy, QuestionResponse, QuestionStatus,
};
use serde_json::{Map, Value, json};
fn typed_text(answer: &QuestionAnswer) -> Option<&str> {
    answer
        .text
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// The user's note beside the ticked options of a multi-select question (senpi#8211). On a
/// single-select question a picked option wins over typed text, as before.
fn note_beside_picks<'a>(
    answer: &'a QuestionAnswer,
    question: Option<&Question>,
) -> Option<&'a str> {
    if !question.is_some_and(|question| question.multi_select) || answer.selected.is_empty() {
        return None;
    }
    let text = typed_text(answer)?;
    (!answer.selected.iter().any(|label| label.as_str() == text)).then_some(text)
}

fn answer_body(answer: &QuestionAnswer, question: Option<&Question>) -> Option<String> {
    if !answer.selected.is_empty() {
        let picks = answer.selected.join(", ");
        return Some(match note_beside_picks(answer, question) {
            Some(note) => format!("{picks}; {note}"),
            None => picks,
        });
    }
    typed_text(answer).map(str::to_owned)
}

fn selected_answers(answer: &QuestionAnswer, question: Option<&Question>) -> Vec<String> {
    if !answer.selected.is_empty() {
        let mut selected = answer.selected.clone();
        if let Some(note) = note_beside_picks(answer, question) {
            selected.push(note.to_owned());
        }
        return selected;
    }
    match typed_text(answer) {
        Some(text) => vec![text.to_owned()],
        None => Vec::new(),
    }
}
pub fn status_name(status: QuestionStatus) -> &'static str {
    match status {
        QuestionStatus::Answered => "answered",
        QuestionStatus::CommentSubmitted => "comment-submitted",
        QuestionStatus::TimedOut => "timed_out",
        QuestionStatus::Cancelled => "cancelled",
        QuestionStatus::OrphanedAfterRestart => "orphaned-after-restart",
        QuestionStatus::Unavailable => "unavailable",
    }
}
/// The marker on every engine-sent ask-user answer frame (senpi#3888): it tells the stored message and the RPC entry
/// apart from identical text a person typed. One definition for every sender, the builtin and `/answer skip`.
pub fn ask_user_answer_details(request_id: &str) -> serde_json::Value {
    json!({ "origin": "ask-user-answer", "requestId": request_id })
}

pub fn format_result_details(
    variant: AskUserVariant,
    response: &QuestionResponse,
    questions: &[Question],
) -> Value {
    let mut answers = Map::new();
    for (id, answer) in &response.answers {
        match variant {
            AskUserVariant::Codex => {
                let question = questions.iter().find(|question| question.id == *id);
                let selected = selected_answers(answer, question);
                answers.insert(id.clone(), json!({"answers":selected}));
            }
            AskUserVariant::Claude => {
                let question = questions.iter().find(|question| question.id == *id);
                if let Some(body) = answer_body(answer, question) {
                    let key = question.map_or(id.as_str(), |question| question.question.as_str());
                    answers.insert(key.into(), body.into());
                }
            }
        }
    }
    let mut details = json!({"answers":answers,"status":status_name(response.status),"unanswered":response.unanswered.iter().map(|id|if variant==AskUserVariant::Claude{questions.iter().find(|question|question.id==*id).map_or(id.as_str(),|question|question.question.as_str())}else{id.as_str()}).collect::<Vec<_>>()});
    if let Some(resolved_by) = response.resolved_by {
        details["resolvedBy"] = resolved_by.as_str().into();
    }
    if variant == AskUserVariant::Claude {
        details["questions"]=Value::Array(questions.iter().map(|question|json!({"id":question.id,"header":question.header,"question":question.question,"multiSelect":question.multi_select,"options":question.options.iter().map(|option|{let mut value=json!({"label":option.label});if let Some(description)=&option.description{value["description"]=description.clone().into();}value}).collect::<Vec<_>>()})).collect());
    }
    if let Some(comment) = &response.comment {
        details[if variant == AskUserVariant::Codex {
            "comment"
        } else {
            "freeText"
        }] = comment.clone().into();
    }
    details
}
pub fn parse_ask_user_answer_frame(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix("[Answer to question ")?;
    let end = rest.find(']')?;
    let id = &rest[..end];
    if id.is_empty() || id.contains(['\r', '\n']) {
        return None;
    }
    let rest = rest[end + 1..]
        .strip_prefix("\r\n")
        .or_else(|| rest[end + 1..].strip_prefix('\n'))?;
    Some((id, rest))
}
fn answered_lines(response: &QuestionResponse, questions: &[Question]) -> Vec<String> {
    let mut lines = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for question in questions {
        if let Some(body) = response
            .answers
            .get(&question.id)
            .and_then(|answer| answer_body(answer, Some(question)))
        {
            lines.push(format!("{}: {body}", question.header));
            seen.insert(question.id.as_str());
        }
    }
    for (id, answer) in &response.answers {
        if !seen.contains(id.as_str()) {
            let question = questions.iter().find(|question| question.id == *id);
            if let Some(body) = answer_body(answer, question) {
                let header = question.map_or(id.as_str(), |question| question.header.as_str());
                lines.push(format!("{header}: {body}"));
            }
        }
    }
    lines
}
/// senpi#6283: a partial answer still gates the action on the unanswered question, so its closing line names
/// that question instead of contradicting the answers above it with "No answer:".
const PARTIAL_GATED_NO_ANSWER: &str = "The unanswered question still gates the action: do not take the action it gates until it is answered. Keep that action pending and end the turn.";
const GATED_NO_ANSWER: &str =
    "No answer: do not take the action it gates. Keep that action pending and end the turn.";

/// A typed message answers the whole question (senpi#3774), so it is never gated.
fn typed_answer(response: &QuestionResponse) -> bool {
    response.status == QuestionStatus::CommentSubmitted
        && response.resolved_by == Some(QuestionResolvedBy::TypedMessage)
}

/// Whether a required call must refuse the gated action: any settlement without an answer, or an
/// answered/comment-submitted call that still leaves a question unanswered (senpi#2966, senpi#6283).
pub fn required_gated(response: &QuestionResponse, required: bool) -> bool {
    required
        && !typed_answer(response)
        && (!matches!(
            response.status,
            QuestionStatus::Answered | QuestionStatus::CommentSubmitted
        ) || !response.unanswered.is_empty())
}

pub fn format_result_text(
    response: &QuestionResponse,
    questions: &[Question],
    required: bool,
) -> String {
    if required_gated(response, required) {
        return format_required_no_answer(response, questions);
    }
    match response.status {
        QuestionStatus::Answered | QuestionStatus::CommentSubmitted => {
            let mut lines = Vec::new();
            let typed_message = response.resolved_by == Some(QuestionResolvedBy::TypedMessage);
            if response.status == QuestionStatus::CommentSubmitted {
                lines.push(format!(
                    "{}: {}",
                    if typed_message {
                        "The user answered with a message"
                    } else {
                        "The user responded"
                    },
                    response.comment.as_deref().unwrap_or("").trim()
                ));
            }
            lines.extend(answered_lines(response, questions));
            if !typed_message && !response.unanswered.is_empty() {
                lines.push(format!(
                    "Unanswered: {}",
                    response
                        .unanswered
                        .iter()
                        .map(|id| questions
                            .iter()
                            .find(|question| question.id == *id)
                            .map_or(id.as_str(), |question| question.header.as_str()))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            lines.join("\n")
        }
        QuestionStatus::TimedOut => {
            let minutes = (response
                .auto_resolved_after_ms
                .unwrap_or(crate::schema::DEFAULT_ASK_USER_TIMEOUT_MS)
                as f64
                / 60_000.0)
                .round();
            // SAFETY-DIVERGENCE(packages/coding-agent/src/core/extensions/builtin/ask-user/format.ts): upstream appends Korean timeout explanation; mhc uses English-only timeout message.
            let mut lines = vec![format!("The user did not answer within {minutes} minutes.")];
            let selected = answered_lines(response, questions);
            if !selected.is_empty() {
                lines.push(format!(
                    "Before going idle the user had selected: {}",
                    selected.join("; ")
                ));
            }
            lines.push("Continue the work to completion on your best judgment; do not ask this question again this turn.".into());
            lines.join("\n")
        }
        QuestionStatus::Cancelled => {
            if !maho_ext_api::shows_partial_answers(response) {
                "The user dismissed the question.".into()
            } else {
                let mut lines = Vec::new();
                if response.cancel_origin == Some(maho_ext_api::QuestionCancelOrigin::UiFailure)
                    && let Some(comment) = &response.comment
                {
                    let trimmed = comment.trim();
                    if !trimmed.is_empty() {
                        lines.push(trimmed.to_string());
                    }
                }
                lines.push(
                    if response.cancel_origin == Some(maho_ext_api::QuestionCancelOrigin::User) {
                        maho_ext_api::CANCELLED_BY_USER.into()
                    } else {
                        maho_ext_api::CANCELLED_AFTER_ANSWERS.into()
                    },
                );
                lines.extend(answered_lines(response, questions));
                if !response.unanswered.is_empty() {
                    lines.push(format!(
                        "Unanswered: {}",
                        response
                            .unanswered
                            .iter()
                            .map(|id| {
                                questions
                                    .iter()
                                    .find(|question| question.id == *id)
                                    .map_or(id.as_str(), |question| question.header.as_str())
                            })
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
                lines.join("\n")
            }
        }
        QuestionStatus::OrphanedAfterRestart => {
            "The pending question could not be resumed after a restart; continue on best judgment."
                .into()
        }
        QuestionStatus::Unavailable => {
            "This session has no user attached (subagent or headless); decide on best judgment."
                .into()
        }
    }
}
pub fn format_required_no_answer(response: &QuestionResponse, questions: &[Question]) -> String {
    let partial = matches!(
        response.status,
        QuestionStatus::Answered | QuestionStatus::CommentSubmitted
    ) && !response.unanswered.is_empty();
    let comment = if response.status == QuestionStatus::CommentSubmitted {
        response.comment.as_deref().unwrap_or("").trim()
    } else {
        ""
    };
    // Registered before the answered lines so the comment keeps its place ahead of them, exactly
    // as the non-gated comment-submitted branch renders it.
    let comment_line = (!comment.is_empty()).then(|| format!("The user responded: {comment}"));
    let selected = answered_lines(response, questions);
    // A comment-only reply still gates: a comment is not an answer to the gating question, so the
    // action stays pending until the question is actually answered. The reason line says so rather
    // than claiming a partial answer (senpi#6283).
    let reason = if partial {
        if !selected.is_empty() {
            "The user answered only part of the question.".to_owned()
        } else if !comment.is_empty() {
            "The user left a comment without answering the question.".to_owned()
        } else {
            "The user did not answer the question.".to_owned()
        }
    } else {
        match response.status {
            // SAFETY-DIVERGENCE(packages/coding-agent/src/core/extensions/builtin/ask-user/format.ts): upstream appends Korean timeout explanation; mhc uses English-only timeout message.
            QuestionStatus::TimedOut => {
                let minutes = (response
                    .auto_resolved_after_ms
                    .unwrap_or(crate::schema::DEFAULT_ASK_USER_TIMEOUT_MS)
                    as f64
                    / 60_000.0)
                    .round();
                format!("The user did not answer within {minutes} minutes.")
            }
            QuestionStatus::Cancelled => "The user dismissed the question.".into(),
            QuestionStatus::OrphanedAfterRestart => {
                "The pending question could not be resumed after a restart.".into()
            }
            _ => "This session has no user attached (subagent or headless).".into(),
        }
    };
    let mut lines = vec![reason];
    if let Some(line) = comment_line {
        lines.push(line);
    }
    if !selected.is_empty() {
        // A partial answer's answered lines are real answers, not idle selections, so they stand on their
        // own; the unanswered questions are named below and the gated action is refused (senpi#2966).
        if partial {
            lines.extend(selected);
        } else {
            lines.push(format!(
                "Before going idle the user had selected (not an answer): {}",
                selected.join("; ")
            ));
        }
    }
    if partial {
        lines.push(format!(
            "Unanswered: {}",
            response
                .unanswered
                .iter()
                .map(|id| questions
                    .iter()
                    .find(|question| question.id == *id)
                    .map_or(id.as_str(), |question| question.header.as_str()))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let closing = if partial {
        PARTIAL_GATED_NO_ANSWER
    } else {
        GATED_NO_ANSWER
    };
    lines.push(closing.into());
    lines.join("\n")
}
pub fn format_user_message(
    response: &QuestionResponse,
    request_id: &str,
    questions: &[Question],
    required: bool,
) -> String {
    format!(
        "[Answer to question {request_id}]\n{}",
        format_result_text(response, questions, required)
    )
}
