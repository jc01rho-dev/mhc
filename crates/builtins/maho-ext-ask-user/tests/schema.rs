use maho_ext_ask_user::schema::*;
use serde_json::json;
#[test]
fn missing_wait_rejected() {
    for variant in [AskUserVariant::Codex, AskUserVariant::Claude] {
        assert!(to_canonical(variant, &json!({"questions":[]}), "r".into(), None).is_err());
    }
}
#[test]
fn required_question_flag_is_optional_boolean() {
    let claude_question = json!({"header":"Choice","question":"Proceed?","multiSelect":false,"options":[{"label":"Yes","description":"Proceed"},{"label":"No","description":"Stop"}]});
    let codex_question = json!({"id":"choice","header":"Choice","question":"Proceed?","options":[{"label":"Yes","description":"Proceed"},{"label":"No","description":"Stop"}]});
    for variant in [AskUserVariant::Codex, AskUserVariant::Claude] {
        let wait = if variant == AskUserVariant::Codex {
            "wait_for_answer"
        } else {
            "waitForAnswer"
        };
        let question = if variant == AskUserVariant::Codex {
            codex_question.clone()
        } else {
            claude_question.clone()
        };
        let mut args = json!({"questions":[question]});
        args[wait] = json!(true);
        assert!(
            !to_canonical(variant, &args, "r".into(), None)
                .unwrap()
                .required
        );
        // senpi#9850 renamed the parameter; a call under its old name still has to pass the schema and
        // gate the action.
        let present = answer_required_name(variant);
        for name in ["required", present] {
            args[name] = json!(true);
            assert!(
                to_canonical(variant, &args, "r".into(), None)
                    .unwrap()
                    .required
            );
            args[name] = json!("yes");
            assert_eq!(
                to_canonical(variant, &args, "r".into(), None).unwrap_err(),
                format!("{present} must be a boolean when present")
            );
            args.as_object_mut()
                .unwrap_or_else(|| panic!("object arguments"))
                .remove(name);
        }
    }
}
#[test]
/// senpi#9850: the old `required` name still means the same thing, and the present name wins when a
/// call carries both.
#[test]
fn present_and_old_required_names_carry_the_same_flag() {
    let question = |variant| {
        if variant == AskUserVariant::Codex {
            json!({"id":"choice","header":"Choice","question":"Proceed?","options":[{"label":"Yes","description":"Proceed"},{"label":"No","description":"Stop"}]})
        } else {
            json!({"header":"Choice","question":"Proceed?","multiSelect":false,"options":[{"label":"Yes","description":"Proceed"},{"label":"No","description":"Stop"}]})
        }
    };
    for variant in [AskUserVariant::Codex, AskUserVariant::Claude] {
        let wait = if variant == AskUserVariant::Codex {
            "wait_for_answer"
        } else {
            "waitForAnswer"
        };
        let present = answer_required_name(variant);
        let mut args = json!({"questions":[question(variant)]});
        args[wait] = json!(true);
        assert!(!answer_required(variant, &args));
        args[present] = json!(true);
        let renamed = with_present_names(variant, &args);
        assert_eq!(renamed[present], json!(true));
        assert!(renamed.get("required").is_none());
        assert!(answer_required(variant, &renamed));
        // Both names: the present one decides, and the old value is dropped.
        args["required"] = json!("yes");
        let renamed = with_present_names(variant, &args);
        assert_eq!(renamed[present], json!(true));
        assert!(renamed.get("required").is_none());
        let mut stored = json!({"questions":[question(variant)]});
        stored[wait] = json!(true);
        stored["required"] = json!(true);
        assert!(answer_required(variant, &stored));
        assert!(
            restore_canonical(variant, &stored, "r".into(), None)
                .unwrap()
                .required
        );
    }
}
#[test]
fn claude_generated_ids_and_required_options() {
    let question = json!({"header":" Auth ","question":" Pick? ","multiSelect":false,"options":[{"label":" A ","description":" Alpha "},{"label":"B"}]});
    let request = to_canonical(
        AskUserVariant::Claude,
        &json!({"waitForAnswer":false,"questions":[question,question]}),
        "r".into(),
        None,
    )
    .unwrap();
    assert_eq!(
        request
            .questions
            .iter()
            .map(|question| question.id.as_str())
            .collect::<Vec<_>>(),
        ["q1", "q2"]
    );
    assert_eq!(request.questions[0].options.len(), 2);
    assert_eq!(request.questions[0].options[0].label, "A");
    assert_eq!(
        request.questions[0].options[0].description.as_deref(),
        Some("Alpha")
    );
    assert_eq!(request.questions[0].header, "Auth");
    assert_eq!(request.timeout_ms, 600_000);
}
#[test]
fn claude_rejects_missing_or_short_options() {
    let question = json!({"header":"Auth","question":"Pick?","multiSelect":false});
    let absent = to_canonical(
        AskUserVariant::Claude,
        &json!({"waitForAnswer":true,"questions":[question.clone()]}),
        "r".into(),
        None,
    )
    .unwrap_err();
    assert_eq!(absent, "options must contain 2 to 4 items");
    let mut empty = question.clone();
    empty["options"] = json!([]);
    let empty = to_canonical(
        AskUserVariant::Claude,
        &json!({"waitForAnswer":true,"questions":[empty]}),
        "r".into(),
        None,
    )
    .unwrap_err();
    assert_eq!(empty, "options must contain 2 to 4 items");
    let mut null_options = question.clone();
    null_options["options"] = json!(null);
    assert_eq!(
        to_canonical(
            AskUserVariant::Claude,
            &json!({"waitForAnswer":true,"questions":[null_options]}),
            "r".into(),
            None,
        )
        .unwrap_err(),
        "options must be an array"
    );
    let mut wrong_type = question;
    wrong_type["options"] = json!("React");
    assert_eq!(
        to_canonical(
            AskUserVariant::Claude,
            &json!({"waitForAnswer":true,"questions":[wrong_type]}),
            "r".into(),
            None,
        )
        .unwrap_err(),
        "options must be an array"
    );
}
#[test]
fn codex_ids_options_and_multiselect() {
    let mut args = json!({"wait_for_answer":true,"questions":[{"id":"auth_2","header":"Auth","question":"Pick?","options":[{"label":" A ","description":" Alpha "},{"label":"B","description":"Beta"}]}]});
    let request = to_canonical(AskUserVariant::Codex, &args, "r".into(), Some(7)).unwrap();
    assert_eq!(request.questions[0].options[0].label, "A");
    assert!(!request.questions[0].multi_select);
    assert_eq!(request.timeout_ms, 7);
    for id in ["Auth", "_auth", "auth__2", "auth_"] {
        args["questions"][0]["id"] = json!(id);
        assert!(to_canonical(AskUserVariant::Codex, &args, "r".into(), None).is_err());
    }
}
#[test]
fn claude_bounds() {
    let question = json!({"header":"Auth","question":"Pick?","multiSelect":false,"options":[{"label":"A"},{"label":"B"}]});
    for count in [0, 5] {
        assert!(
            to_canonical(
                AskUserVariant::Claude,
                &json!({"waitForAnswer":true,"questions":vec![question.clone();count]}),
                "r".into(),
                None
            )
            .is_err()
        );
    }
    let mut args = json!({"waitForAnswer":true,"questions":[question]});
    args["questions"][0]["header"] = json!("😀😀😀😀😀😀a");
    assert!(to_canonical(AskUserVariant::Claude, &args, "r".into(), None).is_err());
}
#[test]
fn option_bounds_and_empty_headers_follow_upstream() {
    let question = json!({"header":"Auth","question":"Pick?","multiSelect":false,"options":[{"label":"A","description":"Choice"},{"label":"B","description":"Other"}]});
    for count in [1, 5] {
        let mut q = question.clone();
        q["options"] = json!(vec![json!({"label":"A","description":"Choice"}); count]);
        assert_eq!(
            to_canonical(
                AskUserVariant::Claude,
                &json!({"waitForAnswer":true,"questions":[q]}),
                "r".into(),
                None
            )
            .unwrap_err(),
            "options must contain 2 to 4 items"
        );
    }
    let mut q = question;
    q["header"] = json!("");
    assert!(
        to_canonical(
            AskUserVariant::Claude,
            &json!({"waitForAnswer":true,"questions":[q]}),
            "r".into(),
            None
        )
        .is_err()
    );
}

