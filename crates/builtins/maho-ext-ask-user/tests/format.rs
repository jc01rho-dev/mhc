use maho_ext_api::{
    Question, QuestionAnswer, QuestionResolvedBy, QuestionResponse, QuestionStatus,
};
use maho_ext_ask_user::{
    format::{
        format_required_no_answer, format_result_details, format_result_text, format_user_message,
        parse_ask_user_answer_frame,
    },
    schema::AskUserVariant,
};
use serde_json::json;
use std::collections::BTreeMap;
#[test]
fn frame_parser_requires_sentinel_and_line_boundary() {
    assert_eq!(
        parse_ask_user_answer_frame("[Answer to question r]\r\nbody\nmore"),
        Some(("r", "body\nmore"))
    );
    for text in [
        "[Answer to question ]\nbody",
        "[Answer to question r]body",
        "prefix[Answer to question r]\nbody",
        "[Answer to question r\ns]\nbody",
    ] {
        assert!(parse_ask_user_answer_frame(text).is_none());
    }
}
#[test]
fn variant_machine_details() {
    let response = QuestionResponse {
        status: QuestionStatus::Answered,
        answers: BTreeMap::from([
            (
                "q1".into(),
                QuestionAnswer {
                    selected: vec!["A".into(), "B".into()],
                    text: None,
                },
            ),
            (
                "q2".into(),
                QuestionAnswer {
                    selected: vec![],
                    text: Some(" free ".into()),
                },
            ),
        ]),
        comment: Some("comment".into()),
        unanswered: vec!["q3".into()],
        auto_resolved_after_ms: None,
        cancel_origin: None,
        resolved_by: None,
    };
    let questions = vec![Question {
        id: "q1".into(),
        header: "Pick".into(),
        question: "Which?".into(),
        options: vec![],
        multi_select: true,
    }];
    let codex = format_result_details(AskUserVariant::Codex, &response, &questions);
    assert_eq!(codex["answers"]["q1"], json!({"answers":["A","B"]}));
    assert_eq!(codex["answers"]["q2"], json!({"answers":["free"]}));
    let claude = format_result_details(AskUserVariant::Claude, &response, &questions);
    assert_eq!(claude["answers"]["Which?"], "A, B");
    assert_eq!(claude["freeText"], "comment");
    assert_eq!(claude["questions"][0]["multiSelect"], true);
}
/// senpi#8211: a note typed after ticking options reaches the model beside the picks instead of
/// being dropped; a single-select pick still wins over typed text.
#[test]
fn multi_select_note_travels_beside_ticked_options_and_single_select_pick_wins() {
    let questions = vec![
        Question {
            id: "q1".into(),
            header: "Features".into(),
            question: "Which features do you want to enable?".into(),
            options: vec![
                maho_ext_api::QuestionOption {
                    label: "OAuth".into(),
                    description: None,
                },
                maho_ext_api::QuestionOption {
                    label: "API keys".into(),
                    description: None,
                },
            ],
            multi_select: true,
        },
        Question {
            id: "q2".into(),
            header: "Auth".into(),
            question: "Which auth flow?".into(),
            options: vec![maho_ext_api::QuestionOption {
                label: "OAuth".into(),
                description: None,
            }],
            multi_select: false,
        },
    ];
    let response = QuestionResponse {
        status: QuestionStatus::Answered,
        answers: BTreeMap::from([
            (
                "q1".into(),
                QuestionAnswer {
                    selected: vec!["OAuth".into(), "API keys".into()],
                    text: Some("SSO later".into()),
                },
            ),
            (
                "q2".into(),
                QuestionAnswer {
                    selected: vec!["OAuth".into()],
                    text: Some("stale draft".into()),
                },
            ),
        ]),
        comment: None,
        unanswered: vec![],
        auto_resolved_after_ms: None,
        cancel_origin: None,
        resolved_by: None,
    };
    assert_eq!(
        format_result_text(&response, &questions, false),
        "Features: OAuth, API keys; SSO later\nAuth: OAuth"
    );
    let claude = format_result_details(AskUserVariant::Claude, &response, &questions);
    assert_eq!(
        claude["answers"]["Which features do you want to enable?"],
        "OAuth, API keys; SSO later"
    );
    assert_eq!(claude["answers"]["Which auth flow?"], "OAuth");
    let codex = format_result_details(AskUserVariant::Codex, &response, &questions);
    assert_eq!(
        codex["answers"]["q1"],
        json!({"answers":["OAuth","API keys","SSO later"]})
    );
    assert_eq!(codex["answers"]["q2"], json!({"answers":["OAuth"]}));
}

