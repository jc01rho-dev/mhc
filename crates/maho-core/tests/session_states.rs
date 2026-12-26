use std::collections::BTreeMap;

use maho_core::agent_session::describe_compaction_rejection;
use maho_core::engine_turn_hold::{HoldKind, INTERRUPTED_RUN_HOLD_KEY, SessionHold};
use maho_core::host_restart_continuation::{
    HOST_DRAIN_HOLD_KEY, RESTART_CONTINUATION_LIMIT, RestartHoldReason, RestartRelease,
    SESSION_CONTROL_DELIVERY_TYPE, engine_started_last_run, restart_hold_data, restart_release,
};
use maho_core::messages::{
    convert_to_llm, sanitize_legacy_wire_turn_id, tool_result_is_error, tool_result_value_is_error,
};
use maho_core::session_archived::{archived_flag_of, is_session_archived, set_session_archived};
use maho_core::session_manager::{NewSessionOptions, SessionManager};
use maho_core::session_settled::{
    NOT_SETTLED, SessionOperatingState, SessionSettled, ThreadSettledBy, parse_session_settled,
    read_session_settled, resolve_session_operating_state, set_session_settled, settled_fields,
    settled_state_of,
};
use maho_core::stop_resume_directive::STOP_RESUME_CUSTOM_TYPE;
use maho_ext_api::{AgentToolResult, CompactionRejectionCause};
use serde_json::{Value, json};

fn hold(kind: HoldKind, key: &str) -> SessionHold {
    SessionHold {
        kind,
        key: key.to_owned(),
        since: "2026-11-19T00:00:00.000Z".to_owned(),
        data: None,
        source_counts: BTreeMap::new(),
    }
}

#[test]
fn session_operating_state_transitions_between_active_held_settled_and_archived() {
    let mut manager = SessionManager::in_memory("/workspace", None, None);
    assert_eq!(
        manager.operating_state(false),
        SessionOperatingState::Active
    );
    assert_eq!(manager.operating_state(true), SessionOperatingState::Held);
    assert!(!is_session_archived(&manager));
    assert_eq!(read_session_settled(&manager), NOT_SETTLED);

    let settled_state = SessionSettled {
        settled: true,
        by: Some(ThreadSettledBy::PrMerged {
            pull_request_number: Some(42),
        }),
    };
    let settled_entry = set_session_settled(&mut manager, &settled_state);
    assert_eq!(
        settled_state_of(&settled_entry, manager.session_id()),
        Some(settled_state.clone())
    );
    assert_eq!(read_session_settled(&manager), settled_state);
    assert_eq!(
        settled_fields(&manager.get_settled()).settled_by,
        Some(ThreadSettledBy::PrMerged {
            pull_request_number: Some(42),
        })
    );
    assert_eq!(
        manager.operating_state(false),
        SessionOperatingState::Settled
    );
    assert_eq!(
        manager.operating_state(true),
        SessionOperatingState::Settled
    );

    let archived_entry = set_session_archived(&mut manager, true);
    assert_eq!(
        archived_flag_of(&archived_entry, manager.session_id()),
        Some(true)
    );
    assert!(is_session_archived(&manager));
    assert_eq!(
        manager.operating_state(false),
        SessionOperatingState::Archived
    );

    set_session_archived(&mut manager, false);
    assert_eq!(
        manager.operating_state(false),
        SessionOperatingState::Settled
    );
    set_session_settled(&mut manager, &NOT_SETTLED);
    assert_eq!(
        manager.operating_state(false),
        SessionOperatingState::Active
    );
    assert_eq!(
        resolve_session_operating_state(false, false, true).as_str(),
        "held"
    );
}

