use maho_codemode::tool::eval_request::*;
use maho_codemode::tool::types::*;
use serde_json::{Value, json};

#[test]
fn summary_rejects_non_strings() {
    for value in [Value::Null, json!(42), json!(true), json!({})] {
        assert!(normalize_eval_summary(&value).is_none());
    }
}
#[test]
fn summary_collapses_whitespace() {
    assert_eq!(
        normalize_eval_summary(&json!(" a\n\tb   c ")),
        Some("a b c".into())
    );
}
#[test]
fn summary_rejects_blank() {
    for value in ["", "  "] {
        assert!(normalize_eval_summary(&json!(value)).is_none());
    }
}
#[test]
fn summary_preserves_long_values() {
    let text = "s".repeat(300);
    assert_eq!(normalize_eval_summary(&json!(text)), Some(text));
}
#[test]
fn run_requires_summary() {
    assert!(parse_eval_request(&json!({"language":"js","code":"print(1)"})).is_err());
}
#[test]
fn run_rejects_invalid_summary() {
    for value in [json!(""), json!("   "), json!(42)] {
        assert!(
            parse_eval_request(&json!({"language":"js","code":"print(1)","summary":value}))
                .is_err()
        );
    }
}
#[test]
fn explicit_run_requires_summary() {
    assert!(
        parse_eval_request(&json!({"action":"run","language":"js","code":"print(1)"})).is_err()
    );
}
#[test]
fn control_ignores_summary() {
    assert_eq!(
        parse_eval_request(&json!({"action":"peek","cell_id":"c","summary":42})).unwrap(),
        EvalToolRequest::Peek {
            cell_id: "c".into()
        }
    );
    assert_eq!(
        parse_eval_request(&json!({"action":"stop","cell_id":"c"})).unwrap(),
        EvalToolRequest::Stop {
            cell_id: "c".into()
        }
    );
}
#[test]
fn legacy_title_dropped() {
    let EvalToolRequest::Run(input) = parse_eval_request(
        &json!({"language":"js","code":"print(1)","summary":"kept","title":"old"}),
    )
    .unwrap() else {
        panic!("expected run");
    };
    assert!(serde_json::to_value(input).unwrap().get("title").is_none());
}
#[test]
fn run_normalizes_summary() {
    let EvalToolRequest::Run(input) =
        parse_eval_request(&json!({"language":"js","code":"1+1","summary":" a\nb "})).unwrap()
    else {
        panic!("expected run");
    };
    assert_eq!(input.summary, "a b");
}
#[test]
fn control_requires_cell_id() {
    for action in ["peek", "stop"] {
        assert!(parse_eval_request(&json!({"action":action,"cell_id":""})).is_err());
    }
}
#[test]
fn list_needs_no_other_fields() {
    assert_eq!(
        parse_eval_request(&json!({"action":"list"})).unwrap(),
        EvalToolRequest::List
    );
}
#[test]
fn invalid_action_language_code_and_behavior_rejected() {
    for value in [
        json!(null),
        json!({"action":"bad"}),
        json!({"language":"bad"}),
        json!({"language":"js"}),
        json!({"language":"js","code":"x","summary":"s","on_timeout":"bad"}),
    ] {
        assert!(parse_eval_request(&value).is_err());
    }
}
#[test]
fn timeout_defaults_follow_mode_and_override() {
    let EvalToolRequest::Run(mut input) =
        parse_eval_request(&json!({"language":"js","code":"x","summary":"s"})).unwrap()
    else {
        panic!("expected run");
    };
    assert_eq!(eval_turn_hold(&input, "tui"), EvalTurnHold::Idle);
    assert_eq!(eval_turn_hold(&input, "print"), EvalTurnHold::Settle);
    assert_eq!(eval_turn_hold(&input, "json"), EvalTurnHold::Settle);
    input.on_timeout = Some(TimeoutBehavior::Detach);
    assert_eq!(eval_turn_hold(&input, "json"), EvalTurnHold::Idle);
    // senpi#9412: an interactive explicit "error" waits for the whole foreground window, not for the cell.
    input.on_timeout = Some(TimeoutBehavior::Error);
    assert_eq!(eval_turn_hold(&input, "tui"), EvalTurnHold::Window);
    assert_eq!(eval_turn_hold(&input, "print"), EvalTurnHold::Settle);
    assert_eq!(eval_turn_hold(&input, "json"), EvalTurnHold::Settle);
}
#[test]
fn ignores_wrong_optional_field_types() {
    let EvalToolRequest::Run(input) = parse_eval_request(
        &json!({"language":"js","code":"x","summary":"s","timeout":"5","reset":1}),
    )
    .unwrap() else {
        panic!("expected run");
    };
    assert!(input.timeout.is_none());
    assert!(input.reset.is_none());
}

