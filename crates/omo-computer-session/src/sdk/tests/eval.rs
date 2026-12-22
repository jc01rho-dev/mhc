//! Port of `packages/omo-computer-tool/test/eval.test.ts`.

use std::sync::{Arc, Mutex, PoisonError};

use omo_computer_core::report::{Disposition, Retry};
use serde_json::{json, Value};

use super::receipt_value;
use crate::sdk::{
    create_computer_sdk, create_computer_tools, ClickButton, ClickStepParams, ComputerStep,
    ComputerTools, EngineFailure, FakeEngine, SessionOptions,
};

struct FixtureEngine {
    sent: Arc<Mutex<Vec<String>>>,
}

impl FakeEngine for FixtureEngine {
    fn backend(&self) -> &str {
        "fake"
    }

    fn request(&self, step: &ComputerStep) -> Result<Value, EngineFailure> {
        match step {
            ComputerStep::Displays { .. } => Ok(json!([])),
            ComputerStep::TypeText { params } => {
                let mut sent = self.sent.lock().unwrap_or_else(PoisonError::into_inner);
                sent.push(format!("{}:{}", params.target, params.text));
                Ok(receipt_value(&format!("a{}", sent.len())))
            }
            ComputerStep::Click { params } => {
                let mut sent = self.sent.lock().unwrap_or_else(PoisonError::into_inner);
                sent.push(format!("{}:{}", params.target, params.count.unwrap_or(1)));
                Ok(receipt_value(&format!("a{}", sent.len())))
            }
            other => Err(EngineFailure::new("TypeError", other.method())),
        }
    }
}

fn fixture() -> (ComputerTools<FixtureEngine>, Arc<Mutex<Vec<String>>>) {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let tools = create_computer_tools(
        FixtureEngine {
            sent: Arc::clone(&sent),
        },
        SessionOptions::default(),
    )
    .expect("tools");
    (tools, sent)
}