#[test]
fn archived_and_settled_markers_are_scoped_to_their_own_session_id_and_validated() {
    let mut manager = SessionManager::in_memory("/workspace", None, None);
    let source_id = manager.session_id().to_owned();
    let foreign_archived = manager.append_custom(
        "session_archived",
        Some(json!({ "archived": true, "sessionId": "foreign-session-id" })),
    );
    let foreign_settled = manager.append_custom(
        "session_settled",
        Some(
            json!({ "settled": true, "by": { "kind": "user" }, "sessionId": "foreign-session-id" }),
        ),
    );
    assert_eq!(archived_flag_of(&foreign_archived, &source_id), None);
    assert_eq!(settled_state_of(&foreign_settled, &source_id), None);
    assert!(!manager.is_archived());
    assert!(!manager.get_settled().settled);

    manager.set_archived(true);
    manager.set_settled(&SessionSettled {
        settled: true,
        by: Some(ThreadSettledBy::User),
    });
    assert!(manager.is_archived() && manager.get_settled().settled);

    let _new_file = manager.new_session(Some(NewSessionOptions {
        id: Some("019a0000-0000-7000-8000-000000000002".to_owned()),
        ..Default::default()
    }));
    assert!(!manager.is_archived());
    assert_eq!(manager.get_settled(), NOT_SETTLED);

    assert_eq!(
        parse_session_settled(&json!({
            "settled": true,
            "by": { "kind": "agent", "threadId": "  t-1 ", "threadTitle": " worker " }
        })),
        Ok(SessionSettled {
            settled: true,
            by: Some(ThreadSettledBy::Agent {
                thread_id: Some("t-1".to_owned()),
                thread_title: Some("worker".to_owned()),
            }),
        })
    );
    assert_eq!(
        parse_session_settled(
            &json!({ "settled": false, "by": { "kind": "inactivity", "days": 7 } })
        ),
        Ok(NOT_SETTLED)
    );
    assert!(parse_session_settled(&json!({ "settled": "yes" })).is_err());
    assert!(
        parse_session_settled(
            &json!({ "settled": true, "by": { "kind": "pr-merged", "pullRequestNumber": 0 } })
        )
        .is_err()
    );
}

#[test]
fn host_restart_continuation_resumes_engine_runs_and_stops_crash_loops() {
    let engine_branch = vec![
        json!({ "type": "custom", "customType": "engine-turn-start", "data": { "customType": "goal-continuation" } }),
        json!({ "type": "message", "message": { "role": "assistant", "stopReason": "toolUse" } }),
    ];
    assert!(engine_started_last_run(&engine_branch));
    assert_eq!(
        restart_release(
            &[
                hold(HoldKind::Unattended, HOST_DRAIN_HOLD_KEY),
                hold(HoldKind::SessionHold, INTERRUPTED_RUN_HOLD_KEY)
            ],
            &engine_branch
        ),
        Some(RestartRelease::Resume {
            interrupted_run: true
        })
    );

    let person_branch =
        vec![json!({ "type": "message", "message": { "role": "user", "content": "deploy" } })];
    assert!(!engine_started_last_run(&person_branch));
    // A crash records no drain hold: the person's run stays held for them (senpi#7768).
    assert_eq!(
        restart_release(
            &[hold(HoldKind::SessionHold, INTERRUPTED_RUN_HOLD_KEY)],
            &person_branch
        ),
        None
    );
    // The drain hold says the host changed over on purpose, so the same run continues (senpi#8500).
    assert_eq!(
        restart_release(
            &[
                hold(HoldKind::Unattended, HOST_DRAIN_HOLD_KEY),
                hold(HoldKind::SessionHold, INTERRUPTED_RUN_HOLD_KEY)
            ],
            &person_branch
        ),
        Some(RestartRelease::Resume {
            interrupted_run: true
        })
    );

    let no_progress = vec![
        json!({ "type": "custom", "customType": "engine-turn-start", "data": { "customType": "goal-continuation" } }),
        json!({ "type": "custom_message", "customType": STOP_RESUME_CUSTOM_TYPE, "details": { "resumeCause": "interrupted" } }),
    ];
    assert_eq!(
        restart_hold_data(true, &no_progress, false),
        Some(json!({ "reason": RestartHoldReason::RepeatedRestartNoProgress.as_str() }))
    );

    let mut limit_branch = vec![
        json!({ "type": "custom", "customType": "engine-turn-start", "data": { "customType": "goal-continuation" } }),
    ];
    for _ in 0..RESTART_CONTINUATION_LIMIT {
        limit_branch.push(json!({ "type": "custom_message", "customType": STOP_RESUME_CUSTOM_TYPE, "details": { "resumeCause": "interrupted" } }));
        limit_branch.push(
            json!({ "type": "message", "message": { "role": "assistant", "stopReason": "stop" } }),
        );
    }
    assert_eq!(
        restart_hold_data(true, &limit_branch, false),
        Some(json!({ "reason": RestartHoldReason::RepeatedRestartLimit.as_str() }))
    );
    limit_branch.insert(
        3,
        json!({ "type": "custom_message", "customType": SESSION_CONTROL_DELIVERY_TYPE, "details": { "delivery_id": "peer-1", "source": "session_control", "deliverAs": "followUp" } }),
    );
    assert_eq!(restart_hold_data(true, &limit_branch, false), None);
}

