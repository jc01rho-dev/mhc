//! Wire coverage for the `RpcSessionState` projection (`buildRpcSessionState`), consumed by
//! lane 35's `RemoteSessionState::from_rpc`. `ordered` stays routed to the core owner: the
//! session exposes no public queued-input-order accessor.

use maho_core::{
    model_runtime::{CreateModelRuntimeOptions, ModelRuntime},
    sdk::{CreateAgentSessionOptions, NoToolsMode, create_agent_session},
    session_manager::SessionManager,
    settings_manager::{InMemorySettingsStorage, SettingsManager},
};
use maho_rpc::{
    connection_handler::{
        build_rpc_session_state, build_rpc_session_state_with_dialogs, handle_input_line,
        handle_session_command,
    },
    rpc_types::{RpcCommand, RpcResponseResult},
    session_attribution::SessionActivityRegistry,
    session_registry::{OpenAdmission, RpcSessionLaunchProfile, RpcSessionRegistry},
};
use serde_json::json;

async fn session_in(temp: &tempfile::TempDir) -> maho_core::agent_session::AgentSession {
    session_with_settings(
        temp,
        SettingsManager::from_storage(Box::new(InMemorySettingsStorage::default()), false),
    )
    .await
}

async fn session_with_settings(
    temp: &tempfile::TempDir,
    settings: SettingsManager,
) -> maho_core::agent_session::AgentSession {
    let cwd = temp.path().to_string_lossy().into_owned();
    let provider =
        maho_ai::providers::faux::faux_provider(Default::default()).expect("valid faux provider");
    let model = provider
        .get_model(Some("faux-1"))
        .expect("the faux provider registers faux-1");
    let runtime = ModelRuntime::create_sync(CreateModelRuntimeOptions {
        models_path: Some(temp.path().join("models.json")),
        auth_path: Some(temp.path().join("auth.json")),
        providers: Some(vec![provider.provider]),
        ..Default::default()
    })
    .expect("valid model runtime");
    create_agent_session(CreateAgentSessionOptions {
        cwd: Some(cwd.clone()),
        agent_dir: Some(cwd.clone()),
        model_runtime: Some(runtime),
        model: Some(model),
        session_manager: Some(SessionManager::in_memory(&cwd, None, None)),
        settings_manager: Some(settings),
        no_tools: Some(NoToolsMode::All),
        auto_title_sessions: Some(false),
        ..Default::default()
    })
    .await
    .expect("the session is created")
    .session
}

#[tokio::test]
async fn state_reads_the_project_trust_store_not_a_cached_setting() {
    let temp = tempfile::tempdir().unwrap();
    let session = session_in(&temp).await;
    assert_eq!(
        build_rpc_session_state(&session, None)["projectTrusted"],
        json!(false)
    );
    maho_core::ProjectTrustStore::new(&session.agent_dir())
        .set(&session.cwd(), Some(true))
        .unwrap();
    assert_eq!(
        build_rpc_session_state(&session, None)["projectTrusted"],
        json!(true)
    );
    maho_core::ProjectTrustStore::new(&session.agent_dir())
        .set(&session.cwd(), Some(false))
        .unwrap();
    assert_eq!(
        build_rpc_session_state(&session, None)["projectTrusted"],
        json!(false)
    );
    session.dispose().await;
}

