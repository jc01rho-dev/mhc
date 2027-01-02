//! The receiver half's entry point: the session's own control surface (senpi `pi.session`) as the thread component
//! reads it, and the control endpoint it registers so that another session's delivery reaches this one.
//!
//! Upstream counterpart: `thread/gateway/registration.ts`. As upstream does, the surface is typed structurally here, so
//! the component depends on no engine crate: the host binds it (`native::NativeThreadHost::session_control`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use maho_ext_api::ExtensionMode;
use serde_json::{Value, json};

use super::adapter::{
    AdmitExternalMessageInput, AdmitResult, BoxFuture, DrainWakeEvent, RuntimePhase,
    SessionAdmissionGate, SessionRuntimePort, WakeReason, WhenIdle,
};
use super::component::GatewayThreadComponent;
use super::endpoint_registry::is_tui_control_socket;
use super::store_api::GatewayStoreApi;
use super::tui_turn::{TuiTurnPublisher, TuiTurnSession};
use super::types::{AdmissionLedger, GatewayDeliveryMode, GatewayEndpointKind};

/// One `session_control_wake` pass's drain: the pass's `SessionControlDrainResult`, `None` for `admitted: []`.
pub type ControlEndpointDrain =
    Arc<dyn Fn(Value) -> BoxFuture<Result<Option<Value>, String>> + Send + Sync>;
/// Releases a registered endpoint.
pub type DisposeControlEndpoint = Arc<dyn Fn() -> BoxFuture<Result<(), String>> + Send + Sync>;

/// senpi `RegisterControlEndpointOptions`.
pub struct RegisterControlEndpointOptions {
    /// The directory whose entries wake the drain (`reason: "inbox"`).
    pub inbox_dir: String,
    pub drain: ControlEndpointDrain,
    /// Asked at clean exit: whether the gateway still names this session.
    pub is_session_referenced: Arc<dyn Fn() -> bool + Send + Sync>,
}

/// senpi `SessionControlRegistration`.
pub enum SessionControlRegistration {
    Registered {
        socket: String,
        dispose: DisposeControlEndpoint,
    },
    Unsupported {
        reason: String,
    },
    Failed {
        reason: String,
    },
}

/// The session's `pi.session` (registration.ts `SessionControlActionsPort`), in the engine's own JSON.
pub trait SessionControlActionsPort: Send + Sync {
    fn admission_gate(&self) -> Value;
    fn admit_external_message(&self, input: Value) -> Result<Value, String>;
    fn list_admitted_deliveries(&self) -> Value;
    fn persist_header_now(&self) -> BoxFuture<Result<(), String>>;
    fn register_control_endpoint(
        &self,
        options: RegisterControlEndpointOptions,
    ) -> BoxFuture<SessionControlRegistration>;
}

/// senpi's ask_user tool per model family and the flag that makes it wait for the answer (component.ts
/// `ASK_USER_WAIT_FLAGS`): such a call holds the run inside the tool until the user answers, so a steer has no turn to
/// enter.
pub fn waits_for_answer(tool_name: &str, args: &Value) -> bool {
    let flag = match tool_name {
        "ask_user_question" => "waitForAnswer",
        "request_user_input" => "wait_for_answer",
        _ => return false,
    };
    args.get(flag).and_then(Value::as_bool) == Some(true)
}

/// The host socket the extension profile's session context names (upstream `hostSocketOf(pi)`). An absent or empty
/// socket is none: senpi's RPC registrar cannot reach a host it cannot name.
pub fn host_socket_of(session_context: &BTreeMap<String, String>) -> Option<&str> {
    session_context
        .get("host_socket")
        .map(String::as_str)
        .filter(|socket| !socket.is_empty())
}

/// Upstream `controlSessionOf`'s mode gate: whether this session can serve a control endpoint at all. Print and JSON
/// sessions install no endpoint, and an RPC session reaches its registrar only through the host's public socket.
/// Deciding before [`register_control_endpoint`] keeps their unused sessions in memory, instead of persisting a header
/// for a registration that can never happen.
pub fn control_endpoint_reachable(mode: ExtensionMode, host_socket: Option<&str>) -> bool {
    match mode {
        ExtensionMode::Print | ExtensionMode::Json => false,
        ExtensionMode::Rpc => host_socket.is_some_and(|socket| !socket.is_empty()),
        ExtensionMode::Tui => true,
    }
}