/// senpi test/suite/regressions/7449-restart-no-replay-provider-error.test.ts (ledger row 61): a run whose newest
/// model response ended in a provider error was not cut by the restart, so the restart holds it, naming why.
#[test]
fn a_run_that_ended_on_a_provider_error_stays_held_after_a_restart() {
    let rate_limited = json!({ "type": "message", "message": { "role": "assistant", "stopReason": "error", "errorMessage": "429 rate_limit_error" } });
    let engine = json!({ "type": "custom", "customType": "engine-turn-start", "data": { "customType": "goal-continuation" } });
    // Ended on its first request.
    let first_request = vec![engine.clone(), rate_limited.clone()];
    assert!(engine_started_last_run(&first_request));
    assert_eq!(
        restart_hold_data(true, &first_request, false),
        Some(json!({ "reason": RestartHoldReason::EndedOnProviderError.as_str() }))
    );
    assert_eq!(
        restart_release(
            &[
                hold(HoldKind::Unattended, HOST_DRAIN_HOLD_KEY),
                hold(HoldKind::SessionHold, INTERRUPTED_RUN_HOLD_KEY)
            ],
            &first_request
        ),
        Some(RestartRelease::Release {
            keys: vec![HOST_DRAIN_HOLD_KEY.to_owned()]
        })
    );
    // Ended on a request after a completed tool step.
    let after_tool = vec![
        engine.clone(),
        json!({ "type": "message", "message": { "role": "assistant", "stopReason": "toolUse" } }),
        json!({ "type": "message", "message": { "role": "toolResult", "toolName": "read", "content": [], "isError": false } }),
        rate_limited,
    ];
    assert_eq!(
        restart_hold_data(true, &after_tool, false),
        Some(json!({ "reason": RestartHoldReason::EndedOnProviderError.as_str() }))
    );
}

/// The same test's second half: a restart that genuinely cut the run still continues it - aborted by the host's
/// shutdown, or cut mid-tool after a 429 a retry already answered.
#[test]
fn a_run_the_restart_cut_still_continues() {
    let engine = json!({ "type": "custom", "customType": "engine-turn-start", "data": { "customType": "goal-continuation" } });
    let holds = [
        hold(HoldKind::Unattended, HOST_DRAIN_HOLD_KEY),
        hold(HoldKind::SessionHold, INTERRUPTED_RUN_HOLD_KEY),
    ];
    let aborted = vec![
        engine.clone(),
        json!({ "type": "message", "message": { "role": "assistant", "stopReason": "aborted" } }),
    ];
    assert_eq!(restart_hold_data(true, &aborted, false), None);
    assert_eq!(
        restart_release(&holds, &aborted),
        Some(RestartRelease::Resume {
            interrupted_run: true
        })
    );
    let cut_mid_tool = vec![
        engine,
        json!({ "type": "message", "message": { "role": "assistant", "stopReason": "error", "errorMessage": "429" } }),
        json!({ "type": "message", "message": { "role": "assistant", "stopReason": "toolUse" } }),
        json!({ "type": "message", "message": { "role": "toolResult", "toolName": "read", "content": [], "isError": false } }),
    ];
    assert_eq!(restart_hold_data(true, &cut_mid_tool, false), None);
    assert_eq!(
        restart_release(&holds, &cut_mid_tool),
        Some(RestartRelease::Resume {
            interrupted_run: true
        })
    );
}