#[tokio::test]
async fn state_publishes_the_session_manager_usage_totals() {
    let temp = tempfile::tempdir().unwrap();
    let session = session_in(&temp).await;
    assert_eq!(
        build_rpc_session_state(&session, None)["usageTotals"],
        json!({"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"cost":0.0})
    );
    session.with_session_manager_mut(|manager| {
        manager.append_message(json!({
            "role":"assistant",
            "content":"hi",
            "usage":{"input":6,"output":5,"cacheRead":2,"cacheWrite":2,"cost":{"total":0.25}}
        }));
    });
    assert_eq!(
        build_rpc_session_state(&session, None)["usageTotals"],
        json!({"input":6,"output":5,"cacheRead":2,"cacheWrite":2,"cost":0.25,"latestCacheHitRate":20.0})
    );
    session.dispose().await;
}

#[tokio::test]
async fn state_publishes_the_queued_input_order() {
    let temp = tempfile::tempdir().unwrap();
    let session = session_in(&temp).await;
    assert_eq!(
        build_rpc_session_state(&session, None)["ordered"],
        json!([])
    );
    session
        .steer("queued", None, Default::default())
        .await
        .unwrap();
    let ordered = &build_rpc_session_state(&session, None)["ordered"];
    assert_eq!(ordered[0]["text"], "queued");
    assert_eq!(ordered[0]["mode"], "steer");
    assert!(ordered[0]["enqueueOrder"].is_number());
    session.dispose().await;
}

#[tokio::test]
async fn native_session_dispatch_get_state_correlates_and_reports_real_state() {
    let temp = tempfile::tempdir().unwrap();
    let session = session_in(&temp).await;
    let cwd = session.cwd();

    let wire_res = handle_input_line(
        &session,
        r#"{"id":"state-1","sessionId":"sess-1","type":"get_state"}"#,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(wire_res.ends_with('\n'));
    let wire_json: serde_json::Value = serde_json::from_str(&wire_res).unwrap();
    assert_eq!(wire_json["type"], "response");
    assert_eq!(wire_json["id"], "state-1");
    assert_eq!(wire_json["sessionId"], "sess-1");
    assert_eq!(wire_json["command"], "get_state");
    assert_eq!(wire_json["success"], true);
    assert_eq!(wire_json["data"]["isStreaming"], json!(false));
    assert_eq!(wire_json["data"]["isCompacting"], json!(false));
    assert_eq!(wire_json["data"]["isBashRunning"], json!(false));
    assert_eq!(wire_json["data"]["retryAttempt"], json!(0));
    assert_eq!(wire_json["data"]["cwd"], json!(cwd));
    assert_eq!(wire_json["data"]["projectTrusted"], json!(false));
    assert_eq!(wire_json["data"]["pendingModelSwitch"], json!(null));
    assert_eq!(
        wire_json["data"]["sessionModelThinkingLevels"],
        json!({"faux/faux-1":"off"})
    );
    assert!(wire_json["data"].get("currentTurnId").is_none());
    assert_eq!(
        wire_json["data"]["lifecycle"]["state"],
        session.lifecycle_snapshot()["state"]
    );
    assert!(wire_json["data"]["lifecycle"]["observedAt"].is_string());

    let command: RpcCommand =
        serde_json::from_value(json!({"id":"state-2","type":"get_state"})).unwrap();
    let response = handle_session_command(&session, &command).await.unwrap();
    let res_val = serde_json::to_value(&response).unwrap();
    assert_eq!(res_val["id"], "state-2");
    assert_eq!(res_val["command"], "get_state");
    assert_eq!(res_val["success"], true);
    assert_eq!(res_val["data"]["isStreaming"], json!(false));
    assert_eq!(res_val["data"]["isCompacting"], json!(false));

    session.dispose().await;
}

#[tokio::test]
async fn registered_session_dispatch_get_state_correlates_and_preserves_runtime_state() {
    let temp = tempfile::tempdir().unwrap();
    let session = session_in(&temp).await;
    let cwd = session.cwd();
    let models = session.model_registry().clone();
    let services = maho_core::agent_session_services::AgentSessionServices {
        cwd: cwd.clone(),
        agent_dir: session.agent_dir(),
        auth_storage: std::sync::Arc::clone(&models.auth_storage),
        model_registry: models,
        settings_manager: SettingsManager::from_storage(
            Box::new(InMemorySettingsStorage::default()),
            false,
        ),
        diagnostics: vec![],
    };
    let runtime = std::sync::Arc::new(maho_core::agent_session_runtime::AgentSessionRuntime::new(
        session.clone(),
        services,
        vec![],
        None,
        None,
    ));
    let mut registry = RpcSessionRegistry::default();
    let OpenAdmission::Create(handle) = registry
        .admit_open(
            RpcSessionLaunchProfile {
                runtime: maho_core::agent_session_runtime::AgentSessionLaunchProfile {
                    cwd: cwd.clone(),
                    ..Default::default()
                },
                session_path: None,
                durable_session_id: None,
                session_kind: None,
                session_context: None,
                attended: None,
                ..Default::default()
            },
            false,
            0.0,
        )
        .unwrap()
    else {
        panic!("expected create admission")
    };
    registry.install_runtime(&handle, runtime).unwrap();

    let command: RpcCommand =
        serde_json::from_value(json!({"id":"reg-state-1","type":"get_state"})).unwrap();
    let activity = SessionActivityRegistry::default();
    let response = registry
        .dispatch_command(&handle, &command, "get_state", 10.0, &activity)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.id.as_deref(), Some("reg-state-1"));
    assert_eq!(response.session_id.as_deref(), Some(handle.as_str()));
    assert_eq!(response.command, "get_state");
    let RpcResponseResult::Success { data: Some(state) } = response.result else {
        panic!("expected success with state data")
    };
    assert_eq!(state["isStreaming"], json!(false));
    assert_eq!(state["isCompacting"], json!(false));
    assert_eq!(state["isBashRunning"], json!(false));
    assert_eq!(state["retryAttempt"], json!(0));
    assert_eq!(state["cwd"], json!(cwd));
    assert_eq!(state["projectTrusted"], json!(false));

    session.dispose().await;
}

/// senpi#7283 (3733-rpc-session-activity.test.ts): `activity` reports the current wake-source counts to a
/// client that did not see the transition, and returns to idle when the source drains.
#[tokio::test]
async fn state_reports_the_current_wake_source_counts() {
    for source in [
        "terminal-background-sessions",
        "terminal-monitors",
        "senpi-codemode",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let session = session_in(&temp).await;
        assert_eq!(
            build_rpc_session_state(&session, None)["activity"],
            json!({"busy":false,"wakeSources":{}})
        );
        let ui = std::sync::Arc::new(maho_rpc::connection_handler::RpcExtensionUi::new(
            std::sync::Arc::new(|_| {}),
            Default::default(),
            Default::default(),
            Vec::new(),
        ));
        let runner = maho_ext_host::ExtensionRunner::new(
            Vec::new(),
            Default::default(),
            Default::default(),
            session.extension_context(ui),
        );
        // The extension's own bus: the session observes its wake sources through the runner it binds.
        let events = runner.events.clone();
        session.set_extension_runner(runner).await;
        events.emit(
            "wake_source_state",
            &json!({"source":source,"activeCount":2}),
        );
        assert!(session.is_session_busy());
        assert_eq!(
            build_rpc_session_state(&session, None)["activity"],
            json!({"busy":true,"wakeSources":{source:2}})
        );
        events.emit(
            "wake_source_state",
            &json!({"source":source,"activeCount":0}),
        );
        assert!(!session.is_session_busy());
        assert_eq!(
            build_rpc_session_state(&session, None)["activity"],
            json!({"busy":false,"wakeSources":{}})
        );
        session.dispose().await;
    }
}

/// senpi#7889 (stream-start-timeout-state.test.ts): session state carries the effective
/// `streamStartTimeoutMs` from `retry.provider.streamStartTimeoutMs`, 0 when the guard is off, and reads the
/// agent's value live.
#[tokio::test]
async fn state_carries_the_effective_stream_start_timeout() {
    for (retry, expected) in [
        (
            Some(json!({"provider":{"streamStartTimeoutMs":45_000}})),
            45_000,
        ),
        (Some(json!({"provider":{"streamStartTimeoutMs":0}})), 0),
        (
            None,
            maho_core::settings_manager::DEFAULT_STREAM_START_TIMEOUT_MS,
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let mut global = serde_json::Map::new();
        if let Some(retry) = retry {
            global.insert("retry".into(), retry);
        }
        let session = session_with_settings(&temp, SettingsManager::in_memory(global, false)).await;
        assert_eq!(
            build_rpc_session_state(&session, None)["streamStartTimeoutMs"],
            json!(expected)
        );
        session.dispose().await;
    }
    let temp = tempfile::tempdir().unwrap();
    let session = session_in(&temp).await;
    session.agent().set_stream_start_timeout_ms(Some(12_000));
    assert_eq!(
        build_rpc_session_state(&session, None)["streamStartTimeoutMs"],
        json!(12_000)
    );
    session.agent().set_stream_start_timeout_ms(None);
    assert_eq!(
        build_rpc_session_state(&session, None)["streamStartTimeoutMs"],
        json!(0)
    );
    session.dispose().await;
}

/// senpi#7944 review HIGH 2: a session opened under `persona.grants` runs under that policy once its runtime is
/// installed in the registry, for a factory that did not apply it while building the session.
#[tokio::test]
async fn installing_a_runtime_puts_it_under_the_open_personas_grants() {
    let temp = tempfile::tempdir().unwrap();
    let session = session_in(&temp).await;
    let cwd = session.cwd();
    let models = session.model_registry().clone();
    let services = maho_core::agent_session_services::AgentSessionServices {
        cwd: cwd.clone(),
        agent_dir: session.agent_dir(),
        auth_storage: std::sync::Arc::clone(&models.auth_storage),
        model_registry: models,
        settings_manager: SettingsManager::from_storage(
            Box::new(InMemorySettingsStorage::default()),
            false,
        ),
        diagnostics: vec![],
    };
    let runtime = std::sync::Arc::new(maho_core::agent_session_runtime::AgentSessionRuntime::new(
        session.clone(),
        services,
        vec![],
        None,
        None,
    ));
    let mut registry = RpcSessionRegistry::default();
    let OpenAdmission::Create(handle) = registry
        .admit_open(
            RpcSessionLaunchProfile {
                runtime: maho_core::agent_session_runtime::AgentSessionLaunchProfile {
                    cwd: cwd.clone(),
                    ..Default::default()
                },
                persona: Some(maho_rpc::session_persona::SessionPersona {
                    grants: Some(vec!["skills".to_owned()]),
                    ..Default::default()
                }),
                ..Default::default()
            },
            false,
            0.0,
        )
        .unwrap()
    else {
        panic!("expected create admission")
    };
    assert_eq!(session.session_grants(), None);
    registry.install_runtime(&handle, runtime).unwrap();
    assert_eq!(
        session.session_grants(),
        Some(std::collections::BTreeSet::from(["skills".to_owned()]))
    );
    session.dispose().await;
}

#[tokio::test]
async fn state_carries_session_quiescence_for_an_idle_session() {
    let temp = tempfile::tempdir().unwrap();
    let session = session_in(&temp).await;
    let state = build_rpc_session_state(&session, None);
    let lifecycle = session.lifecycle_snapshot();
    assert_eq!(
        state["quiescence"],
        json!({
            "version": 1,
            "seq": lifecycle["seq"],
            "epoch": lifecycle["epoch"],
            "humanInputRevision": lifecycle["humanInputRevision"],
            "quiet": true,
            "reason": "idle",
            "blockers": []
        })
    );
    session.dispose().await;
}

// senpi#8849 (upstream 3124d9ba5c, test/suite/regressions/8849-session-quiescence.test.ts). The upstream
// regression mocks the session lifecycle getter and calls `buildRpcSessionState`; the fork has no getter
// mocking, so the pure verdict cases build a real idle lifecycle snapshot, shallow-merge the same overrides
// upstream spreads over it (seq/epoch/revision forced to the upstream constants), and call the verdict fn.
// The live-session cases (input admission, restored delivery) go through the real builder and get_state.

const QUIESCENCE_SINCE: &str = "2026-11-01T00:00:00.000Z";
// Date.parse("2099-11-01T00:00:00.000Z"): a far-future provider retry deadline.
const RETRY_AT_MS: u64 = 4_097_174_400_000;

fn quiescence_human_wait(kind: &str) -> serde_json::Value {
    json!({
        "kind": kind,
        "originSessionId": "root",
        "requestId": kind,
        "revision": 1,
        "since": QUIESCENCE_SINCE,
    })
}

fn quiescence_stalled_waits() -> serde_json::Value {
    json!({
        "human": [quiescence_human_wait("stalled")],
        "background": [],
        "children": 0,
    })
}

fn quiescence_unattended_hold() -> serde_json::Value {
    json!({"kind": "unattended", "since": QUIESCENCE_SINCE})
}

/// Shallow-merge `overrides` onto a real idle lifecycle (seq/epoch/revision forced like upstream's
/// `project(fields)`), then evaluate the pure verdict. `adjust` sets the non-lifecycle facts/live inputs
/// upstream mocks on the session (compacting, pending counts, retry wait, ...).
fn project_quiescence(
    session: &maho_core::agent_session::AgentSession,
    overrides: serde_json::Value,
    adjust: impl FnOnce(
        &mut maho_core::session_quiescence::SessionQuiescenceFacts,
        &mut maho_core::session_quiescence::SessionQuiescenceLive,
    ),
) -> serde_json::Value {
    let mut lifecycle_json = session.lifecycle_snapshot();
    lifecycle_json["seq"] = json!(42);
    lifecycle_json["epoch"] = json!(3);
    lifecycle_json["humanInputRevision"] = json!(9);
    if let (Some(base), Some(over)) = (lifecycle_json.as_object_mut(), overrides.as_object()) {
        for (key, value) in over {
            base.insert(key.clone(), value.clone());
        }
    }
    let lifecycle: maho_core::session_lifecycle_types::SessionLifecycle =
        serde_json::from_value(lifecycle_json).expect("lifecycle snapshot round-trips");
    let mut facts = maho_core::session_quiescence::SessionQuiescenceFacts {
        lifecycle,
        holds: Vec::new(),
        activity_busy: false,
        is_streaming: false,
        is_compacting: false,
        is_bash_running: false,
        run_paused: false,
        pending_message_count: 0,
        paused_held_input_count: 0,
        pending_questions: 0,
        pending_dialogs: 0,
        retry_wait_until: None,
        engine_turn_cap: false,
        blocked_by_history: false,
    };
    let mut live = maho_core::session_quiescence::SessionQuiescenceLive {
        input_admission_pending: false,
        pending_delivery: false,
        retrying: false,
    };
    adjust(&mut facts, &mut live);
    let quiescence = maho_core::session_quiescence::session_quiescence(&facts, &live);
    serde_json::to_value(quiescence).expect("quiescence serializes")
}

/// Upstream: `it.each(["done","failed","cancelled"]) ("a %s run can be quiet")`.
#[tokio::test]
async fn quiescence_terminal_runs_can_be_quiet() {
    let temp = tempfile::tempdir().unwrap();
    let session = session_in(&temp).await;
    for state in ["done", "failed", "cancelled"] {
        let q = project_quiescence(&session, json!({"state": state}), |_, _| {});
        assert_eq!(q["version"], json!(1), "state {state}");
        assert_eq!(q["seq"], json!(42), "state {state}");
        assert_eq!(q["epoch"], json!(3), "state {state}");
        assert_eq!(q["humanInputRevision"], json!(9), "state {state}");
        assert_eq!(q["quiet"], json!(true), "state {state}");
        assert_eq!(q["reason"], json!("ended"), "state {state}");
        assert_eq!(q["blockers"], json!([]), "state {state}");
        assert!(
            q.get("retryAtMs").is_none(),
            "no retry deadline for {state}"
        );
    }
    session.dispose().await;
}

/// Upstream: "reports an inert stall as quiet before restart" and "a reopened unattended stall is quiet even
/// though the legacy paused flag is true". The verdict never reads legacy `paused`; only the RunFence-derived
/// `run_paused` fact (false here), so the mocked legacy paused=true has no input to affect.
#[tokio::test]
async fn quiescence_inert_stall_and_unattended_hold_are_quiet() {
    let temp = tempfile::tempdir().unwrap();
    let session = session_in(&temp).await;

    let q = project_quiescence(
        &session,
        json!({"state": "waiting_human", "waitingOn": quiescence_stalled_waits()}),
        |_, _| {},
    );
    assert_eq!(q["quiet"], json!(true));
    assert_eq!(q["reason"], json!("stalled"));
    assert_eq!(q["blockers"], json!([]));

    let unattended = json!({
        "state": "held",
        "holds": [quiescence_unattended_hold()],
        "waitingOn": quiescence_stalled_waits(),
    });
    let q = project_quiescence(&session, unattended, |_, _| {});
    assert_eq!(q["quiet"], json!(true));
    assert_eq!(q["reason"], json!("unattended"));
    assert_eq!(q["blockers"], json!([]));

    session.dispose().await;
}

/// Upstream: `it.each(["question","approval","goal_blocked","goal_paused","interrupted_run"])
/// ("an unattended hold cannot mask a %s wait")`.
#[tokio::test]
async fn quiescence_unattended_hold_cannot_mask_live_human_waits() {
    let temp = tempfile::tempdir().unwrap();
    let session = session_in(&temp).await;
    for kind in [
        "question",
        "approval",
        "goal_blocked",
        "goal_paused",
        "interrupted_run",
    ] {
        let mut waits = quiescence_stalled_waits();
        waits["human"] = json!([
            quiescence_human_wait("stalled"),
            quiescence_human_wait(kind)
        ]);
        let overrides = json!({
            "state": "held",
            "holds": [quiescence_unattended_hold()],
            "waitingOn": waits,
        });
        let q = project_quiescence(&session, overrides, |_, _| {});
        assert_eq!(q["quiet"], json!(false), "kind {kind}");
        let blockers = q["blockers"].as_array().expect("blockers array");
        assert!(
            blockers.contains(&json!(kind)),
            "kind {kind}: blockers {blockers:?}"
        );
        assert!(!blockers.contains(&json!("unattended")));
        assert!(!blockers.contains(&json!("stalled")));
    }
    session.dispose().await;
}

/// Upstream: `it.each(["run_fence","session_hold","inherited_hold"]) ("an additional %s blocks")`.
#[tokio::test]
async fn quiescence_additional_holds_block_beside_unattended() {
    let temp = tempfile::tempdir().unwrap();
    let session = session_in(&temp).await;
    for kind in ["run_fence", "session_hold", "inherited_hold"] {
        let extra = json!({"kind": kind, "since": QUIESCENCE_SINCE});
        let overrides = json!({
            "state": "held",
            "holds": [quiescence_unattended_hold(), extra],
            "waitingOn": quiescence_stalled_waits(),
        });
        let q = project_quiescence(&session, overrides, |_, _| {});
        assert_eq!(q["quiet"], json!(false), "hold {kind}");
        let blockers = q["blockers"].as_array().expect("blockers array");
        assert!(
            blockers.contains(&json!(kind)),
            "hold {kind}: blockers {blockers:?}"
        );
    }
    session.dispose().await;
}

/// Upstream: the `it.each([...])` table "blocks on %s even without a live turn" (running, children,
/// background, restoring, run_paused, children/background masked beneath an unattended hold, retry).
#[tokio::test]
async fn quiescence_blocks_without_a_live_turn() {
    let temp = tempfile::tempdir().unwrap();
    let session = session_in(&temp).await;

    let mut stalled_children = quiescence_stalled_waits();
    stalled_children["children"] = json!(2);
    let mut stalled_background_omitted = quiescence_stalled_waits();
    stalled_background_omitted["backgroundOmitted"] = json!(1);

    let cases: Vec<(&str, serde_json::Value, &str)> = vec![
        ("running", json!({"state": "running"}), "running"),
        (
            "waiting_children",
            json!({"state": "waiting_children"}),
            "children",
        ),
        (
            "waiting_background",
            json!({"state": "waiting_background"}),
            "background",
        ),
        ("restoring", json!({"restoring": true}), "restoring"),
        ("run_paused", json!({"runPaused": true}), "run_paused"),
        (
            "children beneath an unattended hold",
            json!({
                "state": "held",
                "holds": [quiescence_unattended_hold()],
                "waitingOn": stalled_children,
            }),
            "children",
        ),
        (
            "background omitted beneath an unattended hold",
            json!({
                "state": "held",
                "holds": [quiescence_unattended_hold()],
                "waitingOn": stalled_background_omitted,
            }),
            "background",
        ),
        (
            "scheduled retry",
            json!({
                "state": "failed",
                "failure": {"reason": "provider_error", "retryAtMs": RETRY_AT_MS},
            }),
            "retry",
        ),
    ];

    for (label, overrides, expected) in cases {
        let q = project_quiescence(&session, overrides, |_, _| {});
        assert_eq!(q["quiet"], json!(false), "case {label}");
        let blockers = q["blockers"].as_array().expect("blockers array");
        assert!(
            blockers.contains(&json!(expected)),
            "case {label}: blockers {blockers:?} should contain {expected}"
        );
    }
    session.dispose().await;
}

/// Upstream: "keeps child, background and scheduled retry evidence beneath a stall".
#[tokio::test]
async fn quiescence_keeps_child_background_retry_evidence_beneath_stall() {
    let temp = tempfile::tempdir().unwrap();
    let session = session_in(&temp).await;

    let mut waits = quiescence_stalled_waits();
    waits["children"] = json!(1);
    waits["background"] = json!([{
        "source": "provider-retry",
        "activeCount": 1,
        "retryAtMs": RETRY_AT_MS,
    }]);
    let overrides = json!({
        "state": "held",
        "holds": [quiescence_unattended_hold()],
        "waitingOn": waits,
    });
    let q = project_quiescence(&session, overrides, |_, _| {});
    assert_eq!(q["quiet"], json!(false));
    let blockers = q["blockers"].as_array().expect("blockers array");
    for expected in ["children", "background", "retry"] {
        assert!(
            blockers.contains(&json!(expected)),
            "expected {expected} in blockers {blockers:?}"
        );
    }
    assert_eq!(q["retryAtMs"].as_u64(), Some(RETRY_AT_MS));
    session.dispose().await;
}

/// Upstream: "includes live work while a lifecycle update is still pending" (isCompacting,
/// pendingMessageCount, isBashRunning read live beneath an unattended/stalled lifecycle).
#[tokio::test]
async fn quiescence_includes_live_work_facts_beneath_stall() {
    let temp = tempfile::tempdir().unwrap();
    let session = session_in(&temp).await;
    let overrides = json!({
        "state": "held",
        "holds": [quiescence_unattended_hold()],
        "waitingOn": quiescence_stalled_waits(),
    });
    let q = project_quiescence(&session, overrides, |facts, _live| {
        facts.is_compacting = true;
        facts.pending_message_count = 1;
        facts.is_bash_running = true;
    });
    assert_eq!(q["quiet"], json!(false));
    let blockers = q["blockers"].as_array().expect("blockers array");
    for expected in ["compacting", "pending_messages", "bash"] {
        assert!(
            blockers.contains(&json!(expected)),
            "expected {expected} in blockers {blockers:?}"
        );
    }
    session.dispose().await;
}

/// Blocker-mapping core of upstream "checks the live question and dialog registries before their lifecycle
/// event": a pending question/dialog count turns an otherwise-quiet unattended/stalled lifecycle blocked.
/// The full live-registry integration is skipped in the fork (see report): there is no session-keyed global
/// question bridge for the free state builder, and the builder hardcodes `pending_questions` to 0; the pure
/// verdict mapping is what is expressible without that harness.
#[tokio::test]
async fn quiescence_maps_pending_question_and_dialog_counts() {
    let temp = tempfile::tempdir().unwrap();
    let session = session_in(&temp).await;
    let overrides = json!({
        "state": "held",
        "holds": [quiescence_unattended_hold()],
        "waitingOn": quiescence_stalled_waits(),
    });

    let q = project_quiescence(&session, overrides.clone(), |facts, _live| {
        facts.pending_questions = 1;
    });
    assert_eq!(q["quiet"], json!(false));
    assert!(
        q["blockers"]
            .as_array()
            .expect("blockers array")
            .contains(&json!("question")),
        "question blockers {:?}",
        q["blockers"]
    );

    let q = project_quiescence(&session, overrides, |facts, _live| {
        facts.pending_dialogs = 1;
    });
    assert_eq!(q["quiet"], json!(false));
    assert!(
        q["blockers"]
            .as_array()
            .expect("blockers array")
            .contains(&json!("dialog")),
        "dialog blockers {:?}",
        q["blockers"]
    );

    session.dispose().await;
}

/// Dialog half of the live-registry case through the builder seam: `build_rpc_session_state_with_dialogs`
/// counts the supplied open frames into the quiescence `dialog` blocker before any lifecycle event.
#[tokio::test]
async fn state_quiescence_counts_passed_dialog_frames() {
    let temp = tempfile::tempdir().unwrap();
    let session = session_in(&temp).await;
    let frame = json!({"id": "dialog-1", "type": "extension_ui_request", "method": "confirm"});
    let state = build_rpc_session_state_with_dialogs(&session, None, vec![frame]);
    let q = &state["quiescence"];
    assert_eq!(q["quiet"], json!(false));
    let blockers = q["blockers"].as_array().expect("blockers array");
    assert!(
        blockers.contains(&json!("dialog")),
        "dialog blockers {blockers:?}"
    );
    session.dispose().await;
}

/// Upstream: "get_state reflects an input arriving and settling between reads at the same lifecycle revision".
#[tokio::test]
async fn get_state_quiescence_tracks_input_admission_between_reads() {
    let temp = tempfile::tempdir().unwrap();
    let session = session_in(&temp).await;

    let snapshot = session.lifecycle_snapshot();
    let revision = json!({
        "seq": snapshot["seq"],
        "epoch": snapshot["epoch"],
        "humanInputRevision": snapshot["humanInputRevision"],
    });

    async fn read_quiescence(
        session: &maho_core::agent_session::AgentSession,
        id: &str,
    ) -> serde_json::Value {
        let line = format!(r#"{{"id":"{id}","sessionId":"sess-1","type":"get_state"}}"#);
        let wire = handle_input_line(session, &line)
            .await
            .expect("get_state handles")
            .expect("a response line");
        let value: serde_json::Value = serde_json::from_str(&wire).expect("response json");
        assert_eq!(value["success"], json!(true));
        value["data"]["quiescence"].clone()
    }

    let before = read_quiescence(&session, "before").await;
    assert_eq!(before["quiet"], json!(true));
    assert_eq!(before["reason"], json!("idle"));
    assert_eq!(before["seq"], revision["seq"]);
    assert_eq!(before["epoch"], revision["epoch"]);
    assert_eq!(before["humanInputRevision"], revision["humanInputRevision"]);

    let hold = session.external_admission().begin_input(false, false);
    let during = read_quiescence(&session, "during").await;
    assert_eq!(during["quiet"], json!(false));
    let blockers = during["blockers"].as_array().expect("blockers array");
    assert!(
        blockers.contains(&json!("input_admission")),
        "during blockers {blockers:?}"
    );
    assert_eq!(during["seq"], revision["seq"]);
    assert_eq!(during["epoch"], revision["epoch"]);
    assert_eq!(during["humanInputRevision"], revision["humanInputRevision"]);

    hold.end();
    let after = read_quiescence(&session, "after").await;
    assert_eq!(after["quiet"], json!(true), "after quiescence {after}");
    assert_eq!(after["seq"], revision["seq"]);
    assert_eq!(after["epoch"], revision["epoch"]);
    assert_eq!(after["humanInputRevision"], revision["humanInputRevision"]);

    session.dispose().await;
}

/// Upstream: "does not confuse a restored delivery with an idle session before it enters the queue".
#[tokio::test]
async fn state_quiescence_restored_delivery_ownership() {
    let temp = tempfile::tempdir().unwrap();
    let session = session_in(&temp).await;

    let owned = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let ownership = std::sync::Arc::new({
        let owned = std::sync::Arc::clone(&owned);
        move || owned.load(std::sync::atomic::Ordering::SeqCst)
    });
    session
        .external_admission()
        .restore_queued("restored", ownership);

    let state = build_rpc_session_state(&session, None);
    let q = &state["quiescence"];
    assert_eq!(q["quiet"], json!(false));
    let blockers = q["blockers"].as_array().expect("blockers array");
    assert!(
        blockers.contains(&json!("pending_messages")),
        "restored-owned blockers {blockers:?}"
    );

    owned.store(false, std::sync::atomic::Ordering::SeqCst);
    let state = build_rpc_session_state(&session, None);
    let q = &state["quiescence"];
    assert_eq!(q["quiet"], json!(true), "after ownership release: {q}");
    assert_eq!(q["blockers"], json!([]));

    session.dispose().await;
}

/// Upstream: "keeps the earliest scheduled wake and never copies the provider error". The verdict only
/// carries the earliest timestamp; the retry wait's error/diagnostic fields are never passed to it.
#[tokio::test]
async fn quiescence_keeps_earliest_retry_wake_and_hides_provider_error() {
    let temp = tempfile::tempdir().unwrap();
    let session = session_in(&temp).await;
    let overrides = json!({
        "state": "failed",
        "failure": {
            "reason": "provider_error",
            "message": "private diagnostic",
            "retryAtMs": RETRY_AT_MS,
        },
    });
    let q = project_quiescence(&session, overrides, |facts, _live| {
        facts.retry_wait_until = Some("2099-10-31T23:59:59.000Z".to_owned());
    });
    assert_eq!(q["quiet"], json!(false));
    assert_eq!(q["blockers"], json!(["retry"]));
    // The retryWait deadline is one second before the failure's retryAtMs; the earliest wins.
    assert_eq!(q["retryAtMs"].as_u64(), Some(RETRY_AT_MS - 1000));
    let serialized = serde_json::to_string(&q).expect("serialize verdict");
    assert!(!serialized.contains("private diagnostic"));
    session.dispose().await;
}

/// Fork-added coverage for the ported `engine_turn_cap` fact (senpi#7138): the upstream QuiescenceBlocker
/// type and the fork facts carry it, even though the 8849 regression table does not enumerate it.
#[tokio::test]
async fn quiescence_engine_turn_cap_blocks() {
    let temp = tempfile::tempdir().unwrap();
    let session = session_in(&temp).await;
    let q = project_quiescence(&session, json!({}), |facts, _live| {
        facts.engine_turn_cap = true;
    });
    assert_eq!(q["quiet"], json!(false));
    let blockers = q["blockers"].as_array().expect("blockers array");
    assert!(
        blockers.contains(&json!("engine_turn_cap")),
        "engine_turn_cap blockers {blockers:?}"
    );
    session.dispose().await;
}