#[test]
fn required_no_answer_refuses_gated_action_and_marks_drafts_unanswered() {
    let response = QuestionResponse {
        status: QuestionStatus::TimedOut,
        answers: BTreeMap::from([(
            "q1".into(),
            QuestionAnswer {
                selected: vec!["Proceed".into()],
                text: None,
            },
        )]),
        comment: None,
        unanswered: vec!["q2".into()],
        auto_resolved_after_ms: Some(60_000),
        cancel_origin: None,
        resolved_by: None,
    };
    let questions = vec![
        Question {
            id: "q1".into(),
            header: "Action".into(),
            question: "Proceed?".into(),
            options: vec![],
            multi_select: false,
        },
        Question {
            id: "q2".into(),
            header: "Reason".into(),
            question: "Why?".into(),
            options: vec![],
            multi_select: false,
        },
    ];
    let text = format_required_no_answer(&response, &questions);
    assert!(
        text.contains("Before going idle the user had selected (not an answer): Action: Proceed")
    );
    assert!(text.ends_with(
        "No answer: do not take the action it gates. Keep that action pending and end the turn."
    ));
}

#[test]
fn partial_answers_delivered_only_for_user_or_ui_failure_cancel() {
    let mut response = QuestionResponse {
        status: QuestionStatus::Cancelled,
        answers: BTreeMap::from([(
            "q1".into(),
            QuestionAnswer {
                selected: vec!["A".into()],
                text: None,
            },
        )]),
        comment: None,
        unanswered: vec!["q2".into()],
        auto_resolved_after_ms: None,
        cancel_origin: None,
        resolved_by: None,
    };
    // Lifecycle cancel (no cancel_origin) stays silent
    assert!(!maho_ext_api::shows_partial_answers(&response));
    assert_eq!(
        maho_ext_ask_user::format::format_result_text(&response, &[], false),
        "The user dismissed the question."
    );

    // Turn abort stays silent
    response.cancel_origin = Some(maho_ext_api::QuestionCancelOrigin::TurnAbort);
    assert!(!maho_ext_api::shows_partial_answers(&response));

    // User cancel shows partial answers
    response.cancel_origin = Some(maho_ext_api::QuestionCancelOrigin::User);
    assert!(maho_ext_api::shows_partial_answers(&response));
    let questions = vec![Question {
        id: "q1".into(),
        header: "Choice".into(),
        question: "Pick".into(),
        options: vec![],
        multi_select: false,
    }];
    let text = maho_ext_ask_user::format::format_result_text(&response, &questions, false);
    assert!(text.contains(maho_ext_api::CANCELLED_BY_USER));
    assert!(text.contains("Choice: A"));
}

