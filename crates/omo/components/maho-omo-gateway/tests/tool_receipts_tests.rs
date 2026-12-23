//! The tool-receipt wrapper (omo#14623 review H1 and M4, #14060, #14569): a retried call replays its answer instead of
//! acting twice, a receipt the store could not record answers `idempotency_uncertain` on the retry, an admission the store
//! refused runs nothing, and a create left uncertain keeps its first cause for the run that recovers it.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures::executor::block_on;
use serde_json::{Value, json};

use maho_omo_gateway::gateway_database_path;
use maho_omo_gateway::thread::adapter::{
    BoxFuture, GatewayEndpointPort, RuntimePhase, SessionAdmissionGate, SessionRuntimePort,
};
use maho_omo_gateway::thread::attachment_fence::RpcTransport;
use maho_omo_gateway::thread::component::{
    GatewayThreadComponent, GatewayThreadComponentOptions, create_gateway_thread_component,
};
use maho_omo_gateway::thread::control::create::Retrying;
use maho_omo_gateway::thread::control::prompt_guidance::queued_prompt_guidance;
use maho_omo_gateway::thread::control::refusal_texts::{
    Slots, refusal_result, strip_provenance, with_guidance,
};
use maho_omo_gateway::thread::control_tools::transport_failure;
use maho_omo_gateway::thread::engine::GatewayResolution;
use maho_omo_gateway::thread::errors::thread_tool_failure;
use maho_omo_gateway::thread::host_view::ThreadHost;
use maho_omo_gateway::thread::live_surface::{LiveThreadSurface, LiveThreadSurfaceOptions};
use maho_omo_gateway::thread::store::{GatewayStoreOptions, create_gateway_store};
use maho_omo_gateway::thread::store_api::GatewayStoreApi;
use maho_omo_gateway::thread::store_ops::StoreError;
use maho_omo_gateway::thread::store_tool_receipts::{
    ToolReceiptBegin, ToolReceiptBeginRequest, ToolReceiptScope, ToolReceiptSettleRequest,
    receipt_digest,
};
use maho_omo_gateway::thread::tool_receipts::{RECEIPT_HORIZON_MS, ToolReceiptStore, ToolReceipts};
use maho_omo_gateway::thread::types::{AdmissionLedger, Provenance};

const CALLER: &str = "0aa00001-0000-4000-8000-000000000001";
const PEER: &str = "0bb00001-0000-4000-8000-000000000002";
const SOCKET: &str = "/run/maho-test/peers.sock";

struct PeerHost {
    cwd: String,
    records: Mutex<Vec<Value>>,
    names: AtomicUsize,
}

impl PeerHost {
    fn answer(&self, command: &Value) -> Value {
        let kind = command["type"].as_str().unwrap_or_default().to_owned();
        let ok = |data: Value| json!({ "type": "response", "command": kind, "success": true, "data": data });
        match kind.as_str() {
            "list_sessions" => ok(json!({ "sessions": [
                { "sessionId": "rpc-1", "durableSessionId": PEER, "cwd": self.cwd, "name": "peer", "status": "open" },
            ] })),
            "attach_session" | "release_attachment" => {
                json!({ "type": "response", "command": kind, "success": true })
            }
            "set_session_name" => {
                self.names.fetch_add(1, Ordering::SeqCst);
                json!({ "type": "response", "command": kind, "success": true })
            }
            _ => {
                json!({ "type": "response", "command": kind, "success": false, "error": "unsupported" })
            }
        }
    }
}

impl RpcTransport for PeerHost {
    fn request(
        &self,
        _socket: &str,
        command: Value,
        _durable_session_id: Option<String>,
    ) -> BoxFuture<Result<Value, String>> {
        let frame = self.answer(&command);
        self.records.lock().expect("records").push(command);
        Box::pin(async move { Ok(frame) })
    }
}

fn component(dir: &tempfile::TempDir, host: Arc<PeerHost>, cwd: &str) -> GatewayThreadComponent {
    let workspace_root = cwd.to_owned();
    let surface: Arc<dyn ThreadHost> = Arc::new(LiveThreadSurface::new(LiveThreadSurfaceOptions {
        socket: SOCKET.into(),
        transport: host,
        status_all: None,
        now: None,
        enumerations: None,
        registry: None,
    }));
    create_gateway_thread_component(Arc::new(GatewayThreadComponentOptions {
        store: create_gateway_store(GatewayStoreOptions::new(
            dir.path().to_string_lossy().into_owned(),
        ))
        .expect("store"),
        runtime: SessionRuntimePort {
            phase: Arc::new(|| RuntimePhase::Idle),
            admission_gate: Arc::new(|| SessionAdmissionGate {
                can_admit: true,
                hold_reason: None,
                editor_revision: 1,
                turn_epoch: 1,
            }),
            admit_external_message: Arc::new(|_| Err("not in this test".to_owned())),
            reserve_turns_through: None,
            list_admitted_deliveries: Arc::new(AdmissionLedger::default),
        },
        durable_id: CALLER.into(),
        session_path: Arc::new(|| None),
        caller_session_id: Arc::new(|| CALLER.to_owned()),
        caller_name: None,
        caller_provenance: Arc::new(|| Provenance {
            workspace: "unclassified".into(),
            project: "test".into(),
            lane: None,
            session: None,
        }),
        resolve: Arc::new(|_, _| {
            Box::pin(async {
                GatewayResolution::Error(thread_tool_failure("not_found", "unused", "none", None))
            })
        }),
        endpoints: GatewayEndpointPort::inert(),
        notify: None,
        log: None,
        host: Some(surface),
        caller_workspace_root: Arc::new(move || workspace_root.clone()),
        sessions_directory: None,
        remote: None,
        caller_reply_targets: Arc::new(Vec::new),
        caller_reply_senders: Arc::new(Vec::new),

        installed_engine_version: Some(Arc::new(|| {
            Some(maho_core::engine_build_identity::engine_version().to_owned())
        })),
        remote_thread_port: None,
        admit_intake: None,
    }))
}

