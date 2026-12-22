use std::sync::atomic::Ordering;
use std::sync::Arc;

use omo_computer_core::backend::Backend;
use omo_computer_core::report::Effect;
use omo_computer_core::results::ExecReply;
use serde_json::json;

use super::{click, params, Probe, Run};
use crate::audit::gc::SweepTrigger;
use crate::batch::{self, BatchStep, StepOutcome};
use crate::sdk::CellStop;
use crate::POINT_REQUIRED;

const SKIP: &str = "Skipped: an earlier action in this batch failed.";

#[test]
fn batch_halts_with_skip_text_and_one_frame() {
    let run = Run::new();
    let backend = Probe::new(
        run.fake(),
        Box::new(|inner, input, route| inner.post_input(input, route)),
    );
    let captures = Arc::clone(&backend.captures);
    let mut session = run.session(Box::new(backend));
    let opened_with = captures.load(Ordering::SeqCst);
    let steps = vec![
        BatchStep::Click(Box::new(click("b-1"))),
        BatchStep::Click(Box::new(params(
            json!({ "target": "101", "callId": "b-2" }),
        ))),
        BatchStep::TypeText(params(json!({ "target": "101", "text": "never typed" }))),
        BatchStep::Click(Box::new(click("b-4"))),
    ];
    let outcome = batch::run(&mut session, steps, SKIP);
    assert_eq!(outcome.steps.len(), 4);
    assert!(
        matches!(outcome.steps[0], StepOutcome::Done(_)),
        "{:?}",
        outcome.steps[0]
    );
    assert!(
        matches!(&outcome.steps[1], StepOutcome::Failed(refused) if refused.refusal == POINT_REQUIRED),
        "{:?}",
        outcome.steps[1]
    );
    for step in &outcome.steps[2..] {
        assert_eq!(
            step,
            &StepOutcome::Skipped {
                text: SKIP.to_owned()
            },
            "verbatim skip text"
        );
    }
    assert!(outcome.final_frame.is_ok(), "{:?}", outcome.final_frame);
    assert_eq!(
        captures.load(Ordering::SeqCst) - opened_with,
        1,
        "exactly one appended final frame"
    );
    assert_eq!(
        run.sink.len(),
        3,
        "only step 1 sent input: {:?}",
        run.sink.lines()
    );
    assert_eq!(outcome.stop, None);
}

fn report(effect: &str, extra: serde_json::Value) -> ExecReply {
    let mut report = json!({
        "disposition": { "delivery": "delivered_unverified", "retry": "unsafe" },
        "effect": effect,
        "route": "background_window",
        "evidence": [],
        "observation": { "untrustedText": true },
    });
    if let (Some(base), Some(extra)) = (report.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            base.insert(key.clone(), value.clone());
        }
    }
    ExecReply(Some(
        serde_json::from_value(report).expect("a valid action report"),
    ))
}

#[test]
fn a_reply_whose_effect_did_not_hold_stops_the_cell() {
    let held = [
        report("unverifiable", json!({})),
        report("no_change", json!({})),
    ];
    for reply in &held {
        assert_eq!(batch::stops_cell(reply), None);
    }
    assert_eq!(batch::stops_cell(&ExecReply(None)), None);
    let partial = report("partial", json!({ "delivered": { "count": 1, "of": 2 } }));
    assert_eq!(batch::stops_cell(&partial), Some(Effect::Partial));
    assert_eq!(
        batch::stop_at(1, &partial),
        Some(CellStop {
            step: 2,
            effect: Effect::Partial,
        })
    );
    assert_eq!(batch::stop_at(0, &held[0]), None);
    let noop = report("suspected_noop", json!({}));
    assert_eq!(batch::stops_cell(&noop), Some(Effect::SuspectedNoop));
    assert_eq!(
        batch::stop_at(0, &noop),
        Some(CellStop {
            step: 1,
            effect: Effect::SuspectedNoop,
        })
    );
    let refused = ExecReply(Some(
        serde_json::from_value(json!({
            "disposition": { "delivery": "not_delivered", "retry": "safe" },
            "effect": "refused",
            "route": "background_window",
            "evidence": [],
            "observation": { "untrustedText": true },
        }))
        .expect("a valid refused report"),
    ));
    assert_eq!(batch::stops_cell(&refused), Some(Effect::Refused));
}

#[test]
fn batch_halts_on_non_holding_effect_and_skips_later_steps() {
    for (non_holding, expected) in [
        (
            report("partial", json!({ "delivered": { "count": 1, "of": 2 } })),
            Effect::Partial,
        ),
        (report("suspected_noop", json!({})), Effect::SuspectedNoop),
        (
            ExecReply(Some(
                serde_json::from_value(json!({
                    "disposition": { "delivery": "not_delivered", "retry": "safe" },
                    "effect": "refused",
                    "route": "background_window",
                    "evidence": [],
                    "observation": { "untrustedText": true },
                }))
                .expect("a valid refused report"),
            )),
            Effect::Refused,
        ),
    ] {
        let steps = vec![
            BatchStep::Click(Box::new(click("nh-1"))),
            BatchStep::Click(Box::new(click("nh-2"))),
            BatchStep::TypeText(params(json!({ "target": "101", "text": "never" }))),
            BatchStep::Click(Box::new(click("nh-4"))),
        ];
        let mut executed = 0usize;
        let (outcomes, stop) = batch::run_steps(steps, SKIP, |_step| {
            executed += 1;
            match executed {
                1 => Ok(report("unverifiable", json!({}))),
                2 => Ok(non_holding.clone()),
                other => panic!("later step {other} must not execute after non-holding effect"),
            }
        });
        assert_eq!(executed, 2);
        assert_eq!(outcomes.len(), 4);
        assert!(matches!(outcomes[0], StepOutcome::Done(_)));
        assert!(matches!(outcomes[1], StepOutcome::Done(_)));
        for skipped in &outcomes[2..] {
            assert_eq!(
                skipped,
                &StepOutcome::Skipped {
                    text: SKIP.to_owned()
                }
            );
        }
        assert_eq!(
            stop,
            Some(CellStop {
                step: 2,
                effect: expected,
            })
        );
    }
}

#[test]
fn session_open_and_idle_exit_sweep_the_artifact_dir() {
    let run = Run::new();
    let mut session = run.session(Box::new(run.fake()));
    session.close();
    let triggers: Vec<SweepTrigger> = session
        .artifacts()
        .expect("an engine session keeps artifacts")
        .sweeps()
        .iter()
        .map(|sweep| sweep.trigger)
        .collect();
    assert_eq!(triggers, vec![SweepTrigger::Open, SweepTrigger::IdleExit]);
}