/// senpi test/suite/regressions/7020-host-restart-resumes-engine-run.test.ts (ledger row 160, senpi#7768): a delivery
/// a person sent through session control starts a person's run, so a restart holds it for them; another agent's
/// delivery starts an engine run, which the restart continues.
#[test]
fn a_person_delivery_starts_a_run_the_restart_leaves_held() {
    let engine = json!({ "type": "custom", "customType": "engine-turn-start", "data": { "customType": "goal-continuation" } });
    let delivery = |sender: Value| {
        vec![
            engine.clone(),
            json!({ "type": "custom_message", "customType": SESSION_CONTROL_DELIVERY_TYPE, "details": { "delivery_id": "lead-1", "source": "session_control", "deliverAs": "followUp", "sender": sender } }),
        ]
    };
    let holds = [
        hold(HoldKind::Unattended, HOST_DRAIN_HOLD_KEY),
        hold(HoldKind::SessionHold, INTERRUPTED_RUN_HOLD_KEY),
    ];
    let crash = [hold(HoldKind::SessionHold, INTERRUPTED_RUN_HOLD_KEY)];
    for sender in [
        json!({ "kind": "command_line", "user": "owner" }),
        json!({ "kind": "external", "platform": "chat" }),
    ] {
        let branch = delivery(sender);
        assert!(!engine_started_last_run(&branch));
        // A crash cut it: the person's run waits for them.
        assert_eq!(restart_release(&crash, &branch), None);
        // A planned generation change cut it: the run continues on the successor (senpi#8500).
        assert_eq!(
            restart_release(&holds, &branch),
            Some(RestartRelease::Resume {
                interrupted_run: true
            })
        );
    }
    // A delivery another agent sent starts an engine run, continued as before.
    let peer = delivery(json!({ "kind": "agent", "session_id": "lead" }));
    assert!(engine_started_last_run(&peer));
    assert_eq!(
        restart_release(&holds, &peer),
        Some(RestartRelease::Resume {
            interrupted_run: true
        })
    );
}

/// senpi test/suite/regressions/8500-planned-handoff-continues-person-run.test.ts: a run a person-kind delivery (a
/// terminal command, or a client or connector sending for a person) started and cut by the host's own planned
/// generation change continues on the successor. The superseded generation's drain records that change as its
/// `host-drain` hold; a crash records nothing. A person's Stop, the provider-error rule and the continuation limit
/// still hold for planned continuations.
#[test]
fn a_planned_handoff_continues_a_person_run_where_a_crash_holds_it() {
    let delivery = |sender: Value| {
        vec![
            json!({ "type": "custom_message", "customType": SESSION_CONTROL_DELIVERY_TYPE, "details": { "delivery_id": "d-1", "source": "session_control", "deliverAs": "followUp", "sender": sender } }),
            json!({ "type": "message", "message": { "role": "assistant", "stopReason": "toolUse" } }),
        ]
    };
    let drain = hold(HoldKind::Unattended, HOST_DRAIN_HOLD_KEY);
    let interrupted = hold(HoldKind::SessionHold, INTERRUPTED_RUN_HOLD_KEY);
    let stop = hold(HoldKind::SessionHold, "session_hold:3");
    let planned = [drain.clone(), interrupted.clone()];
    let crash = [interrupted.clone()];

    for sender in [
        json!({ "kind": "command_line", "user": "owner" }),
        json!({ "kind": "external", "platform": "chat" }),
    ] {
        let branch = delivery(sender.clone());
        assert!(!engine_started_last_run(&branch));
        assert_eq!(
            restart_release(&planned, &branch),
            Some(RestartRelease::Resume {
                interrupted_run: true
            })
        );
        // No drain hold means a crash: the person's run waits for them.
        assert_eq!(restart_release(&crash, &branch), None);
        // A person's Stop beside the restart's holds releases only the drain hold.
        assert_eq!(
            restart_release(&[drain.clone(), interrupted.clone(), stop.clone()], &branch),
            Some(RestartRelease::Release {
                keys: vec![HOST_DRAIN_HOLD_KEY.to_owned()]
            })
        );
        // A run whose newest response had already failed at the provider stays held (senpi#7449).
        let failed = vec![
            branch[0].clone(),
            json!({ "type": "message", "message": { "role": "assistant", "stopReason": "error" } }),
        ];
        assert_eq!(
            restart_release(&planned, &failed),
            Some(RestartRelease::Release {
                keys: vec![HOST_DRAIN_HOLD_KEY.to_owned()]
            })
        );
        assert_eq!(
            restart_hold_data(true, &failed, true),
            Some(json!({ "reason": RestartHoldReason::EndedOnProviderError.as_str() }))
        );
        // Planned continuations stop at the limit without new input (senpi#7079).
        let mut limited = branch.clone();
        for _ in 0..RESTART_CONTINUATION_LIMIT {
            limited.push(json!({ "type": "custom_message", "customType": STOP_RESUME_CUSTOM_TYPE, "details": { "resumeCause": "interrupted" } }));
            limited.push(
                json!({ "type": "message", "message": { "role": "assistant", "stopReason": "toolUse" } }),
            );
        }
        assert_eq!(
            restart_release(&planned, &limited),
            Some(RestartRelease::Release {
                keys: vec![HOST_DRAIN_HOLD_KEY.to_owned()]
            })
        );
        assert_eq!(
            restart_hold_data(true, &limited, true),
            Some(json!({ "reason": RestartHoldReason::RepeatedRestartLimit.as_str() }))
        );
    }
    // A typed prompt under a planned change continues too.
    let typed = vec![
        json!({ "type": "message", "message": { "role": "user", "content": "go" } }),
        json!({ "type": "message", "message": { "role": "assistant", "stopReason": "toolUse" } }),
    ];
    assert_eq!(
        restart_release(&planned, &typed),
        Some(RestartRelease::Resume {
            interrupted_run: true
        })
    );
    // An engine-started run keeps continuing after a crash, as before (senpi#7020).
    let engine = vec![
        json!({ "type": "custom", "customType": "engine-turn-start", "data": { "customType": "goal-continuation" } }),
        json!({ "type": "message", "message": { "role": "assistant", "stopReason": "toolUse" } }),
    ];
    assert_eq!(
        restart_release(&crash, &engine),
        Some(RestartRelease::Resume {
            interrupted_run: true
        })
    );
}