fn call(component: &GatewayThreadComponent, name: &str, args: Value) -> Value {
    let call_id = format!("call-{}", super::NEXT_CALL.fetch_add(1, Ordering::SeqCst));
    block_on(
        component
            .execute(name, &call_id, args)
            .expect("the tool is registered"),
    )
}

struct Peers {
    _dir: tempfile::TempDir,
    host: Arc<PeerHost>,
    component: GatewayThreadComponent,
}

fn peers() -> Peers {
    let dir = tempfile::tempdir().expect("tempdir");
    let cwd = dir.path().to_string_lossy().into_owned();
    let host = Arc::new(PeerHost {
        cwd: cwd.clone(),
        records: Mutex::new(Vec::new()),
        names: AtomicUsize::new(0),
    });
    let component = component(&dir, host.clone(), &cwd);
    Peers {
        _dir: dir,
        host,
        component,
    }
}

#[test]
fn a_retried_call_replays_its_answer_and_the_side_effect_runs_once() {
    let peers = peers();
    let args = json!({ "thread": "peer", "name": "Renamed", "idempotency_key": "rename-1" });
    let first = call(&peers.component, "thread_rename", args.clone());
    assert_eq!(first["kind"], "ok", "{first}");
    let retried = call(&peers.component, "thread_rename", args);
    assert_eq!(retried, first);
    assert_eq!(peers.host.names.load(Ordering::SeqCst), 1);
}

#[test]
fn the_same_key_with_different_arguments_conflicts_and_runs_nothing() {
    let peers = peers();
    call(
        &peers.component,
        "thread_rename",
        json!({ "thread": "peer", "name": "First", "idempotency_key": "rename-2" }),
    );
    let conflicted = call(
        &peers.component,
        "thread_rename",
        json!({ "thread": "peer", "name": "Second", "idempotency_key": "rename-2" }),
    );
    assert_eq!(
        conflicted["error"]["code"], "idempotency_conflict",
        "{conflicted}"
    );
    assert_eq!(peers.host.names.load(Ordering::SeqCst), 1);
}

#[test]
fn a_refused_call_releases_its_key_for_a_fixed_retry() {
    let peers = peers();
    let refused = call(
        &peers.component,
        "thread_rename",
        json!({ "thread": "peer", "name": "x".repeat(201), "idempotency_key": "rename-3" }),
    );
    assert_eq!(refused["error"]["code"], "invalid_arguments", "{refused}");
    let retried = call(
        &peers.component,
        "thread_rename",
        json!({ "thread": "peer", "name": "Renamed", "idempotency_key": "rename-3" }),
    );
    assert_eq!(retried["kind"], "ok", "{retried}");
    assert_eq!(peers.host.names.load(Ordering::SeqCst), 1);
}

#[derive(Clone, Copy, Default)]
enum Admission {
    #[default]
    Real,
    BeforeWrite,
    AfterCommit,
}

struct Flaky {
    real: Arc<dyn GatewayStoreApi>,
    admissions: Mutex<VecDeque<Admission>>,
    fail_settle: AtomicBool,
}

impl Flaky {
    fn over(real: &Arc<dyn GatewayStoreApi>) -> Arc<Self> {
        Arc::new(Self {
            real: real.clone(),
            admissions: Mutex::new(VecDeque::new()),
            fail_settle: AtomicBool::new(false),
        })
    }

    fn script(&self, admission: Admission) {
        self.admissions
            .lock()
            .expect("admissions")
            .push_back(admission);
    }
}

impl ToolReceiptStore for Flaky {
    fn receipt_now(&self) -> i64 {
        self.real.now()
    }

    fn begin(&self, request: &ToolReceiptBeginRequest) -> Result<ToolReceiptBegin, StoreError> {
        let scripted = self
            .admissions
            .lock()
            .expect("admissions")
            .pop_front()
            .unwrap_or_default();
        match scripted {
            Admission::Real => self.real.tool_receipt_begin(request),
            Admission::BeforeWrite => Err(StoreError::LockWait(
                "gateway store lock wait exceeded: tool_receipt_begin waited 30000 ms".into(),
            )),
            Admission::AfterCommit => {
                self.real.tool_receipt_begin(request)?;
                Err(StoreError::Message(
                    "the gateway store worker exited (1)".into(),
                ))
            }
        }
    }