#[test]
fn run_field_required_messages_and_validator_report_missing_fields_in_order() {
    use maho_codemode::tool::eval_argument_validator::{
        missing_run_field_errors, register_eval_argument_validator,
    };
    let schema = create_eval_input_schema(
        &maho_codemode::config::settings::Languages { js: true },
        &EvalDeadlineSeconds::default(),
    )
    .expect("schema");
    register_eval_argument_validator(&schema);
    let errors = missing_run_field_errors(&json!({"action":"run"}));
    let fields: Vec<&str> = errors
        .iter()
        .filter_map(|error| error.missing_property())
        .collect();
    assert_eq!(fields, vec!["language", "code", "summary"]);
    assert_eq!(
        errors[0].message.as_deref(),
        Some("eval run requires language: one of \"js\"")
    );
    assert_eq!(
        errors[1].message.as_deref(),
        Some("eval run requires code: the cell body to execute, verbatim")
    );
    assert_eq!(
        errors[2].message.as_deref(),
        Some(
            "eval run requires summary (one line in the user's language): what you are working on and for what purpose"
        )
    );
    assert!(missing_run_field_errors(&json!({"action":"list"})).is_empty());
    assert!(missing_run_field_errors(&json!({"action":"peek","cell_id":"c"})).is_empty());
}

// senpi#9334: cell_id addresses a cell for peek and stop; a run never reads it, so an empty one must not
// refuse the run.
#[test]
fn validator_runs_a_call_that_carries_an_empty_cell_id() {
    use maho_ai::utils::tool_argument_validator::get_tool_argument_validator;
    use maho_codemode::tool::eval_argument_validator::register_eval_argument_validator;
    let schema = create_eval_input_schema(
        &maho_codemode::config::settings::Languages { js: true },
        &EvalDeadlineSeconds::default(),
    )
    .expect("schema");
    register_eval_argument_validator(&schema);
    let validate = get_tool_argument_validator(&schema).expect("registered validator");
    for action in [json!({}), json!({"action":"run"})] {
        let mut args = json!({"language":"js","code":"JSON.parse(\"1\")","summary":"probe"});
        args.as_object_mut()
            .unwrap()
            .extend(action.as_object().unwrap().clone());
        args["cell_id"] = json!("");
        assert_eq!(validate(&args), Ok(()), "{args}");
    }
    // The shape seen in the field: every optional field filled, cell_id empty.
    assert!(
        validate(&json!({
            "code": "JSON.parse(\"1\")",
            "summary": "probe",
            "timeout": 300,
            "on_timeout": "error",
            "reset": false,
            "cell_id": "",
            "language": "js"
        }))
        .is_ok()
    );
    // peek and stop need the id, so an empty one is still refused there.
    for value in [
        json!({"action":"peek","cell_id":""}),
        json!({"action":"stop","cell_id":""}),
    ] {
        assert!(validate(&value).is_err(), "{value}");
    }
    // A dropped cell_id stands only for a run that validates; this one reports what the caller sent.
    let errors = validate(&json!({
        "language": "js",
        "code": "probe",
        "summary": "probe",
        "timeout": "abc",
        "cell_id": ""
    }))
    .expect_err("invalid timeout still fails");
    let paths: Vec<String> = errors
        .iter()
        .map(|error| {
            format!(
                "{}:{}:{}",
                error.instance_path,
                error.keyword,
                error.message.as_deref().unwrap_or_default()
            )
        })
        .collect();
    assert!(
        errors.iter().any(|error| error.instance_path == "/timeout"),
        "{paths:?}"
    );
    assert!(
        errors.iter().any(|error| error.instance_path == "/cell_id"),
        "the caller's own arguments are reported: {paths:?}"
    );
}