#[test]
fn user_message_client_message_id_and_nested_is_error_and_legacy_turn_id_are_preserved() {
    let user = maho_ai::types::UserMessage {
        content: maho_ai::types::UserContent::Text("hello".to_owned()),
        timestamp: 123,
        client_message_id: Some("client-msg-77".to_owned()),
        client_turn_id: None,
        details: None,
        prompt_cache_breakpoint: None,
    };
    let serialized = serde_json::to_value(&user).expect("serialize user message");
    let converted = convert_to_llm(vec![
        serialized,
        json!({ "role": "custom", "customType": "note", "content": "projected", "display": true, "timestamp": 124, "clientMessageId": "client-msg-78" }),
    ]);
    assert_eq!(converted[0]["clientMessageId"], "client-msg-77");
    assert_eq!(converted[1]["clientMessageId"], "client-msg-78");

    let mut top_level_error = AgentToolResult::text("failed without throwing");
    top_level_error.is_error = Some(true);
    assert!(tool_result_is_error(&top_level_error));
    assert!(tool_result_value_is_error(
        &json!({ "content": [], "isError": true })
    ));
    assert!(tool_result_value_is_error(
        &json!({ "content": [], "details": { "isError": true } })
    ));
    assert!(!tool_result_value_is_error(
        &json!({ "content": [], "isError": false })
    ));

    let mut start_event: Value =
        json!({ "type": "agent_start", "runId": "r-1", "turnId": "t-legacy" });
    let mut settled_event: Value =
        json!({ "type": "agent_settled", "reason": "session_closed", "turnId": "t-legacy" });
    sanitize_legacy_wire_turn_id(&mut start_event);
    sanitize_legacy_wire_turn_id(&mut settled_event);
    assert!(start_event.get("turnId").is_none() && start_event["runId"] == "r-1");
    assert!(settled_event.get("turnId").is_none() && settled_event["reason"] == "session_closed");
    assert!(
        describe_compaction_rejection(CompactionRejectionCause::TransientFailure)
            .contains("transient provider error")
    );
}

/// senpi test/suite/regressions/issue-8959-restart-budget.test.ts (senpi#8959): a resume directive can be
/// persisted before the continuation does any work, so only a productive continuation is charged.
mod restart_budget_8959 {
    use super::*;