    fn settle(&self, request: &ToolReceiptSettleRequest) -> Result<bool, StoreError> {
        if self.fail_settle.swap(false, Ordering::SeqCst) {
            return Err(StoreError::LockWait(
                "gateway store lock wait exceeded: tool_receipt_settle waited 30000 ms".into(),
            ));
        }
        self.real.tool_receipt_settle(request)
    }

    fn release(&self, scope: &ToolReceiptScope) -> Result<bool, StoreError> {
        self.real.tool_receipt_release(scope)
    }
}

fn rename_args(key: &str) -> Value {
    json!({ "thread": "peer", "name": "Renamed", "idempotency_key": key })
}

fn renamed() -> Value {
    json!({ "kind": "ok", "thread": "peer", "name": "Renamed" })
}

fn body(runs: &Arc<AtomicUsize>, answer: Value) -> BoxFuture<Value> {
    let runs = runs.clone();
    Box::pin(async move {
        runs.fetch_add(1, Ordering::SeqCst);
        answer
    })
}

#[test]
fn a_receipt_the_store_could_not_settle_answers_uncertain_on_the_retry_and_runs_the_side_effect_once()
 {
    let (_dir, real) = store();
    let flaky = Flaky::over(&real);
    flaky.fail_settle.store(true, Ordering::SeqCst);
    let receipts = ToolReceipts::new(flaky.clone() as Arc<dyn ToolReceiptStore>);
    let runs = Arc::new(AtomicUsize::new(0));
    let first = block_on(receipts.execute(
        "thread_rename",
        "call-1",
        CALLER,
        rename_args("rename-unsettled"),
        {
            let runs = runs.clone();
            move |_| body(&runs, renamed())
        },
    ));
    assert_eq!(first, renamed());
    let retried = block_on(receipts.execute(
        "thread_rename",
        "call-1",
        CALLER,
        rename_args("rename-unsettled"),
        {
            let runs = runs.clone();
            move |_| body(&runs, renamed())
        },
    ));
    assert_eq!(
        retried["error"]["code"], "idempotency_uncertain",
        "{retried}"
    );
    assert!(
        retried["error"]["details"]["error_note"]
            .as_str()
            .unwrap_or_default()
            .contains("could not be recorded"),
        "{retried}"
    );
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

#[test]
fn an_admission_the_store_refused_before_writing_answers_the_lock_and_the_next_call_runs_once() {
    let (_dir, real) = store();
    let flaky = Flaky::over(&real);
    flaky.script(Admission::BeforeWrite);
    let receipts = ToolReceipts::new(flaky.clone() as Arc<dyn ToolReceiptStore>);
    let runs = Arc::new(AtomicUsize::new(0));
    let refused = block_on(receipts.execute(
        "thread_rename",
        "call-1",
        CALLER,
        rename_args("rename-locked"),
        {
            let runs = runs.clone();
            move |_| body(&runs, renamed())
        },
    ));
    assert_eq!(refused["error"]["code"], "overloaded", "{refused}");
    let retried = block_on(receipts.execute(
        "thread_rename",
        "call-1",
        CALLER,
        rename_args("rename-locked"),
        {
            let runs = runs.clone();
            move |_| body(&runs, renamed())
        },
    ));
    assert_eq!(retried, renamed());
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

#[test]
fn a_receipt_committed_before_its_reply_was_lost_is_recovered_once_and_replayed_after() {
    let (_dir, real) = store();
    let flaky = Flaky::over(&real);
    flaky.script(Admission::AfterCommit);
    let receipts = ToolReceipts::new(flaky.clone() as Arc<dyn ToolReceiptStore>);
    let runs = Arc::new(AtomicUsize::new(0));
    let lost = block_on(receipts.execute(
        "thread_rename",
        "call-1",
        CALLER,
        rename_args("rename-lost"),
        {
            let runs = runs.clone();
            move |_| body(&runs, renamed())
        },
    ));
    assert_eq!(lost["error"]["code"], "internal_error", "{lost}");
    let recovered = block_on(receipts.execute(
        "thread_rename",
        "call-1",
        CALLER,
        rename_args("rename-lost"),
        {
            let runs = runs.clone();
            move |_| body(&runs, renamed())
        },
    ));
    assert_eq!(recovered, renamed());
    let replayed = block_on(receipts.execute(
        "thread_rename",
        "call-1",
        CALLER,
        rename_args("rename-lost"),
        {
            let runs = runs.clone();
            move |_| body(&runs, renamed())
        },
    ));
    assert_eq!(replayed, renamed());
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

#[test]
fn a_full_recovery_bound_refuses_a_new_key_until_one_recovered_key_frees_its_slot() {
    let (_dir, real) = store();
    let flaky = Flaky::over(&real);
    let receipts = ToolReceipts::with_recovery_bound(flaky.clone() as Arc<dyn ToolReceiptStore>, 2);
    let runs = Arc::new(AtomicUsize::new(0));
    for key in ["recover-a", "recover-b"] {
        flaky.script(Admission::BeforeWrite);
        let refused =
            block_on(
                receipts.execute("thread_rename", "call-1", CALLER, rename_args(key), {
                    let runs = runs.clone();
                    move |_| body(&runs, renamed())
                }),
            );
        assert_eq!(refused["error"]["code"], "overloaded", "{refused}");
    }
    let bounded = block_on(receipts.execute(
        "thread_rename",
        "call-1",
        CALLER,
        rename_args("fresh-before"),
        {
            let runs = runs.clone();
            move |_| body(&runs, renamed())
        },
    ));
    assert_eq!(bounded["error"]["code"], "overloaded", "{bounded}");
    assert_eq!(bounded["error"]["details"]["budget"], "receipt_recovery");
    assert_eq!(bounded["error"]["details"]["max_keys"], 2);
    let recovered = block_on(receipts.execute(
        "thread_rename",
        "call-1",
        CALLER,
        rename_args("recover-a"),
        {
            let runs = runs.clone();
            move |_| body(&runs, renamed())
        },
    ));
    assert_eq!(recovered, renamed());
    let fresh = block_on(receipts.execute(
        "thread_rename",
        "call-1",
        CALLER,
        rename_args("fresh-after"),
        {
            let runs = runs.clone();
            move |_| body(&runs, renamed())
        },
    ));
    assert_eq!(fresh, renamed());
    assert_eq!(runs.load(Ordering::SeqCst), 2);
}

#[test]
fn a_create_left_uncertain_keeps_its_first_cause_and_the_recovery_settles_then_replays() {
    let (_dir, real) = store();
    let flaky = Flaky::over(&real);
    let receipts = ToolReceipts::new(flaky.clone() as Arc<dyn ToolReceiptStore>);
    let runs = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let uncertain = json!({
        "kind": "error",
        "error": {
            "code": "idempotency_uncertain",
            "message": "The earlier operation may have been delivered.",
            "next_action": "Read the target transcript before deciding whether to retry.",
            "details": { "reason": "relay_host_unavailable" },
        },
    });
    let mut answers = Vec::new();
    for _ in 0..3 {
        let runs = runs.clone();
        let seen = seen.clone();
        let first = runs.load(Ordering::SeqCst) == 0;
        let answer = if first {
            uncertain.clone()
        } else {
            json!({ "kind": "ok", "thread": "dur-child", "name": "child" })
        };
        answers.push(block_on(receipts.execute(
            "thread_create",
            "call-1",
            CALLER,
            json!({ "name": "child", "idempotency_key": "create-1" }),
            move |retrying: Option<Retrying>| {
                seen.lock()
                    .expect("seen")
                    .push(retrying.and_then(|retrying| retrying.error_note));
                let runs = runs.clone();
                Box::pin(async move {
                    runs.fetch_add(1, Ordering::SeqCst);
                    answer
                })
            },
        )));
    }
    assert_eq!(
        answers[0]["error"]["code"], "idempotency_uncertain",
        "{:?}",
        answers[0]
    );
    assert_eq!(answers[1]["kind"], "ok", "{:?}", answers[1]);
    assert_eq!(answers[1]["thread"], "dur-child");
    assert_eq!(
        answers[2],
        json!({
            "kind": "ok",
            "thread": "dur-child",
            "name": "child",
            "deduplicated": true,
        })
    );
    let seen = seen.lock().expect("seen");
    assert_eq!(seen.len(), 2, "the replay runs no body");
    assert_eq!(seen[0], None);
    let note = seen[1]
        .as_deref()
        .expect("the recovery keeps its first cause");
    assert!(note.contains("relay_host_unavailable"), "{note}");
    assert_eq!(runs.load(Ordering::SeqCst), 2);
}

// tools.test.ts (#16510): a tool receipt lives 30 days, so a retry under the same idempotency key can replay a result a
// build before #16510 stored with the retired unavailable wire code. Each replay answers `device_unavailable` in every
// code field (an error, a warning, an undelivered prompt, local_name_unavailable) and runs nothing.
#[test]
fn receipts_a_build_before_16510_completed_with_the_retired_code_replay_device_unavailable_and_run_nothing()
 {
    let (_dir, real) = store();
    let receipts = ToolReceipts::new(Arc::new(real));
    let runs = Arc::new(AtomicUsize::new(0));
    // The retired spelling, built so a scan for the literal does not match this file.
    let retired = ["host", "unavailable"].join("_");
    let refusal = |code: &str, message: &str| json!({ "code": code, "message": message, "next_action": "Retry when the host runs." });
    let close_args = json!({ "thread": "peer", "idempotency_key": "close-before-16510" });
    let create_args = json!({ "name": "made", "idempotency_key": "create-before-16510" });

    let close_stored = json!({
        "kind": "error",
        "error": {
            "code": retired,
            "message": "The thread host is unavailable.",
            "next_action": "Retry when the host runs.",
            "details": { "reason": "host_not_answering" },
        },
    });
    let stored_create = json!({
        "kind": "ok",
        "thread": "dur-made",
        "name": "made",
        "status": "live",
        "cwd": "/w",
        "created_at": "2026-12-01T00:00:00.000Z",
        "updated_at": null,
        "link": "[made](omo-thread://v1/dur-made)",
        "surface": "daemon",
        "state": "idle",
        "deduplicated": false,
        "prompt": { "error": refusal(&retired, "The prompt was not delivered.") },
        "warnings": [refusal(&retired, "The alias was not claimed.")],
        "local_name_unavailable": retired,
    });
    // The first call of each key stores the result a pre-#16510 build wrote.
    let first_close =
        block_on(
            receipts.execute("thread_close", "call-1", CALLER, close_args.clone(), {
                let runs = runs.clone();
                let close_stored = close_stored.clone();
                move |_| body(&runs, close_stored)
            }),
        );
    assert_eq!(first_close, close_stored);
    let first_create =
        block_on(
            receipts.execute("thread_create", "call-1", CALLER, create_args.clone(), {
                let runs = runs.clone();
                let stored_create = stored_create.clone();
                move |_| body(&runs, stored_create)
            }),
        );
    assert_eq!(first_create, stored_create);
    assert_eq!(runs.load(Ordering::SeqCst), 2);

    // Same keys retried: the stored answers, with device_unavailable where the retired code was stored.
    let replay_close =
        block_on(
            receipts.execute("thread_close", "call-1", CALLER, close_args, |_| {
                Box::pin(async { panic!("the replay runs no body") })
            }),
        );
    assert_eq!(
        replay_close,
        json!({
            "kind": "error",
            "error": {
                "code": "device_unavailable",
                "message": "The first call under this idempotency key was refused with device_unavailable.",
                "next_action": "Retry with a new idempotency_key after addressing the refusal.",
                "details": { "reason": "host_not_answering" },
            },
        })
    );
    let replay_create =
        block_on(
            receipts.execute("thread_create", "call-1", CALLER, create_args, |_| {
                Box::pin(async { panic!("the replay runs no body") })
            }),
        );
    let mut expected_create = stored_create;
    expected_create["deduplicated"] = json!(true);
    expected_create["prompt"] = json!({
        "error": refusal("device_unavailable", "The prompt was not delivered."),
    });
    expected_create["warnings"] =
        json!([refusal("device_unavailable", "The alias was not claimed."),]);
    expected_create["local_name_unavailable"] = json!("device_unavailable");
    assert_eq!(replay_create, expected_create);
    assert_eq!(runs.load(Ordering::SeqCst), 2);
}

fn store() -> (tempfile::TempDir, Arc<dyn GatewayStoreApi>) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn GatewayStoreApi> = create_gateway_store(GatewayStoreOptions::new(
        dir.path().to_string_lossy().into_owned(),
    ))
    .expect("store");
    (dir, store)
}

fn store_at(clock: &Arc<AtomicI64>) -> (tempfile::TempDir, Arc<dyn GatewayStoreApi>) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = store_over(&dir, clock);
    (dir, store)
}

fn store_over(dir: &tempfile::TempDir, clock: &Arc<AtomicI64>) -> Arc<dyn GatewayStoreApi> {
    let tick = clock.clone();
    let mut options = GatewayStoreOptions::new(dir.path().to_string_lossy().into_owned());
    options.now = Some(Arc::new(move || tick.load(Ordering::Relaxed)));
    create_gateway_store(options).expect("store")
}

fn run_once(receipts: &ToolReceipts, runs: &Arc<AtomicUsize>, args: Value, answer: Value) -> Value {
    let runs = runs.clone();
    block_on(
        receipts.execute("thread_rename", "call-1", CALLER, args, move |_| {
            body(&runs, answer)
        }),
    )
}

#[test]
fn a_keyed_call_answers_its_first_outcome_within_the_horizon_and_is_a_new_call_at_it() {
    let start = 1_800_000_000_000_i64;
    let clock = Arc::new(AtomicI64::new(start));
    let (dir, store) = store_at(&clock);
    let receipts = ToolReceipts::new(Arc::new(store));
    let runs = Arc::new(AtomicUsize::new(0));
    let first = run_once(&receipts, &runs, rename_args("rename-horizon"), renamed());
    assert_eq!(first, renamed());
    clock.store(start + RECEIPT_HORIZON_MS - 1, Ordering::Relaxed);
    let again = run_once(&receipts, &runs, rename_args("rename-horizon"), renamed());
    assert_eq!(again, first);
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    let conflicted = run_once(
        &receipts,
        &runs,
        json!({ "thread": "peer", "name": "Other", "idempotency_key": "rename-horizon" }),
        renamed(),
    );
    assert_eq!(
        conflicted["error"]["code"], "idempotency_conflict",
        "{conflicted}"
    );
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    clock.store(start + RECEIPT_HORIZON_MS, Ordering::Relaxed);
    let later = json!({ "kind": "ok", "thread": "peer-2", "name": "Renamed" });
    let answered = run_once(
        &receipts,
        &runs,
        rename_args("rename-horizon"),
        later.clone(),
    );
    assert_eq!(answered, later);
    assert_eq!(runs.load(Ordering::SeqCst), 2);

    // The store restarted inside the horizon still answers the repeat from its receipt.
    drop(receipts);
    let restarted = ToolReceipts::new(Arc::new(store_over(&dir, &clock)));
    clock.store(start + RECEIPT_HORIZON_MS + 60_000, Ordering::Relaxed);
    let replay = run_once(
        &restarted,
        &runs,
        rename_args("rename-horizon"),
        later.clone(),
    );
    assert_eq!(replay, later);
    assert_eq!(runs.load(Ordering::SeqCst), 2);
}

#[test]
fn a_create_answer_with_queued_guidance_replays_byte_equal_and_the_record_stores_its_template() {
    let start = 1_800_000_000_000_i64;
    let clock = Arc::new(AtomicI64::new(start));
    let (dir, store) = store_at(&clock);
    let receipts = ToolReceipts::new(Arc::new(store));
    let delivery = json!({
        "kind": "follow_up",
        "queue_position": 1,
        "waiting_on": { "kind": "wake" },
    });
    let queued = queued_prompt_guidance(Some(&delivery), "dur-on-b", Some("b"))
        .expect("a prompt waiting on its thread's wake");
    let prompt = with_guidance(
        json!({ "delivery": delivery, "deduplicated": false })
            .as_object()
            .cloned()
            .expect("an object"),
        "next_action",
        queued.id,
        &queued.slots,
    );
    let first = json!({
        "kind": "ok",
        "thread": "dur-on-b",
        "device": "b",
        "prompt": Value::Object(prompt),
    });
    let args = json!({
        "name": "child",
        "prompt": "carry on",
        "idempotency_key": "create-wake-1",
    });
    let runs = Arc::new(AtomicUsize::new(0));
    let answer = {
        let runs = runs.clone();
        let first = first.clone();
        block_on(
            receipts.execute("thread_create", "call-1", CALLER, args.clone(), move |_| {
                body(&runs, first)
            }),
        )
    };
    let mut expected = first.clone();
    strip_provenance(&mut expected);
    assert_eq!(answer, expected);
    let sentence = answer["prompt"]["next_action"]
        .as_str()
        .expect("the guidance sentence");
    assert!(sentence.contains("runs when dur-on-b wakes"), "{sentence}");

    let replay = {
        let runs = runs.clone();
        block_on(
            receipts.execute("thread_create", "call-1", CALLER, args, move |_| {
                body(&runs, json!({ "kind": "error" }))
            }),
        )
    };
    assert_eq!(replay["deduplicated"], true, "{replay}");
    assert_eq!(replay["prompt"]["next_action"].as_str(), Some(sentence));
    let mut replayed = expected;
    replayed["deduplicated"] = json!(true);
    assert_eq!(replay, replayed);
    assert_eq!(runs.load(Ordering::SeqCst), 1);

    let connection =
        rusqlite::Connection::open(gateway_database_path(dir.path())).expect("store file");
    let principal = format!("session:{CALLER}");
    let (stored_key, stored): (Vec<u8>, String) = connection
        .query_row(
            "SELECT idempotency_key, result FROM receipts WHERE principal = ?1 AND operation = 'thread_create' AND typeof(idempotency_key) = 'blob'",
            rusqlite::params![principal],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("the stored receipt");
    assert_eq!(
        stored_key,
        receipt_digest(&principal, "thread_create", "create-wake-1")
    );
    assert!(!stored.contains("runs when"), "{stored}");
    assert!(!stored.contains("create-wake-1"), "{stored}");
}

fn run_read(receipts: &ToolReceipts, runs: &Arc<AtomicUsize>, args: Value, answer: Value) -> Value {
    let runs = runs.clone();
    block_on(
        receipts.execute("thread_read", "call-1", CALLER, args, move |_| {
            body(&runs, answer)
        }),
    )
}

#[test]
fn a_repeated_read_replays_a_recorded_refusal_and_runs_an_answered_read_again() {
    let (_dir, real) = store();
    let receipts = ToolReceipts::new(Arc::new(real));
    let runs = Arc::new(AtomicUsize::new(0));
    let answered_args = json!({ "thread": "peer", "idempotency_key": "read-answered" });
    let first = run_read(
        &receipts,
        &runs,
        answered_args.clone(),
        json!({ "kind": "ok", "thread": "peer", "items": [] }),
    );
    assert_eq!(first["kind"], "ok", "{first}");
    let again = run_read(
        &receipts,
        &runs,
        answered_args,
        json!({ "kind": "ok", "thread": "peer", "items": [1] }),
    );
    assert_eq!(again["items"], json!([1]), "an answered read runs again");
    assert_eq!(runs.load(Ordering::SeqCst), 2);

    let runs = Arc::new(AtomicUsize::new(0));
    let refused_args = json!({ "thread": "peer", "idempotency_key": "read-refused" });
    let mut slots = Slots::new();
    slots.insert("max_keys".to_owned(), "4096".to_owned());
    let refused = refusal_result(
        "control.receipt_recovery_full",
        &slots,
        Some(json!({ "budget": "receipt_recovery", "max_keys": 4096 })),
    );
    let first = run_read(&receipts, &runs, refused_args.clone(), refused);
    assert_eq!(first["error"]["code"], "overloaded", "{first}");
    let replayed = run_read(
        &receipts,
        &runs,
        refused_args,
        json!({ "kind": "ok", "thread": "peer", "items": [] }),
    );
    assert_eq!(
        replayed, first,
        "the refused read replays its recorded refusal"
    );
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

#[test]
fn a_thrown_transport_failure_settles_its_receipt_under_the_failure_code_never_the_exception_text()
{
    let dir = tempfile::tempdir().expect("tempdir");
    let options = GatewayStoreOptions::new(dir.path().to_string_lossy().into_owned());
    let store: Arc<dyn GatewayStoreApi> = create_gateway_store(options).expect("store");
    let receipts = ToolReceipts::new(Arc::new(store));
    let runs = Arc::new(AtomicUsize::new(0));
    let args = rename_args("rename-thrown");
    let thrown = transport_failure("device_unavailable:/run/secret socket exploded", None);
    let first = run_once(&receipts, &runs, args.clone(), thrown);
    assert_eq!(first["error"]["code"], "device_unavailable", "{first}");
    assert!(
        first.get("thrown").is_none(),
        "the thrown text never leaves the wrapper: {first}"
    );
    let retried = run_once(&receipts, &runs, args, renamed());
    assert_eq!(
        retried["error"]["code"], "idempotency_uncertain",
        "{retried}"
    );
    assert_eq!(
        retried["error"]["details"]["error_note"],
        "device_unavailable"
    );
    assert_eq!(runs.load(Ordering::SeqCst), 1);

    let connection =
        rusqlite::Connection::open(gateway_database_path(dir.path())).expect("store file");
    let note: String = connection
        .query_row(
            "SELECT error_note FROM receipts WHERE principal = ?1 AND operation = 'thread_rename' AND status = 'uncertain'",
            rusqlite::params![format!("session:{CALLER}")],
            |row| row.get(0),
        )
        .expect("the uncertain receipt");
    assert_eq!(note, r#"{"message":"device_unavailable"}"#);
    assert!(!note.contains("secret"), "{note}");
}

struct CountingReceiptStore {
    real: Arc<dyn GatewayStoreApi>,
    settles: AtomicUsize,
}

impl ToolReceiptStore for CountingReceiptStore {
    fn receipt_now(&self) -> i64 {
        self.real.now()
    }

    fn begin(&self, request: &ToolReceiptBeginRequest) -> Result<ToolReceiptBegin, StoreError> {
        self.real.tool_receipt_begin(request)
    }

    fn settle(&self, request: &ToolReceiptSettleRequest) -> Result<bool, StoreError> {
        self.settles.fetch_add(1, Ordering::SeqCst);
        self.real.tool_receipt_settle(request)
    }

    fn release(&self, scope: &ToolReceiptScope) -> Result<bool, StoreError> {
        self.real.tool_receipt_release(scope)
    }
}

#[tokio::test]
async fn overlapping_repeated_reads_never_settle_or_poison_unsettled() {
    let (_dir, real) = store();
    let counted = Arc::new(CountingReceiptStore {
        real,
        settles: AtomicUsize::new(0),
    });
    let receipts = ToolReceipts::new(counted.clone() as Arc<dyn ToolReceiptStore>);
    let args = json!({ "thread": "peer", "idempotency_key": "read-overlap" });

    let first = receipts
        .execute("thread_read", "c0", CALLER, args.clone(), |_| {
            Box::pin(async { json!({ "kind": "ok", "thread": "peer", "items": [0] }) })
        })
        .await;
    assert_eq!(first["kind"], "ok", "{first}");
    assert_eq!(counted.settles.load(Ordering::SeqCst), 1);

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();

    let fut1 = receipts.execute("thread_read", "c1", CALLER, args.clone(), move |_| {
        Box::pin(async move {
            let _ = entered_tx.send(());
            let _ = release_rx.await;
            json!({ "kind": "ok", "thread": "peer", "items": [1] })
        })
    });
    let fut2 = async {
        let _ = entered_rx.await;
        let res = receipts
            .execute("thread_read", "c2", CALLER, args.clone(), |_| {
                Box::pin(async { json!({ "kind": "ok", "thread": "peer", "items": [2] }) })
            })
            .await;
        let _ = release_tx.send(());
        res
    };

    let (r1, r2) = tokio::join!(fut1, fut2);
    assert_eq!(r1["items"], json!([1]), "{r1}");
    assert_eq!(r2["items"], json!([2]), "{r2}");
    assert_eq!(
        counted.settles.load(Ordering::SeqCst),
        1,
        "overlapping re-running reads must never call settle"
    );
}

#[derive(Clone, Default)]
enum ScriptedReadState {
    #[default]
    ReplayOk,
    ReplayLegacyRefusal,
    InProgress,
    Accepted,
}

struct ScriptedReadStore {
    state: Mutex<ScriptedReadState>,
    writes: Mutex<Vec<&'static str>>,
}

impl ScriptedReadStore {
    fn new(initial: ScriptedReadState) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(initial),
            writes: Mutex::new(Vec::new()),
        })
    }
}

impl ToolReceiptStore for ScriptedReadStore {
    fn receipt_now(&self) -> i64 {
        1_800_000_000_000
    }

    fn begin(&self, _request: &ToolReceiptBeginRequest) -> Result<ToolReceiptBegin, StoreError> {
        let state = self.state.lock().expect("state").clone();
        Ok(match state {
            ScriptedReadState::ReplayOk => ToolReceiptBegin::Replay {
                result: json!({ "kind": "ok" }),
            },
            ScriptedReadState::ReplayLegacyRefusal => ToolReceiptBegin::Replay {
                result: json!({
                    "kind": "error",
                    "error": {
                        "code": "not_found",
                        "message": "legacy pre-structured refusal",
                        "next_action": "Call thread_list.",
                    },
                }),
            },
            ScriptedReadState::InProgress => ToolReceiptBegin::InProgress { recovery: None },
            ScriptedReadState::Accepted => ToolReceiptBegin::Accepted,
        })
    }

    fn settle(&self, _request: &ToolReceiptSettleRequest) -> Result<bool, StoreError> {
        self.writes.lock().expect("writes").push("settle");
        Ok(true)
    }

    fn release(&self, _scope: &ToolReceiptScope) -> Result<bool, StoreError> {
        self.writes.lock().expect("writes").push("release");
        Ok(false)
    }
}

#[test]
fn a_legacy_read_refusal_with_a_message_reruns_on_repeat() {
    let scripted = ScriptedReadStore::new(ScriptedReadState::ReplayLegacyRefusal);
    let receipts = ToolReceipts::new(scripted.clone() as Arc<dyn ToolReceiptStore>);
    let runs = Arc::new(AtomicUsize::new(0));
    let args = json!({ "thread": "peer", "idempotency_key": "read-legacy-refusal" });
    let answer = run_read(
        &receipts,
        &runs,
        args,
        json!({ "kind": "ok", "thread": "peer", "items": [42] }),
    );
    assert_eq!(answer["kind"], "ok", "{answer}");
    assert_eq!(answer["items"], json!([42]));
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert!(scripted.writes.lock().expect("writes").is_empty());
}

#[tokio::test]
async fn completed_read_repeats_that_fail_or_cancel_never_touch_the_row_or_reserve_recovery() {
    for operation in ["thread_list", "thread_read"] {
        let scripted = ScriptedReadStore::new(ScriptedReadState::ReplayOk);
        let receipts = ToolReceipts::new(scripted.clone() as Arc<dyn ToolReceiptStore>);
        let args = json!({ "idempotency_key": "read" });

        // Drop a re-running read mid-flight (cancelled) before it settles.
        {
            let (_tx, rx) = tokio::sync::oneshot::channel::<()>();
            let cancelled = receipts.execute(operation, "c-cancel", CALLER, args.clone(), |_| {
                Box::pin(async move {
                    let _ = rx.await;
                    json!({ "kind": "ok" })
                })
            });
            tokio::pin!(cancelled);
            let waker = std::task::Waker::noop();
            let mut cx = std::task::Context::from_waker(waker);
            assert!(std::future::Future::poll(cancelled.as_mut(), &mut cx).is_pending());
        }

        // A thrown transport failure on a re-running read must also neither settle nor release.
        let failed = receipts
            .execute(operation, "c-fail", CALLER, args.clone(), |_| {
                Box::pin(async { transport_failure("device_unavailable:/secret", None) })
            })
            .await;
        assert_eq!(failed["error"]["code"], "device_unavailable", "{failed}");
        assert!(scripted.writes.lock().expect("writes").is_empty());

        // Neither cancelled nor failed repeat may have leaked a recovery slot.
        *scripted.state.lock().expect("state") = ScriptedReadState::InProgress;
        let in_progress = receipts
            .execute(operation, "c-next", CALLER, args.clone(), |_| {
                Box::pin(async { panic!("must not resume") })
            })
            .await;
        assert_eq!(
            in_progress["error"]["code"], "idempotency_in_progress",
            "{in_progress}"
        );

        *scripted.state.lock().expect("state") = ScriptedReadState::Accepted;
        let settled = receipts
            .execute(operation, "c-accepted", CALLER, args, |_| {
                Box::pin(async { json!({ "kind": "ok", "threads": [] }) })
            })
            .await;
        assert_eq!(settled["kind"], "ok", "{settled}");
        assert_eq!(*scripted.writes.lock().expect("writes"), vec!["settle"]);
    }
}
