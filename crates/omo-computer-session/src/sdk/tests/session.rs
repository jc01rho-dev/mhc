//! Port of `packages/omo-computer-sdk/test/session.test.ts`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};

use omo_computer_core::report::Effect;
use serde_json::{json, Value};

use super::{noop_receipt, noop_receipt_value, receipt, receipt_value, type_step, CallbackEngine};
use crate::sdk::{
    create_computer_sdk, CellStop, ComputerStep, EmptyStepParams, EngineFailure, SessionOptions,
    TypeTextStepParams,
};

#[test]
fn concurrent_calls_own_their_reports_and_audit_ids_even_when_replies_interleave() {
    let barrier = Arc::new(Barrier::new(2));
    let engine = CallbackEngine::fake({
        let barrier = Arc::clone(&barrier);
        move |step: &ComputerStep| -> Result<Value, EngineFailure> {
            barrier.wait();
            match step {
                ComputerStep::TypeText { params } => Ok(receipt_value(&params.text)),
                other => Err(EngineFailure::new("TypeError", other.method())),
            }
        }
    });
    let sdk = Arc::new(create_computer_sdk(engine, SessionOptions::default()).expect("sdk"));
    let spawn = |id: &str| {
        let sdk = Arc::clone(&sdk);
        let id = id.to_owned();
        std::thread::spawn(move || {
            let steps = [
                ComputerStep::TypeText {
                    params: TypeTextStepParams {
                        target: "101".to_owned(),
                        text: format!("{id}1"),
                    },
                },
                ComputerStep::TypeText {
                    params: TypeTextStepParams {
                        target: "101".to_owned(),
                        text: format!("{id}2"),
                    },
                },
            ];
            sdk.chain(&id, &steps).expect("chain")
        })
    };
    let left = spawn("A");
    let right = spawn("B");
    let left = left.join().expect("left thread");
    let right = right.join().expect("right thread");
    assert_eq!(left.tool_call_id, "A");
    assert_eq!(left.audit_ids, vec!["A1".to_owned(), "A2".to_owned()]);
    let expected = receipt("A2");
    assert_eq!(left.report.as_deref(), Some(&expected));
    assert_eq!(right.tool_call_id, "B");
    assert_eq!(right.audit_ids, vec!["B1".to_owned(), "B2".to_owned()]);
    assert_eq!(right.reports, vec![receipt("B1"), receipt("B2")]);
}

#[test]
fn a_failed_step_preserves_earlier_evidence_and_never_sends_the_tail() {
    let sent = Arc::new(AtomicUsize::new(0));
    let sdk = create_computer_sdk(
        CallbackEngine::fake({
            let sent = Arc::clone(&sent);
            move |_step: &ComputerStep| -> Result<Value, EngineFailure> {
                let count = sent.fetch_add(1, Ordering::SeqCst) + 1;
                if count == 2 {
                    return Err(EngineFailure::new("RangeError", "fixture refusal"));
                }
                Ok(receipt_value("a"))
            }
        }),
        SessionOptions::default(),
    )
    .expect("sdk");
    let error = sdk
        .chain(
            "partial",
            &[type_step("hello"), type_step("hello"), type_step("hello")],
        )
        .expect_err("failed step");
    assert_eq!(error.code, "COMPUTER_STEP_FAILED");
    assert_eq!(error.message, "RangeError at step 2");
    assert_eq!(error.step(), Some(2));
    assert_eq!(error.tool_call_id(), Some("partial"));
    let expected_audit_ids = ["a".to_owned()];
    assert_eq!(error.audit_ids(), expected_audit_ids.as_slice());
    let expected_reports = [receipt("a")];
    assert_eq!(error.reports(), expected_reports.as_slice());
    let report = receipt("a");
    assert_eq!(error.report(), Some(&report));
    let cause = error.cause().cloned().expect("cause");
    assert_eq!(cause, EngineFailure::new("RangeError", "fixture refusal"));
    assert_eq!(sent.load(Ordering::SeqCst), 2);
}

#[test]
fn the_cell_stops_at_the_first_step_whose_effect_did_not_hold_and_refunds_the_unsent_tail() {
    let sent = Arc::new(AtomicUsize::new(0));
    let sdk = create_computer_sdk(
        CallbackEngine::fake({
            let sent = Arc::clone(&sent);
            move |_step: &ComputerStep| -> Result<Value, EngineFailure> {
                let count = sent.fetch_add(1, Ordering::SeqCst) + 1;
                if count == 2 {
                    Ok(noop_receipt_value("b"))
                } else {
                    Ok(receipt_value(&count.to_string()))
                }
            }
        }),
        SessionOptions {
            call_budget: 4,
            ..SessionOptions::default()
        },
    )
    .expect("sdk");
    let stop = CellStop {
        step: 2,
        effect: Effect::SuspectedNoop,
    };
    let outcome = sdk
        .batch(
            "stop",
            &[type_step("hello"), type_step("hello"), type_step("hello")],
        )
        .expect("stopped batch");
    assert_eq!(outcome.stop, Some(stop));
    assert_eq!(
        outcome.value,
        vec![receipt_value("1"), noop_receipt_value("b")]
    );
    let expected_report = noop_receipt("b");
    assert_eq!(outcome.report.as_deref(), Some(&expected_report));
    assert_eq!(outcome.audit_ids, vec!["1".to_owned(), "b".to_owned()]);
    assert_eq!(sent.load(Ordering::SeqCst), 2);
    let tail = sdk
        .chain("tail", &[type_step("hello"), type_step("hello")])
        .expect("tail fits the refunded budget");
    assert_eq!(tail.stop, None);
}