/// What the session is doing, as the drain's runtime port reads it.
pub struct SessionActivity {
    pub is_idle: Arc<dyn Fn() -> bool + Send + Sync>,
    pub is_compacting: Arc<dyn Fn() -> bool + Send + Sync>,
    /// The tool calls of the questions the session waits on ([`waits_for_answer`]).
    pub open_questions: Arc<Mutex<BTreeSet<String>>>,
}

/// The drain's view of the session (registration.ts `runtime`): its phase, and admission through `pi.session`.
pub fn session_runtime_port(
    control: Arc<dyn SessionControlActionsPort>,
    activity: SessionActivity,
) -> SessionRuntimePort {
    let gate = control.clone();
    let admit = control.clone();
    let ledger = control;
    SessionRuntimePort {
        phase: Arc::new(move || {
            if (activity.is_compacting)() {
                RuntimePhase::Compacting
            } else if (activity.is_idle)() {
                RuntimePhase::Idle
            } else if activity
                .open_questions
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty()
            {
                RuntimePhase::MidTurn
            } else {
                RuntimePhase::WaitingQuestion
            }
        }),
        admission_gate: Arc::new(move || admission_gate_of(gate.admission_gate())),
        admit_external_message: Arc::new(move |input: AdmitExternalMessageInput| {
            let answer = admit.admit_external_message(admission_input(&input))?;
            serde_json::from_value::<AdmitResult>(answer.clone()).map_err(|error| {
                format!(
                    "the session answered an admission this build cannot read ({error}): {answer}"
                )
            })
        }),
        reserve_turns_through: None,
        list_admitted_deliveries: Arc::new(move || {
            serde_json::from_value::<AdmissionLedger>(ledger.list_admitted_deliveries())
                .unwrap_or_default()
        }),
    }
}

/// The engine's gate; one this build cannot read admits nothing, keeping the engine's hold reason when it gave one.
fn admission_gate_of(gate: Value) -> SessionAdmissionGate {
    serde_json::from_value::<SessionAdmissionGate>(gate.clone()).unwrap_or_else(|_| {
        SessionAdmissionGate {
            can_admit: false,
            hold_reason: Some(
                gate.get("hold_reason")
                    .and_then(Value::as_str)
                    .unwrap_or("unreadable_gate")
                    .to_owned(),
            ),
            editor_revision: 0,
            turn_epoch: 0,
        }
    })
}

/// senpi's `admitExternalMessage` input (adapter.ts `AdmitExternalMessageInput`): `deliverAs` and `whenIdle` keep the
/// engine's names.
pub fn admission_input(input: &AdmitExternalMessageInput) -> Value {
    let deliver_as = match input.deliver_as {
        GatewayDeliveryMode::Steer => "steer",
        GatewayDeliveryMode::FollowUp | GatewayDeliveryMode::Auto => "followUp",
    };
    let mut wire = json!({
        "delivery_id": input.delivery_id,
        "text": input.text,
        "deliverAs": deliver_as,
    });
    if let Some(turn) = input.expected_turn_id {
        wire["expected_turn_id"] = json!(turn);
    }
    if let Some(seat) = input.start_turn_epoch {
        wire["start_turn_epoch"] = json!(seat);
    }
    if let Some(when_idle) = input.when_idle {
        wire["whenIdle"] = json!(match when_idle {
            WhenIdle::Start => "start",
            WhenIdle::Queue => "queue",
        });
    }
    if let Some(sender) = &input.sender {
        wire["sender"] = json!(sender);
    }
    if let Some(display_text) = &input.display_text {
        wire["display_text"] = json!(display_text);
    }
    wire
}

/// senpi's wake as the drain reads it (registration.ts `drainEvent`): a reason the drain does not take is `inbox`.
fn drain_event(event: &Value) -> DrainWakeEvent {
    let reason = event
        .get("reason")
        .cloned()
        .and_then(|reason| serde_json::from_value::<WakeReason>(reason).ok());
    DrainWakeEvent {
        reason: match reason {
            Some(WakeReason::Start) | None => WakeReason::Inbox,
            Some(reason) => reason,
        },
        delivery_ids: event
            .get("delivery_ids")
            .cloned()
            .and_then(|ids| serde_json::from_value::<Vec<String>>(ids).ok()),
    }
}