// senpi#2966 / senpi#6283: a required multi-question call answered only in part refuses the gated action,
// names the unanswered question, and keeps a comment that came with the answer.
fn gate_questions() -> Vec<Question> {
    let question = |id: &str, header: &str, question: &str| Question {
        id: id.into(),
        header: header.into(),
        question: question.into(),
        options: vec![
            maho_ext_api::QuestionOption {
                label: "Yes".into(),
                description: None,
            },
            maho_ext_api::QuestionOption {
                label: "No".into(),
                description: None,
            },
        ],
        multi_select: false,
    };
    vec![
        question("q1", "Approve", "Write the plan now?"),
        question("q2", "Deploy", "Deploy it now?"),
    ]
}
fn answered(label: &str) -> QuestionAnswer {
    QuestionAnswer {
        selected: vec![label.into()],
        text: None,
    }
}
fn response(
    status: QuestionStatus,
    answers: BTreeMap<String, QuestionAnswer>,
    comment: Option<&str>,
    unanswered: &[&str],
    resolved_by: Option<QuestionResolvedBy>,
) -> QuestionResponse {
    QuestionResponse {
        status,
        answers,
        comment: comment.map(str::to_owned),
        unanswered: unanswered.iter().map(|id| (*id).to_owned()).collect(),
        auto_resolved_after_ms: None,
        cancel_origin: None,
        resolved_by,
    }
}
fn partial_answered() -> QuestionResponse {
    response(
        QuestionStatus::Answered,
        BTreeMap::from([("q2".to_owned(), answered("Yes"))]),
        None,
        &["q1"],
        None,
    )
}
fn partial_comment() -> QuestionResponse {
    response(
        QuestionStatus::CommentSubmitted,
        BTreeMap::from([("q2".to_owned(), answered("Yes"))]),
        Some("go ahead with the second one"),
        &["q1"],
        None,
    )
}
fn comment_only() -> QuestionResponse {
    response(
        QuestionStatus::CommentSubmitted,
        BTreeMap::new(),
        Some("hold on, checking with the team"),
        &["q1"],
        None,
    )
}
fn renderings(response: QuestionResponse, required: bool) -> [String; 2] {
    let questions = gate_questions();
    [
        format_result_text(&response, &questions, required),
        format_user_message(&response, "req-1", &questions, required),
    ]
}
#[test]
fn a_required_call_with_an_unanswered_question_gates_its_partial_answer() {
    for (label, response) in [
        ("answered", partial_answered()),
        ("comment-submitted", partial_comment()),
    ] {
        for rendered in renderings(response, true) {
            assert!(
                rendered.contains("do not take the action it gates"),
                "{label}: {rendered}"
            );
            assert!(rendered.contains("Approve"), "{label}: {rendered}");
            assert!(
                !rendered.to_lowercase().contains("best judgment"),
                "{label}: {rendered}"
            );
            assert!(
                !rendered.to_lowercase().contains("continue the work"),
                "{label}: {rendered}"
            );
        }
    }
}
#[test]
fn a_fully_answered_required_call_is_unchanged() {
    let response = response(
        QuestionStatus::Answered,
        BTreeMap::from([
            ("q1".to_owned(), answered("Yes")),
            ("q2".to_owned(), answered("No")),
        ]),
        None,
        &[],
        None,
    );
    for rendered in renderings(response, true) {
        assert!(rendered.contains("Approve: Yes"), "{rendered}");
        assert!(rendered.contains("Deploy: No"), "{rendered}");
        assert!(
            !rendered.contains("do not take the action it gates"),
            "{rendered}"
        );
    }
}
#[test]
fn a_partial_answer_that_is_not_required_keeps_its_text() {
    let questions = gate_questions();
    assert_eq!(
        format_result_text(&partial_answered(), &questions, false),
        "Deploy: Yes\nUnanswered: Approve"
    );
    assert_eq!(
        format_result_text(&partial_comment(), &questions, false),
        "The user responded: go ahead with the second one\nDeploy: Yes\nUnanswered: Approve"
    );
}
#[test]
fn a_comment_only_reply_to_a_required_call_stays_gated_with_its_comment() {
    for rendered in renderings(comment_only(), true) {
        assert!(
            rendered.contains("The user left a comment without answering the question."),
            "{rendered}"
        );
        assert!(
            rendered.contains("do not take the action it gates"),
            "{rendered}"
        );
        assert!(
            !rendered.contains("The user answered only part of the question."),
            "{rendered}"
        );
        assert!(!rendered.contains("No answer:"), "{rendered}");
        assert!(
            !rendered.to_lowercase().contains("best judgment"),
            "{rendered}"
        );
        assert!(
            rendered.contains("hold on, checking with the team"),
            "{rendered}"
        );
        assert!(rendered.contains("Unanswered: Approve"), "{rendered}");
    }
}
#[test]
fn a_comment_on_a_partial_required_answer_survives() {
    for rendered in renderings(partial_comment(), true) {
        assert!(
            rendered.contains("The user answered only part of the question."),
            "{rendered}"
        );
        assert!(rendered.contains("until it is answered"), "{rendered}");
        assert!(!rendered.contains("No answer:"), "{rendered}");
        assert!(
            rendered.contains("The user responded: go ahead with the second one"),
            "{rendered}"
        );
        assert!(rendered.contains("Deploy: Yes"), "{rendered}");
        assert!(rendered.contains("Unanswered: Approve"), "{rendered}");
    }
}
#[test]
fn a_partial_gate_ends_with_its_own_line_not_no_answer() {
    for rendered in renderings(partial_answered(), true) {
        assert!(rendered.contains("until it is answered"), "{rendered}");
        assert!(!rendered.contains("No answer:"), "{rendered}");
    }
}
#[test]
fn a_typed_message_never_gates_a_required_call() {
    // senpi#3774: a typed message answers the whole question even though the offered options stay unanswered.
    let typed = response(
        QuestionStatus::CommentSubmitted,
        BTreeMap::new(),
        Some("ship it"),
        &["q1", "q2"],
        Some(QuestionResolvedBy::TypedMessage),
    );
    for rendered in renderings(typed, true) {
        assert!(
            rendered.contains("The user answered with a message: ship it"),
            "{rendered}"
        );
        assert!(!rendered.contains("Unanswered:"), "{rendered}");
        assert!(
            !rendered.contains("do not take the action it gates"),
            "{rendered}"
        );
    }
}

/// senpi#8211: a note that only repeats a ticked option is sent once; the same dedup the submit
/// summary renders (`note_beside_picks`).
#[test]
fn multi_select_note_that_repeats_a_tick_is_sent_once() {
    let questions = vec![Question {
        id: "q1".into(),
        header: "Features".into(),
        question: "Which features do you want to enable?".into(),
        options: vec![
            maho_ext_api::QuestionOption {
                label: "OAuth".into(),
                description: None,
            },
            maho_ext_api::QuestionOption {
                label: "API keys".into(),
                description: None,
            },
        ],
        multi_select: true,
    }];
    let response = QuestionResponse {
        status: QuestionStatus::Answered,
        answers: BTreeMap::from([(
            "q1".into(),
            QuestionAnswer {
                selected: vec!["OAuth".into(), "API keys".into()],
                text: Some("OAuth".into()),
            },
        )]),
        comment: None,
        unanswered: vec![],
        auto_resolved_after_ms: None,
        cancel_origin: None,
        resolved_by: None,
    };
    assert_eq!(
        format_result_text(&response, &questions, false),
        "Features: OAuth, API keys"
    );
    let claude = format_result_details(AskUserVariant::Claude, &response, &questions);
    assert_eq!(
        claude["answers"]["Which features do you want to enable?"],
        "OAuth, API keys"
    );
    let codex = format_result_details(AskUserVariant::Codex, &response, &questions);
    assert_eq!(
        codex["answers"]["q1"],
        json!({"answers": ["OAuth", "API keys"]})
    );
}