    fn killed_mid_run(run: impl FnOnce(&mut Vec<Value>), cut_tool: bool) -> Vec<Value> {
        let mut branch = vec![
            json!({ "type": "message", "message": { "role": "user", "content": "Original request", "timestamp": 1 } }),
            json!({ "type": "message", "message": { "role": "assistant", "stopReason": "stop" } }),
        ];
        run(&mut branch);
        branch.push(json!({ "type": "custom", "customType": "session-lifecycle", "data": { "runActive": true } }));
        if cut_tool {
            branch.push(json!({ "type": "message", "message": { "role": "assistant", "stopReason": "toolUse" } }));
        }
        branch
    }

    fn engine_started(branch: &mut Vec<Value>) {
        branch.push(json!({ "type": "custom", "customType": "engine-turn-start", "data": { "customType": "senpi-monitor:event" } }));
        branch.push(json!({ "type": "custom_message", "customType": "senpi-monitor:event", "content": "build finished", "display": false, "details": {} }));
    }

    fn interrupted(branch: &mut Vec<Value>) {
        branch.push(json!({ "type": "custom_message", "customType": STOP_RESUME_CUSTOM_TYPE, "content": "resume", "display": false, "details": { "resumeCause": "interrupted" } }));
    }

    fn assistant_answer(branch: &mut Vec<Value>, stop_reason: &str) {
        branch.push(json!({ "type": "message", "message": { "role": "assistant", "stopReason": stop_reason } }));
    }

    fn crash_holds() -> Vec<SessionHold> {
        vec![hold(HoldKind::SessionHold, INTERRUPTED_RUN_HOLD_KEY)]
    }

    #[test]
    fn continues_once_after_two_empty_attempts_and_a_single_productive_continuation() {
        let branch = killed_mid_run(
            |branch| {
                engine_started(branch);
                interrupted(branch);
                assistant_answer(branch, "aborted");
                interrupted(branch);
                branch.push(json!({ "type": "message", "message": { "role": "toolResult", "toolCallId": "cut", "toolName": "read", "content": [{ "type": "text", "text": "interrupted" }], "details": { "interrupted": true }, "isError": true, "timestamp": 2 } }));
                interrupted(branch);
                assistant_answer(branch, "stop");
                assistant_answer(branch, "stop");
            },
            true,
        );
        assert_eq!(restart_hold_data(true, &branch, false), None);
        assert_eq!(
            restart_release(&crash_holds(), &branch),
            Some(RestartRelease::Resume {
                interrupted_run: true
            })
        );
    }

    #[test]
    fn does_not_charge_an_earlier_empty_directive_for_work_done_by_a_later_engine_turn() {
        let branch = killed_mid_run(
            |branch| {
                engine_started(branch);
                interrupted(branch);
                engine_started(branch);
                assistant_answer(branch, "stop");
                interrupted(branch);
                assistant_answer(branch, "stop");
                interrupted(branch);
            },
            true,
        );
        assert_eq!(restart_hold_data(true, &branch, false), None);
        assert_eq!(
            restart_release(&crash_holds(), &branch),
            Some(RestartRelease::Resume {
                interrupted_run: true
            })
        );
    }

    #[test]
    fn still_stops_after_three_productive_continuations_even_with_empty_attempts_between_them() {
        let branch = killed_mid_run(
            |branch| {
                engine_started(branch);
                for _ in 0..RESTART_CONTINUATION_LIMIT {
                    interrupted(branch);
                    interrupted(branch);
                    assistant_answer(branch, "stop");
                }
            },
            true,
        );
        assert_eq!(
            restart_hold_data(true, &branch, false),
            Some(json!({ "reason": RestartHoldReason::RepeatedRestartLimit.as_str() }))
        );
        assert_eq!(restart_release(&crash_holds(), &branch), None);
    }

    #[test]
    fn holds_a_fresh_crash_without_progress() {
        let branch = killed_mid_run(
            |branch| {
                engine_started(branch);
                for _ in 0..RESTART_CONTINUATION_LIMIT {
                    interrupted(branch);
                }
            },
            false,
        );
        assert_eq!(
            restart_hold_data(true, &branch, false),
            Some(json!({ "reason": RestartHoldReason::RepeatedRestartNoProgress.as_str() }))
        );
        assert_eq!(restart_release(&crash_holds(), &branch), None);
    }
}