/// endpoint-registry.ts `endpointKindOf(socket, [])`: a terminal's control socket is named `t-<16 hex digits>.sock`,
/// every other endpoint is a host's.
pub fn endpoint_kind_of(socket: &str) -> GatewayEndpointKind {
    let name = Path::new(socket)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(socket);
    let terminal = name
        .strip_prefix("t-")
        .and_then(|rest| rest.strip_suffix(".sock"))
        .is_some_and(|hash| {
            hash.len() == 16
                && hash
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        });
    if terminal {
        GatewayEndpointKind::Tui
    } else {
        GatewayEndpointKind::RpcHost
    }
}

/// What a turn is doing, as the TUI turn heartbeat reads it (registration.ts `turnPhase`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnPhase {
    Idle,
    Starting,
    Running,
}

struct TurnState {
    phase: TurnPhase,
    publisher: Option<TuiTurnPublisher>,
}

/// The turn heartbeat's shared handle: engine events drive it while the control endpoint attaches
/// the TUI publisher once registration completes (which `session_start` does not await, so a turn
/// may already be starting or running).
#[derive(Clone)]
pub struct ControlTurnHandle {
    state: Arc<Mutex<TurnState>>,
    session: Arc<TuiTurnSession>,
}

impl ControlTurnHandle {
    pub fn new(session: TuiTurnSession) -> Self {
        Self {
            state: Arc::new(Mutex::new(TurnState {
                phase: TurnPhase::Idle,
                publisher: None,
            })),
            session: Arc::new(session),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TurnState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `before_agent_start`: an actual prompt starts the heartbeat; a preview composition must not
    /// consume state (upstream `component.ts`).
    pub fn note_before_agent_start(&self, preview: bool) {
        if !preview {
            self.note_turn_starting();
        }
    }

    /// The engine can dispatch `agent_start` after the provider entered its synchronous work:
    /// publish once before that call. Only an actual `agent_start` arms recurring renewals.
    pub fn note_turn_starting(&self) {
        let mut state = self.lock();
        if state.phase == TurnPhase::Idle {
            state.phase = TurnPhase::Starting;
        }
        if let Some(publisher) = &state.publisher {
            publisher.publish();
        }
    }

    pub fn note_turn_started(&self) {
        let mut state = self.lock();
        state.phase = TurnPhase::Running;
        if let Some(publisher) = &state.publisher {
            publisher.start();
        }
    }

    pub fn note_turn_settled(&self) {
        let mut state = self.lock();
        state.phase = TurnPhase::Idle;
        if let Some(publisher) = &state.publisher {
            publisher.stop();
        }
    }

    /// Stops the heartbeat and clears the phase, before the endpoint disposes.
    pub fn stop(&self) {
        let mut state = self.lock();
        state.phase = TurnPhase::Idle;
        if let Some(publisher) = state.publisher.take() {
            publisher.stop();
        }
    }

    /// Attaches the publisher created for a registered TUI control socket, catching it up with a
    /// turn that started before the registration completed.
    fn attach(&self, publisher: Option<TuiTurnPublisher>) {
        let mut state = self.lock();
        state.publisher = publisher;
        match state.phase {
            TurnPhase::Idle => {}
            TurnPhase::Starting => {
                if let Some(publisher) = &state.publisher {
                    publisher.publish();
                }
            }
            TurnPhase::Running => {
                if let Some(publisher) = &state.publisher {
                    publisher.start();
                }
            }
        }
    }

    fn tui_session(&self) -> TuiTurnSession {
        TuiTurnSession {
            durable_id: self.session.durable_id.clone(),
            session_path: self.session.session_path.clone(),
            cwd: self.session.cwd.clone(),
        }
    }
}

/// A registered control endpoint, released when its session ends.
pub struct ControlEndpoint {
    incarnation: String,
    dispose: DisposeControlEndpoint,
    turn: Option<ControlTurnHandle>,
    /// Whether the endpoint bound a terminal's own control socket (senpi isTuiControlSocket).
    tui_socket: bool,
}

impl ControlEndpoint {
    /// Whether this endpoint registered as the terminal's own control endpoint (omo#17475): this
    /// process is then the session's foreground holder, never a host's.
    pub fn is_tui_control_endpoint(&self) -> bool {
        self.tui_socket
    }

    /// Disposes the endpoint first (senpi's clean exit asks whether the session is referenced then) and clears the
    /// published endpoint last.
    pub async fn release(self, component: &GatewayThreadComponent) -> Result<(), String> {
        if let Some(turn) = &self.turn {
            turn.stop();
        }
        let disposed = (self.dispose)().await;
        component
            .stop(&self.incarnation)
            .map_err(|error| error.to_string())?;
        disposed
    }
}

/// Registers `component`'s drain as the session's control endpoint (registration.ts `register`). The header is persisted
/// first, so the durable id is on disk before the endpoint is visible; the incarnation is recorded once the engine
/// registered the endpoint, and no pass runs before it is (an earlier wake answers `admitted: []`, and the first pass
/// after the record takes what it would have). `None` when the session's mode serves no endpoint (print mode), or the
/// registration failed, which `log` reports.
pub async fn register_control_endpoint(
    control: Arc<dyn SessionControlActionsPort>,
    component: Arc<GatewayThreadComponent>,
    agent_dir: &Path,
    log: Arc<dyn Fn(&str) + Send + Sync>,
) -> Option<ControlEndpoint> {
    register_control_endpoint_with_turn(control, component, agent_dir, log, None).await
}

/// [`register_control_endpoint`] with the session's shared turn handle: a TUI control socket gets a
/// [`TuiTurnPublisher`] attached to it, catching up with a turn that began while registration ran.
pub async fn register_control_endpoint_with_turn(
    control: Arc<dyn SessionControlActionsPort>,
    component: Arc<GatewayThreadComponent>,
    agent_dir: &Path,
    log: Arc<dyn Fn(&str) + Send + Sync>,
    turn: Option<ControlTurnHandle>,
) -> Option<ControlEndpoint> {
    let durable_id = component.durable_id.clone();
    if let Err(reason) = control.persist_header_now().await {
        log(&format!(
            "thread gateway: the session header could not be persisted, so the session is not registered: {reason}"
        ));
        return None;
    }
    // The drain claims for this incarnation from its first pass, so a registration that replaced it on the same
    // socket fences every later claim of this one.
    let incarnation = uuid::Uuid::new_v4().to_string();
    component.drain.set_incarnation(incarnation.as_str());
    let recorded = Arc::new(AtomicBool::new(false));
    let drain = {
        let recorded = recorded.clone();
        let drain = component.drain.clone();
        Arc::new(
            move |event: Value| -> BoxFuture<Result<Option<Value>, String>> {
                let ready = recorded.load(Ordering::SeqCst);
                let drain = drain.clone();
                Box::pin(async move {
                    if !ready {
                        return Ok(None);
                    }
                    drain
                        .drain(&drain_event(&event))
                        .map(|pass| serde_json::to_value(pass.session_control_result()).ok())
                        .map_err(|error| error.to_string())
                })
            },
        )
    };
    let referenced = component.drain.clone();
    let registration = control
        .register_control_endpoint(RegisterControlEndpointOptions {
            inbox_dir: crate::paths::gateway_inbox_directory(agent_dir, &durable_id)
                .to_string_lossy()
                .into_owned(),
            drain,
            is_session_referenced: Arc::new(move || referenced.is_session_referenced()),
        })
        .await;
    let (socket, dispose) = match registration {
        SessionControlRegistration::Registered { socket, dispose } => (socket, dispose),
        SessionControlRegistration::Unsupported { .. } => return None,
        SessionControlRegistration::Failed { reason } => {
            log(&format!(
                "thread gateway: the control endpoint for {durable_id} failed to register: {reason}"
            ));
            return None;
        }
    };
    if let Err(error) = GatewayStoreApi::register_incarnation(
        component.store.as_ref(),
        &durable_id,
        &incarnation,
        Some(&socket),
        Some(endpoint_kind_of(&socket).as_str()),
    ) {
        log(&format!(
            "thread gateway: the session incarnation for {durable_id} could not be recorded, so the session is not registered: {error}"
        ));
        if let Err(disposal) = dispose().await {
            log(&format!(
                "thread gateway: the control endpoint for {durable_id} was not disposed: {disposal}"
            ));
        }
        return None;
    }
    recorded.store(true, Ordering::SeqCst);
    let tui_socket = is_tui_control_socket(&socket);
    if let Some(handle) = &turn
        && tui_socket
    {
        let publisher = TuiTurnPublisher::new(socket.clone(), handle.tui_session(), log.clone());
        handle.attach(Some(publisher));
    }
    if let Err(error) = component.drain.drain(&DrainWakeEvent {
        reason: WakeReason::Start,
        delivery_ids: None,
    }) {
        log(&format!(
            "thread gateway: the first drain pass for {durable_id} failed: {error}"
        ));
    }
    Some(ControlEndpoint {
        incarnation,
        dispose,
        turn,
        tui_socket,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread::adapter::DeliverySender;
    #[cfg(unix)]
    use crate::thread::adapter::GatewayEndpointPort;
    #[cfg(unix)]
    use crate::thread::component::{
        GatewayThreadComponentOptions, create_gateway_thread_component,
    };
    #[cfg(unix)]
    use crate::thread::engine::GatewayResolution;
    #[cfg(unix)]
    use crate::thread::errors::thread_tool_failure;
    #[cfg(unix)]
    use crate::thread::store::{GatewayStoreOptions, create_gateway_store};
    #[cfg(unix)]
    use crate::thread::tui_turn::read_tui_turn;
    #[cfg(unix)]
    use crate::thread::types::Provenance;
    #[cfg(unix)]
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::net::UnixListener;
    #[cfg(unix)]
    use std::sync::atomic::AtomicBool;

    #[test]
    fn an_admission_reaches_the_engine_under_its_own_field_names() {
        let input = AdmitExternalMessageInput {
            delivery_id: "d-1".into(),
            text: "hello".into(),
            deliver_as: GatewayDeliveryMode::FollowUp,
            expected_turn_id: Some(3),
            when_idle: Some(WhenIdle::Queue),
            sender: Some(DeliverySender::Agent {
                session_id: "s-1".into(),
                name: None,
            }),
            display_text: None,
            start_turn_epoch: None,
        };
        assert_eq!(
            admission_input(&input),
            json!({
                "delivery_id": "d-1",
                "text": "hello",
                "deliverAs": "followUp",
                "expected_turn_id": 3,
                "whenIdle": "queue",
                "sender": { "kind": "agent", "session_id": "s-1" },
            })
        );
    }

    #[test]
    fn a_wake_reason_the_drain_does_not_take_reads_as_inbox() {
        let wake = drain_event(&json!({ "reason": "command", "delivery_ids": ["d-1"] }));
        assert_eq!(wake.reason, WakeReason::Command);
        assert_eq!(wake.delivery_ids, Some(vec!["d-1".to_owned()]));
        assert_eq!(
            drain_event(&json!({ "reason": "start" })).reason,
            WakeReason::Inbox
        );
        assert_eq!(
            drain_event(&json!({ "reason": "sigcont" })).reason,
            WakeReason::Inbox
        );
    }

    #[test]
    fn a_terminal_socket_is_told_from_a_host_socket_by_its_name() {
        assert_eq!(
            endpoint_kind_of("/home/u/.omo/agent/rpc/tui/t-0123456789abcdef.sock"),
            GatewayEndpointKind::Tui
        );
        assert_eq!(
            endpoint_kind_of("/home/u/.omo/agent/rpc/rpc.sock"),
            GatewayEndpointKind::RpcHost
        );
        assert_eq!(
            endpoint_kind_of("/run/t-0123456789ABCDEF.sock"),
            GatewayEndpointKind::RpcHost
        );
    }

    #[test]
    fn an_unreadable_gate_admits_nothing_and_keeps_the_hold_reason() {
        let gate =
            admission_gate_of(json!({ "can_admit": false, "hold_reason": "session disposed" }));
        assert!(!gate.can_admit);
        assert_eq!(gate.hold_reason.as_deref(), Some("session disposed"));
        let read =
            admission_gate_of(json!({ "can_admit": true, "editor_revision": 2, "turn_epoch": 5 }));
        assert!(read.can_admit);
        assert_eq!(read.turn_epoch, 5);
    }

    #[test]
    fn only_a_question_that_waits_for_its_answer_holds_the_run() {
        assert!(waits_for_answer(
            "ask_user_question",
            &json!({ "waitForAnswer": true })
        ));
        assert!(waits_for_answer(
            "request_user_input",
            &json!({ "wait_for_answer": true })
        ));
        assert!(!waits_for_answer("ask_user_question", &json!({})));
        assert!(!waits_for_answer("bash", &json!({ "waitForAnswer": true })));
    }

    #[test]
    fn only_a_session_context_that_names_a_socket_carries_one() {
        assert_eq!(host_socket_of(&BTreeMap::new()), None);
        assert_eq!(
            host_socket_of(&BTreeMap::from([("host_socket".to_owned(), String::new())])),
            None
        );
        assert_eq!(
            host_socket_of(&BTreeMap::from([(
                "host_socket".to_owned(),
                "/rpc/shards/h-0123456789abcdef.sock".to_owned()
            )])),
            Some("/rpc/shards/h-0123456789abcdef.sock")
        );
    }

    #[test]
    fn only_a_tui_or_hosted_rpc_session_can_serve_a_control_endpoint() {
        let socket = Some("/rpc/shards/h-0123456789abcdef.sock");
        assert!(!control_endpoint_reachable(ExtensionMode::Print, None));
        assert!(!control_endpoint_reachable(ExtensionMode::Json, None));
        assert!(!control_endpoint_reachable(ExtensionMode::Rpc, None));
        assert!(!control_endpoint_reachable(ExtensionMode::Rpc, Some("")));
        assert!(control_endpoint_reachable(ExtensionMode::Rpc, socket));
        assert!(control_endpoint_reachable(ExtensionMode::Tui, None));
    }

    #[cfg(unix)]
    struct TestControl {
        socket: String,
        disposed: Arc<AtomicBool>,
        fail: bool,
    }

    #[cfg(unix)]
    impl SessionControlActionsPort for TestControl {
        fn admission_gate(&self) -> Value {
            json!({ "can_admit": true, "editor_revision": 0, "turn_epoch": 0 })
        }

        fn admit_external_message(&self, _input: Value) -> Result<Value, String> {
            Err("not admitted in this test".into())
        }

        fn list_admitted_deliveries(&self) -> Value {
            json!({ "pending": [], "emitted": [] })
        }

        fn persist_header_now(&self) -> BoxFuture<Result<(), String>> {
            Box::pin(async { Ok(()) })
        }

        fn register_control_endpoint(
            &self,
            _options: RegisterControlEndpointOptions,
        ) -> BoxFuture<SessionControlRegistration> {
            let socket = self.socket.clone();
            let disposed = self.disposed.clone();
            let fail = self.fail;
            Box::pin(async move {
                if fail {
                    return SessionControlRegistration::Failed {
                        reason: "refused in this test".into(),
                    };
                }
                SessionControlRegistration::Registered {
                    socket,
                    dispose: Arc::new(move || {
                        disposed.store(true, Ordering::SeqCst);
                        Box::pin(async { Ok(()) })
                    }),
                }
            })
        }
    }

    #[cfg(unix)]
    fn test_component(dir: &tempfile::TempDir) -> Arc<GatewayThreadComponent> {
        let store: Arc<dyn GatewayStoreApi> = create_gateway_store(GatewayStoreOptions::new(
            dir.path().to_string_lossy().into_owned(),
        ))
        .expect("store");
        let runtime = SessionRuntimePort {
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
        };
        Arc::new(create_gateway_thread_component(Arc::new(
            GatewayThreadComponentOptions {
                store,
                runtime,
                durable_id: "durable-1".into(),
                session_path: Arc::new(|| None),
                caller_session_id: Arc::new(|| "durable-1".into()),
                caller_name: None,
                caller_provenance: Arc::new(|| Provenance {
                    workspace: "unclassified".into(),
                    project: "test".into(),
                    lane: None,
                    session: None,
                }),
                resolve: Arc::new(|_, _| {
                    Box::pin(async {
                        GatewayResolution::Error(thread_tool_failure(
                            "not_found",
                            "unused",
                            "none",
                            None,
                        ))
                    })
                }),
                endpoints: GatewayEndpointPort::inert(),
                notify: None,
                log: None,
                host: None,
                caller_workspace_root: Arc::new(String::new),
                sessions_directory: None,
                remote: None,
                caller_reply_targets: Arc::new(Vec::new),
                caller_reply_senders: Arc::new(Vec::new),
                installed_engine_version: None,
                remote_thread_port: None,
                admit_intake: None,
            },
        )))
    }

    #[cfg(unix)]
    fn socket_in(dir: &tempfile::TempDir, name: &str) -> (String, UnixListener) {
        let socket = dir.path().join(name).to_string_lossy().into_owned();
        let listener = UnixListener::bind(socket.as_str()).expect("bind unix socket");
        fs::write(format!("{socket}.secret"), [7u8; 32]).expect("write socket secret");
        (socket, listener)
    }

    #[cfg(unix)]
    fn tui_socket(dir: &tempfile::TempDir) -> (String, UnixListener) {
        socket_in(dir, "t-0123456789abcdef.sock")
    }

    #[cfg(unix)]
    fn turn_session(session_path: Option<&str>) -> TuiTurnSession {
        let path = session_path.map(str::to_owned);
        TuiTurnSession {
            durable_id: "durable-1".into(),
            session_path: Arc::new(move || path.clone()),
            cwd: "/work".into(),
        }
    }

    #[cfg(unix)]
    type RecordedLog = (Arc<Mutex<Vec<String>>>, Arc<dyn Fn(&str) + Send + Sync>);

    #[cfg(unix)]
    fn recording_log() -> RecordedLog {
        let lines: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = lines.clone();
        (
            lines,
            Arc::new(move |line: &str| {
                sink.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(line.to_owned());
            }),
        )
    }

    #[cfg(unix)]
    fn turn_path(socket: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(format!("{socket}.turn"))
    }

    /// Reads the heartbeat with the file's own timestamp, so a clock tick cannot make the check flaky.
    #[cfg(unix)]
    fn heartbeat(socket: &str) -> Option<crate::thread::host_view::ThreadHostSession> {
        let raw = fs::read_to_string(format!("{socket}.turn")).ok()?;
        let (_, payload) = raw.split_once('\n')?;
        let payload: Value = serde_json::from_str(payload).ok()?;
        let at = payload.get("at").and_then(Value::as_i64)?;
        read_tui_turn(socket, at + 1, |path| {
            fs::read(format!("{path}.secret")).ok()
        })
    }

    #[cfg(unix)]
    #[test]
    fn a_preview_before_agent_start_skips_the_heartbeat_and_a_real_prompt_publishes_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let component = test_component(&dir);
        let (socket, _listener) = tui_socket(&dir);
        let (lines, log) = recording_log();
        let control = Arc::new(TestControl {
            socket: socket.clone(),
            disposed: Arc::new(AtomicBool::new(false)),
            fail: false,
        });
        let turn = ControlTurnHandle::new(turn_session(Some("/sessions/durable-1.jsonl")));
        let endpoint = futures::executor::block_on(register_control_endpoint_with_turn(
            control,
            component.clone(),
            dir.path(),
            log,
            Some(turn.clone()),
        ))
        .expect("registered");

        turn.note_before_agent_start(true);
        assert!(!turn_path(&socket).exists());
        assert!(heartbeat(&socket).is_none());

        turn.note_before_agent_start(false);
        assert!(turn_path(&socket).exists());
        let proof = heartbeat(&socket).expect("turn heartbeat");
        assert_eq!(proof.session_id, "durable-1");
        assert_eq!(proof.cwd, "/work");
        assert_eq!(
            proof.session_path.as_deref(),
            Some("/sessions/durable-1.jsonl")
        );
        assert_eq!(proof.activity.as_deref(), Some("running"));

        futures::executor::block_on(endpoint.release(&component)).expect("release");
        assert!(!turn_path(&socket).exists());
        assert!(
            lines
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty()
        );
    }

    #[cfg(unix)]
    #[test]
    fn agent_start_publishes_the_heartbeat_and_agent_settled_removes_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let component = test_component(&dir);
        let (socket, _listener) = tui_socket(&dir);
        let (_lines, log) = recording_log();
        let control = Arc::new(TestControl {
            socket: socket.clone(),
            disposed: Arc::new(AtomicBool::new(false)),
            fail: false,
        });
        let turn = ControlTurnHandle::new(turn_session(None));
        let endpoint = futures::executor::block_on(register_control_endpoint_with_turn(
            control,
            component.clone(),
            dir.path(),
            log,
            Some(turn.clone()),
        ))
        .expect("registered");

        assert!(!turn_path(&socket).exists());
        turn.note_turn_started();
        assert!(heartbeat(&socket).is_some());
        turn.note_turn_settled();
        assert!(!turn_path(&socket).exists());
        assert!(heartbeat(&socket).is_none());

        futures::executor::block_on(endpoint.release(&component)).expect("release");
    }

    #[cfg(unix)]
    #[test]
    fn registration_arriving_after_note_turn_starting_publishes_the_heartbeat_at_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (socket, _listener) = tui_socket(&dir);
        let turn = ControlTurnHandle::new(turn_session(None));
        turn.note_turn_starting();
        assert!(!turn_path(&socket).exists());

        let component = test_component(&dir);
        let (_lines, log) = recording_log();
        let control = Arc::new(TestControl {
            socket: socket.clone(),
            disposed: Arc::new(AtomicBool::new(false)),
            fail: false,
        });
        let endpoint = futures::executor::block_on(register_control_endpoint_with_turn(
            control,
            component.clone(),
            dir.path(),
            log,
            Some(turn.clone()),
        ))
        .expect("registered");

        assert!(heartbeat(&socket).is_some());
        futures::executor::block_on(endpoint.release(&component)).expect("release");
        assert!(!turn_path(&socket).exists());
    }

    #[cfg(unix)]
    #[test]
    fn registration_arriving_after_agent_start_starts_the_heartbeat_and_release_stops_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (socket, _listener) = tui_socket(&dir);
        let turn = ControlTurnHandle::new(turn_session(None));
        turn.note_turn_started();
        assert!(!turn_path(&socket).exists());

        let component = test_component(&dir);
        let (_lines, log) = recording_log();
        let control = Arc::new(TestControl {
            socket: socket.clone(),
            disposed: Arc::new(AtomicBool::new(false)),
            fail: false,
        });
        let endpoint = futures::executor::block_on(register_control_endpoint_with_turn(
            control,
            component.clone(),
            dir.path(),
            log,
            Some(turn.clone()),
        ))
        .expect("registered");

        assert!(heartbeat(&socket).is_some());
        futures::executor::block_on(endpoint.release(&component)).expect("release");
        assert!(!turn_path(&socket).exists());
        assert!(heartbeat(&socket).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_host_control_socket_never_publishes_a_turn_heartbeat() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (socket, _listener) = socket_in(&dir, "rpc.sock");
        let component = test_component(&dir);
        let (lines, log) = recording_log();
        let control = Arc::new(TestControl {
            socket: socket.clone(),
            disposed: Arc::new(AtomicBool::new(false)),
            fail: false,
        });
        let turn = ControlTurnHandle::new(turn_session(None));
        let endpoint = futures::executor::block_on(register_control_endpoint_with_turn(
            control,
            component.clone(),
            dir.path(),
            log,
            Some(turn.clone()),
        ))
        .expect("registered");

        turn.note_turn_started();
        assert!(!turn_path(&socket).exists());
        futures::executor::block_on(endpoint.release(&component)).expect("release");
        assert!(
            lines
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_registration_never_attaches_a_heartbeat() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (socket, _listener) = tui_socket(&dir);
        let component = test_component(&dir);
        let (lines, log) = recording_log();
        let control = Arc::new(TestControl {
            socket: socket.clone(),
            disposed: Arc::new(AtomicBool::new(false)),
            fail: true,
        });
        let turn = ControlTurnHandle::new(turn_session(None));
        turn.note_turn_started();

        let registered = futures::executor::block_on(register_control_endpoint_with_turn(
            control,
            component,
            dir.path(),
            log,
            Some(turn),
        ));

        assert!(registered.is_none());
        assert!(!turn_path(&socket).exists());
        assert!(
            !lines
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty()
        );
    }
}