#[test]
fn the_session_budget_refuses_a_whole_oversized_chain_without_spending_it() {
    let sent = Arc::new(AtomicUsize::new(0));
    let sdk = create_computer_sdk(
        CallbackEngine::fake({
            let sent = Arc::clone(&sent);
            move |_step: &ComputerStep| -> Result<Value, EngineFailure> {
                let count = sent.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(receipt_value(&count.to_string()))
            }
        }),
        SessionOptions {
            call_budget: 1,
            ..SessionOptions::default()
        },
    )
    .expect("sdk");
    let error = sdk
        .chain("two", &[type_step("hello"), type_step("hello")])
        .expect_err("oversized chain");
    assert_eq!(error.code, "COMPUTER_CALL_BUDGET_EXCEEDED");
    assert_eq!(error.tool_call_id(), Some("two"));
    let one = sdk.chain("one", &[type_step("hello")]).expect("one call");
    assert_eq!(one.audit_ids, vec!["1".to_owned()]);
    let error = sdk
        .chain("extra", &[type_step("hello")])
        .expect_err("spent budget");
    assert_eq!(error.code, "COMPUTER_CALL_BUDGET_EXCEEDED");
    assert_eq!(sent.load(Ordering::SeqCst), 1);
}

#[test]
fn a_non_fake_backend_cannot_start_a_session_even_from_untyped_callers() {
    let engine = CallbackEngine::with_backend(
        "x11",
        |_step: &ComputerStep| -> Result<Value, EngineFailure> { Ok(Value::Null) },
    );
    let error = create_computer_sdk(engine, SessionOptions::default())
        .err()
        .expect("non-fake backend refused");
    assert_eq!(error.code, "COMPUTER_INVALID_ARGUMENTS");
    assert!(error.message.contains("fake"), "{}", error.message);
}

#[test]
fn batch_results_retain_method_specific_types_and_snapshot_the_validated_tail() {
    let sdk = create_computer_sdk(
        CallbackEngine::fake(|step: &ComputerStep| -> Result<Value, EngineFailure> {
            match step {
                ComputerStep::Displays { .. } => Ok(json!([])),
                ComputerStep::TypeText { params } => Ok(receipt_value(&params.text)),
                other => Err(EngineFailure::new("TypeError", other.method())),
            }
        }),
        SessionOptions::default(),
    )
    .expect("sdk");
    let mut params = TypeTextStepParams {
        target: "101".to_owned(),
        text: "original".to_owned(),
    };
    let steps = [
        ComputerStep::Displays {
            params: EmptyStepParams {},
        },
        ComputerStep::TypeText {
            params: params.clone(),
        },
    ];
    let outcome = sdk.batch("snapshot", &steps).expect("batch");
    params.text = "changed".to_owned();
    assert_eq!(outcome.value.len(), 2);
    assert_eq!(outcome.value[0], json!([]));
    assert_eq!(outcome.value[1]["auditIds"], json!(["original"]));
    let expected_audit_ids = ["original".to_owned()];
    assert_eq!(
        outcome.report.expect("report").audit_ids(),
        expected_audit_ids.as_slice()
    );
}

#[test]
fn read_only_sessions_classify_the_whole_chain_before_the_first_read() {
    let sent = Arc::new(AtomicUsize::new(0));
    let sdk = create_computer_sdk(
        CallbackEngine::fake({
            let sent = Arc::clone(&sent);
            move |_step: &ComputerStep| -> Result<Value, EngineFailure> {
                let count = sent.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(receipt_value(&count.to_string()))
            }
        }),
        SessionOptions {
            read_only: true,
            ..SessionOptions::default()
        },
    )
    .expect("sdk");
    let steps = [
        ComputerStep::Displays {
            params: EmptyStepParams {},
        },
        type_step("hello"),
    ];
    let error = sdk
        .chain("mixed", &steps)
        .expect_err("read-only refuses exec");
    assert_eq!(error.code, "COMPUTER_INVALID_ARGUMENTS");
    assert_eq!(sent.load(Ordering::SeqCst), 0);
}
