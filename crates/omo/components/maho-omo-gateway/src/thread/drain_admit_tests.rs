//! The admitter decides a claimed row's lane again at its admission, and one drain pass starts one turn that carries
//! every queued delivery (omo v5.1.84 thread-gateway track).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use super::super::adapter::{
    AdmitResult, DrainWakeEvent, SessionAdmissionGate, SessionRuntimePort, WakeReason,
};
use super::super::drain::{InboxDrainOptions, InboxDrainResult};
use super::super::store::{GatewayStoreOptions, create_gateway_store};
use super::super::store_api::{ExtensionErrorListener, GatewayStoreApi};
use super::super::store_extensions::{
    DeclaredSessionOp, SessionCaller, StoreExtensionRegistration, StoreExtensionResult,
};
use super::super::store_ops::{DeliveryView, ReceiptOutcomeRequest, StoreError};
use super::super::store_tool_receipts::{
    ReconcileRemoteReceiptRequest, RemoteReceipt, ToolReceiptBegin, ToolReceiptBeginRequest,
    ToolReceiptReviseRequest, ToolReceiptScope, ToolReceiptSettleRequest,
};
use super::super::types::{
    AdmissionLedger, ClaimOutcome, ClaimRequest, DeliveryRow, DeliveryState, EnqueueOutcome,
    EnqueueRequest, EnvelopeOrigin, GatewayStoreStats, IntakeOutcome, IntakeRequest,
    ProcessIdentity, Provenance, ReceiptOutcome, ReceiptRef, ReconcileOutcome, ReconcileRequest,
    RecordOutcomeRequest, RefusalNotice, RefusalReason,
};
use super::*;

