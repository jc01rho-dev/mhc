use maho_ai::types::ImageContent;
use maho_ext_api::{QuestionResolvedBy, QuestionStatus};
use maho_ext_ask_user::{
    format::format_result_text,
    pending::PendingQuestion,
    schema::{AskUserVariant, to_canonical},
    typed_message::{IMAGE_ONLY_ANSWER, take_typed_message_images},
};
use serde_json::json;
use std::collections::BTreeMap;

fn pending(wait_for_answer: bool) -> PendingQuestion {
    let request = to_canonical(
        AskUserVariant::Claude,
        &json!({
            "waitForAnswer": wait_for_answer,
            "questions": [{"header": "Auth", "question": "Pick?", "multiSelect": false,
                "options": [{"label": "A"}, {"label": "B"}]}]
        }),
        "r".into(),
        None,
    )
    .expect("valid request");
    PendingQuestion::new(request, 100, 30, Some(80))
}

#[test]
fn typed_message_settles_as_comment_submitted() {
    let mut pending = pending(true);
    let response = pending
        .submit_with_resolved_by(
            BTreeMap::new(),
            Some("ship it".into()),
            Some(QuestionResolvedBy::TypedMessage),
        )
        .expect("typed message settles");
    assert_eq!(response.status, QuestionStatus::CommentSubmitted);
    assert_eq!(response.resolved_by, Some(QuestionResolvedBy::TypedMessage));
    assert_eq!(response.comment.as_deref(), Some("ship it"));
}

#[test]
fn typed_message_format_drops_unanswered_line() {
    let mut pending = pending(true);
    let request = to_canonical(
        AskUserVariant::Claude,
        &json!({
            "waitForAnswer": true,
            "questions": [{"header": "Auth", "question": "Pick?", "multiSelect": false,
                "options": [{"label": "A"}, {"label": "B"}]}]
        }),
        "r".into(),
        None,
    )
    .expect("valid request");
    let response = pending
        .submit_with_resolved_by(
            BTreeMap::new(),
            Some("ship it".into()),
            Some(QuestionResolvedBy::TypedMessage),
        )
        .expect("typed message settles");
    let text = format_result_text(&response, &request.questions);
    assert!(
        text.starts_with("The user answered with a message: ship it"),
        "typed body: {text}"
    );
    assert!(!text.contains("Unanswered:"), "no unanswered line: {text}");
}

#[test]
fn image_only_typed_answer_carries_the_image_comment() {
    assert_eq!(
        IMAGE_ONLY_ANSWER,
        "(The user answered with the attached image.)"
    );
    let mut pending = pending(true);
    let response = pending
        .submit_with_resolved_by(
            BTreeMap::new(),
            Some(IMAGE_ONLY_ANSWER.into()),
            Some(QuestionResolvedBy::TypedMessage),
        )
        .expect("image-only settles");
    assert_eq!(response.status, QuestionStatus::CommentSubmitted);
}

#[test]
fn typed_images_are_keyed_by_the_question_not_by_a_response_object() {
    let images = vec![ImageContent {
        data: "aGVsbG8=".into(),
        mime_type: "image/png".into(),
    }];
    maho_ext_ask_user::typed_message::store_typed_message_images("request-a", images.clone());
    assert!(take_typed_message_images("request-b").is_empty());
    assert_eq!(take_typed_message_images("request-a"), images);
    assert!(take_typed_message_images("request-a").is_empty());
}