#[test]
fn codex_rejects_duplicate_question_ids() {
    let question = json!({"id":"choice","header":"Choice","question":"Pick?","options":[{"label":"A","description":"First"},{"label":"B","description":"Second"}]});
    let args = json!({"wait_for_answer":true,"questions":[question.clone(),question]});
    assert!(to_canonical(AskUserVariant::Codex, &args, "r".into(), None).is_err());
}

#[test]
fn canonical_variant_limits_and_option_metadata() {
    for variant in [AskUserVariant::Codex, AskUserVariant::Claude] {
        let codex = variant == AskUserVariant::Codex;
        let wait = if codex {
            "wait_for_answer"
        } else {
            "waitForAnswer"
        };
        let maximum = if codex { 3 } else { 4 };
        let question = json!({"id":"choice","header":"Choice","question":"Pick?","multiSelect":true,"options":[{"label":" A ","description":" Alpha "},{"label":"B","description":"Beta"}]});
        let mut args = json!({"questions":[question.clone()]});
        args[wait] = json!(false);
        let request = to_canonical(variant, &args, "request".into(), Some(42)).expect("canonical");
        assert_eq!(request.request_id, "request");
        assert_eq!(request.timeout_ms, 42);
        assert!(!request.wait_for_answer);
        assert!(request.questions[0].multi_select);
        assert_eq!(
            request.questions[0].options[0].description.as_deref(),
            Some("Alpha")
        );
        for count in [0, maximum + 1] {
            args["questions"] = json!(vec![question.clone(); count]);
            assert!(to_canonical(variant, &args, "r".into(), None).is_err());
        }
        args["questions"] = json!([question.clone()]);
        for count in [0, 1, maximum + 1] {
            args["questions"][0]["options"] =
                json!(vec![json!({"label":"A","description":"Alpha"}); count]);
            assert!(to_canonical(variant, &args, "r".into(), None).is_err());
        }
        args["questions"] = json!([question]);
        args["questions"][0]["options"][0]["description"] = json!("");
        let parsed = to_canonical(variant, &args, "r".into(), None);
        if codex {
            assert!(parsed.is_err());
        } else {
            assert_eq!(
                parsed.expect("optional description").questions[0].options[0].description,
                None
            );
        }
    }
}
#[test]
fn a_stored_claude_question_without_options_is_restored_but_not_asked_anew() {
    let claude = json!({"waitForAnswer":false,"questions":[{"header":"Choice","question":"Proceed?","multiSelect":false}]});
    assert!(to_canonical(AskUserVariant::Claude, &claude, "r".into(), None).is_err());
    let restored = restore_canonical(AskUserVariant::Claude, &claude, "r".into(), None)
        .expect("a question stored before options were required");
    assert_eq!(restored.questions[0].question, "Proceed?");
    assert!(restored.questions[0].options.is_empty());
    let codex = json!({"wait_for_answer":false,"questions":[{"id":"choice","header":"Choice","question":"Proceed?"}]});
    assert!(restore_canonical(AskUserVariant::Codex, &codex, "r".into(), None).is_err());
}