struct World {
    phase: RuntimePhase,
    epoch: i64,
    starting: bool,
    conflicts: usize,
    calls: Vec<(&'static str, String)>,
    pending: Vec<String>,
    when_idle: Vec<(String, Option<WhenIdle>)>,
    /// Scripted admission answers, one per admit call, before the default behaviour.
    scripted: std::collections::VecDeque<ExternalAdmissionKind>,
    /// When true the runtime's live gate reports an active draft hold (can_admit false); released without changing
    /// `editor_revision`, matching an input submission hold that ends without an editor edit.
    input_held: bool,
    /// The `start_turn_epoch` seats the drain asked the engine to open at, in call order.
    seats: Vec<Option<i64>>,
    /// The `reserve_turns_through` floors the drain told a seat-taking engine, in call order.
    floors: Vec<i64>,
}

fn world() -> Arc<Mutex<World>> {
    Arc::new(Mutex::new(World {
        phase: RuntimePhase::Idle,
        epoch: 0,
        starting: false,
        conflicts: 0,
        calls: Vec::new(),
        pending: Vec::new(),
        when_idle: Vec::new(),
        scripted: std::collections::VecDeque::new(),
        input_held: false,
        seats: Vec::new(),
        floors: Vec::new(),
    }))
}

/// The runtime's admission contract as a session answers it: an idle session starts a turn unless the delivery asks to
/// be queued, a busy one takes a steer into its turn or a follow-up behind it, and a stale turn is a conflict.
fn admit_into(world: &mut World, input: &AdmitExternalMessageInput) -> Result<AdmitResult, String> {
    let epoch = world.epoch;
    let answer = |kind| {
        Ok(AdmitResult {
            kind,
            turn_epoch: epoch,
        })
    };
    if world.conflicts > 0 {
        world.conflicts -= 1;
        return answer(ExternalAdmissionKind::TurnConflict);
    }
    world.seats.push(input.start_turn_epoch);
    if let Some(kind) = world.scripted.pop_front() {
        return answer(kind);
    }
    let id = input.delivery_id.clone();
    if world.pending.contains(&id) {
        return answer(ExternalAdmissionKind::AlreadyAdmitted);
    }
    if input
        .expected_turn_id
        .is_some_and(|expected| expected != epoch)
    {
        return answer(ExternalAdmissionKind::TurnConflict);
    }
    world.when_idle.push((id.clone(), input.when_idle));
    let busy = world.phase != RuntimePhase::Idle || world.starting;
    if !busy && input.when_idle != Some(WhenIdle::Queue) {
        world.pending.push(id.clone());
        world.calls.push(("start", id));
        world.starting = true;
        world.phase = RuntimePhase::MidTurn;
        // A promised follow-up opens its turn at the seat the drain names (`start_turn_epoch`).
        if let Some(seat) = input.start_turn_epoch {
            world.epoch = seat + 1;
            return Ok(AdmitResult {
                kind: ExternalAdmissionKind::Started,
                turn_epoch: seat,
            });
        }
        world.epoch += 1;
        return answer(ExternalAdmissionKind::Started);
    }
    let steering = input.deliver_as == GatewayDeliveryMode::Steer;
    if !busy {
        world.pending.push(id.clone());
        world
            .calls
            .push((if steering { "steer" } else { "followUp" }, id));
        return answer(ExternalAdmissionKind::Queued);
    }
    if steering {
        if input.expected_turn_id.is_none() {
            return answer(ExternalAdmissionKind::TurnConflict);
        }
        world.pending.push(id.clone());
        world.calls.push(("steer", id));
        return answer(ExternalAdmissionKind::Steered);
    }
    world.pending.push(id.clone());
    world.calls.push(("followUp", id));
    answer(ExternalAdmissionKind::Queued)
}

/// `takes_seats`: the engine opens a promised follow-up at its own turn (upstream `reserveTurnsThrough`); the
/// default engine takes none, as this fork's engine does.
fn port(world: &Arc<Mutex<World>>, takes_seats: bool) -> SessionRuntimePort {
    let phase = Arc::clone(world);
    let gate = Arc::clone(world);
    let admit = Arc::clone(world);
    let ledger = Arc::clone(world);
    let floors = Arc::clone(world);
    let reserve_turns_through: Option<Arc<dyn Fn(i64) + Send + Sync>> = takes_seats.then(|| {
        Arc::new(move |through: i64| floors.lock().expect("world").floors.push(through))
            as Arc<dyn Fn(i64) + Send + Sync>
    });
    SessionRuntimePort {
        phase: Arc::new(move || phase.lock().expect("world").phase),
        admission_gate: Arc::new(move || {
            let w = gate.lock().expect("world");
            SessionAdmissionGate {
                can_admit: !w.input_held,
                hold_reason: if w.input_held {
                    Some("draft".to_owned())
                } else {
                    None
                },
                editor_revision: 0,
                turn_epoch: w.epoch,
            }
        }),
        admit_external_message: Arc::new(move |input| {
            admit_into(&mut admit.lock().expect("world"), &input)
        }),
        reserve_turns_through,
        list_admitted_deliveries: Arc::new(move || AdmissionLedger {
            pending: ledger.lock().expect("world").pending.clone(),
            emitted: Vec::new(),
        }),
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    store: Arc<dyn GatewayStoreApi>,
    raw_store: Arc<dyn GatewayStoreApi>,
    drain: InboxDrain,
    world: Arc<Mutex<World>>,
    logs: Arc<Mutex<Vec<String>>>,
    record_error: Arc<Mutex<Option<String>>>,
}

/// Delegates every store call to the real SQLite store, with the two failures this test injects.
struct FailingRereserveStore {
    inner: Arc<dyn GatewayStoreApi>,
    fail_rereserve: bool,
    record_error: Arc<Mutex<Option<String>>>,
}

impl GatewayStoreApi for FailingRereserveStore {
    fn on_after_commit_error(&self, listener: ExtensionErrorListener) {
        self.inner.on_after_commit_error(listener)
    }
    fn busy_timeout_ms(&self) -> u64 {
        self.inner.busy_timeout_ms()
    }
    fn now(&self) -> i64 {
        self.inner.now()
    }
    fn identity(&self) -> Result<ProcessIdentity, StoreError> {
        self.inner.identity()
    }
    fn enqueue(&self, request: &EnqueueRequest) -> Result<EnqueueOutcome, StoreError> {
        self.inner.enqueue(request)
    }
    fn intake(&self, request: &IntakeRequest) -> Result<IntakeOutcome, StoreError> {
        self.inner.intake(request)
    }
    fn reconcile(&self, request: &ReconcileRequest) -> Result<ReconcileOutcome, StoreError> {
        self.inner.reconcile(request)
    }
    fn claim(&self, request: &ClaimRequest) -> Result<ClaimOutcome, StoreError> {
        self.inner.claim(request)
    }
    fn record_outcome(&self, request: &RecordOutcomeRequest) -> Result<ClaimOutcome, StoreError> {
        if let Some(message) = self.record_error.lock().expect("record_error").clone() {
            return Err(StoreError::Message(message));
        }
        self.inner.record_outcome(request)
    }
    fn refuse_queued(
        &self,
        now: i64,
        delivery_id: &str,
        reason: RefusalReason,
    ) -> Result<bool, StoreError> {
        self.inner.refuse_queued(now, delivery_id, reason)
    }
    fn rereserve_turn(
        &self,
        delivery_id: &str,
        target_durable_id: &str,
        issued: i64,
    ) -> Result<i64, StoreError> {
        if self.fail_rereserve {
            return Err(StoreError::Message("injected rereserve failure".to_owned()));
        }
        self.inner
            .rereserve_turn(delivery_id, target_durable_id, issued)
    }
    fn hold_queued(
        &self,
        now: i64,
        delivery_id: &str,
        wait_kind: Option<&str>,
    ) -> Result<bool, StoreError> {
        self.inner.hold_queued(now, delivery_id, wait_kind)
    }
    fn refuse_returned(
        &self,
        now: i64,
        delivery_id: &str,
        reason: RefusalReason,
    ) -> Result<bool, StoreError> {
        self.inner.refuse_returned(now, delivery_id, reason)
    }
    fn complete_receipt(
        &self,
        now: i64,
        principal: &str,
        idempotency_key: &str,
        result: &serde_json::Value,
    ) -> Result<bool, StoreError> {
        self.inner
            .complete_receipt(now, principal, idempotency_key, result)
    }
    fn abandon_receipt(
        &self,
        now: i64,
        principal: &str,
        idempotency_key: &str,
        error_note: &str,
    ) -> Result<bool, StoreError> {
        self.inner
            .abandon_receipt(now, principal, idempotency_key, error_note)
    }
    fn delivery_view(&self, delivery_id: &str) -> Result<Option<DeliveryView>, StoreError> {
        self.inner.delivery_view(delivery_id)
    }
    fn receipt_outcome(
        &self,
        request: &ReceiptOutcomeRequest,
    ) -> Result<ReceiptOutcome, StoreError> {
        self.inner.receipt_outcome(request)
    }
    fn refusal_notices(&self, now: i64) -> Result<Vec<RefusalNotice>, StoreError> {
        self.inner.refusal_notices(now)
    }
    fn claim_refusal_notice(
        &self,
        now: i64,
        notice: &RefusalNotice,
        suppress: bool,
    ) -> Result<bool, StoreError> {
        self.inner.claim_refusal_notice(now, notice, suppress)
    }
    fn remote_receipt(
        &self,
        now: i64,
        principal: &str,
        delivery_id: &str,
    ) -> Result<Option<RemoteReceipt>, StoreError> {
        self.inner.remote_receipt(now, principal, delivery_id)
    }
    fn reconcile_remote_receipt(
        &self,
        request: &ReconcileRemoteReceiptRequest,
    ) -> Result<ReceiptOutcome, StoreError> {
        self.inner.reconcile_remote_receipt(request)
    }
    fn tool_receipt_begin(
        &self,
        request: &ToolReceiptBeginRequest,
    ) -> Result<ToolReceiptBegin, StoreError> {
        self.inner.tool_receipt_begin(request)
    }
    fn tool_receipt_settle(&self, request: &ToolReceiptSettleRequest) -> Result<bool, StoreError> {
        self.inner.tool_receipt_settle(request)
    }
    fn tool_receipt_revise(&self, request: &ToolReceiptReviseRequest) -> Result<bool, StoreError> {
        self.inner.tool_receipt_revise(request)
    }
    fn tool_receipt_release(&self, scope: &ToolReceiptScope) -> Result<bool, StoreError> {
        self.inner.tool_receipt_release(scope)
    }
    fn list(
        &self,
        target_durable_id: Option<&str>,
        root_id: Option<&str>,
        states: Option<&[DeliveryState]>,
    ) -> Result<Vec<DeliveryRow>, StoreError> {
        self.inner.list(target_durable_id, root_id, states)
    }
    fn is_referenced(&self, durable_id: &str) -> Result<bool, StoreError> {
        self.inner.is_referenced(durable_id)
    }
    fn backlogs(
        &self,
        durable_ids: &[String],
    ) -> Result<BTreeMap<String, super::super::backlog::TargetBacklog>, StoreError> {
        self.inner.backlogs(durable_ids)
    }
    fn journal_mode(&self) -> Result<String, StoreError> {
        self.inner.journal_mode()
    }
    fn stats(&self) -> GatewayStoreStats {
        self.inner.stats()
    }
    fn register_incarnation(
        &self,
        durable_id: &str,
        incarnation: &str,
        endpoint_socket: Option<&str>,
        endpoint_kind: Option<&str>,
    ) -> Result<(), StoreError> {
        self.inner
            .register_incarnation(durable_id, incarnation, endpoint_socket, endpoint_kind)
    }
    fn clear_endpoint(&self, durable_id: &str, incarnation: &str) -> Result<(), StoreError> {
        self.inner.clear_endpoint(durable_id, incarnation)
    }
    fn session_endpoint(
        &self,
        durable_id: &str,
    ) -> Result<Option<(String, String, String)>, StoreError> {
        self.inner.session_endpoint(durable_id)
    }
    fn register_store_extension(
        &self,
        descriptor: &StoreExtensionRegistration,
        now: i64,
        restored_at: Option<i64>,
    ) -> StoreExtensionResult<i64> {
        self.inner
            .register_store_extension(descriptor, now, restored_at)
    }
    fn extension_call(
        &self,
        name: &str,
        op: &str,
        args: &serde_json::Value,
        now: i64,
    ) -> StoreExtensionResult<serde_json::Value> {
        self.inner.extension_call(name, op, args, now)
    }
    fn session_callable_ops(&self) -> Vec<DeclaredSessionOp> {
        self.inner.session_callable_ops()
    }
    fn extension_session_await(
        &self,
        name: &str,
        op: &str,
        args: &serde_json::Value,
        caller: &SessionCaller,
        now: i64,
    ) -> StoreExtensionResult<serde_json::Value> {
        self.inner
            .extension_session_await(name, op, args, caller, now)
    }
    fn record_thread_creation(
        &self,
        record: &super::super::store_extension_facade::ThreadCreationRecord,
        now: i64,
    ) -> Result<(), StoreError> {
        self.inner.record_thread_creation(record, now)
    }
    fn thread_opener(
        &self,
        created: &str,
    ) -> Result<Option<super::super::store_ledger_ops::ThreadOpener>, StoreError> {
        self.inner.thread_opener(created)
    }
    fn thread_openers(
        &self,
        created: &[String],
    ) -> Result<BTreeMap<String, super::super::store_ledger_ops::ThreadOpener>, StoreError> {
        self.inner.thread_openers(created)
    }
    fn thread_children(
        &self,
        creator: &str,
    ) -> Result<Vec<super::super::store_ledger_ops::ThreadChild>, StoreError> {
        self.inner.thread_children(creator)
    }
    fn hand_over_thread(
        &self,
        request: &super::super::store_ledger_ops::HandOverRequest,
        now: i64,
    ) -> Result<super::super::store_ledger_ops::HandOverResult, StoreError> {
        self.inner.hand_over_thread(request, now)
    }
    fn set_thread_metadata(
        &self,
        durable_id: &str,
        value: &serde_json::Value,
        updated_by: Option<&str>,
        now: i64,
    ) -> Result<super::super::store_ledger_ops::SetMetadataResult, StoreError> {
        self.inner
            .set_thread_metadata(durable_id, value, updated_by, now)
    }
    fn thread_metadata(
        &self,
        durable_id: &str,
    ) -> Result<Option<super::super::store_ledger_ops::ThreadMetadata>, StoreError> {
        self.inner.thread_metadata(durable_id)
    }
    fn mark_notice_seen(
        &self,
        durable_id: &str,
        notice_id: &str,
        now: i64,
    ) -> Result<bool, StoreError> {
        self.inner.mark_notice_seen(durable_id, notice_id, now)
    }
    fn forget_notice_seen(&self, durable_id: &str, notice_id: &str) -> Result<(), StoreError> {
        self.inner.forget_notice_seen(durable_id, notice_id)
    }
}

fn fixture() -> Fixture {
    fixture_with(false)
}

/// A drain over an engine that takes promised seats (upstream `reservedTurns`).
fn seating_fixture() -> Fixture {
    fixture_with(true)
}

fn fixture_with(takes_seats: bool) -> Fixture {
    fixture_with_store(takes_seats, false)
}

fn fixture_with_store(takes_seats: bool, fail_rereserve: bool) -> Fixture {
    let dir = tempfile::tempdir().expect("temp dir");
    let raw_store: Arc<dyn GatewayStoreApi> = create_gateway_store(GatewayStoreOptions::new(
        dir.path().to_string_lossy().into_owned(),
    ))
    .expect("store");
    let record_error = Arc::new(Mutex::new(None));
    let store: Arc<dyn GatewayStoreApi> = Arc::new(FailingRereserveStore {
        inner: raw_store.clone(),
        fail_rereserve,
        record_error: Arc::clone(&record_error),
    });
    let world = world();
    let logs = Arc::new(Mutex::new(Vec::new()));
    let drain_logs = Arc::clone(&logs);
    let drain = InboxDrain::new(InboxDrainOptions {
        store: store.clone(),
        runtime: port(&world, takes_seats),
        durable_id: "receiver".into(),
        session_path: Arc::new(|| None),
        now: Some(Arc::new(|| 1_001)),
        log: Some(Arc::new(move |line: &str| {
            drain_logs.lock().expect("logs").push(line.to_owned())
        })),
        notify: None,
        on_admitted: None,
        on_notice_admitted: None,
        admit_intake: None,
        wake_gated: None,
    });
    Fixture {
        _dir: dir,
        store,
        raw_store,
        drain,
        world,
        logs,
        record_error,
    }
}

fn send(
    store: &Arc<dyn GatewayStoreApi>,
    id: &str,
    mode: GatewayDeliveryMode,
    expected_turn_id: Option<i64>,
) {
    let outcome = store
        .enqueue(&EnqueueRequest {
            provenance: Provenance {
                workspace: "w".into(),
                project: "p".into(),
                lane: None,
                session: None,
            },
            now: 1_000,
            delivery_id: id.into(),
            target_durable_id: "receiver".into(),
            sender_principal: "session:sender".into(),
            rate_principal: None,
            sender_node: "sender".into(),
            sender_turn: None,
            cause_delivery_id: None,
            claimed_root_id: None,
            origin: EnvelopeOrigin::Session {
                session: "sender".into(),
            },
            actor: "planner".into(),
            body: id.into(),
            mode,
            expected_turn_id,
            receipt: ReceiptRef {
                idempotency_key: id.into(),
                args_hash: id.into(),
            },
            endpoint_kind: None,
            collapse_key: None,
            notice: None,
        })
        .expect("enqueue");
    assert!(
        matches!(outcome, EnqueueOutcome::Inserted { .. }),
        "{outcome:?}"
    );
}

fn row(store: &Arc<dyn GatewayStoreApi>, id: &str) -> DeliveryRow {
    store.delivery_view(id).expect("view").expect("row").row
}

fn claim(store: &Arc<dyn GatewayStoreApi>, id: &str, lane: EffectiveLane) -> DeliveryRow {
    let claimed = store
        .claim(&ClaimRequest {
            now: 1_001,
            delivery_id: id.into(),
            incarnation: None,
            self_identity: store.identity().expect("identity"),
            lane,
        })
        .expect("claim");
    match claimed {
        ClaimOutcome::Claimed { row } => *row,
        other => panic!("expected {id} claimed, got {other:?}"),
    }
}

fn start_pass(fixture: &Fixture) -> InboxDrainResult {
    fixture
        .drain
        .drain(&DrainWakeEvent {
            reason: WakeReason::Start,
            delivery_ids: None,
        })
        .expect("drain pass")
}

fn kinds(result: &InboxDrainResult) -> Vec<(String, ExternalAdmissionKind)> {
    result
        .admitted
        .iter()
        .map(|admission| (admission.delivery_id.clone(), admission.kind))
        .collect()
}

#[test]
fn deliveries_to_an_idle_session_join_one_start_that_is_admitted_last() {
    let fixture = fixture();
    for id in ["d-1", "d-2", "d-3"] {
        send(&fixture.store, id, GatewayDeliveryMode::Auto, None);
    }

    let result = start_pass(&fixture);

    let world = fixture.world.lock().expect("world");
    assert_eq!(
        world.calls,
        vec![
            ("steer", "d-2".to_owned()),
            ("steer", "d-3".to_owned()),
            ("start", "d-1".to_owned())
        ],
        "the start carries the rows that joined it, and is admitted after them"
    );
    assert_eq!(
        world.when_idle,
        vec![
            ("d-2".to_owned(), Some(WhenIdle::Queue)),
            ("d-3".to_owned(), Some(WhenIdle::Queue)),
            ("d-1".to_owned(), None)
        ]
    );
    assert_eq!(
        kinds(&result),
        vec![
            ("d-1".to_owned(), ExternalAdmissionKind::Started),
            ("d-2".to_owned(), ExternalAdmissionKind::Steered),
            ("d-3".to_owned(), ExternalAdmissionKind::Steered)
        ],
        "the pass reports its rows in queue order"
    );
    let lane = |id: &str| row(&fixture.store, id).mode_effective;
    assert_eq!(lane("d-1"), Some(EffectiveLane::Start));
    assert_eq!(lane("d-2"), Some(EffectiveLane::Steer));
    assert_eq!(lane("d-3"), Some(EffectiveLane::Steer));
}

#[test]
fn a_single_delivery_to_an_idle_session_starts_it_without_a_join() {
    let fixture = fixture();
    send(&fixture.store, "d-1", GatewayDeliveryMode::Auto, None);

    let result = start_pass(&fixture);

    assert_eq!(
        kinds(&result),
        vec![("d-1".to_owned(), ExternalAdmissionKind::Started)]
    );
    let world = fixture.world.lock().expect("world");
    assert_eq!(world.calls, vec![("start", "d-1".to_owned())]);
    assert_eq!(world.when_idle, vec![("d-1".to_owned(), None)]);
}

#[test]
fn an_auto_row_decided_as_a_start_is_steered_into_a_run_that_began_before_its_admission() {
    let fixture = fixture();
    send(&fixture.store, "d-1", GatewayDeliveryMode::Auto, None);
    let queued = row(&fixture.store, "d-1");
    let claimed = claim(&fixture.store, "d-1", EffectiveLane::Start);
    {
        let mut world = fixture.world.lock().expect("world");
        world.phase = RuntimePhase::MidTurn;
        world.epoch = 1;
    }

    let mut out = DrainOutputs::default();
    let step = fixture
        .drain
        .admit_claimed(&mut out, &queued, &claimed, false)
        .expect("admit");

    assert_eq!(step, AdmitStep::Next);
    assert_eq!(
        out.admitted,
        vec![Admission {
            delivery_id: "d-1".into(),
            kind: ExternalAdmissionKind::Steered
        }]
    );
    assert_eq!(
        fixture.world.lock().expect("world").calls,
        vec![("steer", "d-1".to_owned())]
    );
    assert_eq!(
        row(&fixture.store, "d-1").mode_effective,
        Some(EffectiveLane::Steer)
    );
}

#[test]
fn an_auto_row_decided_as_a_steer_is_steered_into_the_turn_that_replaced_the_one_it_was_decided_on()
{
    let fixture = fixture();
    {
        let mut world = fixture.world.lock().expect("world");
        world.phase = RuntimePhase::MidTurn;
        world.epoch = 1;
    }
    send(&fixture.store, "d-1", GatewayDeliveryMode::Auto, None);
    let queued = row(&fixture.store, "d-1");
    let claimed = claim(&fixture.store, "d-1", EffectiveLane::Steer);
    fixture.world.lock().expect("world").epoch = 2;

    let mut out = DrainOutputs::default();
    let step = fixture
        .drain
        .admit_claimed(&mut out, &queued, &claimed, false)
        .expect("admit");

    assert_eq!(step, AdmitStep::Next);
    assert_eq!(
        out.admitted,
        vec![Admission {
            delivery_id: "d-1".into(),
            kind: ExternalAdmissionKind::Steered
        }]
    );
    assert_eq!(
        fixture.world.lock().expect("world").calls,
        vec![("steer", "d-1".to_owned())]
    );
    let steered = row(&fixture.store, "d-1");
    assert_eq!(steered.state, DeliveryState::Admitted);
    assert_eq!(steered.mode_effective, Some(EffectiveLane::Steer));
}

#[test]
fn deliveries_to_a_running_turn_are_steered_together_in_send_order() {
    let fixture = fixture();
    {
        let mut world = fixture.world.lock().expect("world");
        world.phase = RuntimePhase::MidTurn;
        world.epoch = 1;
    }
    for id in ["d-1", "d-2", "d-3"] {
        send(&fixture.store, id, GatewayDeliveryMode::Auto, None);
    }

    let result = start_pass(&fixture);

    assert_eq!(
        kinds(&result),
        vec![
            ("d-1".to_owned(), ExternalAdmissionKind::Steered),
            ("d-2".to_owned(), ExternalAdmissionKind::Steered),
            ("d-3".to_owned(), ExternalAdmissionKind::Steered)
        ]
    );
    let world = fixture.world.lock().expect("world");
    assert_eq!(
        world.calls,
        vec![
            ("steer", "d-1".to_owned()),
            ("steer", "d-2".to_owned()),
            ("steer", "d-3".to_owned())
        ],
        "one run takes every steer, in the order they were sent"
    );
    assert!(
        world
            .when_idle
            .iter()
            .all(|(_, when_idle)| when_idle.is_none()),
        "a run that began needs no join: {:?}",
        world.when_idle
    );
}

#[test]
fn an_explicit_follow_up_decided_as_a_start_still_queues_behind_a_run_that_began() {
    let fixture = fixture();
    send(&fixture.store, "d-1", GatewayDeliveryMode::FollowUp, None);
    let queued = row(&fixture.store, "d-1");
    let claimed = claim(&fixture.store, "d-1", EffectiveLane::Start);
    fixture.world.lock().expect("world").phase = RuntimePhase::MidTurn;

    let mut out = DrainOutputs::default();
    fixture
        .drain
        .admit_claimed(&mut out, &queued, &claimed, false)
        .expect("admit");

    assert_eq!(
        out.admitted,
        vec![Admission {
            delivery_id: "d-1".into(),
            kind: ExternalAdmissionKind::Queued
        }]
    );
    assert_eq!(
        fixture.world.lock().expect("world").calls,
        vec![("followUp", "d-1".to_owned())]
    );
    assert_eq!(
        row(&fixture.store, "d-1").mode_effective,
        Some(EffectiveLane::FollowUp)
    );
}

#[test]
fn an_auto_row_decided_as_a_start_queues_as_an_approval_wait_when_the_session_waits_on_a_question()
{
    let fixture = fixture();
    send(&fixture.store, "d-1", GatewayDeliveryMode::Auto, None);
    let queued = row(&fixture.store, "d-1");
    let claimed = claim(&fixture.store, "d-1", EffectiveLane::Start);
    fixture.world.lock().expect("world").phase = RuntimePhase::WaitingQuestion;

    let mut out = DrainOutputs::default();
    fixture
        .drain
        .admit_claimed(&mut out, &queued, &claimed, false)
        .expect("admit");

    assert_eq!(
        out.admitted,
        vec![Admission {
            delivery_id: "d-1".into(),
            kind: ExternalAdmissionKind::Queued
        }]
    );
    assert_eq!(
        row(&fixture.store, "d-1").wait_kind.as_deref(),
        Some("approval")
    );
}

#[test]
fn rows_to_a_compacting_session_queue_and_none_is_reported_as_steered() {
    let fixture = fixture();
    fixture.world.lock().expect("world").phase = RuntimePhase::Compacting;
    for id in ["d-1", "d-2"] {
        send(&fixture.store, id, GatewayDeliveryMode::Auto, None);
    }

    let result = start_pass(&fixture);

    assert_eq!(
        kinds(&result),
        vec![
            ("d-1".to_owned(), ExternalAdmissionKind::Queued),
            ("d-2".to_owned(), ExternalAdmissionKind::Queued)
        ]
    );
}

#[test]
fn an_auto_row_the_engine_answers_turn_conflict_is_queued_again_once_and_admitted_once_by_the_next_pass()
 {
    let fixture = fixture();
    fixture.world.lock().expect("world").conflicts = 1;
    send(&fixture.store, "d-1", GatewayDeliveryMode::Auto, None);

    let first = start_pass(&fixture);

    assert!(first.admitted.is_empty(), "{first:?}");
    assert_eq!(row(&fixture.store, "d-1").state, DeliveryState::Queued);
    let second = fixture
        .drain
        .drain(&DrainWakeEvent {
            reason: WakeReason::Inbox,
            delivery_ids: None,
        })
        .expect("second pass");
    assert_eq!(
        kinds(&second),
        vec![("d-1".to_owned(), ExternalAdmissionKind::Started)]
    );
    let world = fixture.world.lock().expect("world");
    assert_eq!(
        world.calls.iter().filter(|(_, id)| id == "d-1").count(),
        1,
        "the engine took the delivery exactly once"
    );
}

#[test]
fn an_explicit_row_the_engine_answers_turn_conflict_is_refused_not_queued_again() {
    let fixture = fixture();
    fixture.world.lock().expect("world").conflicts = 1;
    send(&fixture.store, "d-1", GatewayDeliveryMode::FollowUp, None);

    let result = start_pass(&fixture);

    assert_eq!(
        kinds(&result),
        vec![("d-1".to_owned(), ExternalAdmissionKind::TurnConflict)]
    );
    let refused = row(&fixture.store, "d-1");
    assert_eq!(refused.state, DeliveryState::Refused);
    assert_eq!(refused.reason.as_deref(), Some("turn_conflict"));
}

#[test]
fn a_turn_pinned_steer_whose_turn_ended_never_joins_a_new_turn_and_is_refused() {
    let fixture = fixture();
    send(&fixture.store, "d-1", GatewayDeliveryMode::Steer, Some(1));
    let queued = row(&fixture.store, "d-1");
    let claimed = claim(&fixture.store, "d-1", EffectiveLane::Steer);

    let mut out = DrainOutputs::default();
    fixture
        .drain
        .admit_claimed(&mut out, &queued, &claimed, true)
        .expect("admit");

    assert_eq!(
        out.outcomes,
        vec![("d-1".to_owned(), GatewayAdmissionKind::NotSteerable)]
    );
    assert!(fixture.world.lock().expect("world").calls.is_empty());
    let refused = row(&fixture.store, "d-1");
    assert_eq!(refused.state, DeliveryState::Refused);
    assert_eq!(refused.reason.as_deref(), Some("not_steerable"));
}

#[test]
fn a_reserved_follow_up_starts_at_its_promised_turn() {
    let fixture = seating_fixture();
    send(&fixture.store, "d-1", GatewayDeliveryMode::FollowUp, None);
    let queued = row(&fixture.store, "d-1");
    let promised = queued.reserved_turn_epoch.expect("promised at enqueue");
    let claimed = claim(&fixture.store, "d-1", EffectiveLane::Start);

    let mut out = DrainOutputs::default();
    fixture
        .drain
        .admit_claimed(&mut out, &queued, &claimed, false)
        .expect("admit");

    let world = fixture.world.lock().expect("world");
    assert_eq!(world.seats, vec![Some(promised)]);
    assert_eq!(world.calls, vec![("start", "d-1".to_owned())]);
    assert_eq!(
        out.outcomes,
        vec![("d-1".to_owned(), GatewayAdmissionKind::Started)]
    );
}

#[test]
fn a_reserved_follow_up_the_engine_answers_busy_waits_held_not_admitted() {
    let fixture = seating_fixture();
    fixture.world.lock().expect("world").scripted =
        std::collections::VecDeque::from([ExternalAdmissionKind::Busy]);
    send(&fixture.store, "d-1", GatewayDeliveryMode::FollowUp, None);
    let queued = row(&fixture.store, "d-1");
    let claimed = claim(&fixture.store, "d-1", EffectiveLane::Start);

    let mut out = DrainOutputs::default();
    fixture
        .drain
        .admit_claimed(&mut out, &queued, &claimed, false)
        .expect("admit");

    let held = row(&fixture.store, "d-1");
    assert_eq!(
        held.state,
        DeliveryState::Queued,
        "busy retry never records admitted"
    );
    assert_eq!(held.reserved_turn_epoch, queued.reserved_turn_epoch);
    assert_eq!(
        out.admitted,
        vec![Admission {
            delivery_id: "d-1".to_owned(),
            kind: ExternalAdmissionKind::Queued,
        }]
    );
    assert!(
        out.outcomes.is_empty(),
        "nothing was admitted: {:?}",
        out.outcomes
    );
}

#[test]
fn a_reserved_follow_up_rereserved_after_a_conflict_starting_busy_waits_held() {
    let fixture = seating_fixture();
    fixture.world.lock().expect("world").scripted = std::collections::VecDeque::from([
        ExternalAdmissionKind::TurnConflict,
        ExternalAdmissionKind::Busy,
    ]);
    fixture.world.lock().expect("world").epoch = 5;
    send(&fixture.store, "d-1", GatewayDeliveryMode::FollowUp, None);
    let queued = row(&fixture.store, "d-1");
    let claimed = claim(&fixture.store, "d-1", EffectiveLane::Start);

    let mut out = DrainOutputs::default();
    fixture
        .drain
        .admit_claimed(&mut out, &queued, &claimed, false)
        .expect("admit");

    let held = row(&fixture.store, "d-1");
    assert_eq!(
        held.state,
        DeliveryState::Queued,
        "retry-Busy must hold, never admit"
    );
    assert!(
        held.reserved_turn_epoch.expect("re-promised")
            > queued.reserved_turn_epoch.expect("promised")
    );
    assert!(
        out.outcomes.is_empty(),
        "nothing admitted: {:?}",
        out.outcomes
    );
    let world = fixture.world.lock().expect("world");
    assert_eq!(
        world.seats.len(),
        2,
        "first attempt plus the rereserved retry"
    );
    assert_eq!(world.seats[1], held.reserved_turn_epoch);
}

#[test]
fn a_reserved_follow_up_rereserved_after_a_conflict_and_held_is_recorded_held_not_requeued() {
    // `held` is not `busy`: the engine took the delivery under a hold (it was delivered), so it is recorded
    // admitted as held, never requeued to be delivered a second time.
    let fixture = seating_fixture();
    fixture.world.lock().expect("world").scripted = std::collections::VecDeque::from([
        ExternalAdmissionKind::TurnConflict,
        ExternalAdmissionKind::Held,
    ]);
    fixture.world.lock().expect("world").epoch = 5;
    send(&fixture.store, "d-1", GatewayDeliveryMode::FollowUp, None);
    let queued = row(&fixture.store, "d-1");
    let claimed = claim(&fixture.store, "d-1", EffectiveLane::Start);

    let mut out = DrainOutputs::default();
    fixture
        .drain
        .admit_claimed(&mut out, &queued, &claimed, false)
        .expect("admit");

    let recorded = row(&fixture.store, "d-1");
    assert_eq!(recorded.state, DeliveryState::Admitted);
    assert_eq!(recorded.admission_kind.as_deref(), Some("held"));
    assert_eq!(
        out.outcomes,
        vec![("d-1".to_owned(), GatewayAdmissionKind::Held)]
    );
    let world = fixture.world.lock().expect("world");
    assert_eq!(
        world.floors,
        vec![recorded.reserved_turn_epoch.expect("re-promised")],
        "the engine learned the new promise before the retry"
    );
}

#[test]
fn two_follow_ups_are_promised_distinct_turns_in_enqueue_order() {
    let fixture = fixture();
    send(&fixture.store, "d-1", GatewayDeliveryMode::FollowUp, None);
    send(&fixture.store, "d-2", GatewayDeliveryMode::FollowUp, None);
    let first = row(&fixture.store, "d-1")
        .reserved_turn_epoch
        .expect("first promised");
    let second = row(&fixture.store, "d-2")
        .reserved_turn_epoch
        .expect("second promised");
    assert_eq!(second, first + 1, "two senders never promise one id");
}

#[test]
fn a_reserved_follow_up_conflicted_then_rereserved_starts_at_the_new_seat() {
    let fixture = seating_fixture();
    // First admit conflicts (a run took the promised id); the rereserved retry then starts normally.
    fixture.world.lock().expect("world").scripted =
        std::collections::VecDeque::from([ExternalAdmissionKind::TurnConflict]);
    fixture.world.lock().expect("world").epoch = 5;
    send(&fixture.store, "d-1", GatewayDeliveryMode::FollowUp, None);
    let queued = row(&fixture.store, "d-1");
    let promised = queued.reserved_turn_epoch.expect("promised");
    let claimed = claim(&fixture.store, "d-1", EffectiveLane::Start);

    let mut out = DrainOutputs::default();
    fixture
        .drain
        .admit_claimed(&mut out, &queued, &claimed, false)
        .expect("admit");

    let world = fixture.world.lock().expect("world");
    assert_eq!(
        world.seats.len(),
        2,
        "first attempt plus the rereserved retry"
    );
    assert_eq!(world.seats[0], Some(promised));
    let reseated = world.seats[1].expect("retry seat");
    assert!(
        reseated > promised,
        "rereserve promises a fresh id past the taken one"
    );
    assert_eq!(world.calls, vec![("start", "d-1".to_owned())]);
    assert_eq!(
        out.outcomes,
        vec![("d-1".to_owned(), GatewayAdmissionKind::Started)]
    );
    let stored = row(&fixture.store, "d-1");
    assert_eq!(
        stored.reserved_turn_epoch,
        Some(reseated),
        "the store keeps the re-reserved id"
    );
    assert_eq!(
        stored.turn_epoch,
        Some(reseated),
        "the receipt's turn id is the re-reserved seat"
    );
    assert_eq!(
        world.floors,
        vec![reseated],
        "the engine learned the new promise"
    );
}

#[test]
fn a_reserved_follow_up_conflicting_past_the_cap_waits_held() {
    let fixture = seating_fixture();
    // The engine keeps answering turn_conflict: the drain must stop re-promising after the cap.
    fixture.world.lock().expect("world").scripted = std::collections::VecDeque::from([
        ExternalAdmissionKind::TurnConflict,
        ExternalAdmissionKind::TurnConflict,
        ExternalAdmissionKind::TurnConflict,
        ExternalAdmissionKind::TurnConflict,
        ExternalAdmissionKind::TurnConflict,
    ]);
    fixture.world.lock().expect("world").epoch = 5;
    send(&fixture.store, "d-1", GatewayDeliveryMode::FollowUp, None);
    let queued = row(&fixture.store, "d-1");
    let claimed = claim(&fixture.store, "d-1", EffectiveLane::Start);

    let mut out = DrainOutputs::default();
    fixture
        .drain
        .admit_claimed(&mut out, &queued, &claimed, false)
        .expect("admit");

    let world = fixture.world.lock().expect("world");
    assert_eq!(
        world.seats.len(),
        4,
        "first attempt plus three capped rereserves"
    );
    let held = row(&fixture.store, "d-1");
    assert_eq!(
        held.state,
        DeliveryState::Queued,
        "past the cap the row waits held"
    );
    assert!(
        out.outcomes.is_empty(),
        "nothing admitted: {:?}",
        out.outcomes
    );
}

#[test]
fn a_follow_up_on_an_engine_that_takes_no_seat_is_admitted_as_before() {
    // upstream `reservedTurns`: without the engine's seat the promised id is only a receipt; the follow-up is
    // decided by the live table and no `start_turn_epoch` is sent.
    let fixture = fixture();
    send(&fixture.store, "d-1", GatewayDeliveryMode::FollowUp, None);
    let queued = row(&fixture.store, "d-1");
    assert!(
        queued.reserved_turn_epoch.is_some(),
        "the store still promises an id"
    );
    let claimed = claim(&fixture.store, "d-1", EffectiveLane::Start);

    let mut out = DrainOutputs::default();
    fixture
        .drain
        .admit_claimed(&mut out, &queued, &claimed, false)
        .expect("admit");

    let world = fixture.world.lock().expect("world");
    assert_eq!(
        world.seats,
        vec![None],
        "no seat is sent to an engine that takes none"
    );
    assert!(world.floors.is_empty());
}

#[test]
fn a_failed_rereserve_logs_requeues_attempt_and_stops_before_the_next_row() {
    let fixture = fixture_with_store(true, true);
    // First admit conflicts on the promised seat; the re-promise then fails in the store.
    fixture.world.lock().expect("world").scripted =
        std::collections::VecDeque::from([ExternalAdmissionKind::TurnConflict]);
    fixture.world.lock().expect("world").epoch = 5;
    send(&fixture.store, "d-1", GatewayDeliveryMode::FollowUp, None);
    send(&fixture.store, "d-2", GatewayDeliveryMode::FollowUp, None);
    let queued_one = row(&fixture.raw_store, "d-1");
    let claimed_one = claim(&fixture.raw_store, "d-1", EffectiveLane::Start);
    let _queued_two = row(&fixture.raw_store, "d-2");

    let mut out = DrainOutputs::default();
    let step = fixture
        .drain
        .admit_claimed(&mut out, &queued_one, &claimed_one, false)
        .expect("admit step is returned, not a store error");

    assert_eq!(step, AdmitStep::Stop);
    assert!(
        out.admitted.is_empty(),
        "nothing admitted: {:?}",
        out.admitted
    );
    assert!(
        out.outcomes.is_empty(),
        "no outcome recorded: {:?}",
        out.outcomes
    );
    let logs = fixture.logs.lock().expect("logs").clone();
    assert!(
        logs.iter()
            .any(|line| line.contains("failed to re-promise turn")),
        "the rereserve failure is logged before any requeue attempt: {logs:?}"
    );
    let after = row(&fixture.raw_store, "d-1");
    assert_eq!(
        after.state,
        DeliveryState::Queued,
        "the row was requeued: {after:?}"
    );
    assert_eq!(
        fixture.world.lock().expect("world").seats.len(),
        1,
        "only the first (conflicting) admit ran; the retry never reached the engine"
    );
    let untouched = row(&fixture.raw_store, "d-2");
    assert_eq!(untouched.state, DeliveryState::Queued);
    assert_eq!(
        untouched.mode_effective, None,
        "the following row was not processed"
    );
}

#[test]
fn a_failed_requeue_after_rereserve_failure_is_logged_and_still_stops() {
    let fixture = fixture_with_store(true, true);
    fixture.world.lock().expect("world").scripted =
        std::collections::VecDeque::from([ExternalAdmissionKind::TurnConflict]);
    fixture.world.lock().expect("world").epoch = 5;
    send(&fixture.store, "d-1", GatewayDeliveryMode::FollowUp, None);
    let queued = row(&fixture.raw_store, "d-1");
    let claimed = claim(&fixture.raw_store, "d-1", EffectiveLane::Start);
    *fixture.record_error.lock().expect("record_error") =
        Some("injected record failure".to_owned());

    let mut out = DrainOutputs::default();
    let step = fixture
        .drain
        .admit_claimed(&mut out, &queued, &claimed, false)
        .expect("record failure does not escape as an error");

    assert_eq!(step, AdmitStep::Stop);
    let logs = fixture.logs.lock().expect("logs").clone();
    assert!(
        logs.iter()
            .any(|line| line.contains("failed to re-promise turn")),
        "{logs:?}"
    );
    assert!(
        logs.iter()
            .any(|line| line.contains("failed to requeue after re-promise failure")),
        "the requeue failure is itself logged: {logs:?}"
    );
    assert!(out.admitted.is_empty() && out.outcomes.is_empty());
}

/// #16797: a hold released by the next submission is retried by any later wake reading the live gate, even at the
/// same editor revision and for a reason that used to be non-releasing (`command`/`inbox`).
fn released_input_hold_is_retried_on(reason: WakeReason) {
    let fixture = fixture();
    {
        let mut world = fixture.world.lock().expect("world");
        world.phase = RuntimePhase::MidTurn;
        world.epoch = 1;
    }
    send(&fixture.store, "d-1", GatewayDeliveryMode::Auto, None);
    send(&fixture.store, "d-2", GatewayDeliveryMode::Auto, None);

    // The input hold is active before the wakes and stays set through both passes.
    fixture.world.lock().expect("world").input_held = true;
    let held_inbox = fixture
        .drain
        .drain(&DrainWakeEvent {
            reason: WakeReason::Inbox,
            delivery_ids: None,
        })
        .expect("held inbox pass");
    assert!(
        held_inbox
            .admitted
            .iter()
            .all(|admission| admission.kind == ExternalAdmissionKind::HeldDraft),
        "{held_inbox:?}"
    );
    fixture
        .drain
        .drain(&DrainWakeEvent {
            reason: WakeReason::Command,
            delivery_ids: None,
        })
        .expect("held command pass");
    assert_eq!(row(&fixture.store, "d-1").attempt, 0);
    assert_eq!(row(&fixture.store, "d-2").attempt, 0);

    // The submission edge is late (command) or never arrives (inbox): ending input releases the live gate without an
    // editor revision change.
    fixture.world.lock().expect("world").input_held = false;
    let result = fixture
        .drain
        .drain(&DrainWakeEvent {
            reason,
            delivery_ids: None,
        })
        .expect("retry pass");

    assert_eq!(
        kinds(&result),
        vec![
            ("d-1".to_owned(), ExternalAdmissionKind::Steered),
            ("d-2".to_owned(), ExternalAdmissionKind::Steered),
        ]
    );
    let world = fixture.world.lock().expect("world");
    assert!(world.calls.contains(&("steer", "d-1".to_owned())));
    assert!(world.calls.contains(&("steer", "d-2".to_owned())));
    drop(world);
    assert_eq!(row(&fixture.store, "d-1").state, DeliveryState::Admitted);
    assert_eq!(row(&fixture.store, "d-2").state, DeliveryState::Admitted);
    assert_eq!(row(&fixture.store, "d-1").attempt, 1);
    assert_eq!(row(&fixture.store, "d-2").attempt, 1);
}

#[test]
fn a_command_wake_retries_a_released_input_hold_without_waiting_for_submission() {
    released_input_hold_is_retried_on(WakeReason::Command);
}

#[test]
fn an_inbox_wake_retries_a_released_input_hold_without_waiting_for_submission() {
    released_input_hold_is_retried_on(WakeReason::Inbox);
}

#[test]
fn a_draft_hold_between_claim_and_admission_keeps_the_delivery_queued_until_the_next_pass() {
    // The real-engine tail of the upstream case (submit, tool boundary, transcript `applied`, tokens on disk) has no
    // control-endpoint/ledger harness in this fork; the drain/store seam is what is asserted here.
    let fixture = fixture();
    send(&fixture.store, "d-1", GatewayDeliveryMode::Auto, None);
    fixture.world.lock().expect("world").scripted =
        std::collections::VecDeque::from([ExternalAdmissionKind::HeldDraft]);

    let held = start_pass(&fixture);
    assert_eq!(
        kinds(&held),
        vec![("d-1".to_owned(), ExternalAdmissionKind::HeldDraft)]
    );
    let held_row = row(&fixture.store, "d-1");
    assert_eq!(held_row.state, DeliveryState::Queued, "{held_row:?}");
    assert_eq!(
        held_row.attempt, 1,
        "the claim bumped once; the requeue does not"
    );

    // The draft ends and the next wake re-reads the live gate: the stale held revision does not block, and the row is
    // claimed once more and admitted.
    let result = fixture
        .drain
        .drain(&DrainWakeEvent {
            reason: WakeReason::Submission,
            delivery_ids: None,
        })
        .expect("retry pass");
    assert_eq!(
        kinds(&result),
        vec![("d-1".to_owned(), ExternalAdmissionKind::Started)]
    );
    let admitted_row = row(&fixture.store, "d-1");
    assert_eq!(
        admitted_row.state,
        DeliveryState::Admitted,
        "{admitted_row:?}"
    );
    assert_eq!(admitted_row.attempt, 2);
}