fn sent_lines(sent: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    sent.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

fn input() -> Value {
    json!({ "method": "typeText", "args": ["101", "first"] })
}

const TEXT: &str = "literal ${x} ' ` ; return 7";

#[test]
fn a_window_chain_sends_text_as_data_and_retains_the_action_report() {
    let (tools, sent) = fixture();
    let result = tools
        .computer(
            "cell-1",
            &json!({
                "action": "call",
                "chain": [
                    { "method": "window", "args": ["101"] },
                    { "method": "type", "args": [TEXT] },
                ],
            }),
        )
        .expect("computer call");
    assert_eq!(sent_lines(&sent), vec![format!("101:{TEXT}")]);
    assert_eq!(result.tool_call_id, "cell-1");
    assert_eq!(result.audit_ids, vec!["a1".to_owned()]);
    let report = result.report.expect("report");
    assert_eq!(report.disposition(), Disposition::DELIVERED_UNVERIFIED);
    assert_eq!(report.disposition().retry(), Retry::Unsafe);
}

#[test]
fn a_trailing_read_keeps_the_last_action_report_and_returns_the_read_value() {
    let (tools, _) = fixture();
    let result = tools
        .computer(
            "cell-2",
            &json!({
                "action": "call",
                "chain": [input(), { "method": "displays" }],
            }),
        )
        .expect("computer call");
    assert_eq!(result.value, json!([]));
    assert_eq!(result.audit_ids, vec!["a1".to_owned()]);
    let expected_audit_ids = ["a1".to_owned()];
    assert_eq!(
        result.report.expect("report").audit_ids(),
        expected_audit_ids.as_slice()
    );
}

#[test]
fn a_batch_interprets_actions_in_order_with_one_tool_call_id_and_all_receipts() {
    let (tools, sent) = fixture();
    let result = tools
        .computer_actions(
            "batch-1",
            &json!({
                "action": "batch",
                "target": "101",
                "actions": [
                    { "action": "double_click", "x": 10, "y": 12 },
                    { "action": "type", "text": TEXT },
                ],
            }),
        )
        .expect("computer_actions call");
    assert_eq!(
        sent_lines(&sent),
        vec!["101:2".to_owned(), format!("101:{TEXT}")]
    );
    assert_eq!(result.tool_call_id, "batch-1");
    assert_eq!(result.audit_ids, vec!["a1".to_owned(), "a2".to_owned()]);
    assert_eq!(result.reports.len(), 2);
    let expected_first = ["a1".to_owned()];
    let expected_second = ["a2".to_owned()];
    assert_eq!(result.reports[0].audit_ids(), expected_first.as_slice());
    assert_eq!(result.reports[1].audit_ids(), expected_second.as_slice());
}

#[test]
fn invalid_calls_refuse_the_entire_chain_before_input() {
    let cases = [
        json!({ "action": "run", "code": "return 1" }),
        json!({ "action": "call", "chain": [input()], "code": "return 1" }),
        json!({ "action": "call", "chain": [] }),
        json!({
            "action": "call",
            "chain": [input(), { "method": "constructor" }],
        }),
        json!({
            "action": "call",
            "chain": [input(), { "method": "control.grant" }],
        }),
        json!({
            "action": "call",
            "chain": [input(), { "method": "$/test.advanceClock" }],
        }),
        json!({
            "action": "call",
            "chain": [input(), { "method": "click", "args": ["101", 3] }],
        }),
        json!({
            "action": "call",
            "chain": [input(), { "method": "typeText", "args": ["101", {}] }],
        }),
    ];
    for case in cases {
        let (tools, sent) = fixture();
        let error = tools
            .computer("bad", &case)
            .expect_err("invalid call refused");
        assert_eq!(error.code, "COMPUTER_INVALID_ARGUMENTS", "{case}");
        assert!(sent_lines(&sent).is_empty(), "{case}");
    }
}

#[test]
fn invalid_batch_tails_prevent_earlier_sends() {
    let tails = [
        json!({ "action": "batch", "actions": [] }),
        json!({ "action": "run" }),
    ];
    for tail in tails {
        let (tools, sent) = fixture();
        let bad = json!({
            "action": "batch",
            "actions": [{ "action": "type", "text": TEXT }, tail],
        });
        let error = tools
            .computer_actions("bad", &bad)
            .expect_err("invalid batch refused");
        assert_eq!(error.code, "COMPUTER_INVALID_ARGUMENTS", "{bad}");
        assert!(sent_lines(&sent).is_empty(), "{bad}");
    }
}

#[test]
fn a_non_finite_batch_click_is_refused_before_input() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let sdk = create_computer_sdk(
        FixtureEngine {
            sent: Arc::clone(&sent),
        },
        SessionOptions::default(),
    )
    .expect("sdk");
    let steps = [ComputerStep::Click {
        params: ClickStepParams {
            target: "101".to_owned(),
            x: 1.0,
            y: f64::NAN,
            count: Some(1),
            button: Some(ClickButton::Left),
        },
    }];
    let error = sdk.batch("bad", &steps).expect_err("NaN click refused");
    assert_eq!(error.code, "COMPUTER_INVALID_ARGUMENTS");
    assert!(sent_lines(&sent).is_empty());
}

#[test]
fn the_argument_limit_counts_utf8_bytes_before_dispatch() {
    let (tools, sent) = fixture();
    let text = "界".repeat(350_000);
    let error = tools
        .computer_actions("big", &json!({ "action": "type", "text": text }))
        .expect_err("oversized arguments");
    assert_eq!(error.code, "COMPUTER_ARGUMENTS_TOO_LARGE");
    assert!(sent_lines(&sent).is_empty());
}

struct LargeReadEngine;

impl FakeEngine for LargeReadEngine {
    fn backend(&self) -> &str {
        "fake"
    }

    fn request(&self, step: &ComputerStep) -> Result<Value, EngineFailure> {
        match step {
            ComputerStep::Displays { .. } => {
                let id = "x".repeat(8 * 1024 * 1024);
                Ok(json!([{
                    "id": id,
                    "bounds": { "x": 0, "y": 0, "width": 1, "height": 1 },
                    "scale": 1,
                    "primary": true,
                }]))
            }
            _ => Ok(receipt_value("sent")),
        }
    }
}

#[test]
fn a_large_read_cannot_hide_evidence_that_the_preceding_input_was_sent() {
    let tools = create_computer_tools(LargeReadEngine, SessionOptions::default()).expect("tools");
    let error = tools
        .computer(
            "large",
            &json!({
                "action": "call",
                "chain": [input(), { "method": "displays" }],
            }),
        )
        .expect_err("oversized result");
    assert_eq!(error.code, "COMPUTER_RESULT_TOO_LARGE");
    assert_eq!(error.tool_call_id(), Some("large"));
    let expected_audit_ids = ["sent".to_owned()];
    assert_eq!(error.audit_ids(), expected_audit_ids.as_slice());
}
