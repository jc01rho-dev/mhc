use std::collections::HashMap;
pub const RPC_SESSION_IDLE_EVICTION_MS_ENV: &str = "SENPI_RPC_SESSION_IDLE_EVICTION_MS";
pub const RPC_HOST_EMPTY_EXIT_MS_ENV: &str = "SENPI_RPC_HOST_EMPTY_EXIT_MS";
pub const RPC_CLOSE_GRACE_MS_ENV: &str = "SENPI_RPC_CLOSE_GRACE_MS";
pub const DEFAULT_SESSION_IDLE_EVICTION_MS: f64 = 30. * 60_000.;
pub const DEFAULT_HOST_EMPTY_EXIT_MS: f64 = 15. * 60_000.;
/// `session_closed` reason of a session parked for a generation handoff (the only end that writes a
/// park record).
const HANDOFF_PARKED_REASON: &str = "handoff_parked";
#[derive(Debug, PartialEq)]
pub struct HostIdlePolicy {
    pub idle_eviction_ms: f64,
    pub empty_exit_ms: f64,
}
/// senpi `listingMemory` (senpi#8657): ONE host reading per `list_sessions` request, grouped by session, so every row
/// of one reply describes the same instant and no row walks the kernel list again. NATIVE-DIVERGENCE: a native host has
/// no JS main-thread heap, so `main_heap_bytes` is 0; the kernel figures come from the codemode kernel registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListingMemory {
    main_heap_bytes: u64,
    by_session: HashMap<String, (u64, u64)>,
}

impl ListingMemory {
    /// Groups one kernel snapshot: one pass for the whole listing, never one per row.
    pub fn from_kernels(
        main_heap_bytes: u64,
        kernels: &[maho_core::memory_report::kernel_registry_read::HostKernelMemoryRow],
    ) -> Self {
        let mut by_session: HashMap<String, (u64, u64)> = HashMap::new();
        for kernel in kernels {
            let total = by_session
                .entry(kernel.session_id.clone())
                .or_insert((0, 0));
            total.0 += 1;
            total.1 += kernel.live_bytes;
        }
        Self {
            main_heap_bytes,
            by_session,
        }
    }

    /// The request's one reading of the host: the codemode kernel registry is read here, once.
    pub fn read() -> Self {
        Self::from_kernels(
            0,
            &maho_core::memory_report::kernel_registry_read::read_codemode_kernel_rows(),
        )
    }

    /// senpi `sessionMemory`: one row's heap split out of that reading. A session holding no kernel reports
    /// `kernel_heap_bytes` 0 and `kernel_count` 0, while `main_heap_bytes` stays the snapshot's figure.
    pub fn row(&self, session_id: &str) -> serde_json::Value {
        let (count, bytes) = self.by_session.get(session_id).copied().unwrap_or((0, 0));
        serde_json::json!({
            "main_heap_bytes": self.main_heap_bytes,
            "kernel_heap_bytes": bytes,
            "kernel_count": count,
        })
    }
}
/// Compatibility wrapper for the pre-#8657 free function: one row's heap split out of a fresh kernel
/// grouping (production `main_heap_bytes` is 0; see [`ListingMemory::read`]).
pub fn session_memory(
    kernels: &[maho_core::memory_report::kernel_registry_read::HostKernelMemoryRow],
    session_id: &str,
) -> serde_json::Value {
    ListingMemory::from_kernels(0, kernels).row(session_id)
}
/// senpi `createZeroSessionTrim` + the trim half of `startHostObservers`: a host that drops to zero sessions (or one
/// that grew 2 GiB past its last collection) reports one `host_trimmed` record. NATIVE-DIVERGENCE: a native process
/// has no garbage collector to run, so `collect` answers `false` and the record reports `collected: false`.
pub fn create_zero_session_trim(
    emit: impl FnMut(serde_json::Value) + Send + 'static,
    sessions: impl FnMut() -> usize + Send + 'static,
) -> crate::host_zero_session_trim::ZeroSessionTrimmer {
    let started = std::time::Instant::now();
    crate::host_zero_session_trim::ZeroSessionTrimmer::new(
        crate::host_zero_session_trim::ZeroSessionTrimmerOptions {
            emit: Box::new(emit),
            sessions: Box::new(sessions),
            now: Box::new(|| crate::connection_handler::now_ms() as u64),
            monotonic_now: Box::new(move || started.elapsed().as_millis() as u64),
            read_footprint: Box::new(|| {
                let footprint = maho_core::process_footprint::read_own_footprint();
                crate::host_zero_session_trim::ProcessFootprint {
                    bytes: footprint.bytes,
                    measure: footprint.measure.as_str().to_owned(),
                }
            }),
            collect: Box::new(|| false),
        },
    )
}
pub enum HostMonitorSample {
    Lag(crate::loop_lag_watchdog::LagSample),
    Memory(crate::host_memory_sampler::MemorySample),
}
pub async fn run_host_monitors(
    env: &HashMap<String, String>,
    activity: &crate::session_attribution::SessionActivityRegistry,
    blocked: &std::sync::Mutex<crate::loop_blocked_time::LoopBlockedTime>,
    mut memory: impl FnMut() -> (u64, u64, u64),
    mut now: impl FnMut() -> f64,
    publish: impl FnMut(HostMonitorSample),
    stopped: tokio::sync::watch::Receiver<bool>,
) {
    let publish = std::sync::Mutex::new(publish);
    let mut lag = crate::loop_lag_watchdog::LoopLagWatchdog::new(env);
    let mut rss = crate::host_memory_sampler::HostMemorySampler::new(env);
    // senpi `onSessionActivityStart`: attributed work starting returns the watchdog to its fast tick at once.
    let wake = std::sync::Arc::new(tokio::sync::Notify::new());
    let unsubscribe = crate::session_attribution::on_session_activity_start({
        let wake = wake.clone();
        move || wake.notify_one()
    });
    let stall = lag.run_shared_with_wake(
        activity,
        blocked,
        &mut now,
        |sample| {
            publish
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)(
                HostMonitorSample::Lag(sample)
            );
        },
        stopped.clone(),
        Some(wake),
    );
    let pressure = rss.run_until_stopped(
        &mut memory,
        |sample| {
            publish
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)(
                HostMonitorSample::Memory(sample),
            );
        },
        stopped,
    );
    tokio::join!(stall, pressure);
    unsubscribe();
}
/// The Windows presenter control pipe (senpi `presenterPipePath`). Its name comes from its own random value, never
/// the host's public protocol instanceId, so nothing can learn it before the host listens and squat it.
pub fn presenter_pipe_path() -> String {
    format!(r"\\.\pipe\senpi-presenter-{}", uuid::Uuid::new_v4())
}
pub fn resolve_host_idle_policy(
    env: &HashMap<String, String>,
    idle_eviction_ms: Option<f64>,
    empty_exit_ms: Option<f64>,
) -> HostIdlePolicy {
    HostIdlePolicy {
        idle_eviction_ms: idle_eviction_ms
            .or_else(|| {
                crate::host_lifecycle::parse_idle_exit_ms(
                    env.get(RPC_SESSION_IDLE_EVICTION_MS_ENV)
                        .map(String::as_str),
                )
            })
            .unwrap_or(DEFAULT_SESSION_IDLE_EVICTION_MS),
        empty_exit_ms: empty_exit_ms
            .or_else(|| {
                crate::host_lifecycle::parse_idle_exit_ms(
                    env.get(RPC_HOST_EMPTY_EXIT_MS_ENV).map(String::as_str),
                )
            })
            .unwrap_or(DEFAULT_HOST_EMPTY_EXIT_MS),
    }
}
/**
 * Creates the runtime an `open_session` needs. Supplied by the caller: the DEFAULT factory that
 * builds one from CLI configuration is the owner-blocked piece (maho-core needs a canonical
 * `createAgentSessionRuntime`; which `CliRuntimeConfiguration` to build from is maho-cli's).
 * This seam is the contract lane 35 consumes.
 */
pub type HostRuntimeFactory = std::sync::Arc<
    dyn Fn(
            crate::session_registry::RpcSessionLaunchProfile,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            maho_core::agent_session_runtime::AgentSessionRuntime,
                            String,
                        >,
                    > + Send,
            >,
        > + Send
        + Sync,
>;
/// Everything one shared host needs to serve sessions.
pub struct HostCoreOptions {
    pub agent_dir: std::path::PathBuf,
    pub cwd: String,
    pub create_runtime: HostRuntimeFactory,
    pub capabilities: Vec<String>,
    pub close_grace_ms: u64,
    /// Called when a worker told to stop after a telemetry revocation was not seen to stop (senpi#7446): an
    /// observer in tests, the process exit (79) by default.
    pub on_telemetry_containment_lost: Option<crate::host_telemetry_delivery::ContainmentObserver>,
}
type SessionBindings = tokio::sync::Mutex<
    std::collections::BTreeMap<String, std::sync::Arc<crate::session_binding::RpcSessionBinding>>,
>;

/// Drains the host's shared MCP registry once its sessions are disposed on shutdown (senpi
/// `disposeSessions` -> `mcpRegistry.dispose("exit")`). The registry belongs to the crate that builds the host.
pub type HostMcpDrainer = std::sync::Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync,
>;

/// Process-local lifecycle owner for multi-session RPC runtimes (senpi's `createHostCore`
/// result): one registry, one binding per session, and one event fanout every connection is
/// registered with (senpi `SessionEventWriter`'s `SessionEventFanout`).
pub struct HostCore {
    pub registry: std::sync::Arc<tokio::sync::Mutex<crate::session_registry::RpcSessionRegistry>>,
    pub default_writer: std::sync::Arc<crate::session_event_writer::SessionWriterActor>,
    pub attachments:
        std::sync::Arc<std::sync::Mutex<crate::session_command_router::ConnectionAttachments>>,
    /// Per-connection delivery: attachment sets, capabilities, late-joiner snapshots.
    pub fanout: std::sync::Arc<std::sync::Mutex<crate::session_event_fanout::SessionEventFanout>>,
    /// Loop time the stall watchdog recorded; socket sinks extend their drain deadline by it.
    pub blocked: std::sync::Arc<std::sync::Mutex<crate::loop_blocked_time::LoopBlockedTime>>,
    /// senpi#7572: which connection answers each run's prompts, when the run asked for a designated answerer.
    pub answerers: std::sync::Arc<crate::prompt_answerer::PromptAnswerers>,
    widths: std::sync::Mutex<crate::session_command_router::SharedSessionWidths>,
    /// Session attribution the stall watchdog blames a blocked loop on (senpi `runWithSessionAttribution`).
    pub activity: crate::session_attribution::SessionActivityRegistry,
    /// Raised by the memory sampler: idle sessions park at half the window (senpi `setMemoryPressure`).
    memory_pressure: std::sync::atomic::AtomicBool,
    /// `set_client_info` capabilities a connection sent before it attached (senpi `pendingCapabilities`).
    pending_capabilities: std::sync::Mutex<std::collections::BTreeMap<String, Vec<String>>>,
    /// Each connection's opens still in flight (senpi `opensByConnection`): an open's barrier settles when it answers.
    opens_by_connection: std::sync::Mutex<OpensByConnection>,
    /// Same-durable-id opens queued behind the active opener on this host (senpi `opensByDurableId`,
    /// senpi#9003): an overlapping open or restart restore waits its turn before touching the file lock.
    opens_by_durable_id: std::sync::Arc<maho_core::session_retirement::RetirementOpenQueue>,
    /// The client each connection declared with `set_client_info { client_id }` (senpi#6443): two connections of one
    /// client share an id. A connection that named none is its own client, as it was without the capability.
    client_ids: std::sync::Mutex<std::collections::BTreeMap<String, String>>,
    remote_origins: crate::remote_origin_records::RemoteOrigins,
    bindings: std::sync::Arc<SessionBindings>,
    options: HostCoreOptions,
    /// Resolved `--tool-runtime` (senpi `MultiSessionHostOptions.toolRuntime`); absent means `in-process`.
    /// Advertised as `tool_runtime:<value>`.
    tool_runtime: crate::host_capabilities::ToolRuntimeKind,
    /// Set only where a SIGUSR1 drain handler is actually installed (senpi `runSocketHost`): the
    /// `handoff_admission` capability is the proof a handler exists and is advertised with it.
    handoff_enabled: std::sync::atomic::AtomicBool,
    /// The handoff admissions this host issued (senpi `HostCoreHooks.admission`), one grant per connection
    /// (senpi#7044). Unset, `admit_handoff`/`drain_for_handoff` are refused `handoff_unsupported`.
    admission: std::sync::OnceLock<crate::host_handoff_admission::HostHandoffAdmissions>,
    drain: std::sync::Mutex<crate::session_command_router::HandoffDrain>,
    /// Sessions a drain has already claimed, so a later sweep never parks one twice.
    handoff_closed: std::sync::Mutex<std::collections::BTreeSet<String>>,
    drain_held_sessions: std::sync::Mutex<std::collections::BTreeSet<String>>,
    /// Idle sessions whose late turn input was refused past grace; parked on the next drain pass
    /// even while an open in flight holds other parks back (senpi `refusedParks`, senpi#8514).
    refused_parks: std::sync::Mutex<std::collections::BTreeSet<String>>,
    /// In-flight parks, so the drain exit waits for them (senpi `handoffParks`).
    handoff_parks: std::sync::atomic::AtomicUsize,
    /// Woken whenever an in-flight park finishes, so shutdown can join them (senpi#8634).
    handoff_parks_settled: tokio::sync::Notify,
    /// Set when the host runs every session in its own worker process (senpi `createHostCore` selects
    /// `WorkerSessionRegistry` when a `workerConfiguration` is passed); `None` is the in-process registry.
    pub(crate) workers:
        Option<std::sync::Arc<crate::worker_session_registry::WorkerSessionRegistry>>,
    warm: Option<crate::host_warm::HostWarm>,
    /// Occupancy watch state for `watch_host_occupancy` (senpi `host-occupancy-watch.ts`, oh-my-openagent#14272).
    pub occupancy: std::sync::Mutex<crate::host_occupancy_watch::HostOccupancyWatch>,
    occupancy_clients: std::sync::Mutex<crate::host_client_occupancy::ClientOccupancy<String>>,
    session_owner: Option<String>,
    session_takeover: Option<std::sync::Arc<dyn crate::attach_ledger::AttachLedger>>,
    /// Who each connection speaks for (senpi `SessionCommandRouter.connectionRoles`, senpi#3811).
    connection_roles: crate::session_binding::SharedConnectionRoles,
    /// `<daemonDir>` the handoff-parked record lives under (senpi `handoverParkedDir`); set once a socket host
    /// knows its endpoint.
    handover_parked_dir: std::sync::OnceLock<std::path::PathBuf>,
    /// Drains the host's shared MCP registry once sessions are disposed (senpi `disposeSessions`).
    mcp_drainer: std::sync::OnceLock<HostMcpDrainer>,
    /// Requests in flight per session routing handle, the release itself included (senpi `activeRequests`).
    active_requests: std::sync::Mutex<std::collections::BTreeMap<String, usize>>,
    /// Woken whenever a request settles (senpi `requestSettledListeners`).
    request_settled: tokio::sync::Notify,
    /// The writer's MCP presenter state (senpi `SessionEventWriter` presenter half); enabled only by enforcement.
    pub presenters: std::sync::Arc<crate::session_event_writer::SessionMcpPresenters>,
    /// Each session's unanswered prompt preflights (senpi `bindings.get(id).pendingPrompts` and
    /// `abandonPreflights`, senpi#8057, senpi#8061): a drain keeps a session whose prompt has not started
    /// its turn, and abandons that prompt once the handoff grace passed.
    preflights: std::sync::Mutex<
        std::collections::BTreeMap<
            String,
            std::sync::Arc<crate::prompt_preflights::PromptPreflights>,
        >,
    >,
    /// `--mcp-presenter-fd 4` (senpi `MultiSessionHostOptions.presenterBootstrapFd`), adopted (close-on-exec) as
    /// soon as the host is configured so no child this host spawns inherits it.
    presenter_bootstrap:
        std::sync::Mutex<Option<crate::mcp_presenter_bootstrap::AdoptedPresenterBootstrap>>,
    /// The private control endpoint a socket host opens when it was launched with enforcement and a bootstrap.
    presenter_control:
        std::sync::Mutex<Option<std::sync::Arc<crate::mcp_presenter_control::McpPresenterControl>>>,
    /// The conditional idle handover a POSIX socket host can perform, with its endpoint and loaded runtime (senpi
    /// `HostCoreGate`); unset, `begin_handover` is refused `handover_unsupported`.
    handover: std::sync::OnceLock<HostHandoverGate>,
    /// The public endpoint clients dial (senpi `hostSessionContext(...).host_socket`), set once a socket host knows it:
    /// a hosted session's control endpoint is this socket.
    public_socket: std::sync::OnceLock<String>,
    /// senpi `HostCoreHooks.runtimeBuildId`: the runtime this host loaded at startup, reported by `get_protocol_info`
    /// on every platform (the idle handover that also reads it is POSIX-only).
    runtime_build_id: std::sync::OnceLock<String>,
    /// Requests in flight that carry no session (an open being admitted): a conditional drain waits for them.
    sessionless_requests: std::sync::atomic::AtomicUsize,
    /// Requests in flight and whether the writer already took an answer for them (senpi#6545).
    answered: AnsweredRequests,
    /// senpi `HostCoreGate.answering`: `begin_handover` requests whose answer has not been delivered yet.
    handover_answering: std::sync::atomic::AtomicUsize,
    /// Woken whenever a `begin_handover` answer was delivered.
    handover_answered: tokio::sync::Notify,
    inherited_handover: std::sync::Mutex<Option<crate::host_handover_reopen::InheritedHandover>>,
    /// Each session's callers and their telemetry answers (senpi `RpcSessionEntry.telemetry`, senpi#7446).
    telemetry_states: std::sync::Mutex<
        std::collections::BTreeMap<
            String,
            std::sync::Arc<
                tokio::sync::Mutex<crate::session_router_telemetry::SessionTelemetryState>,
            >,
        >,
    >,
    /// How this host hands telemetry verdicts to its sessions, built once (senpi#7446).
    telemetry_delivery_once:
        std::sync::OnceLock<std::sync::Arc<dyn crate::session_router_telemetry::TelemetryDelivery>>,
    /// What happens when containment is lost (senpi `onTelemetryContainmentLost`, senpi#7446).
    telemetry_containment: std::sync::Arc<crate::host_telemetry_delivery::TelemetryContainment>,
    parks: std::sync::OnceLock<crate::host_park_ledger::HostParkLedger<String>>,
    /// The handles this generation gave the parked sessions it listed (senpi `dormantHandles`): a listed dormant
    /// row's handle is the one the open that loads it uses, so the session keeps the handle it was listed under.
    dormant_handles: std::sync::Mutex<crate::session_dormant::DormantHandles>,
    /// The session headers this host's listings read (senpi `listedHeaders`, senpi#8730): each listing replaces the
    /// map, and an unchanged session file version reuses the header it already read.
    listed_headers: std::sync::Mutex<crate::session_dormant::ListedHeaderCache>,
    /// The one host reading a `list_sessions` reply is built from (senpi#8657); `ListingMemory::read` unless a
    /// test installs its own reader to count readings.
    listing_memory_reader:
        std::sync::Mutex<std::sync::Arc<dyn Fn() -> ListingMemory + Send + Sync>>,
}
/// senpi `HostCoreGate`'s state: the idle handover, this host's endpoint (a `begin_handover` naming another agent
/// dir is refused), and the runtime build id `get_protocol_info` reports.
pub struct HostHandoverGate {
    pub handover: crate::host_idle_handover::HostIdleHandover,
    pub endpoint: crate::host_handover_wire::HostEndpoint,
    pub runtime_build_id: Option<String>,
}
/// A refused open: the wire message, and the registry code when one carried it (`session_path_in_use`).
#[derive(Debug)]
struct OpenRefusal {
    message: String,
    code: Option<String>,
    /// `errorData` a client acts on (`session_output_overflow { sessionId, sessionPath, action }`).
    data: Option<serde_json::Value>,
}
impl OpenRefusal {
    fn with_data(
        message: impl Into<String>,
        code: impl Into<String>,
        data: serde_json::Value,
    ) -> Self {
        Self {
            message: message.into(),
            code: Some(code.into()),
            data: Some(data),
        }
    }
    /// A held-session refusal: the holders and their `session_held` detail, or a failed holder read.
    fn held(refusal: &crate::session_held::HeldRefusal, session_ref: Option<&str>) -> Self {
        Self {
            message: refusal.message(session_ref),
            code: refusal.error_code().map(str::to_owned),
            data: refusal.error_data(),
        }
    }
    fn plain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
            data: None,
        }
    }
    /// senpi router `error(id, command, code(cause), detail(cause))`: the registry's detail (who holds a path, when
    /// to retry) rides as `errorData`.
    fn from_registry(error: &crate::session_registry::RpcSessionRegistryError) -> Self {
        Self {
            message: error.to_string(),
            code: Some(error.code.clone()),
            data: error.detail.clone(),
        }
    }
    fn sealed(data: serde_json::Value) -> Self {
        Self {
            message: crate::rpc_types::RPC_ERROR_SESSION_OUTPUT_OVERFLOW.to_owned(),
            code: Some(crate::rpc_types::RPC_ERROR_SESSION_OUTPUT_OVERFLOW.to_owned()),
            data: Some(data),
        }
    }
}
/// An `open_session { forkFrom }` this host cannot fork (omo #13031). The code is also the wire `error`, which is where a
/// client reads the reason.
fn fork_refusal(source: &str, code: &str, detail: String) -> OpenRefusal {
    OpenRefusal::with_data(
        format!("{code}: {source}"),
        code,
        serde_json::json!({ "reason": code, "forkFrom": source, "detail": detail }),
    )
}
/// A sessionless request in flight, until dropped.
struct SessionlessGuard<'a>(&'a std::sync::atomic::AtomicUsize);
impl Drop for SessionlessGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}
/// senpi `HostCoreGate.intercept`'s `answering` entry: held until the `begin_handover` answer was delivered.
struct HandoverAnswering<'a>(&'a HostCore);
impl<'a> HandoverAnswering<'a> {
    fn new(core: &'a HostCore) -> Self {
        core.handover_answering
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self(core)
    }
}
impl Drop for HandoverAnswering<'_> {
    fn drop(&mut self) {
        self.0
            .handover_answering
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        self.0.handover_answered.notify_waiters();
    }
}
/// Counts one routed request against its session until dropped.
struct RequestGuard<'a> {
    core: &'a HostCore,
    session_id: String,
}
impl Drop for RequestGuard<'_> {
    fn drop(&mut self) {
        {
            let mut active = self
                .core
                .active_requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match active.get_mut(&self.session_id) {
                Some(count) if *count > 1 => *count -= 1,
                _ => {
                    active.remove(&self.session_id);
                }
            }
        }
        self.core.request_settled.notify_waiters();
    }
}
impl HostCore {
    pub fn new(
        options: HostCoreOptions,
        default_writer: std::sync::Arc<crate::session_event_writer::SessionWriterActor>,
    ) -> Self {
        let on_telemetry_containment_lost = options.on_telemetry_containment_lost.clone();
        // Resolve the install root at construction, while it is still on disk (senpi#7086): a host that reports
        // its install through `get_protocol_info` must have resolved it before a removal could make the exe link
        // read as deleted. Idempotent across cores in one process.
        let _ = crate::host_install::resolve_running_install_path();
        let presenters =
            std::sync::Arc::<crate::session_event_writer::SessionMcpPresenters>::default();
        let fanout = std::sync::Arc::new(std::sync::Mutex::new(
            crate::session_event_fanout::SessionEventFanout::default(),
        ));
        // senpi `fanout.onConnectionClosed`: a connection reaped on a failed queue loses its presenter state. The
        // detach never re-enters the fanout: a revoked grant is no longer current, so no private frame is sent.
        let reaped = std::sync::Arc::downgrade(&presenters);
        fanout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_on_connection_closed(std::sync::Arc::new(move |id| {
                if let Some(presenters) = reaped.upgrade() {
                    presenters.unregister_connection(id);
                }
            }));
        Self {
            // Each installed runtime's swap hook reconciles its entry through this lock (senpi#6484).
            registry: std::sync::Arc::new_cyclic(|registry| {
                tokio::sync::Mutex::new(
                    crate::session_registry::RpcSessionRegistry::following_swaps(registry),
                )
            }),
            default_writer,
            attachments: Default::default(),
            fanout,
            blocked: Default::default(),
            answerers: std::sync::Arc::new(crate::prompt_answerer::PromptAnswerers::default()),
            widths: Default::default(),
            activity: Default::default(),
            memory_pressure: std::sync::atomic::AtomicBool::new(false),
            pending_capabilities: Default::default(),
            opens_by_connection: Default::default(),
            opens_by_durable_id: std::sync::Arc::new(
                maho_core::session_retirement::RetirementOpenQueue::default(),
            ),
            client_ids: Default::default(),
            remote_origins: Default::default(),
            bindings: Default::default(),
            options,
            tool_runtime: crate::host_capabilities::ToolRuntimeKind::InProcess,
            handoff_enabled: std::sync::atomic::AtomicBool::new(false),
            admission: std::sync::OnceLock::new(),
            drain: std::sync::Mutex::new(crate::session_command_router::HandoffDrain::default()),
            handoff_closed: std::sync::Mutex::new(std::collections::BTreeSet::new()),
            drain_held_sessions: std::sync::Mutex::new(std::collections::BTreeSet::new()),
            refused_parks: std::sync::Mutex::new(std::collections::BTreeSet::new()),
            handoff_parks: std::sync::atomic::AtomicUsize::new(0),
            handoff_parks_settled: tokio::sync::Notify::new(),
            workers: None,
            warm: None,
            occupancy: std::sync::Mutex::new(crate::host_occupancy_watch::HostOccupancyWatch::new()),
            occupancy_clients: std::sync::Mutex::new(
                crate::host_client_occupancy::ClientOccupancy::new(
                    || {},
                    Some(crate::protocol_identity::host_instance_id().to_owned()),
                ),
            ),
            session_owner: None,
            session_takeover: None,
            connection_roles: Default::default(),
            handover_parked_dir: std::sync::OnceLock::new(),
            mcp_drainer: std::sync::OnceLock::new(),
            active_requests: Default::default(),
            request_settled: tokio::sync::Notify::new(),
            presenters,
            preflights: Default::default(),
            presenter_bootstrap: std::sync::Mutex::new(None),
            presenter_control: std::sync::Mutex::new(None),
            handover: std::sync::OnceLock::new(),
            public_socket: std::sync::OnceLock::new(),
            runtime_build_id: std::sync::OnceLock::new(),
            sessionless_requests: std::sync::atomic::AtomicUsize::new(0),
            answered: AnsweredRequests::default(),
            handover_answering: std::sync::atomic::AtomicUsize::new(0),
            handover_answered: tokio::sync::Notify::new(),
            inherited_handover: std::sync::Mutex::new(None),
            telemetry_states: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            telemetry_delivery_once: std::sync::OnceLock::new(),
            telemetry_containment: std::sync::Arc::new(
                crate::host_telemetry_delivery::TelemetryContainment {
                    observer: on_telemetry_containment_lost,
                },
            ),
            parks: std::sync::OnceLock::new(),
            dormant_handles: std::sync::Mutex::new(
                crate::session_dormant::DormantHandles::default(),
            ),
            listed_headers: std::sync::Mutex::new(
                crate::session_dormant::ListedHeaderCache::default(),
            ),
            listing_memory_reader: std::sync::Mutex::new(std::sync::Arc::new(
                ListingMemory::read as fn() -> ListingMemory,
            )),
        }
    }
    fn parks(self: &std::sync::Arc<Self>) -> &crate::host_park_ledger::HostParkLedger<String> {
        self.parks.get_or_init(|| {
            let weak = std::sync::Arc::downgrade(self);
            crate::host_park_ledger::HostParkLedger::new(move |session_id: String| {
                let weak = weak.clone();
                Box::pin(async move {
                    if let Some(core) = weak.upgrade() {
                        core.close_parked_session(&session_id).await;
                    }
                })
            })
        })
    }
    async fn close_parked_session(&self, session_id: &str) {
        if let Some(binding) = self.bindings.lock().await.remove(session_id) {
            binding.cancel_pending_extension_ui_requests();
        }
        {
            let mut registry = self.registry.lock().await;
            let _ = registry.mark_close(session_id, true);
            let _ = registry
                .close_marked(session_id, self.options.close_grace_ms)
                .await;
        }
        self.forget_session(session_id);
    }
    pub fn set_inherited_handover(
        &self,
        state: Option<crate::host_handover_reopen::InheritedHandover>,
    ) {
        *self
            .inherited_handover
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = state;
    }
    /// Installs the conditional idle handover (senpi `runSocketHost` `canHandOver`): the operation starts the
    /// successor at once, with this host's successor enrollment channel ([`Self::presenter_successor_bootstrap`]), and
    /// this host keeps serving what it still runs while it drains. The first call wins.
    pub fn enable_idle_handover(
        self: &std::sync::Arc<Self>,
        endpoint: crate::host_handover_wire::HostEndpoint,
        runtime_build_id: String,
    ) {
        // Resolve the install root now, while it is still on disk: a first resolution after its removal would
        // cache a deleted/missing path and the host could never report its install gone (senpi#7086).
        let _ = crate::host_install::resolve_running_install_path();
        let identity_build = runtime_build_id.clone();
        let performer = std::sync::Arc::downgrade(self);
        let perform_endpoint = endpoint.clone();
        let handover = crate::host_idle_handover::HostIdleHandover::new(
            crate::host_idle_handover::HostIdleHandoverOptions {
                identity: Box::new(move || crate::host_idle_handover::HostIdentityView {
                    instance_id: crate::protocol_identity::host_instance_id().to_owned(),
                    generation: crate::protocol_identity::host_generation(
                        &maho_support::env_vars().collect(),
                    ),
                    runtime_build_id: Some(identity_build.clone()),
                }),
                perform: Box::new(move |request| {
                    let core = performer.upgrade();
                    let endpoint = perform_endpoint.clone();
                    Box::pin(async move {
                        let bootstrap = match &core {
                            Some(core) => core.presenter_successor_bootstrap().await,
                            None => None,
                        };
                        crate::host_handover_wire::perform_idle_handover(
                            request,
                            &endpoint.socket,
                            &endpoint.agent_dir,
                            bootstrap,
                        )
                        .await
                    })
                }),
                log: Some(Box::new(|line: &str| eprintln!("senpi rpc host: {line}"))),
            },
        );
        handover.set_install_presence(Box::new(|| {
            crate::host_install::current_host_install().map(|install| install.present)
        }));
        let _ = self.handover.set(HostHandoverGate {
            handover,
            endpoint,
            runtime_build_id: Some(runtime_build_id),
        });
    }
    /// senpi `HostCoreHooks.runtimeBuildId`: reported by `get_protocol_info`; the first call wins.
    pub fn set_runtime_build_id(&self, runtime_build_id: String) {
        let _ = self.runtime_build_id.set(runtime_build_id);
    }
    /// senpi `closeIdleDrainAdmission`: a conditional drain of THIS generation, settled synchronously (no await) and
    /// refused while the host is busy or attached, with admission left as it was.
    ///
    /// Atomicity does not rest on a single-threaded executor: admission is closed FIRST, in one step with reading
    /// whether it already was, and only then is the census read, so a request another thread admits meanwhile finds
    /// admission closed. A refusal reopens the gate it closed. (The shared host does run on a current-thread runtime,
    /// where nothing can interleave between these steps at all.) The caller answers, then runs `begin_drain` for a
    /// settled drain, so the client's reply never waits on the sweep.
    fn conditional_drain(
        &self,
        instance_id: &str,
    ) -> crate::host_conditional_drain::ConditionalDrainDecision {
        use crate::host_conditional_drain::{ConditionalDrainEvidence, close_idle_drain_admission};
        let was_draining = self
            .drain
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .close();
        let (rows, busy_lock) = match &self.workers {
            Some(workers) => (workers.list_sessions(true), false),
            None => match self.registry.try_lock() {
                Ok(mut registry) => (registry.list_sessions(true), false),
                Err(_) => (Vec::new(), true),
            },
        };
        let mut evidence = ConditionalDrainEvidence {
            draining: was_draining,
            busy: busy_lock
                || self
                    .sessionless_requests
                    .load(std::sync::atomic::Ordering::SeqCst)
                    > 0
                || rows.iter().any(|row| row["status"] == "opening")
                || self
                    .handover_answering
                    .load(std::sync::atomic::Ordering::SeqCst)
                    > 0,
            activity_readable: true,
            settled: 0,
            sessions: 0,
            attached: false,
            worker: false,
        };
        evidence.sessions = rows.len();
        evidence.attached = rows
            .iter()
            .any(|row| row["attachments"].as_u64().is_some_and(|count| count > 0));
        evidence.worker = rows.iter().any(|row| row["kind"] == "worker");
        if self.workers.is_some() {
            // A session in a worker process has no activity snapshot here: it can only be refused
            // `drain_unsupported` (never judged busy from a count of zero), and a host with no session has none unseen.
            evidence.worker |= !rows.is_empty();
            evidence.settled = evidence.sessions;
        } else {
            let mut readable = true;
            let candidates = rows
                .iter()
                .filter_map(|row| row["sessionId"].as_str())
                .map(|id| crate::session_drain::DrainCandidate {
                    session_id: id,
                    session_path: None,
                    worker_handoff_busy: false,
                    activity: match self.registry.try_lock() {
                        Ok(registry) => registry
                            .get(id)
                            .and_then(|entry| entry.runtime.as_ref())
                            .map(|runtime| Ok(runtime.session().activity_snapshot())),
                        Err(_) => {
                            readable = false;
                            None
                        }
                    },
                })
                .collect::<Vec<_>>();
            let in_flight = |id: &str| self.active_request_count(id) > 0;
            let verdicts =
                crate::session_drain::select_drain_verdicts(candidates, in_flight, |_, _| {
                    readable = false;
                });
            evidence.activity_readable = readable;
            evidence.settled = verdicts.park.len() + verdicts.gone.len();
        }
        let decision = close_idle_drain_admission(
            instance_id,
            crate::protocol_identity::host_instance_id(),
            evidence,
        );
        if decision != crate::host_conditional_drain::ConditionalDrainDecision::Drained
            && !was_draining
        {
            self.drain
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .reopen();
        }
        decision
    }
    /// Names the daemon directory the handoff-parked record lives under (senpi `handoverParkedDir`); the first
    /// call wins.
    pub fn set_handover_parked_dir(&self, dir: std::path::PathBuf) {
        let _ = self.handover_parked_dir.set(dir);
    }
    /// The host builder owns the shared MCP registry; the host calls this drainer after its sessions
    /// are disposed on shutdown (senpi `disposeSessions` -> `mcpRegistry.dispose("exit")`).
    pub fn set_host_mcp_drainer(&self, drainer: HostMcpDrainer) {
        let _ = self.mcp_drainer.set(drainer);
    }
    /// Only host shutdown drains the shared MCP registry; a session close releases just its leases.
    pub async fn drain_host_mcp(&self) {
        if let Some(drain) = self.mcp_drainer.get() {
            drain().await;
        }
    }
    /// senpi `createHostCore` `pathReservations`: the cross-generation claims the in-process registry publishes for
    /// its sessions' files, in the daemon directory of the endpoint clients dial (a told
    /// `SENPI_RPC_HOST_DAEMON_DIR` wins). Two generations of this daemon can be alive at once during a handoff; these
    /// claims keep them off one session file. A worker-runtime host keeps its own claims per worker.
    pub async fn install_endpoint_reservations(&self, endpoint_socket: Option<&str>) {
        if let Some(socket) = endpoint_socket {
            let _ = self.public_socket.set(socket.to_owned());
        }
        if self.workers.is_some() {
            return;
        }
        let reservations = crate::host_reservations::create_endpoint_reservations(
            &self.options.agent_dir,
            endpoint_socket,
            crate::protocol_identity::host_instance_id().to_owned(),
            |message| eprintln!("senpi rpc host: {message}"),
        )
        .map(|reservations| reservations.with_public_socket(endpoint_socket.map(str::to_owned)));
        self.registry
            .lock()
            .await
            .set_path_reservations(reservations);
    }
    /// senpi `HostCoreGate.answered`: settles once every `begin_handover` being answered has its answer. A host idle at
    /// once drains the moment its successor takes the socket, and its shutdown waits here so the caller that asked is
    /// told the outcome instead of reading a closed connection.
    pub async fn handover_answered(&self) {
        loop {
            // Registered before the count is read, so a delivery between the read and the wait still wakes it.
            let answered = self.handover_answered.notified();
            tokio::pin!(answered);
            answered.as_mut().enable();
            if self
                .handover_answering
                .load(std::sync::atomic::Ordering::SeqCst)
                == 0
            {
                return;
            }
            answered.await;
        }
    }
    /// Whether a handoff drain is running (senpi `router.draining`).
    pub fn is_draining(&self) -> bool {
        self.drain
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_draining()
    }
    fn begin_request(&self, session_id: Option<&str>) -> Option<RequestGuard<'_>> {
        let session_id = session_id?.to_owned();
        *self
            .active_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(session_id.clone())
            .or_insert(0) += 1;
        Some(RequestGuard {
            core: self,
            session_id,
        })
    }
    fn active_request_count(&self, session_id: &str) -> usize {
        self.active_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .copied()
            .unwrap_or(0)
    }
    /// The successor's reopen of a handoff-parked session (senpi `reopenParked`): the same open as an
    /// `open_session`, with no requesting connection and nothing to reply to. A session that was live when its host
    /// ended continues as that host left it (senpi#7020); any other park reopens unattended, holding automatic turns.
    /// A `wake` is a client asking for the session (senpi#7609): it opens attended and continues, so a park the
    /// restore left parked releases the restart's own holds, such as the drain hold a handoff wrote into it, once it
    /// loads (senpi#8551).
    pub async fn reopen_parked(
        self: &std::sync::Arc<Self>,
        entry: crate::host_handover_parked::HandoverParkedEntry,
    ) -> Result<(), crate::host_handover_reopen::ReopenError> {
        self.reopen_parked_under_handle(entry, None, false).await
    }
    /// [`Self::reopen_parked`] under a handle this generation already listed the session with (senpi
    /// `openUnderDormantHandle`): a wake of a listed dormant row keeps the handle the client listed.
    pub async fn reopen_parked_under_handle(
        self: &std::sync::Arc<Self>,
        entry: crate::host_handover_parked::HandoverParkedEntry,
        reserved_handle: Option<String>,
        wake: bool,
    ) -> Result<(), crate::host_handover_reopen::ReopenError> {
        let refused = |message: String, code: Option<String>| {
            crate::host_handover_reopen::ReopenError { code, message }
        };
        let continued = entry.live == Some(true) || wake;
        let mut wire = crate::host_handover_parked_open::parked_open_command(&entry);
        if !continued {
            wire["attended"] = false.into();
        }
        let command = serde_json::from_value::<crate::rpc_types::RpcCommand>(wire)
            .map_err(|error| refused(format!("open_failed: {error}"), None))?;
        let designated = entry.designated_answerer == Some(true);
        self.open_session_inner(
            None,
            &command.body,
            entry.context_overlay.as_ref(),
            reserved_handle,
            continued,
        )
        .await
        .map(|reply| {
            // senpi#7572: a run the host reopens on its own has no answerer - no key survives a generation
            // change, so every answer is refused with `host_handover` until it is closed and reopened.
            let session_id = reply["sessionId"].as_str().unwrap_or_default().to_owned();
            if designated {
                self.answerers.open_after_handover(&session_id);
            } else {
                self.answerers.forget_session(&session_id);
            }
            self.sync_answerer_presence(&session_id);
        })
        .map_err(|refusal| refused(refusal.message, refusal.code))
    }
    /// senpi `wakeForCommand`: a command naming a listed dormant row's handle loads that session first (senpi#7609).
    /// `Err` is the refusal that answered the command when the wake failed; `Ok(None)` when there is nothing to wake
    /// (a read, a handle nothing listed, a concurrency the caller keeps) or the session is loaded now. A teardown
    /// (`close_session`, `unload_session`) never starts a runtime: it answers `Ok(Some)` with the unloaded park it
    /// ends (senpi#8554).
    async fn wake_for_command(
        self: &std::sync::Arc<Self>,
        command: &crate::rpc_types::RpcCommand,
    ) -> Result<Option<crate::session_dormant::DormantEnd>, serde_json::Value> {
        if self.workers.is_some() || self.is_draining() {
            return Ok(None);
        }
        let Some(handle) = command.session_id.clone() else {
            return Ok(None);
        };
        let kind = match &command.body {
            crate::rpc_types::RpcCommandBody::ParkSession { .. }
            | crate::rpc_types::RpcCommandBody::ClaimSession { .. }
            | crate::rpc_types::RpcCommandBody::Warm { .. } => return Ok(None),
            crate::rpc_types::RpcCommandBody::AttachSession { .. }
            | crate::rpc_types::RpcCommandBody::ReclaimSession { .. }
            | crate::rpc_types::RpcCommandBody::ReleaseAttachment => return Ok(None),
            crate::rpc_types::RpcCommandBody::ListSessions { .. }
            | crate::rpc_types::RpcCommandBody::RetireSession { .. } => return Ok(None),
            _ => match serde_json::to_value(command)
                .ok()
                .and_then(|value| value["type"].as_str().map(str::to_owned))
            {
                Some(kind) => kind,
                None => return Ok(None),
            },
        };
        // A read does not load the session: it answers as for any handle nothing is loaded under.
        if crate::session_attachment_gate::ATTACH_GATE_EXEMPT.contains(&kind.as_str())
            && crate::method_effects::method_effect(&kind)
                == Some(crate::method_effects::MethodEffect::Read)
        {
            return Ok(None);
        }
        if self.registry.lock().await.get(&handle).is_some() {
            return Ok(None);
        }
        let Some(path) = self
            .dormant_handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .path_of(&handle)
            .map(std::path::Path::to_path_buf)
        else {
            return Ok(None);
        };
        let park = crate::session_dormant::listable_parks(
            self.handover_parked_dir
                .get()
                .map(std::path::PathBuf::as_path),
            Some(self.options.agent_dir.as_path()),
            false,
            crate::session_dormant::ParkFaults::Skip,
            None,
        )
        .await
        .unwrap_or_default()
        .into_iter()
        .find(|listed| {
            crate::session_path_key::canonical_session_path(std::path::Path::new(
                &listed.park.session_path,
            )) == path
        });
        let Some(park) = park.map(|listed| listed.park) else {
            return Ok(None);
        };
        if matches!(
            command.body,
            crate::rpc_types::RpcCommandBody::CloseSession { .. }
                | crate::rpc_types::RpcCommandBody::UnloadSession { .. }
        ) {
            // senpi `parksNotLoaded` + the recheck after it: a handle an open took meanwhile, a listing rebound, or a
            // park a loaded row names gets the normal gates instead.
            let mut registry = self.registry.lock().await;
            let still_listed = self
                .dormant_handles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .path_of(&handle)
                == Some(path.as_path());
            let rows = registry.list_sessions(true);
            let loaded = rows.iter().any(|row| {
                row["sessionPath"].as_str().is_some_and(|loaded| {
                    crate::session_path_key::canonical_session_path(std::path::Path::new(loaded))
                        == path
                })
            });
            if registry.get(&handle).is_some() || !still_listed || loaded {
                return Ok(None);
            }
            return Ok(Some(crate::session_dormant::DormantEnd {
                path,
                park,
                rows,
            }));
        }
        // Boxed: the open seam's future is large, and inlining it into every caller's state (`handle` runs this on
        // each command) would overflow a test thread's stack in debug builds.
        match Box::pin(self.reopen_parked_under_handle(park, Some(handle.clone()), true)).await {
            Ok(()) => Ok(None),
            Err(failure) => Err(serde_json::json!({
                "type": "response",
                "command": kind,
                "success": false,
                "error": failure.code.clone().unwrap_or_else(|| failure.message.clone()),
                "errorCode": failure.code,
                "errorData": {"detail": failure.message},
                "id": command.id,
            })),
        }
    }
    /// senpi `claimDormantEnd` and the dormant arms of `close` and `unload_session` (senpi#8554): a dormant handle
    /// owns only a park, so ending it never opens the session's working directory. The listing is claimed against a
    /// concurrent open or a second close before any write, an explicit retirement still applies to the parked file,
    /// open children still refuse an unload, and only a park unchanged since it was read is removed.
    async fn end_dormant(
        self: &std::sync::Arc<Self>,
        connection: Option<&str>,
        command: &crate::rpc_types::RpcCommand,
        value: &serde_json::Value,
        end: crate::session_dormant::DormantEnd,
    ) {
        let handle = command.session_id.clone().unwrap_or_default();
        let retire = match &command.body {
            crate::rpc_types::RpcCommandBody::CloseSession { retire } => {
                Some(retire.unwrap_or(false))
            }
            _ => None,
        };
        let kind = if retire.is_some() {
            "close_session"
        } else {
            "unload_session"
        };
        let response = |result: crate::rpc_types::RpcResponseResult| {
            serde_json::to_value(crate::rpc_types::RpcResponse {
                id: command.id.clone(),
                record_type: crate::rpc_types::ResponseRecordType::Response,
                command: kind.into(),
                session_id: Some(handle.clone()),
                result,
            })
            .unwrap_or_default()
        };
        let refusal = |code: &str| {
            response(crate::rpc_types::RpcResponseResult::Error {
                error: code.into(),
                error_code: None,
                error_data: None,
            })
        };
        let Some(dir) = self.handover_parked_dir.get().cloned() else {
            self.respond_record(
                connection,
                &handle,
                refusal(crate::rpc_types::RPC_ERROR_UNKNOWN_SESSION),
            );
            return;
        };
        if self.is_draining() {
            self.respond_record(
                connection,
                &handle,
                refusal(crate::rpc_types::RPC_ERROR_HOST_DRAINING),
            );
            return;
        }
        let claim = self
            .dormant_handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .claim_close(&end.park.session_path, &handle);
        let refused = match claim {
            crate::session_dormant::DormantCloseClaim::Claimed => None,
            crate::session_dormant::DormantCloseClaim::Busy => {
                Some(crate::rpc_types::RPC_ERROR_SESSION_BUSY)
            }
            crate::session_dormant::DormantCloseClaim::Closing => {
                Some(crate::rpc_types::RPC_ERROR_SESSION_CLOSING)
            }
        };
        if let Some(code) = refused {
            self.respond_record(connection, &handle, refusal(code));
            return;
        }
        // If this future is dropped while it awaits, the claim must not stay in Closing.
        struct FinishCloseOnDrop<'a> {
            handles: &'a std::sync::Mutex<crate::session_dormant::DormantHandles>,
            path: &'a str,
            handle: &'a str,
            armed: bool,
        }
        impl Drop for FinishCloseOnDrop<'_> {
            fn drop(&mut self) {
                if self.armed {
                    self.handles
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .finish_close(self.path, self.handle, false);
                }
            }
        }
        let mut close_guard = FinishCloseOnDrop {
            handles: &self.dormant_handles,
            path: &end.park.session_path,
            handle: &handle,
            armed: true,
        };
        let (answer, cleared) = if let Some(retire) = retire {
            match self.retire_dormant(retire, &end.park).await {
                Err(Some(failure)) => {
                    // Raw error text names host paths: the host log keeps it, the client reads the typed fault.
                    eprintln!(
                        "senpi rpc close_session {handle} kept no retirement: {}",
                        failure.host_log
                    );
                    let answer = response(crate::rpc_types::RpcResponseResult::Error {
                        error: "retirement_failed".into(),
                        error_code: Some("retirement_failed".into()),
                        error_data: Some(failure.error_data),
                    });
                    (answer, false)
                }
                Err(None) => (refusal("retirement_failed"), false),
                Ok(()) => {
                    if crate::host_handover_parked::clear_parked_session_if_unchanged(
                        &dir, &end.park,
                    )
                    .await
                    {
                        let answer =
                            response(crate::rpc_types::RpcResponseResult::Success { data: None });
                        (answer, true)
                    } else {
                        (refusal(crate::rpc_types::RPC_ERROR_SESSION_BUSY), false)
                    }
                }
            }
        } else {
            let children = end
                .park
                .durable_session_id
                .as_deref()
                .map(|parent| open_child_session_ids(&end.rows, parent))
                .unwrap_or_default();
            let answer = crate::session_unload::dormant_unload_answer(
                value,
                &children,
                &end.park.session_path,
            );
            if answer["data"]["outcome"] != "unloaded" {
                (answer, false)
            } else if crate::host_handover_parked::clear_parked_session_if_unchanged(
                &dir, &end.park,
            )
            .await
            {
                (answer, true)
            } else {
                (refusal(crate::rpc_types::RPC_ERROR_SESSION_BUSY), false)
            }
        };
        close_guard.armed = false;
        self.dormant_handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .finish_close(&end.park.session_path, &handle, cleared);
        self.respond_record(connection, &handle, answer);
    }
    /// An explicit retirement of a parked file (senpi#8554): under the id its header names, else the park's own.
    /// `Err(None)` when neither names one.
    async fn retire_dormant(
        &self,
        retire: bool,
        park: &crate::host_handover_parked::HandoverParkedEntry,
    ) -> Result<(), Option<maho_core::session_retirement::RetirementFailure>> {
        if !retire {
            return Ok(());
        }
        if maho_core::session_retirement::session_id_from_file(&park.session_path).is_some() {
            return self
                .record_retirement(&park.session_path)
                .await
                .map_err(Some);
        }
        let Some(id) = park.durable_session_id.clone() else {
            return Err(None);
        };
        let lock = maho_core::session_retirement::RetirementLock::acquire(
            self.options.agent_dir.clone(),
            id,
        )
        .await
        .map_err(|fault| {
            Some(maho_core::session_retirement::describe_retirement_failure(
                &fault,
            ))
        })?;
        let recorded = lock.record(maho_core::session_retirement::RetirementReason::Requested);
        let _released = lock.release();
        recorded.map(|_| ()).map_err(|fault| {
            Some(maho_core::session_retirement::describe_retirement_failure(
                &fault,
            ))
        })
    }
    /// A client's `open_session` of a parked path with the park record's launch choices wherever the request names
    /// none (senpi#7380 `withParkedChoices`); the open then clears the record as before.
    async fn with_parked_choices(
        &self,
        body: &crate::rpc_types::RpcCommandBody,
    ) -> crate::rpc_types::RpcCommandBody {
        let names_path = matches!(
            body,
            crate::rpc_types::RpcCommandBody::OpenSession {
                session_path: Some(_),
                ..
            }
        );
        let Some(dir) = self.handover_parked_dir.get().filter(|_| names_path) else {
            return body.clone();
        };
        let parks = crate::host_handover_parked::read_handover_parked_sessions(dir).await;
        let Ok(mut wire) = serde_json::to_value(body) else {
            return body.clone();
        };
        crate::host_handover_parked_open::with_parked_choices(&mut wire, &parks);
        serde_json::from_value(wire).unwrap_or_else(|_| body.clone())
    }
    /// The park record of a retained session, `None` for anything a successor must not reopen.
    fn park_record(
        &self,
        retain: bool,
        session_path: Option<&str>,
        durable_session_id: Option<&str>,
        profile: &crate::session_registry::RpcSessionLaunchProfile,
        overlay: Option<&crate::session_context_patch::SessionContextOverlay>,
        live: Option<&crate::host_handover_parked_open::LiveLaunchChoices>,
    ) -> Option<crate::host_handover_parked::HandoverParkedEntry> {
        self.handover_parked_dir.get()?;
        let session_path = session_path.filter(|_| retain)?;
        let overlay = overlay.cloned().map(serde_json::Value::Object);
        let mut entry = crate::host_handover_parked_open::parked_entry_from_profile(
            &crate::host_handover_parked_open::ParkedSession {
                session_path,
                durable_session_id,
                context_overlay: overlay.as_ref(),
            },
            Some(profile),
            &crate::host_handover_parked_open::ParkedLaunchExtras::default(),
            &[],
        );
        // senpi#7380: the record carries the model, thinking level and preset the session runs under, not only the
        // choices its open named.
        entry = crate::host_handover_parked_open::complete_parked_entry(entry, live);
        entry.parked_by = Some(crate::protocol_identity::host_instance_id().to_owned());
        // senpi#7020 / senpi#7776: a handoff park records that the session was LOADED when this host ended, which is
        // what lets the successor's watch reopen it at all. Every other park is one the host had already put away.
        if self.is_draining() {
            entry.live = Some(true);
        }
        Some(entry)
    }
    /// Writes one park record, awaited before the drain proceeds (senpi `recordHandoverParkedSession`).
    async fn write_park_record(
        &self,
        entry: Option<crate::host_handover_parked::HandoverParkedEntry>,
    ) {
        let (Some(entry), Some(dir)) = (entry, self.handover_parked_dir.get()) else {
            return;
        };
        // oh-my-openagent#16533 (senpi `recordRetainedSession`): a park of a session a live standalone process (a TUI)
        // holds is that process's, and would make every later start of this endpoint adopt the session again. Its
        // entry goes, and nothing is written in its place.
        match crate::session_held::held_by_standalone_process(
            &entry.session_path,
            entry.durable_session_id.as_deref(),
            || self.holder_pids(),
        )
        .await
        {
            Ok(false) => {}
            Ok(true) => {
                crate::host_handover_parked::clear_handover_parked_session(
                    dir,
                    &entry.session_path,
                )
                .await;
                eprintln!(
                    "senpi rpc retained session {} not recorded: a live standalone process holds it",
                    entry.session_path
                );
                return;
            }
            Err(error) => {
                eprintln!(
                    "senpi rpc handover park record {} failed: unable to inspect session holders: {error}",
                    entry.session_path
                );
                return;
            }
        }
        if let Err(error) =
            crate::host_handover_parked::record_handover_parked_session(dir, &entry).await
        {
            eprintln!(
                "senpi rpc handover park record {} failed: {error}",
                entry.session_path
            );
        }
    }
    /// Selects where heavy tool work runs (senpi `toolRuntime`); the host advertises it in `get_protocol_info`.
    pub fn with_tool_runtime(
        mut self,
        tool_runtime: crate::host_capabilities::ToolRuntimeKind,
    ) -> Self {
        self.tool_runtime = tool_runtime;
        self
    }
    /// Host deployment policy; never derived from client capabilities or project settings (senpi
    /// `MultiSessionHostOptions.mcpPresenterEnforcement`): private MCP forms are enforced and
    /// `mcp_form_presenter_v1` is advertised.
    pub fn with_mcp_presenter_enforcement(self, enforce: bool) -> Self {
        if enforce {
            self.presenters.enable();
        }
        self
    }
    /// `--mcp-presenter-fd 4`: the inherited enrollment channel a socket host opens its presenter control with.
    /// The descriptor is adopted here: it is close-on-exec from now on and closed when the host drops it.
    pub fn with_presenter_bootstrap_fd(self, fd: Option<i32>) -> Self {
        if let Some(adopted) =
            fd.and_then(crate::mcp_presenter_bootstrap::adopt_presenter_bootstrap_fd)
        {
            *self
                .presenter_bootstrap
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(adopted);
        }
        self
    }
    /// A deferred handover's successor enrollment channel (senpi `presenterControl?.successorBootstrap()`).
    pub async fn presenter_successor_bootstrap(
        &self,
    ) -> Option<crate::mcp_presenter_wire::BoxedPrivateStream> {
        let control = self
            .presenter_control
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()?;
        control.successor_bootstrap().await
    }
    /// senpi `runSocketHost` presenter startup: with a bootstrap descriptor and enforcement, open the private
    /// control endpoint in a private temp dir and enroll over the descriptor; otherwise the descriptor is dropped.
    /// Bootstrap is optional authority, never a reason to fail the host.
    #[cfg(unix)]
    async fn start_presenter_control(
        self: &std::sync::Arc<Self>,
    ) -> Option<tempfile_dir::PresenterDir> {
        let adopted = self
            .presenter_bootstrap
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()?;
        let bootstrap = crate::mcp_presenter_bootstrap::presenter_bootstrap_stream_from(adopted)?;
        if !self.presenters.enabled() {
            drop(bootstrap);
            return None;
        }
        let dir = tempfile_dir::PresenterDir::create()?;
        let control = std::sync::Arc::new(crate::mcp_presenter_control::McpPresenterControl::new(
            std::sync::Arc::new(PresenterWriter {
                presenters: std::sync::Arc::clone(&self.presenters),
                fanout: std::sync::Arc::clone(&self.fanout),
            }),
            self.presenters.enable(),
            &dir.path.join("control.sock").to_string_lossy(),
        ));
        if control.listen().await.is_err() {
            control.dispose();
            return None;
        }
        control.bootstrap(bootstrap);
        *self
            .presenter_control
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(control);
        Some(dir)
    }
    fn dispose_presenter_control(&self) {
        let control = self
            .presenter_control
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(control) = control {
            control.dispose();
        }
    }
    /// The tool runtime this host advertises.
    pub fn tool_runtime(&self) -> crate::host_capabilities::ToolRuntimeKind {
        self.tool_runtime
    }
    /// Selects the worker runtime: every opened session runs in an isolated worker process.
    pub fn with_worker_registry(
        mut self,
        workers: crate::worker_session_registry::WorkerSessionRegistry,
    ) -> Self {
        self.workers = Some(std::sync::Arc::new(workers));
        self
    }
    pub fn with_warm(mut self, warm: crate::host_warm::HostWarm) -> Self {
        self.warm = Some(warm);
        self
    }
    pub fn with_session_owner(mut self, owner: impl Into<String>) -> Self {
        self.session_owner = Some(owner.into());
        self
    }
    pub fn with_session_takeover(
        mut self,
        ledger: std::sync::Arc<dyn crate::attach_ledger::AttachLedger>,
    ) -> Self {
        self.session_takeover = Some(ledger);
        self
    }
    pub fn uses_worker_runtime(&self) -> bool {
        self.workers.is_some()
    }
    /// Processes a held-session check counts as this host's own family (senpi `registry.holderPids`):
    /// its session workers, or the processes registered to its daemon. Only the open-time checks pass it.
    /// The per-command guard runs in the process that owns the session, which drops its own pid, and passes
    /// no family: a lease held by another process of this daemon is excused at open but still refuses a
    /// later write (conservative, not symmetric). A worker-runtime host installs no endpoint reservations,
    /// so unlike an in-process host it does not count a predecessor generation's processes.
    async fn holder_pids(&self) -> Vec<u32> {
        match &self.workers {
            Some(workers) => workers.holder_pids(),
            None => self.registry.lock().await.holder_pids(),
        }
    }
    /// Sessions the host holds in whichever registry serves them.
    pub async fn session_count(&self) -> usize {
        match &self.workers {
            Some(workers) => workers.size(),
            None => self.registry.lock().await.size(),
        }
    }
    /// Registers one connection's sink with the fanout (senpi `SessionEventWriter.registerConnection`).
    pub fn register_connection(
        &self,
        connection: &str,
        actor: crate::socket_event_fanout::SocketEventSinkActor,
    ) {
        self.fanout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .register(connection, actor);
        self.occupancy_clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .admit(connection.to_owned());
        // A private frame is written raw on the connection's control lane, never through a session queue.
        let fanout = std::sync::Arc::downgrade(&self.fanout);
        let id = connection.to_owned();
        self.presenters.register_connection(
            connection,
            std::sync::Arc::new(move |frame| {
                fanout.upgrade().is_some_and(|fanout| {
                    fanout
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .enqueue_raw(&id, frame)
                })
            }),
        );
    }
    /// Process one occupancy change against a single snapshot, and write records on the JSONL control lane.
    fn occupancy_change(&self, change: OccupancyChange<'_>) -> bool {
        let mut watch = self
            .occupancy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut clients = self
            .occupancy_clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match change {
            OccupancyChange::Begin(connection, line) | OccupancyChange::Watch(connection, line) => {
                clients.data(&connection.to_owned(), format!("{line}\n").as_bytes());
            }
            OccupancyChange::Forget(connection) => {
                clients.release(&connection.to_owned());
            }
            _ => {}
        }
        let connections = self
            .fanout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .connection_ids();
        if let OccupancyChange::End(connection) = change
            && !connections.iter().any(|id| id == connection)
        {
            return false;
        }
        let attached: std::collections::BTreeSet<_> = connections
            .iter()
            .filter(|id| clients.is_attached(id))
            .cloned()
            .collect();
        drop(clients);
        let holds: std::collections::BTreeSet<_> = {
            let attachments = self
                .attachments
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            connections
                .iter()
                .filter(|id| !attachments.owned_by(id).is_empty())
                .cloned()
                .collect()
        };
        let opens: std::collections::BTreeSet<_> = self
            .opens_by_connection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();
        let is_attached = |c: &str| attached.contains(c);
        let holds_sessions = |c: &str| holds.contains(c) || opens.contains(c);
        let send = |id: &str, value| {
            if let Err(error) = self
                .fanout
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .enqueue_control(id, &value)
            {
                eprintln!("senpi rpc connection {id} occupancy write failed: {error}");
            }
        };
        let ids = || connections.iter().map(String::as_str);
        match change {
            OccupancyChange::Watch(connection, _) => {
                watch.watch(connection, ids(), is_attached, holds_sessions, send);
                false
            }
            OccupancyChange::Begin(connection, line) => {
                watch.begin(connection, line, ids(), is_attached, holds_sessions, send)
            }
            OccupancyChange::End(connection) => {
                watch.end(connection, ids(), is_attached, holds_sessions, send);
                false
            }
            OccupancyChange::Forget(connection) => {
                watch.forget(connection, ids(), is_attached, holds_sessions, send);
                false
            }
            OccupancyChange::Refresh => {
                watch.refresh(ids(), is_attached, holds_sessions, send);
                false
            }
        }
    }

    pub fn occupancy_begin(&self, connection: &str, line: &str) -> bool {
        self.occupancy_change(OccupancyChange::Begin(connection, line))
    }

    pub fn occupancy_end(&self, connection: &str) {
        self.occupancy_change(OccupancyChange::End(connection));
    }

    /// Unregisters a connection's sink, its capabilities and its render widths.
    pub fn unregister_connection(&self, connection: &str) {
        self.unregister_connection_sink(connection);
        self.remote_origins.release(connection);
    }
    fn unregister_connection_sink(&self, connection: &str) {
        // senpi#7572: the connection is nobody's answerer any more; a reconnect presents the key.
        let sessions = self.answerers.forget_connection(connection);
        self.presenters.unregister_connection(connection);
        self.fanout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .unregister(connection);
        self.occupancy_change(OccupancyChange::Forget(connection));
        self.pending_capabilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(connection);
        self.widths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear_connection(connection);
        self.client_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(connection);
        self.connection_roles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .release(connection);
        if let Some(admissions) = self.admission.get() {
            admissions.release(connection);
        }
        for session_id in sessions {
            self.sync_answerer_presence(&session_id);
        }
    }
    /// senpi#7985: whether this command's input is a person's - the connection declared `interactive_user`, or it
    /// sent `origin: "person"` from a `person_inputs` connection.
    pub(crate) fn person_input_for(
        &self,
        connection: Option<&str>,
        command: &serde_json::Value,
    ) -> bool {
        let roles = self
            .connection_roles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if roles.has(
            connection,
            crate::custom_capability::INTERACTIVE_USER_CAPABILITY,
        ) {
            return true;
        }
        command["origin"] == "person"
            && roles.has(
                connection,
                crate::custom_capability::PERSON_INPUTS_CAPABILITY,
            )
    }

    /// Advertises `handoff_admission` only once a SIGUSR1 handler is actually installed (senpi
    /// `runSocketHost`): the capability IS the proof a handler exists, and a host without it is
    /// never signalled - SIGUSR1 would simply terminate it, sessions and all.
    pub fn enable_handoff(&self) {
        self.handoff_enabled
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    /// Installs the host's own handoff admission hooks (senpi `HostCoreHooks.admission`, senpi#7044): the first
    /// call wins, so a host that already judged a handoff keeps the engine it judged with.
    pub fn enable_handoff_admission(
        &self,
        hooks: crate::host_handoff_admission::HandoffAdmissionHooks,
    ) {
        let _ = self
            .admission
            .set(crate::host_handoff_admission::HostHandoffAdmissions::new(
                hooks,
            ));
    }
    /// Host capabilities first, then the launch's client capabilities, deduplicated in order
    /// (senpi `SessionCommandRouter.dispatch` `get_protocol_info`).
    fn advertised_capabilities(&self) -> Vec<String> {
        use crate::custom_capability::*;
        let mut capabilities = Vec::<String>::new();
        // senpi `multiSessionHostCapabilities`: `mcp_form_presenter_v1` only when this deployment enforces presenters.
        let presenter = self
            .presenters
            .enabled()
            .then_some(crate::host_capabilities::MCP_FORM_PRESENTER_CAPABILITY);
        // senpi `hostToolRuntimeCapabilities`: the host's own placement first; a negotiated `tool_runtime:*` never overrides it.
        let tool_runtime = crate::host_capabilities::host_tool_runtime_capabilities(
            self.tool_runtime,
            &self.options.capabilities,
        );
        for capability in [
            "multi_session",
            SNAPSHOT_CURSOR_CAPABILITY,
            UI_ANSWER_LEDGER_CAPABILITY,
        ]
        .into_iter()
        .chain(presenter)
        .chain([
            ATTACH_SESSION_CAPABILITY,
            RELEASE_ATTACHMENT_CAPABILITY,
            // `release_session` already counts only OTHER connections' attachments (`other_attachments`).
            RELEASE_CALLER_AWARE_CAPABILITY,
            // ...and compares the durable id of the session the caller expects (senpi#6484).
            crate::session_move_wire::RELEASE_SESSION_EXPECT_ID_CAPABILITY,
            RECLAIM_SESSION_CAPABILITY,
            AUTO_TITLE_SESSIONS_CAPABILITY,
            MEDIA_PLACEHOLDERS_CAPABILITY,
            ACCOUNT_RESET_CAPABILITY,
            crate::rpc_types::STEER_WHEN_IDLE_CAPABILITY,
            crate::rpc_types::STEER_AS_TEXT_CAPABILITY,
            crate::rpc_types::QUEUED_MESSAGE_REVISION_CAPABILITY,
            crate::rpc_types::USER_ACTIVITY_CAPABILITY,
            crate::rpc_types::SESSION_MODEL_SCOPE_CAPABILITY,
            crate::rpc_types::SESSION_MODEL_APPLY_CAPABILITY,
            SESSION_HELD_CAPABILITY,
            // `admit_external_message { deliverAs: "notice" }`: a delivery that never starts or adds a turn (senpi#7964).
            DELIVERY_NOTICE_CAPABILITY,
            RESUME_SESSION_CAPABILITY,
            crate::prompt_answerer::PROMPT_ANSWERER_CAPABILITY,
            STOP_KEEP_PERSON_QUEUED_CAPABILITY,
            STREAM_START_TIMEOUT_STATE_CAPABILITY,
            ATTENDED_CAPABILITY,
            // `get_state`/`get_entries` marked `observe` never attach, and history reads page backward too (senpi#4267).
            OBSERVE_READS_CAPABILITY,
            ENTRIES_TAIL_CAPABILITY,
            RETAIN_ON_DISCONNECT_CAPABILITY,
            SESSION_CONTEXT_CAPABILITY,
            SESSION_STATUS_CAPABILITY,
            DIALOG_OBSERVER_CAPABILITY,
            SESSION_KIND_CAPABILITY,
            AUTO_TITLE_PER_SESSION_CAPABILITY,
            DURABLE_SESSION_ID_CAPABILITY,
            SESSION_ENV_CAPABILITY,
            crate::host_capabilities::UNLOAD_SESSION_CAPABILITY,
            crate::host_capabilities::UNLOAD_REFUSE_DELIVERIES_CAPABILITY,
            crate::host_capabilities::UNLOAD_SESSION_DRY_RUN_CAPABILITY,
            crate::host_capabilities::CLIENT_IDENTITY_CAPABILITY,
            crate::host_capabilities::FIND_SESSION_CAPABILITY,
            crate::host_capabilities::REMEMBERED_PERMISSIONS_CAPABILITY,
            crate::host_capabilities::OPEN_SESSION_FORK_CAPABILITY,
            DETACH_CONNECTION_CAPABILITY,
            MEMORY_WRITE_DENY_CAPABILITY,
            MEMORY_WRITE_DENY_EFFECTS_CAPABILITY,
            EFFECT_TOOLS_DENY_CAPABILITY,
            TOOLS_EXCLUDE_CAPABILITY,
            SUPERVISOR_WORK_TOOLS_CAPABILITY,
            MEMORY_RECEIPTS_CAPABILITY,
            MEMORY_FORGET_CAPABILITY,
        ])
        .chain(std::iter::once(
            crate::socket_peer_recovery::EVENT_RESYNC_CAPABILITY,
        ))
        .chain(tool_runtime.iter().map(String::as_str))
        {
            if !capabilities.iter().any(|existing| existing == capability) {
                capabilities.push(capability.to_owned());
            }
        }
        if self.warm.is_some()
            && !capabilities
                .iter()
                .any(|capability| capability == WARM_CAPABILITY)
        {
            capabilities.push(WARM_CAPABILITY.into());
        }
        if self.workers.is_none()
            && !capabilities
                .iter()
                .any(|capability| capability == crate::custom_capability::PARK_CLAIM_CAPABILITY)
        {
            capabilities.push(crate::custom_capability::PARK_CLAIM_CAPABILITY.into());
        }
        if self.handover.get().is_some() {
            capabilities
                .push(crate::host_handover_request::RUNTIME_IDENTITY_HANDOVER_CAPABILITY.into());
        }
        if self
            .handoff_enabled
            .load(std::sync::atomic::Ordering::SeqCst)
            && !capabilities
                .iter()
                .any(|capability| capability == crate::host_decision::HANDOFF_ADMISSION_CAPABILITY)
        {
            capabilities.push(crate::host_decision::HANDOFF_ADMISSION_CAPABILITY.into());
        }
        capabilities
    }
    /// Broadcasts one host-lifecycle record to every registered connection (senpi
    /// `SessionEventWriter.broadcastHostRecord`); a host with no connection answers on its default writer.
    pub fn broadcast_record(&self, record: &serde_json::Value) {
        let stdio = self
            .fanout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .broadcast_host_record(record);
        match stdio {
            Ok(Some(record)) => {
                let _ = self.default_writer.enqueue("", record);
            }
            Ok(None) => {}
            Err(error) => eprintln!("senpi rpc host record failed: {error}"),
        }
    }
    /// The roles `connection` explicitly declared, handed to a worker isolate that keeps its own registry.
    fn declared_roles(&self, connection: Option<&str>) -> Option<Vec<String>> {
        self.connection_roles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .roles_of(connection)
            .map(<[String]>::to_vec)
    }
    /// Routes one session record through the fanout (senpi `SessionEventWriter.enqueue`).
    fn route(&self, session_id: &str, owner: Option<&str>, record: serde_json::Value) {
        // senpi#6545: a session's own answer counts as taken too, so a handler failing after it is not answered twice.
        if record["type"] == "response" {
            self.answered.taken(owner, record["id"].as_str());
        }
        route_session_record(
            &self.fanout,
            &self.default_writer,
            session_id,
            owner,
            record,
        );
    }
    /// Re-reads one session's registry half into the status source (senpi `registryStatusSource` reads it live);
    /// a handle no registry holds any more leaves the source.
    async fn sync_status(&self, session_id: &str) {
        use crate::session_status_source::{RegistryEntryFields, StatusRuntime, entry_view};
        let projected = match &self.workers {
            Some(workers) => workers.with_entry(session_id, |entry| {
                (
                    entry_view(RegistryEntryFields {
                        state: entry.close.state,
                        kind: entry.identity.kind,
                        cwd: &entry.cwd,
                        attachments: entry.close.attachments,
                        last_activity_at: (entry.last_command_at > 0.)
                            .then_some(entry.last_command_at),
                        durable_session_id: entry.durable_session_id.clone(),
                        session_path: entry.session_path.clone(),
                        context: &entry.identity.context,
                        overlay: entry.context_overlay.as_ref(),
                    }),
                    StatusRuntime::Worker(std::sync::Arc::clone(&entry.worker)),
                )
            }),
            None => self
                .registry
                .lock()
                .await
                .get(session_id)
                .filter(|entry| !entry.speculative)
                .map(|entry| {
                    // A switch replaces the session in place, so its live cwd is the session's, not the runtime's.
                    let cwd = entry.runtime.as_ref().map_or_else(
                        || entry.profile.runtime.cwd.clone(),
                        |runtime| runtime.session().cwd(),
                    );
                    (
                        entry_view(RegistryEntryFields {
                            state: entry.close.state,
                            kind: entry.identity.kind,
                            cwd: &cwd,
                            attachments: entry.close.attachments,
                            last_activity_at: (entry.last_command_at > 0.)
                                .then_some(entry.last_command_at),
                            durable_session_id: entry.durable_session_id.clone(),
                            session_path: entry.session_path.clone(),
                            context: &entry.identity.context,
                            overlay: entry.context_overlay.as_ref(),
                        }),
                        entry
                            .runtime
                            .as_ref()
                            .map_or(StatusRuntime::None, |runtime| {
                                StatusRuntime::Session(std::sync::Arc::clone(runtime))
                            }),
                    )
                }),
        };
        let fanout = self
            .fanout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut hub = fanout
            .status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match projected {
            Some((entry, runtime)) => hub.source.upsert(session_id, entry, runtime),
            None => hub.source.remove(session_id),
        }
    }
    /// Syncs the session's registry half, then publishes one status change (senpi `writer.status.publish`).
    async fn publish_status(
        &self,
        session_id: &str,
        cause: crate::session_status::SessionStatusCause,
        by: crate::session_status::SessionStatusActor,
        context_only: bool,
    ) {
        self.sync_status(session_id).await;
        let fanout = self
            .fanout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let status = std::sync::Arc::clone(&fanout.status);
        let mut guard = status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let hub = &mut *guard;
        hub.stream
            .publish(&hub.source, &*fanout, session_id, cause, by, context_only);
    }
    /// Resolves worktree metadata for an opened session off-thread (without holding fanout/status locks)
    /// before `publish_status(..., "open", ...)` runs (senpi#8879).
    async fn prepare_open_worktree(&self, session_id: &str) {
        let planned = {
            let fanout = self
                .fanout
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut hub = fanout
                .status
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let hub = &mut *hub;
            hub.stream.plan_prepare_open(&hub.source, session_id)
        };
        if let Some((rows, plan)) = planned {
            let locations = crate::session_worktree::session_worktrees(&plan.cwds).await;
            let fanout = self
                .fanout
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut hub = fanout
                .status
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _ = hub.stream.finish_observe_worktrees(&rows, plan, &locations);
        }
    }
    /// Attachments held by the asking connection (or another connection of its declared client).
    fn own_attachments(&self, connection: Option<&str>, session_id: &str) -> u64 {
        let Some(connection) = connection else {
            return 0;
        };
        let client_ids = self
            .client_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let fanout = self
            .fanout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        u64::try_from(
            fanout
                .targets
                .attached_connections(session_id)
                .iter()
                .filter(|id| is_own_client_connection(&client_ids, Some(connection), id))
                .count(),
        )
        .unwrap_or(u64::MAX)
    }
    /// `subscribe_sessions` (senpi `answerSubscribeSessions` + the router's two-hop activation): the answer carrying
    /// the `seq 0` snapshot is on the connection's FIFO before the subscription goes live.
    async fn subscribe_sessions(&self, connection: Option<&str>, request: &serde_json::Value) {
        if let Some(conn) = connection
            && let Ok(options) = crate::session_status_subscriptions::parse_subscription(request)
        {
            let planned = {
                let fanout = self
                    .fanout
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let status = std::sync::Arc::clone(&fanout.status);
                let mut guard = status
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let hub = &mut *guard;
                if hub.stream.connection_size(conn)
                    >= crate::session_status_stream::MAX_SUBSCRIPTIONS_PER_CONNECTION
                {
                    None
                } else {
                    hub.stream.plan_prepare_snapshot(&hub.source, &options)
                }
            };
            if let Some((rows, plan)) = planned {
                let locations = crate::session_worktree::session_worktrees(&plan.cwds).await;
                let fanout = self
                    .fanout
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let status = std::sync::Arc::clone(&fanout.status);
                let mut guard = status
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let _ = guard
                    .stream
                    .finish_observe_worktrees(&rows, plan, &locations);
            }
        }
        let fanout = self
            .fanout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let status = std::sync::Arc::clone(&fanout.status);
        let mut guard = status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let hub = &mut *guard;
        let answered = crate::session_status_commands::answer_subscribe_sessions_prepared(
            request,
            connection,
            &mut hub.stream,
            &hub.source,
            &*fanout,
        );
        let (Some(connection), Some(subscription)) = (connection, answered.activate) else {
            drop(guard);
            drop(fanout);
            return self.respond_value(connection, "", answered.answer);
        };
        // Both locks are held across the answer and the activation, so no delta can land between them.
        match fanout.enqueue_control(connection, &answered.answer) {
            Ok(true) => hub.stream.activate(&*fanout, &subscription),
            Ok(false) | Err(_) => {
                hub.stream.unsubscribe(connection, &subscription);
                eprintln!("senpi rpc subscribe answer could not be delivered to {connection}");
            }
        }
    }
    /// `unsubscribe_sessions` (senpi `answerUnsubscribeSessions`).
    fn unsubscribe_sessions(&self, connection: Option<&str>, request: &serde_json::Value) {
        let answer = {
            let fanout = self
                .fanout
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut status = fanout
                .status
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            crate::session_status_commands::answer_unsubscribe_sessions(
                request,
                connection,
                &mut status.stream,
            )
        };
        self.respond_value(connection, "", answer);
    }
    /// Drops every per-connection record of a handle the host ended (senpi `forgetSessionOwnership`).
    fn forget_session(&self, session_id: &str) {
        {
            let fanout = self
                .fanout
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut hub = fanout
                .status
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            hub.source.remove(session_id);
            hub.stream.forget(session_id);
        }
        self.presenters.dispose_session(session_id);
        self.answerers.forget_session(session_id);
        self.fanout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .forget_session(session_id);
        self.attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .forget_session(session_id);
        self.widths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .forget_session(session_id);
        self.drain_held_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(session_id);
        self.refused_parks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(session_id);
        self.telemetry_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(session_id);
        self.preflights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(session_id);
        self.default_writer.forget_session(session_id);
        self.occupancy_change(OccupancyChange::Refresh);
    }
    /// Starts the drain this host parks itself with (senpi `SessionCommandRouter.beginDrain`).
    pub async fn begin_drain(self: &std::sync::Arc<Self>) {
        let env = maho_support::env_vars().collect();
        self.begin_drain_with_policy(
            crate::host_lifecycle::resolve_handoff_grace_ms(&env),
            Some(crate::host_lifecycle::resolve_handoff_retire_ms(&env)),
        )
        .await;
    }
    /// [`HostCore::begin_drain`] with the handoff grace the supervisor hands this child (senpi#8061): the drain's
    /// preflight deadline and the supervisor's overdue alarm read the same budget.
    pub async fn begin_drain_with_grace(self: &std::sync::Arc<Self>, grace_ms: f64) {
        self.begin_drain_with_policy(grace_ms, None).await;
    }
    pub async fn begin_drain_with_policy(
        self: &std::sync::Arc<Self>,
        grace_ms: f64,
        retire_ms: Option<f64>,
    ) {
        {
            let mut drain = self
                .drain
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            drain.set_grace_ms(grace_ms);
            if let Some(retire_ms) = retire_ms {
                drain.set_retire_ms(retire_ms);
            }
            drain.begin();
        }
        if let Some(parks) = self.parks.get() {
            parks.stop().await;
        }
        let _ = self.drain_sweep().await;
    }
    /// Holds every open session at once: a run this host's end cuts from here on is a planned
    /// cut (senpi#7098, senpi#9528/#9537). Each session is held once per drain; an attached
    /// client may still steer the running turn and reopen the session on the successor.
    pub async fn hold_for_drain(self: &std::sync::Arc<Self>) {
        let rows = self.list_rows(true).await;
        let targets = {
            let mut held = self
                .drain_held_sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let targets = crate::session_drain_hold::drain_turn_targets(&rows, &held);
            for handle in &targets {
                held.insert(handle.clone());
            }
            targets
        };
        let mut sessions = Vec::new();
        let mut missing = Vec::new();
        {
            let registry = self.registry.lock().await;
            for handle in targets {
                let session = self.workers.is_none().then(|| {
                    registry
                        .get(&handle)
                        .and_then(|entry| entry.runtime.as_ref())
                        .map(|runtime| runtime.session().clone())
                });
                match session.flatten() {
                    Some(session) => sessions.push(session),
                    None => missing.push(handle),
                }
            }
        }
        for handle in missing {
            // senpi#8533: a worker-backed session has no in-process runtime to hold; it may still
            // chain automatic turns here.
            eprintln!(
                "senpi rpc handoff cannot hold automatic turns of {handle}: no in-process runtime"
            );
        }
        for session in sessions {
            session.hold_automatic_turns();
        }
    }
    /// The prompt preflights one session has not answered yet (senpi `binding.pendingPrompts()`).
    fn session_preflights(
        &self,
        session_id: &str,
    ) -> Option<std::sync::Arc<crate::prompt_preflights::PromptPreflights>> {
        self.preflights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .cloned()
    }
    /// The registry a session's `prompt` tracks itself in, created on first use (senpi's `io.preflights` is fixed per
    /// connection; a host keys it by the session it routes to, which is what a park decides on).
    fn session_preflights_or_create(
        &self,
        session_id: &str,
    ) -> std::sync::Arc<crate::prompt_preflights::PromptPreflights> {
        self.preflights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(session_id.to_owned())
            .or_default()
            .clone()
    }
    /// Counts of the unanswered preflights a session still owes its client, for the drain gate.
    fn pending_preflight_count(&self, session_id: &str) -> usize {
        self.session_preflights(session_id)
            .map_or(0, |preflights| preflights.open_count())
    }
    /// Fails every prompt still in preflight once the handoff grace passed (senpi `abandonOverduePreflights`,
    /// senpi#8061). The prompt is cancelled before its turn starts, answers `handoff_preflight_expired`, and its
    /// session parks on a later pass. A prompt whose turn already started is settled, so it is never cut short.
    fn abandon_overdue_preflights(&self, now: f64) {
        let Some((retiring, grace)) = self
            .drain
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .preflight_overdue_check(now)
        else {
            return;
        };
        let preflights = self
            .preflights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for preflights in preflights {
            preflights.abandon_overdue(now, |since| retiring || now - since >= grace);
        }
    }
    async fn session_handoff_busy(&self, handle: &str) -> bool {
        match &self.workers {
            Some(workers) => workers
                .worker(handle)
                .is_some_and(|worker| worker.handoff_busy()),
            None => {
                let registry = self.registry.lock().await;
                registry
                    .get(handle)
                    .and_then(|entry| entry.runtime.as_ref())
                    .is_some_and(|runtime| {
                        crate::handoff_activity::is_handoff_busy(
                            runtime.session().activity_snapshot(),
                        )
                    })
            }
        }
    }
    async fn late_input_parkable(&self, handle: &str) -> bool {
        self.has_session(handle).await
            && self.pending_preflight_count(handle) == 0
            && !self
                .handoff_closed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(handle)
            && !self.session_handoff_busy(handle).await
    }
    /// One drain pass (senpi `sweepDrain`): park every open session whose work has settled, then
    /// report whether the host holds nothing and the generation may leave. A busy accepted open
    /// blocks the pass exactly as senpi's `activeRequests.has(undefined)` guard does.
    pub async fn drain_sweep(self: &std::sync::Arc<Self>) -> bool {
        if !self
            .drain
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_draining()
        {
            return false;
        }
        self.hold_for_drain().await;
        self.abandon_overdue_preflights(crate::connection_handler::now_ms());
        let (active_open, open) = {
            let rows = self.list_rows(true).await;
            let active_open = rows.iter().any(|row| row["status"] == "opening");
            let open = rows
                .iter()
                .filter(|row| row["status"] == "open")
                .filter_map(|row| row["sessionId"].as_str().map(str::to_owned))
                .collect::<Vec<_>>();
            (active_open, open)
        };
        let refused = self
            .refused_parks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if !active_open || !refused.is_empty() {
            for handle in &open {
                if active_open && !refused.contains(handle) {
                    continue;
                }
                if self
                    .handoff_closed
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .contains(handle)
                {
                    continue;
                }
                // senpi#8057: `prompt` answers `queued` before its preflight runs the turn, so the request itself
                // has settled. A session whose acknowledged prompt is still in preflight is still owed an outcome;
                // it parks only once that prompt started (and runs here as its last) or was answered.
                if self.pending_preflight_count(handle) > 0 {
                    continue;
                }
                if self.session_handoff_busy(handle).await {
                    continue;
                }
                self.handoff_closed
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(handle.clone());
                self.handoff_parks
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let core = std::sync::Arc::clone(self);
                let handle = handle.clone();
                tokio::spawn(async move {
                    core.park_session(&handle).await;
                    core.handoff_parks
                        .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                    core.handoff_parks_settled.notify_waiters();
                    if core.has_session(&handle).await {
                        core.handoff_closed
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remove(&handle);
                    }
                });
            }
            if !refused.is_empty() {
                let mut pending = self
                    .refused_parks
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for handle in &refused {
                    // A handle the pass skipped (busy, preflight, or already closed) keeps its
                    // reservation until a later pass actually parks it or the session is gone.
                    let parked = self
                        .handoff_closed
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .contains(handle);
                    if parked || !open.contains(handle) {
                        pending.remove(handle);
                    }
                }
            }
        }
        let size = self.session_count().await;
        let parks = self.handoff_parks.load(std::sync::atomic::Ordering::SeqCst)
            + self.parks.get().map_or(0, |p| p.size());
        let preflights = open
            .iter()
            .map(|handle| self.pending_preflight_count(handle))
            .sum();
        let step = {
            self.drain
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .step(active_open, size, parks, preflights)
        };
        matches!(step, crate::session_command_router::DrainStep::Exit)
    }
    /// Waits for every in-flight handoff park (senpi `dispose` joining `host.finalizations`, senpi#8634): a
    /// shutdown that meets a park still closing must not flush and detach before its terminal record.
    pub async fn join_handoff_parks(&self) {
        loop {
            let settled = self.handoff_parks_settled.notified();
            tokio::pin!(settled);
            // Register before the counter check, so a park that settles between the check and the await is
            // never lost (tokio's notify_waiters stores no permit).
            settled.as_mut().enable();
            if self.handoff_parks.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                return;
            }
            settled.await;
        }
    }
    /// Flushes what every connection still has queued, within `SOCKET_CUT_GRACE_MS` (senpi#8634): an empty host
    /// can still have a small park record buffered for a client, which must reach it before EOF.
    pub async fn flush_connections(&self) {
        let drains = self
            .fanout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .connection_drains();
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(crate::socket_sink::SOCKET_CUT_GRACE_MS),
            futures::future::join_all(drains),
        )
        .await;
    }
    /// The park teardown of `release_session` (senpi `tearDownReleased`): claimed in one synchronous step, every
    /// attachment drained, the runtime disposed and the path reservation freed before this resolves, and sealed
    /// `session_closed { reason: "released" }` naming the file. `false` when another close already owns the entry.
    async fn tear_down_released(&self, session_id: &str, session_path: &str) -> bool {
        let mut recorded_paths = std::collections::BTreeSet::from([session_path.to_owned()]);
        if let Some(workers) = &self.workers {
            if let Some(paths) = workers.with_entry(session_id, |entry| {
                [
                    entry.session_path.clone(),
                    entry.profile.session_path.clone(),
                ]
            }) {
                recorded_paths.extend(paths.into_iter().flatten());
            }
            if workers.force_close(session_id).is_none() {
                return false;
            }
            // The file is another runtime's now: drop its handover-parked record entry as an explicit close does,
            // or the next host on this endpoint would reopen it (senpi#6444).
            if let Some(dir) = self.handover_parked_dir.get() {
                for path in &recorded_paths {
                    crate::host_handover_parked::clear_handover_parked_session(dir, path).await;
                }
            }
            if let Some(worker) = workers.worker(session_id) {
                worker.cancel_pending_extension_ui_requests();
            }
            let _ = workers.close_marked(session_id).await;
        } else {
            {
                let mut registry = self.registry.lock().await;
                let Some(entry) = registry.get_mut(session_id) else {
                    return false;
                };
                if entry.close.state != crate::session_registry::RpcSessionState::Open {
                    return false;
                }
                recorded_paths.extend(
                    [
                        entry.session_path.clone(),
                        entry.profile.session_path.clone(),
                        entry
                            .runtime
                            .as_ref()
                            .and_then(|runtime| runtime.session().session_file()),
                    ]
                    .into_iter()
                    .flatten(),
                );
                entry.close.attachments = 0;
                entry.close.state = crate::session_registry::RpcSessionState::Closing;
            }
            // The file is another runtime's now: drop its handover-parked record entry as an explicit close does,
            // or the next host on this endpoint would reopen it (senpi#6444).
            if let Some(dir) = self.handover_parked_dir.get() {
                for path in &recorded_paths {
                    crate::host_handover_parked::clear_handover_parked_session(dir, path).await;
                }
            }
            if let Some(binding) = self.bindings.lock().await.remove(session_id) {
                binding.cancel_pending_extension_ui_requests();
                binding.dispose().await;
            }
            let mut registry = self.registry.lock().await;
            let _ = registry
                .close_marked(session_id, self.options.close_grace_ms)
                .await;
        }
        if let Ok(value) =
            serde_json::to_value(crate::rpc_types::RpcSessionLifecycleEvent::SessionClosed {
                session_id: session_id.into(),
                reason: Some("released".into()),
                session_path: Some(session_path.to_owned()),
            })
        {
            self.route(session_id, None, value);
        }
        self.forget_session(session_id);
        true
    }
    /// The park teardown of `unload_session` (senpi `tearDownUnloaded`): claimed while still open, every attachment
    /// drained, the runtime disposed and the path reservation freed, sealed `session_parked { reason: "unloaded" }`.
    /// `false` when another close already owns the entry.
    async fn tear_down_unloaded(&self, session_id: &str, session_path: &str) -> bool {
        if let Some(workers) = &self.workers {
            if workers.force_close(session_id).is_none() {
                return false;
            }
            if let Some(worker) = workers.worker(session_id) {
                worker.cancel_pending_extension_ui_requests();
            }
            let _ = workers.close_marked(session_id).await;
        } else {
            {
                let mut registry = self.registry.lock().await;
                let Some(entry) = registry.get_mut(session_id) else {
                    return false;
                };
                if entry.close.state != crate::session_registry::RpcSessionState::Open {
                    return false;
                }
                entry.close.attachments = 0;
                entry.close.state = crate::session_registry::RpcSessionState::Closing;
            }
            if let Some(binding) = self.bindings.lock().await.remove(session_id) {
                binding.cancel_pending_extension_ui_requests();
                binding.dispose().await;
            }
            let mut registry = self.registry.lock().await;
            let _ = registry
                .close_marked(session_id, self.options.close_grace_ms)
                .await;
        }
        if let Ok(value) =
            serde_json::to_value(crate::rpc_types::RpcSessionLifecycleEvent::SessionParked {
                session_id: session_id.into(),
                session_path: session_path.to_owned(),
                reason: Some("unloaded".into()),
            })
        {
            self.route(session_id, None, value);
        }
        self.forget_session(session_id);
        true
    }
    /// Parks one settled session for a handoff (senpi `evictIdleSession(sessionId,"handoff_parked")`).
    async fn park_session(&self, session_id: &str) {
        self.end_session(session_id, HANDOFF_PARKED_REASON).await;
    }
    /// Ends one open session regardless of attachments (a handoff park, the stdio peer's departure):
    /// the routing handle ends exactly as a close ends it, the terminal record names the reason (and
    /// the file a retained session reopens by) so a client is not told the session vanished, and
    /// every attachment is drained because the shared session ends. Only a handoff park writes the
    /// park record the next generation reopens from.
    async fn end_session(&self, session_id: &str, reason: &str) {
        // senpi#7580: a memory-only session a handoff ends has nothing a successor could reopen and no park record;
        // the controller opens a new one.
        let memory_only =
            reason == HANDOFF_PARKED_REASON && self.session_memory_only(session_id).await;
        let reason = if memory_only {
            crate::session_persistence::NOT_PERSISTED_REASON
        } else {
            reason
        };
        let parking = reason == HANDOFF_PARKED_REASON;
        // senpi#6194: only a host stop carries shutdown attribution; a handoff/eviction close is
        // an ordinary session end and must not suppress user-abort handling.
        let host_cause = if reason == "host_shutdown" {
            Some(maho_ext_api::HostShutdownCause::HostShutdown)
        } else {
            None
        };
        if let Some(workers) = &self.workers {
            let record = workers
                .with_entry(session_id, |entry| {
                    let live = worker_live_choices(entry);
                    self.park_record(
                        entry.close.retain_on_disconnect,
                        entry.session_path.as_deref(),
                        entry.durable_session_id.as_deref(),
                        &entry.profile,
                        entry.context_overlay.as_ref(),
                        live.as_ref(),
                    )
                })
                .flatten()
                .filter(|_| parking);
            let Some(retained) = workers.force_close(session_id) else {
                return;
            };
            if let Some(cause) = host_cause {
                workers.with_entry(session_id, |entry| {
                    entry.close.close_cause = Some(cause);
                });
            }
            self.write_park_record(record.filter(|_| retained.is_some()))
                .await;
            let _ = workers.close_marked(session_id).await;
            if let Ok(value) =
                serde_json::to_value(crate::rpc_types::RpcSessionLifecycleEvent::SessionClosed {
                    session_id: session_id.into(),
                    reason: Some(reason.into()),
                    session_path: retained,
                })
            {
                self.route(session_id, None, value);
            }
            self.forget_session(session_id);
            return;
        }
        let (retained, record) = {
            let mut registry = self.registry.lock().await;
            let Some(entry) = registry.get_mut(session_id) else {
                return;
            };
            if entry.close.state != crate::session_registry::RpcSessionState::Open {
                return;
            }
            let retained = if entry.close.retain_on_disconnect {
                entry.session_path.clone()
            } else {
                None
            };
            let live = entry
                .runtime
                .as_deref()
                .map(crate::host_handover_parked_open::LiveLaunchChoices::from_runtime);
            let record = self
                .park_record(
                    entry.close.retain_on_disconnect,
                    entry.session_path.as_deref(),
                    entry.durable_session_id.as_deref(),
                    &entry.profile,
                    entry.context_overlay.as_ref(),
                    live.as_ref(),
                )
                .filter(|_| parking);
            entry.close.attachments = 0;
            entry.close.state = crate::session_registry::RpcSessionState::Closing;
            entry.close.close_cause = host_cause;
            (retained, record)
        };
        // Written once the claim is won and awaited before the drain proceeds, or the generation can hand over
        // and exit before it lands and the park is lost (senpi `recordHandoverParkedSession`).
        self.write_park_record(record).await;
        if let Some(binding) = self.bindings.lock().await.remove(session_id) {
            binding.cancel_pending_extension_ui_requests();
            binding.dispose().await;
        }
        {
            let mut registry = self.registry.lock().await;
            let _ = registry
                .close_marked(session_id, self.options.close_grace_ms)
                .await;
        }
        if let Ok(value) =
            serde_json::to_value(crate::rpc_types::RpcSessionLifecycleEvent::SessionClosed {
                session_id: session_id.into(),
                reason: Some(reason.into()),
                session_path: retained,
            })
        {
            self.route(session_id, None, value);
        }
        self.forget_session(session_id);
    }
    /// Ends every session the host still holds once its stdio peer is gone (stdin EOF). The closes
    /// run together; each awaits its worker's actual exit (the close grace quarantines a stuck one),
    /// so no owned session process outlives the host.
    async fn end_all_sessions(&self, reason: &str) {
        let handles = self
            .list_rows(true)
            .await
            .iter()
            .filter_map(|row| row["sessionId"].as_str().map(str::to_owned))
            .collect::<Vec<_>>();
        futures::future::join_all(
            handles
                .iter()
                .map(|handle| self.end_session(handle, reason)),
        )
        .await;
    }
    /// Releases the RETAINED sessions a dropped connection still owned (senpi `releaseConnection`
    /// -> `releaseOwnedSession` for `retainOnDisconnect` entries): a retained session is never closed
    /// by a drop, so each attachment is released at once, and the release that leaves the session
    /// with no attachment parks it and tells its extensions `session_parked`.
    pub async fn release_retained_attachments(&self, connection: &str) {
        let owned = self
            .attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .owned_by(connection);
        if let Some(workers) = &self.workers {
            for (session_id, count) in owned {
                for _ in 0..count {
                    let retained = workers
                        .with_entry(&session_id, |entry| {
                            entry.close.state == crate::session_registry::RpcSessionState::Open
                                && entry.close.retain_on_disconnect
                        })
                        .unwrap_or(false);
                    if !retained || workers.mark_close(&session_id, true).is_err() {
                        break;
                    }
                    self.attachments
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .release(connection, &session_id);
                }
            }
            return;
        }
        for (session_id, count) in owned {
            for _ in 0..count {
                let parked = {
                    let mut registry = self.registry.lock().await;
                    let Some(entry) = registry.get(&session_id) else {
                        break;
                    };
                    if entry.close.state != crate::session_registry::RpcSessionState::Open
                        || !entry.close.retain_on_disconnect
                    {
                        break;
                    }
                    let parks = entry.close.attachments == 1;
                    let parked = if parks { entry.runtime.clone() } else { None };
                    // A failed claim means the entry is already closed or owned by another path.
                    if registry.mark_close(&session_id, true).is_err() {
                        break;
                    }
                    parked
                };
                self.attachments
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .release(connection, &session_id);
                if let Some(runtime) = parked {
                    runtime
                        .emit_attachment_event(
                            maho_core::agent_session_runtime::AttachmentEvent::SessionParked,
                        )
                        .await;
                }
            }
        }
    }
    fn respond(&self, connection: Option<&str>, response: &crate::rpc_types::RpcResponse) {
        let Ok(value) = serde_json::to_value(response) else {
            return;
        };
        self.answered.taken(connection, response.id.as_deref());
        self.respond_record(
            connection,
            response.session_id.as_deref().unwrap_or(""),
            value,
        );
    }
    /// Answers an already-built response record (`release_session` builds its own wire answer), tagged to its session.
    fn respond_value(&self, connection: Option<&str>, session_id: &str, value: serde_json::Value) {
        self.respond_record(connection, session_id, value);
    }
    fn respond_record(
        &self,
        connection: Option<&str>,
        session_id: &str,
        mut value: serde_json::Value,
    ) {
        crate::lifecycle_delivery::observe_lifecycle_delivery(&mut value);
        if value["type"] == "response" {
            self.answered.taken(connection, value["id"].as_str());
        }
        if let Some(connection) = connection {
            match self
                .fanout
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .enqueue_control(connection, &value)
            {
                Ok(true) => return,
                Ok(false) => {}
                Err(error) => {
                    eprintln!("senpi rpc connection {connection} failed: {error}");
                    return;
                }
            }
        }
        let _ = self.default_writer.enqueue(session_id, value);
    }
    fn error(
        &self,
        connection: Option<&str>,
        id: Option<String>,
        command: &str,
        message: impl Into<String>,
        session_id: Option<String>,
    ) {
        // A typed open failure (`invalid_session_context`) carries its machine code in `errorCode`.
        let error = message.into();
        let error_code = matches!(command, "open_session" | "park_session" | "claim_session")
            .then(|| crate::rpc_input_validation::open_session_error_code(&error))
            .flatten()
            .map(str::to_owned);
        self.respond(
            connection,
            &crate::rpc_types::RpcResponse {
                id,
                record_type: crate::rpc_types::ResponseRecordType::Response,
                command: command.into(),
                session_id,
                result: crate::rpc_types::RpcResponseResult::Error {
                    error,
                    error_code,
                    error_data: None,
                },
            },
        );
    }
    /// A refusal whose stable code is also `errorCode`, with the `errorData` a client acts on (senpi router `error`).
    fn refuse(
        &self,
        connection: Option<&str>,
        id: Option<String>,
        command: &str,
        code: &str,
        data: serde_json::Value,
        session_id: Option<String>,
    ) {
        self.respond(
            connection,
            &crate::rpc_types::RpcResponse {
                id,
                record_type: crate::rpc_types::ResponseRecordType::Response,
                command: command.into(),
                session_id,
                result: crate::rpc_types::RpcResponseResult::Error {
                    error: code.into(),
                    error_code: Some(code.into()),
                    error_data: Some(data),
                },
            },
        );
    }
    fn success(
        &self,
        connection: Option<&str>,
        id: Option<String>,
        command: &str,
        data: Option<serde_json::Value>,
        session_id: Option<String>,
    ) {
        self.respond(
            connection,
            &crate::rpc_types::RpcResponse {
                id,
                record_type: crate::rpc_types::ResponseRecordType::Response,
                command: command.into(),
                session_id,
                result: crate::rpc_types::RpcResponseResult::Success { data },
            },
        );
    }
    fn write_presenter_reply(&self, connection: Option<&str>, reply: &serde_json::Value) {
        write_presenter_reply(
            &std::sync::Arc::downgrade(&self.fanout),
            &self.default_writer,
            &std::sync::Arc::downgrade(&self.presenters),
            connection,
            reply,
        );
    }
    /// Feed one inbound JSONL line on one connection (senpi's `handle` inside `createHostCore`).
    pub async fn handle(
        self: &std::sync::Arc<Self>,
        connection: Option<&str>,
        line: &str,
    ) -> Result<(), String> {
        let parsed = serde_json::from_str::<serde_json::Value>(line).ok();
        let _answer_watch = self.answered.watch(
            connection,
            parsed.as_ref().and_then(|value| value["id"].as_str()),
        );
        // Boxed: the routed-command future is very large (the `handle_line` match over every command
        // body), and holding it inline here copies it onto every caller's stack — which is what forced
        // tests driving `handle` onto 16 MB-stack threads. Boxing at this one seam keeps the heap copy
        // single, so callers' futures stay small.
        match Box::pin(self.handle_line(connection, line)).await {
            Ok(()) => Ok(()),
            Err(error) => {
                // senpi#6545 `answerLine`: the failure is reported on stderr and answered `internal_error` for the
                // same id, unless that id already had an answer taken for this connection.
                if connection.is_some() {
                    eprintln!(
                        "senpi rpc connection {} failed: {error}",
                        connection.unwrap_or_default()
                    );
                } else {
                    eprintln!("senpi rpc stdio request failed: {error}");
                }
                self.answer_line_failure(connection, line, &error);
                Ok(())
            }
        }
    }
    fn answer_line_failure(&self, connection: Option<&str>, line: &str, detail: &str) {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            return;
        };
        let Some(id) = value["id"].as_str().filter(|id| !id.is_empty()) else {
            return;
        };
        // Check-and-claim in one lock: the failure answer takes this id's slot atomically, so a handler answer
        // cannot slip between the check and the write and duplicate it.
        if !self.answered.claim_answer(connection, id) {
            return;
        }
        self.respond(
            connection,
            &crate::rpc_types::RpcResponse {
                id: Some(id.to_owned()),
                record_type: crate::rpc_types::ResponseRecordType::Response,
                command: value["type"].as_str().unwrap_or_default().to_owned(),
                session_id: value["sessionId"].as_str().map(str::to_owned),
                result: crate::rpc_types::RpcResponseResult::Error {
                    error: "internal_error".to_owned(),
                    error_code: Some("internal_error".to_owned()),
                    error_data: Some(serde_json::json!({ "detail": detail })),
                },
            },
        );
    }
    /// Test-only commands whose handler really fails, so `handle`'s failure answer is exercised through its own
    /// entry: one answers its request and then returns `Err`, one returns `Err` without answering.
    #[cfg(test)]
    fn injected_line_failure(
        &self,
        connection: Option<&str>,
        value: &serde_json::Value,
    ) -> Option<Result<(), String>> {
        match value["type"].as_str()? {
            "test_answer_then_fail" => {
                let id = value["id"].as_str().map(str::to_owned);
                self.success(connection, id, "test_answer_then_fail", None, None);
                Some(Err("the handler failed after answering".to_owned()))
            }
            "test_fail_without_answer" => {
                Some(Err("the handler failed before answering".to_owned()))
            }
            _ => None,
        }
    }
    #[cfg(not(test))]
    fn injected_line_failure(
        &self,
        _connection: Option<&str>,
        _value: &serde_json::Value,
    ) -> Option<Result<(), String>> {
        None
    }
    async fn handle_line(
        self: &std::sync::Arc<Self>,
        connection: Option<&str>,
        line: &str,
    ) -> Result<(), String> {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            // With presenters enabled a parse error never echoes the (possibly private) body.
            let message = if self.presenters.enabled() {
                "Invalid command".to_owned()
            } else {
                format!(
                    "Failed to parse command: {}",
                    crate::connection_handler::json_parse_error_message(line)
                )
            };
            self.error(connection, None, "parse", message, None);
            return Ok(());
        };
        if let Some(result) = self.injected_line_failure(connection, &value) {
            return result;
        }
        // senpi `writer.handleMcpForm(parsed)`: private records bypass the gate, queues, snapshots and replay.
        if let Some(reply) = self.presenters.handle(&value, connection) {
            self.write_presenter_reply(connection, &reply);
            return Ok(());
        }
        if let Some(refusal) =
            connection.and_then(|id| self.remote_origins.refusal(id, &value, line))
        {
            self.respond(connection, &refusal);
            return Ok(());
        }
        // senpi `closeIdleDrainAdmission`: a conditional drain of this generation, settled before any await on the
        // verdict itself, so a busy or attached host refuses with its admission untouched (senpi#6819).
        if value["type"] == crate::host_conditional_drain::DRAIN_IF_IDLE_COMMAND
            && let Some(record) = value.as_object()
        {
            let instance_id = record
                .get("instanceId")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let decision = self.conditional_drain(instance_id);
            let answer = crate::host_conditional_drain::conditional_drain_response(
                record.get("id"),
                decision,
            );
            self.respond_record(connection, "", answer);
            // The same drain `begin_drain` starts (guards closed, parks stopped, one sweep to park what settled), run
            // only after the answer is written: the client's `drained` never waits on the sweep.
            if decision == crate::host_conditional_drain::ConditionalDrainDecision::Drained {
                self.clone().begin_drain().await;
            }
            return Ok(());
        }
        // senpi `gate.intercept`: the host's own handoff admission (`admit_handoff`, `drain_for_handoff`,
        // senpi#7044), answered with `success: true` whatever the verdict. Both records are bound to the connection
        // they arrive on; a host without the hooks, or a record with no connection, is refused `handoff_unsupported`.
        let handoff_record = value["type"] == crate::host_handoff_admission::ADMIT_HANDOFF_COMMAND
            || value["type"] == crate::host_handoff_admission::DRAIN_FOR_HANDOFF_COMMAND;
        if handoff_record && let Some(record) = value.as_object() {
            let admit = value["type"] == crate::host_handoff_admission::ADMIT_HANDOFF_COMMAND;
            match (self.admission.get(), connection) {
                (Some(admissions), Some(connection)) if admit => {
                    let answer = admissions.admit(record, connection);
                    self.respond_record(Some(connection), "", answer);
                }
                (Some(admissions), Some(connection)) => {
                    let answered = admissions.drain(record, connection).await;
                    self.respond_record(Some(connection), "", answered.answer);
                    if let Some(admitted) = answered.admitted {
                        admissions.start_drain(admitted);
                    }
                }
                _ => {
                    let answer = crate::host_handoff_admission::handoff_unsupported_answer(record);
                    self.respond_record(connection, "", answer);
                }
            }
            return Ok(());
        }
        // senpi `gate.intercept`: the conditional idle handover's own request, answered with `success: true`
        // whatever the verdict (a foreign agent dir is refused before the operation).
        if value["type"] == crate::host_handover_wire::BEGIN_HANDOVER_COMMAND
            && let Some(record) = value.as_object()
        {
            let gate = self.handover.get();
            let _answering = HandoverAnswering::new(self);
            let answer = crate::host_handover_wire::answer_begin_handover(
                gate.map(|gate| &gate.handover),
                gate.map(|gate| &gate.endpoint),
                record,
            )
            .await;
            self.respond_record(connection, "", answer);
            return Ok(());
        }
        // senpi `moveSession(agentDir, hostedPaths, command)`: the host-level, session-less move transaction. It
        // is advertised (`move_session` capability) and implemented in `session_move_commands`, and is not an
        // `RpcCommand` variant, so it is answered here before the typed parse that would call it unknown.
        if value["type"] == "move_session" {
            let release = HostReleasePort {
                core: self.as_ref(),
                connection,
            };
            let hosted = self
                .list_rows(true)
                .await
                .iter()
                .filter_map(|row| {
                    let path = row["sessionPath"].as_str()?.to_owned();
                    let session_id = row["sessionId"].as_str()?.to_owned();
                    let attachments = row["attachments"].as_i64().unwrap_or(0).max(0) as u64;
                    // Count the caller's own fanout attachments directly so unattributed/Opening holds
                    // always land in `other_count` and never look safe for self-release.
                    let self_count = self.own_attachments(connection, &session_id);
                    // `SessionReleasePort::other_attachments` is a trait method; the trait is not imported at this
                    // scope, so name it fully qualified (same form as the `HostUnloadPort` forwarding impl).
                    let other = crate::session_release::SessionReleasePort::other_attachments(
                        &release,
                        &session_id,
                    );
                    let other_count = other.max(attachments.saturating_sub(self_count));
                    Some(crate::session_move_commands::HostedOpenSession {
                        path,
                        session_id,
                        self_count,
                        other_count,
                    })
                })
                .collect::<Vec<_>>();
            let agent_dir = std::path::absolute(&self.options.agent_dir)
                .unwrap_or_else(|_| self.options.agent_dir.clone());
            // The move steps hold guards that are not `Sync` across awaits, so the transaction cannot be a
            // `Send` future on the host's task; it runs to completion on a blocking thread instead.
            let runtime = tokio::runtime::Handle::current();
            let agent_dir = agent_dir.to_string_lossy().into_owned();
            let command = value.clone();
            let answer = tokio::task::spawn_blocking(move || {
                runtime.block_on(crate::session_move_commands::move_session(
                    &agent_dir, &hosted, &command,
                ))
            })
            .await
            .unwrap_or_else(|error| {
                serde_json::json!({"id":value["id"],"type":"response","command":"move_session","success":false,"error":"move_failed","errorCode":"move_failed","errorData":{"detail":error.to_string()}})
            });
            let mut answer = answer;
            if value["op"] == "import"
                && answer["success"] == true
                && let Some(open_arg) = value.get("open")
                && let Some(landed_path) =
                    answer["data"]["session_path"].as_str().map(str::to_owned)
                && let Some(import_cwd) = value["cwd"].as_str().map(str::to_owned)
            {
                let mut open_val = match open_arg {
                    serde_json::Value::Object(obj) => serde_json::Value::Object(obj.clone()),
                    _ => serde_json::json!({}),
                };
                open_val["type"] = "open_session".into();
                open_val["sessionPath"] = landed_path.into();
                open_val["cwd"] = import_cwd.into();
                if self.is_draining() {
                    answer["data"]["open_error"] = serde_json::json!({
                        "error": crate::rpc_types::RPC_ERROR_HOST_DRAINING,
                    });
                } else {
                    match serde_json::from_value::<crate::rpc_types::RpcCommand>(open_val) {
                        Ok(open_cmd) => {
                            let _barrier = self.open_barrier(
                                connection,
                                value.get("id").and_then(serde_json::Value::as_str),
                            );
                            match self
                                .open_session_inner(connection, &open_cmd.body, None, None, false)
                                .await
                            {
                                Ok(open_data) => {
                                    if let (Some(ans_obj), Some(open_obj)) =
                                        (answer["data"].as_object_mut(), open_data.as_object())
                                    {
                                        for (k, v) in open_obj {
                                            ans_obj.insert(k.clone(), v.clone());
                                        }
                                    }
                                }
                                Err(refusal) => {
                                    let mut err_obj =
                                        serde_json::json!({ "error": refusal.message });
                                    if let Some(code) = refusal.code {
                                        err_obj["errorCode"] = code.into();
                                    }
                                    if let Some(data) = refusal.data {
                                        err_obj["errorData"] = data;
                                    }
                                    answer["data"]["open_error"] = err_obj;
                                }
                            }
                        }
                        Err(err) => {
                            answer["data"]["open_error"] =
                                serde_json::json!({ "error": err.to_string() });
                        }
                    }
                }
            }
            self.respond_record(connection, "", answer);
            return Ok(());
        }
        // senpi router `find_session` (senpi#6429): which session file of this host carries a durable id. Like
        // `move_session` it is a session-less host command that is not an `RpcCommand` variant, so it is answered
        // here, before the typed parse that would call it unknown. The hosted rows are the live sessions (workers
        // included) and the folder searched is this host's own agent directory.
        if value["type"] == "find_session" {
            let hosted = self.list_rows(true).await;
            let answer = crate::host_session_find::find_session(
                Some(self.options.agent_dir.as_path()),
                &hosted,
                &value,
            )
            .await;
            self.respond_record(connection, "", answer);
            return Ok(());
        }
        // senpi `remembered-permissions.ts` (senpi#8870): a project's remembered "Always allow" rules, listed or
        // forgotten without an open session. Like `find_session` it is a session-less host command outside
        // `RpcCommand`.
        if matches!(
            value["type"].as_str(),
            Some("list_remembered_permissions" | "remove_remembered_permission")
        ) {
            let kind = value["type"].as_str().unwrap_or_default().to_owned();
            let id = value["id"].clone();
            let agent_dir = self.options.agent_dir.clone();
            let command = value.clone();
            let answer = match tokio::task::spawn_blocking(move || {
                crate::remembered_permissions::answer_remembered_permissions(
                    Some(agent_dir.as_path()),
                    &command,
                )
            })
            .await
            {
                Ok(answer) => answer,
                Err(error) => {
                    let mut response = serde_json::Map::new();
                    if !id.is_null() {
                        response.insert("id".into(), id);
                    }
                    response.insert("type".into(), "response".into());
                    response.insert("command".into(), kind.into());
                    response.insert("success".into(), false.into());
                    response.insert(
                        "error".into(),
                        format!("remembered permissions task failed: {error}").into(),
                    );
                    response.insert(
                        "errorCode".into(),
                        crate::remembered_permissions::RPC_ERROR_REMEMBERED_PERMISSIONS_UNAVAILABLE
                            .into(),
                    );
                    serde_json::Value::Object(response)
                }
            };
            self.respond_record(connection, "", answer);
            return Ok(());
        }
        if let Some(error) = crate::rpc_input_validation::rpc_command_shape_error(&value) {
            self.error(
                connection,
                value["id"].as_str().map(str::to_owned),
                "parse",
                error,
                None,
            );
            return Ok(());
        }
        let command = match serde_json::from_value::<crate::rpc_types::RpcCommand>(value.clone()) {
            Ok(command) => command,
            Err(error) => {
                let kind = value["type"].as_str().unwrap_or_default();
                let message = if error
                    .to_string()
                    .starts_with(&format!("unknown variant `{kind}`,"))
                {
                    format!("Unknown command: {kind}")
                } else {
                    error.to_string()
                };
                self.error(
                    connection,
                    value["id"].as_str().map(str::to_owned),
                    kind,
                    message,
                    None,
                );
                return Ok(());
            }
        };
        if let Some(error) = crate::rpc_input_validation::rpc_command_payload_error(&value)
            .map(str::to_owned)
            .or_else(|| crate::rpc_input_validation::rpc_message_length_error(&value))
        {
            self.error(
                connection,
                command.id.clone(),
                value["type"].as_str().unwrap_or_default(),
                error,
                command.session_id.clone(),
            );
            return Ok(());
        }
        // senpi router `handle` (`SessionCommandRouter.handle`): a command naming a listed dormant handle loads that
        // session first, so the gate and the arm below see it loaded; a refused wake is the command's own answer.
        match Box::pin(self.wake_for_command(&command)).await {
            Err(refusal) => {
                self.respond_record(connection, "", refusal);
                return Ok(());
            }
            Ok(Some(end)) => {
                // senpi#8554: a dormant handle owns only a park, never a runtime or an attachment, so no attachment
                // gate applies. Ending it is host work a drain waits for, though the registry names no session.
                self.sessionless_requests
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _sessionless = SessionlessGuard(&self.sessionless_requests);
                Box::pin(self.end_dormant(connection, &command, &value, end)).await;
                return Ok(());
            }
            Ok(None) => {}
        }
        // senpi router `handle`: socket ownership is checked before lifecycle routing and worker dispatch.
        let kind = value["type"].as_str().unwrap_or_default();
        let attached = command.session_id.as_deref().is_some_and(|session_id| {
            self.attachments
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .owns(connection, session_id)
        });
        match crate::session_attachment_gate::attachment_gate(
            connection,
            kind,
            command.session_id.as_deref(),
            attached,
            || maho_support::env_vars().collect(),
        ) {
            crate::session_attachment_gate::AttachmentGate::Pass => {}
            crate::session_attachment_gate::AttachmentGate::Warn(line) => eprintln!("{line}"),
            crate::session_attachment_gate::AttachmentGate::Refuse => {
                self.refuse(
                    connection,
                    command.id.clone(),
                    kind,
                    crate::rpc_types::RPC_ERROR_SESSION_NOT_ATTACHED,
                    crate::session_attachment_gate::not_attached_detail(),
                    command.session_id.clone(),
                );
                return Ok(());
            }
        }
        // senpi#8514: a generation past its handoff grace starts no new turn on an idle session;
        // refuse before recording anything and let the drain pass park it (even during an open).
        if matches!(
            command.body,
            crate::rpc_types::RpcCommandBody::Prompt { .. }
        ) && let Some(session_id) = command.session_id.as_deref()
            && self
                .drain
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .past_grace(crate::connection_handler::now_ms())
            && self.late_input_parkable(session_id).await
        {
            self.refused_parks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(session_id.to_owned());
            let core = std::sync::Arc::clone(self);
            tokio::spawn(async move {
                let _ = core.drain_sweep().await;
            });
            self.respond_record(
                connection,
                session_id,
                crate::prompt_preflights::preflight_abandoned_response(
                    command.id.as_deref(),
                    Some(session_id),
                ),
            );
            return Ok(());
        }
        // senpi#8345: a handover refuses nothing; its successor takes the new connections, and this host keeps
        // serving the sessions it still runs until they settle.
        // A warm or park_session holds no session and no path, so it stays out of the accounting a drain waits on.
        let warm = matches!(
            command.body,
            crate::rpc_types::RpcCommandBody::Warm { .. }
                | crate::rpc_types::RpcCommandBody::ParkSession { .. }
        );
        let _sessionless = (command.session_id.is_none() && !warm).then(|| {
            self.sessionless_requests
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            SessionlessGuard(&self.sessionless_requests)
        });
        // senpi router `handle`: every routed request counts against its session until it answers, so a
        // release can tell other work from itself.
        let _request = self.begin_request(command.session_id.as_deref());
        match &command.body {
            crate::rpc_types::RpcCommandBody::AttachSession {
                answer_key,
                durable_session_id,
                telemetry,
                expected_host_instance,
                takeover,
                holder,
            } => {
                let session_id = command.session_id.clone().unwrap_or_default();
                match self
                    .attach_session(
                        connection,
                        &session_id,
                        durable_session_id,
                        expected_host_instance,
                        takeover,
                        holder,
                        telemetry,
                    )
                    .await
                {
                    Ok(mut reply) => {
                        // The session attached: a stale handle resolves to another one by its durable id.
                        let session_id = reply["sessionId"]
                            .as_str()
                            .map_or(session_id, str::to_owned);
                        // senpi#7572 `attachAnswerer`: a caller presenting the run's key becomes its answerer; the
                        // reply says whether it is one.
                        if let Some(object) = reply.as_object_mut() {
                            object.extend(self.answerer_fields(
                                &session_id,
                                connection,
                                answer_key.as_deref(),
                            ));
                        }
                        self.success(
                            connection,
                            command.id.clone(),
                            "attach_session",
                            Some(reply),
                            Some(session_id),
                        )
                    }
                    Err((code, data)) => self.refuse(
                        connection,
                        command.id.clone(),
                        "attach_session",
                        code,
                        data,
                        Some(session_id),
                    ),
                }
            }
            crate::rpc_types::RpcCommandBody::SetTelemetryConsent { consent } => {
                let session_id = command.session_id.clone().unwrap_or_default();
                self.set_telemetry_consent(connection, command.id.clone(), session_id, consent)
                    .await;
            }
            crate::rpc_types::RpcCommandBody::ReleaseAttachment => {
                let session_id = command.session_id.clone().unwrap_or_default();
                self.release_attachment(connection, command.id.clone(), session_id)
                    .await;
            }
            crate::rpc_types::RpcCommandBody::ReclaimSession {
                session_path,
                durable_session_id,
                expected_host_instance,
            } => match self
                .reclaim_session(
                    connection,
                    session_path,
                    durable_session_id,
                    expected_host_instance,
                )
                .await
            {
                Ok(session_id) => self.success(
                    connection,
                    command.id.clone(),
                    "reclaim_session",
                    Some(crate::session_attachment_commands::reclaim_reply(
                        &session_id,
                    )),
                    None,
                ),
                Err((code, data)) => self.refuse(
                    connection,
                    command.id.clone(),
                    "reclaim_session",
                    code,
                    data,
                    None,
                ),
            },
            crate::rpc_types::RpcCommandBody::GetProtocolInfo => {
                // senpi `process.argv.slice(2)`: every CLI argument after the executable.
                let argv = maho_support::args_lossy().skip(1).collect::<Vec<_>>();
                let mut data =
                    crate::protocol_identity::host_launch_profile(&argv, &self.options.cwd)
                        .ok()
                        .map_or_else(
                            || serde_json::json!({}),
                            |profile| {
                                // The agent dir this host captured at startup: only a client of it may
                                // replace this host (#3560).
                                crate::protocol_identity::protocol_identity_for(
                                    profile,
                                    &maho_support::env_vars().collect(),
                                    &std::path::absolute(&self.options.agent_dir)
                                        .unwrap_or_else(|_| self.options.agent_dir.clone())
                                        .to_string_lossy(),
                                )
                            },
                        );
                data["protocolVersion"] = crate::host_decision::HOST_PROTOCOL_VERSION.into();
                data["serverVersion"] = maho_core::engine_build_identity::engine_build_identity()
                    .text
                    .clone()
                    .into();
                data["capabilities"] = serde_json::json!(self.advertised_capabilities());
                data["mode"] = "multi".into();
                // A successor taking over inherited sessions says so with `true` alone; settled replies leave the
                // field out (senpi 45b39cb9e5, ef5aed6b07).
                if self
                    .inherited_handover
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_some()
                {
                    data["restoring"] = true.into();
                }
                // The asking connection's own id, the value `raisedBy` and effect receipts name it by (senpi#7307);
                // a caller without a connection (stdio) gets none.
                if let Some(connection) = connection {
                    data["connectionId"] = connection.into();
                }
                let gate = self.handover.get();
                crate::host_handover_wire::with_host_identity(
                    &mut data,
                    self.runtime_build_id
                        .get()
                        .map(String::as_str)
                        .or_else(|| gate.and_then(|gate| gate.runtime_build_id.as_deref())),
                    gate.and_then(|gate| gate.handover.view()).as_ref(),
                );
                crate::host_handover_wire::with_host_install(
                    &mut data,
                    crate::host_install::current_host_install().as_ref(),
                );
                self.success(
                    connection,
                    command.id.clone(),
                    "get_protocol_info",
                    Some(data),
                    None,
                );
            }
            crate::rpc_types::RpcCommandBody::SetClientInfo {
                width,
                capabilities,
                client_id,
            } => {
                // Session-less: the connection's capabilities (senpi router `set_client_info`); with a
                // handle, also this connection's render width for that session (senpi `sharedWidth`).
                // senpi router `set_client_info`: a connection's declared role is fixed once declared.
                if command.session_id.is_none()
                    && let Some(capabilities) = capabilities
                    && !self
                        .connection_roles
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .declare(
                            crate::connection_roles::role_connection(connection),
                            capabilities,
                        )
                {
                    self.error(
                        connection,
                        command.id.clone(),
                        "set_client_info",
                        crate::connection_roles::CONNECTION_ROLE_FIXED,
                        None,
                    );
                    return Ok(());
                }
                if let Some(connection) = connection {
                    if command.session_id.is_none() && value["remoteOrigin"].is_object() {
                        self.remote_origins.declare(connection);
                    }
                    // senpi#6443: the name is kept only now that the declaration was accepted; a refused one
                    // changed nothing, and a later declaration without a name keeps the one already declared.
                    if let Some(client_id) = client_id {
                        self.client_ids
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(connection.to_owned(), client_id.clone());
                    }
                    let capabilities = capabilities.clone().unwrap_or_default();
                    self.pending_capabilities
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(connection.to_owned(), capabilities.clone());
                    if let Err(error) = self
                        .fanout
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .set_capabilities(connection, &capabilities)
                    {
                        eprintln!("senpi rpc connection {connection} failed: {error}");
                    }
                    // A connection that stops declaring `interactive_user` + `mcp_form_presenter_v1` loses its grants.
                    self.presenters
                        .capabilities_changed(connection, &capabilities);
                    if let Some(session_id) = &command.session_id {
                        self.widths
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .set_width(session_id, Some(connection), *width);
                    }
                }
                self.success(
                    connection,
                    command.id.clone(),
                    "set_client_info",
                    None,
                    command.session_id.clone(),
                );
            }
            // The port's sessions hold no pause/hold or prewarm state, so both acknowledge on a live session.
            crate::rpc_types::RpcCommandBody::ResumeSession
            | crate::rpc_types::RpcCommandBody::RecordUserActivity { .. } => {
                let kind = value["type"].as_str().unwrap_or_default().to_owned();
                let Some(session_id) = command.session_id.clone() else {
                    self.error(
                        connection,
                        command.id.clone(),
                        &kind,
                        crate::rpc_types::RPC_ERROR_MISSING_SESSION_ID,
                        None,
                    );
                    return Ok(());
                };
                if self.has_session(&session_id).await {
                    self.success(
                        connection,
                        command.id.clone(),
                        &kind,
                        None,
                        Some(session_id),
                    );
                } else {
                    self.error(
                        connection,
                        command.id.clone(),
                        &kind,
                        crate::rpc_types::RPC_ERROR_UNKNOWN_SESSION,
                        Some(session_id),
                    );
                }
            }
            // senpi router: a warm holds no session and no path, so it is answered outside the drain accounting.
            // This host builds runtimes whole and has no prepare-only factory, so it answers `unsupported` and
            // does not advertise `warm` (senpi: a registry without `warm`).
            crate::rpc_types::RpcCommandBody::Warm { .. } => {
                let answer = crate::host_warm::answer_warm(
                    &value,
                    crate::host_warm::WarmHost {
                        draining: self.is_draining(),
                        warm: self.warm.as_ref(),
                        cwd: &self.options.cwd,
                        host_context: None,
                    },
                )
                .await;
                self.respond_record(connection, "", answer);
            }
            // senpi router `detachConnection`: answered only once the asking connection's attachments are released.
            crate::rpc_types::RpcCommandBody::DetachConnection => {
                let id = command.id.clone().map(serde_json::Value::from);
                let answer =
                    crate::connection_detach::detach_connection(id.as_ref(), connection, |owner| {
                        let core = std::sync::Arc::clone(self);
                        async move {
                            // senpi `releaseConnection`: a detached connection keeps no session role and no
                            // session's records reach it any more; the socket itself stays open.
                            core.connection_roles
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .release(&owner);
                            core.client_ids
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .remove(&owner);
                            let owned = core
                                .attachments
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .owned_by(&owner);
                            for (session_id, _) in &owned {
                                core.presenters.detach(&owner, session_id);
                                core.fanout
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .detach(&owner, session_id);
                            }
                            core.release_connection(&owner).await
                        }
                    })
                    .await;
                self.respond_record(connection, "", answer);
            }
            // senpi router: every subscription account's latest limit windows, answered without a session.
            crate::rpc_types::RpcCommandBody::GetSubscriptionLimits => {
                let snapshot =
                    maho_core::subscription_limits::limit_store::subscription_limits().snapshot();
                let accounts =
                    serde_json::to_value(&snapshot).unwrap_or_else(|_| serde_json::json!([]));
                let readings =
                    maho_core::subscription_limits::usage_poller::subscription_usage_readings_for(
                        &snapshot,
                    );
                self.success(
                    connection,
                    command.id.clone(),
                    "get_subscription_limits",
                    Some(serde_json::json!({ "accounts": accounts, "readings": readings })),
                    None,
                );
            }
            crate::rpc_types::RpcCommandBody::ListSessions { include_workers } => {
                // senpi `answerListSessions`: the parks are read FIRST and the loaded rows after, and the dormant rows
                // are merged against those loaded rows (a park whose path a loaded row already names is not listed
                // again), so a session whose open registers while the parks are read (the restore's, a client's wake)
                // is listed once: by its loaded row when it registered before the rows were read, by its park
                // otherwise (senpi#7615). A park whose retirement marker cannot be read refuses the listing typed
                // (senpi#8094).
                let agent_dir = self.options.agent_dir.clone();
                let parks = match crate::session_dormant::listable_parks(
                    self.handover_parked_dir
                        .get()
                        .map(std::path::PathBuf::as_path),
                    Some(&agent_dir),
                    self.is_draining(),
                    crate::session_dormant::ParkFaults::Throw,
                    Some(&self.listed_headers),
                )
                .await
                {
                    Ok(parks) => parks,
                    Err(fault) => {
                        self.refuse(
                            connection,
                            command.id.clone(),
                            "list_sessions",
                            fault.code(),
                            fault.detail(),
                            None,
                        );
                        return Ok(());
                    }
                };
                let mut sessions = match self
                    .list_rows_with_retirement(include_workers.unwrap_or(false))
                    .await
                {
                    Ok(rows) => rows,
                    Err(fault) => {
                        self.refuse(
                            connection,
                            command.id.clone(),
                            "list_sessions",
                            fault.code(),
                            fault.detail(),
                            None,
                        );
                        return Ok(());
                    }
                };
                // The dormant merge reads the parks captured above and the loaded rows just read. A park whose
                // path a loaded row already names is skipped, so a session is never listed twice (senpi#7615).
                let dormant = {
                    let mut registry = self.registry.lock().await;
                    let handles = &mut self
                        .dormant_handles
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    crate::session_dormant::dormant_rows(&parks, &sessions, handles, || {
                        Some(registry.reserve_handle())
                    })
                };
                sessions.extend(dormant);
                // senpi#8879: include checkout roots and branches in the listed rows (off-thread, never under lock).
                let worktree_plan = {
                    let fanout = self
                        .fanout
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let mut hub = fanout
                        .status
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    hub.stream.begin_observe_worktrees(&sessions, false)
                };
                let worktree_locations =
                    crate::session_worktree::session_worktrees(&worktree_plan.cwds).await;
                sessions = {
                    let fanout = self
                        .fanout
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let mut hub = fanout
                        .status
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    hub.stream.finish_observe_worktrees(
                        &sessions,
                        worktree_plan,
                        &worktree_locations,
                    )
                };
                // senpi#8657: one snapshot for the whole listing; a heap walk per row would block every session on
                // the host loop and could report two sizes for the same heap in one reply.
                let memory =
                    self.listing_memory_reader
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)();
                let generation =
                    crate::protocol_identity::host_generation(&maho_support::env_vars().collect());
                let instance_id = crate::protocol_identity::host_instance_id();
                for row in &mut sessions {
                    row["memory"] = memory.row(row["sessionId"].as_str().unwrap_or(""));
                    row["generation"] = generation.into();
                    row["hostInstanceId"] = instance_id.into();
                }
                let mut data = serde_json::json!({"sessions":sessions});
                if let Some(handover) = *self
                    .inherited_handover
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                {
                    data["handover"] = serde_json::json!({
                        "pending": handover.pending,
                        "predecessor_draining": handover.predecessor_draining,
                    });
                }
                self.success(
                    connection,
                    command.id.clone(),
                    "list_sessions",
                    Some(data),
                    None,
                );
            }
            // senpi#7862 `list_background`: the session's live background work as one set. An observing read: it
            // answers from the fold the session already keeps and never starts or changes work.
            crate::rpc_types::RpcCommandBody::ListBackground => {
                let Some(session_id) = command.session_id.clone() else {
                    self.refuse(
                        connection,
                        command.id.clone(),
                        "list_background",
                        "invalid_request",
                        serde_json::json!({"detail": "list_background names a session"}),
                        None,
                    );
                    return Ok(());
                };
                let set = {
                    let registry = self.registry.lock().await;
                    registry.get(&session_id).map(|entry| {
                        entry
                            .runtime
                            .as_ref()
                            .map(|runtime| runtime.session().background_set())
                    })
                };
                match set {
                    // A retained row (an entry the registry holds with no runtime) has no live work yet: the empty
                    // set is the truth, not an unknown session.
                    Some(None) => self.success(
                        connection,
                        command.id.clone(),
                        "list_background",
                        Some(maho_core::background_set::BackgroundSet::default().to_value()),
                        Some(session_id),
                    ),
                    Some(Some(set)) => self.success(
                        connection,
                        command.id.clone(),
                        "list_background",
                        Some(set.to_value()),
                        Some(session_id),
                    ),
                    None => self.refuse(
                        connection,
                        command.id.clone(),
                        "list_background",
                        "unknown_session",
                        serde_json::json!({"detail": "this host has no loaded session under that id"}),
                        Some(session_id),
                    ),
                }
            }
            crate::rpc_types::RpcCommandBody::RetireSession { durable_session_id } => {
                let hosted = self.list_rows(true).await;
                let answer = crate::retire_session::retire_session(
                    Some(self.options.agent_dir.as_path()),
                    &hosted,
                    &value,
                )
                .await;
                // The retired session's park, an unload's or the idle sweep's, would keep it listed as a dormant row
                // (senpi#8094): the retire drops it at once, whichever spelling it was recorded under.
                if answer["success"] == true
                    && let Some(id) = durable_session_id.as_str()
                {
                    crate::session_dormant::clear_retired_parks(
                        self.handover_parked_dir
                            .get()
                            .map(std::path::PathBuf::as_path),
                        Some(self.options.agent_dir.as_path()),
                        id,
                    )
                    .await;
                }
                self.respond_value(connection, "", answer);
            }
            crate::rpc_types::RpcCommandBody::ParkSession { cwd, kind, context } => {
                if self.workers.is_some() {
                    self.error(
                        connection,
                        command.id.clone(),
                        "park_session",
                        "park_claim_unsupported",
                        None,
                    );
                    return Ok(());
                }
                if self.is_draining() {
                    self.error(
                        connection,
                        command.id.clone(),
                        "park_session",
                        crate::rpc_types::RPC_ERROR_HOST_DRAINING,
                        None,
                    );
                    return Ok(());
                }
                match self
                    .park_speculative_session(cwd.as_deref(), kind.as_ref(), context.as_ref())
                    .await
                {
                    Ok(state) => {
                        if self.is_draining() {
                            self.error(
                                connection,
                                command.id.clone(),
                                "park_session",
                                crate::rpc_types::RPC_ERROR_HOST_DRAINING,
                                None,
                            );
                        } else {
                            self.success(
                                connection,
                                command.id.clone(),
                                "park_session",
                                Some(serde_json::json!({ "state": state.as_str() })),
                                None,
                            );
                        }
                    }
                    Err(OpenRefusal {
                        code: Some(code),
                        data: Some(data),
                        ..
                    }) => {
                        self.refuse(
                            connection,
                            command.id.clone(),
                            "park_session",
                            &code,
                            data,
                            None,
                        );
                    }
                    Err(refusal) => {
                        self.error(
                            connection,
                            command.id.clone(),
                            "park_session",
                            refusal.message,
                            None,
                        );
                    }
                }
            }
            crate::rpc_types::RpcCommandBody::ClaimSession { .. } => {
                if self.workers.is_some() {
                    self.error(
                        connection,
                        command.id.clone(),
                        "claim_session",
                        "park_claim_unsupported",
                        None,
                    );
                    return Ok(());
                }
                if self.is_draining() {
                    self.error(
                        connection,
                        command.id.clone(),
                        "claim_session",
                        crate::rpc_types::RPC_ERROR_HOST_DRAINING,
                        None,
                    );
                    return Ok(());
                }
                let _barrier = self.open_barrier(connection, command.id.as_deref());
                match self
                    .claim_speculative_session(connection, &command, &value)
                    .await
                {
                    Ok(data) => {
                        self.success(
                            connection,
                            command.id.clone(),
                            "claim_session",
                            Some(data),
                            None,
                        );
                    }
                    Err(OpenRefusal {
                        code: Some(code),
                        data: Some(data),
                        ..
                    }) => {
                        self.refuse(
                            connection,
                            command.id.clone(),
                            "claim_session",
                            &code,
                            data,
                            None,
                        );
                    }
                    Err(refusal) => {
                        self.error(
                            connection,
                            command.id.clone(),
                            "claim_session",
                            refusal.message,
                            None,
                        );
                    }
                }
            }
            crate::rpc_types::RpcCommandBody::OpenSession { .. } => {
                // senpi router `handle`: a draining host parks every session itself and admits no open.
                if self.is_draining() {
                    self.error(
                        connection,
                        command.id.clone(),
                        "open_session",
                        crate::rpc_types::RPC_ERROR_HOST_DRAINING,
                        None,
                    );
                    return Ok(());
                }
                // Settles once the open answered (dropped at the end of this arm).
                let _barrier = self.open_barrier(connection, command.id.as_deref());
                let body = self.with_parked_choices(&command.body).await;
                match self
                    .open_session_inner(connection, &body, None, None, false)
                    .await
                {
                    Ok(data) => {
                        self.success(
                            connection,
                            command.id.clone(),
                            "open_session",
                            Some(data),
                            None,
                        );
                    }
                    Err(OpenRefusal {
                        code: Some(code),
                        data: Some(data),
                        ..
                    }) => {
                        self.refuse(
                            connection,
                            command.id.clone(),
                            "open_session",
                            &code,
                            data,
                            None,
                        );
                    }
                    Err(refusal) => {
                        self.error(
                            connection,
                            command.id.clone(),
                            "open_session",
                            refusal.message,
                            None,
                        );
                    }
                }
            }
            crate::rpc_types::RpcCommandBody::ReleaseSession {
                reason,
                move_id,
                target,
                interrupt,
                force,
                expect_session_id,
            } => {
                let Some(session_id) = command.session_id.clone() else {
                    self.error(
                        connection,
                        command.id.clone(),
                        "release_session",
                        crate::rpc_types::RPC_ERROR_MISSING_SESSION_ID,
                        None,
                    );
                    return Ok(());
                };
                let release = crate::session_release::ReleaseSessionCommand {
                    id: command.id.clone(),
                    session_id: session_id.clone(),
                    reason: reason.clone(),
                    move_id: move_id.clone(),
                    target: target.clone(),
                    force: *force,
                    interrupt: *interrupt,
                    expect_session_id: expect_session_id.clone(),
                };
                let port = HostReleasePort {
                    core: self,
                    connection,
                };
                let response = crate::session_release::release_session(&port, &release).await;
                self.respond_value(connection, &session_id, response);
            }
            crate::rpc_types::RpcCommandBody::UnloadSession { .. } => {
                let Some(session_id) = command.session_id.clone() else {
                    self.error(
                        connection,
                        command.id.clone(),
                        "unload_session",
                        crate::rpc_types::RPC_ERROR_MISSING_SESSION_ID,
                        None,
                    );
                    return Ok(());
                };
                let port = HostUnloadPort {
                    release: HostReleasePort {
                        core: self,
                        connection,
                    },
                };
                let response = crate::session_unload::unload_session(&port, &value).await;
                self.respond_value(connection, &session_id, response);
            }
            crate::rpc_types::RpcCommandBody::SubscribeSessions => {
                self.subscribe_sessions(connection, &value).await;
            }
            crate::rpc_types::RpcCommandBody::UnsubscribeSessions => {
                self.unsubscribe_sessions(connection, &value);
            }
            crate::rpc_types::RpcCommandBody::SetSessionContext { patch } => {
                let Some(session_id) = command.session_id.clone() else {
                    self.error(
                        connection,
                        command.id.clone(),
                        "set_session_context",
                        crate::rpc_types::RPC_ERROR_MISSING_SESSION_ID,
                        None,
                    );
                    return Ok(());
                };
                self.set_session_context(connection, command.id.clone(), session_id, patch)
                    .await;
            }
            crate::rpc_types::RpcCommandBody::CloseSession { retire } => {
                let retire = retire.unwrap_or(false);
                let Some(session_id) = command.session_id.clone().or(self.only_session().await)
                else {
                    self.error(
                        connection,
                        command.id.clone(),
                        "close_session",
                        crate::rpc_types::RPC_ERROR_UNKNOWN_SESSION,
                        None,
                    );
                    return Ok(());
                };
                if let Some(workers) = self.workers.clone() {
                    self.close_worker_session(
                        &workers,
                        connection,
                        command.id.clone(),
                        session_id,
                        retire,
                    )
                    .await;
                    return Ok(());
                }
                let admitted = {
                    let mut registry = self.registry.lock().await;
                    let mut attachments = self
                        .attachments
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    match registry.get_mut(&session_id) {
                        Some(entry) => attachments.admit_close(
                            (connection, &session_id),
                            &serde_json::json!({}),
                            &mut entry.close,
                            false,
                            &self.default_writer,
                        ),
                        None => Err(crate::rpc_types::RPC_ERROR_UNKNOWN_SESSION.to_owned()),
                    }
                };
                match admitted {
                    Err(error) => self.error(
                        connection,
                        command.id.clone(),
                        "close_session",
                        error,
                        Some(session_id),
                    ),
                    Ok(None) => {}
                    Ok(Some((reservation, claim))) => {
                        self.default_writer.release_close_response(reservation);
                        if let Some(connection) = connection {
                            self.release_owner_attachment(connection, &session_id).await;
                        }
                        // Only the LAST attachment tears the session down; a surviving attachment keeps
                        // the shared binding and its event stream (senpi `close`/`claimClose`).
                        if claim.finalizer != Some(true) {
                            // senpi `close`: a surviving attachment is a detach; the last one seals instead.
                            self.publish_status(&session_id, "detach", "client", false)
                                .await;
                            self.success(
                                connection,
                                command.id.clone(),
                                "close_session",
                                None,
                                Some(session_id),
                            );
                            return Ok(());
                        }
                        // senpi#7577: only an explicit `retire: true` retires, and only when this close is the
                        // session's final one; a plain close still reopens from its file with a plain open. A
                        // session with no transcript file has nothing to retire and closes as usual.
                        // senpi#7577: only an explicit `retire: true` retires, and only when this close is the
                        // session's final one; a plain close still reopens from its file with a plain open. A
                        // session with no transcript file has nothing to retire and closes as usual.
                        if retire {
                            let path = {
                                let registry = self.registry.lock().await;
                                registry.get(&session_id).and_then(|entry| {
                                    entry
                                        .runtime
                                        .as_ref()
                                        .and_then(|runtime| runtime.session().session_file())
                                })
                            };
                            if let Some(path) = path
                                && let Err(failure) = self.record_retirement(&path).await
                            {
                                // senpi#7626 `session-router-close.ts`: the close is finished FIRST, then the failed
                                // retirement answers the typed fault. A client that retries `retire: true` finds the
                                // session gone and its park cleared, so it repairs the store instead of retrying the
                                // close. Raw error text names host paths: the host log keeps it, the client reads
                                // the typed fault.
                                if let Err(error) = self.finish_close(&session_id).await {
                                    // The close itself failed too: the retirement fault is what the client acts on,
                                    // but the close's own error must not be swallowed.
                                    eprintln!(
                                        "senpi rpc close_session {session_id} also failed to close: {error}"
                                    );
                                }
                                eprintln!(
                                    "senpi rpc close_session {session_id} kept no retirement: {}",
                                    failure.host_log
                                );
                                self.refuse(
                                    connection,
                                    command.id.clone(),
                                    "close_session",
                                    "retirement_failed",
                                    failure.error_data,
                                    Some(session_id),
                                );
                                return Ok(());
                            }
                        }
                        let result = self.finish_close(&session_id).await;
                        match result {
                            Ok(()) => self.success(
                                connection,
                                command.id.clone(),
                                "close_session",
                                None,
                                Some(session_id),
                            ),
                            Err(error) => self.error(
                                connection,
                                command.id.clone(),
                                "close_session",
                                error,
                                Some(session_id),
                            ),
                        }
                    }
                }
            }
            // senpi session-router-routing.ts: a receipt of a session this host has not loaded is read from its
            // transcript, never by loading it.
            crate::rpc_types::RpcCommandBody::GetEffectStatus {
                effect_id,
                session_path: Some(session_path),
            } if command.session_id.is_none() => {
                let id = command
                    .id
                    .clone()
                    .map_or(serde_json::Value::Null, Into::into);
                let answer = crate::effect_commands::answer_effect_from_transcript(
                    &id,
                    session_path,
                    effect_id,
                )
                .await;
                self.respond_record(connection, "", answer);
            }
            // senpi#7107 `session-router-extension-read.ts`: a session-less observing read of extension state.
            // It is handed to a LOADED session's runner as an unattached read. A named session must already be
            // open; without a name the oldest open session answers, in the registry's open order, so the choice
            // is stable. A parked or unknown session is refused rather than reopened, and the read joins no
            // connection to it.
            crate::rpc_types::RpcCommandBody::ReadExtensionState { name, data, .. } => {
                let registry = self.registry.lock().await;
                let target = command
                    .session_id
                    .clone()
                    .or_else(|| registry.oldest_open_session_id());
                let entry = target.as_deref().and_then(|id| registry.get(id));
                let session = entry
                    .filter(|entry| {
                        !entry.speculative
                            && entry.close.state == crate::session_registry::RpcSessionState::Open
                    })
                    .and_then(|entry| entry.runtime.as_ref())
                    .map(|runtime| runtime.session().clone());
                drop(registry);
                let kind = "read_extension_state";
                let Some(session) = session else {
                    self.refuse(
                        connection,
                        command.id.clone(),
                        kind,
                        crate::rpc_types::RPC_ERROR_EXTENSION_RUNTIME_UNAVAILABLE,
                        serde_json::json!({}),
                        command.session_id.clone(),
                    );
                    return Ok(());
                };
                if name.trim().is_empty() {
                    self.error(
                        connection,
                        command.id.clone(),
                        kind,
                        "Extension RPC request name cannot be empty",
                        command.session_id.clone(),
                    );
                    return Ok(());
                }
                // `sessionNamed` is the caller's choice, not the host's: an unnamed read of a `session`-scoped
                // handler is refused instead of being answered for a session nobody picked.
                let session_named = command.session_id.is_some();
                match session
                    .extension_runner_read_observable(
                        name,
                        data.clone().unwrap_or(serde_json::Value::Null),
                        session_named,
                    )
                    .await
                {
                    Ok(value) => self.success(
                        connection,
                        command.id.clone(),
                        kind,
                        Some(value),
                        command.session_id.clone(),
                    ),
                    // A typed refusal (`unknown_observable_request`, `ambiguous_observable_request`, an unbound
                    // runner's `extension_runtime_unavailable`) keeps its code. Any other failure is the handler's
                    // own error and is answered as the classic binding answers it, never as an unavailable runtime.
                    Err(error) => match error.code.as_deref() {
                        Some(code) => self.refuse(
                            connection,
                            command.id.clone(),
                            kind,
                            code,
                            serde_json::json!({"detail": error.message, "reason": code}),
                            command.session_id.clone(),
                        ),
                        None => self.error(
                            connection,
                            command.id.clone(),
                            kind,
                            error.message,
                            command.session_id.clone(),
                        ),
                    },
                }
            }
            _ => {
                let Some(session_id) = command.session_id.clone() else {
                    self.error(
                        connection,
                        command.id.clone(),
                        value["type"].as_str().unwrap_or_default(),
                        crate::rpc_types::RPC_ERROR_MISSING_SESSION_ID,
                        None,
                    );
                    return Ok(());
                };
                // An open session whose output is sealed answers every command with the recovery it needs.
                if self.default_writer.is_session_sealed(&session_id)
                    && self.session_open(&session_id).await
                {
                    self.refuse(
                        connection,
                        command.id.clone(),
                        value["type"].as_str().unwrap_or_default(),
                        crate::rpc_types::RPC_ERROR_SESSION_OUTPUT_OVERFLOW,
                        serde_json::json!({"sessionId":session_id,"action":"unload_and_reopen"}),
                        Some(session_id),
                    );
                    return Ok(());
                }
                // senpi#7580: a memory-only session is never switched to or imported into a file.
                let command_type = value["type"].as_str().unwrap_or_default();
                if crate::session_persistence::persists_session(command_type)
                    && self.session_memory_only(&session_id).await
                {
                    self.respond(
                        connection,
                        &crate::rpc_types::RpcResponse {
                            id: command.id.clone(),
                            record_type: crate::rpc_types::ResponseRecordType::Response,
                            command: command_type.into(),
                            session_id: Some(session_id),
                            result: crate::rpc_types::RpcResponseResult::Error {
                                error: format!(
                                    "{}: this session was opened with persistence \"none\" and cannot switch to or import a session file",
                                    crate::session_persistence::RPC_ERROR_SESSION_NOT_PERSISTED
                                ),
                                error_code: Some(
                                    crate::session_persistence::RPC_ERROR_SESSION_NOT_PERSISTED
                                        .to_owned(),
                                ),
                                error_data: None,
                            },
                        },
                    );
                    return Ok(());
                }
                // senpi#7580: a session opened with no tools can never run a process, by its model or by a client.
                if matches!(command.body, crate::rpc_types::RpcCommandBody::Bash { .. })
                    && self.session_tools_disabled(&session_id).await
                {
                    self.respond(
                        connection,
                        &crate::rpc_types::RpcResponse {
                            id: command.id.clone(),
                            record_type: crate::rpc_types::ResponseRecordType::Response,
                            command: "bash".into(),
                            session_id: Some(session_id),
                            result: crate::rpc_types::RpcResponseResult::Error {
                                error: format!(
                                    "{}: this session was opened with no tools",
                                    crate::session_persona::RPC_ERROR_TOOLS_DISABLED
                                ),
                                error_code: Some(
                                    crate::session_persona::RPC_ERROR_TOOLS_DISABLED.to_owned(),
                                ),
                                error_data: None,
                            },
                        },
                    );
                    return Ok(());
                }
                // senpi#7572 `answererGate`: a worker run's answers are gated here, before the worker sees them; a
                // frame's own `secret` flag exempts nothing, and the refusal is acknowledged under the frame's id.
                if matches!(
                    value["type"].as_str(),
                    Some("extension_ui_response" | "extension_ui_progress")
                ) && self.workers.is_some()
                    && !self.answerers.admits(
                        &session_id,
                        connection,
                        self.connection_attached_to(connection, &session_id),
                        value["answerKey"].as_str(),
                    )
                {
                    let refusal = crate::prompt_answerer::answerer_refusal(
                        &value,
                        &session_id,
                        self.answerers.unavailable(&session_id),
                    );
                    self.respond_record(connection, &session_id, refusal);
                    return Ok(());
                }
                if let Some(workers) = &self.workers {
                    let kind = value["type"].as_str().unwrap_or_default().to_owned();
                    match workers.get_for_command(
                        &session_id,
                        &kind,
                        crate::connection_handler::now_ms(),
                    ) {
                        Err(error) => self.error(
                            connection,
                            command.id.clone(),
                            &kind,
                            error.to_string(),
                            Some(session_id),
                        ),
                        Ok(worker) => {
                            let result = crate::session_attribution::run_with_session_attribution(
                                &self.activity,
                                crate::session_attribution::SessionAttribution {
                                    session_id: Some(session_id.clone()),
                                    tool: None,
                                    job: None,
                                },
                                worker.command(
                                    crate::prompt_answerer::without_answer_key(&value).into_owned(),
                                    connection.map(str::to_owned),
                                    self.declared_roles(connection),
                                ),
                            )
                            .await;
                            if let Err(error) = result {
                                self.error(
                                    connection,
                                    command.id.clone(),
                                    &kind,
                                    error,
                                    Some(session_id),
                                );
                            }
                        }
                    }
                    return Ok(());
                }
                // A routed command restarts the session's idle window (senpi `registry.getForCommand`).
                if let Some(entry) = self.registry.lock().await.get_mut(&session_id) {
                    entry.last_command_at = crate::connection_handler::now_ms();
                }
                // senpi#6495 `reserveSwitchTarget`: a switch onto a file another handle of this host holds (open,
                // opening or closing) is refused before anything is replaced. The memory-only refusal above stands
                // first (50d042c49a): an unpersisted session switches onto no file at all.
                let _switch_target =
                    match self.reserve_switch_target(&session_id, &command.body).await {
                        Ok(reserved) => reserved,
                        Err(refusal) => {
                            self.refuse(
                                connection,
                                command.id.clone(),
                                "switch_session",
                                &refusal.code,
                                refusal.detail.unwrap_or_else(|| serde_json::json!({})),
                                Some(session_id),
                            );
                            return Ok(());
                        }
                    };
                let binding = self.bindings.lock().await.get(&session_id).cloned();
                // Every routed command runs inside its session's attribution scope (senpi router
                // `handle`) and its connection's scope, so a response reaches only its requester. A
                // `prompt` also gets this session's preflight registry (senpi `io.preflights`,
                // senpi#8057, senpi#8061), so a drain can tell an unstarted prompt from a settled one.
                match binding {
                    Some(binding) => {
                        let preflights = self.session_preflights_or_create(&session_id);
                        // Boxed: the routed command future is very large, and wrapping it in the preflight scope
                        // below would copy it onto the stack once more (a debug build overflows a test thread's).
                        let handle = Box::pin(
                            CURRENT_CONNECTION
                                .scope(connection.map(str::to_owned), binding.handle(&value)),
                        );
                        crate::session_attribution::run_with_session_attribution(
                            &self.activity,
                            crate::session_attribution::SessionAttribution {
                                session_id: Some(session_id.clone()),
                                tool: None,
                                job: None,
                            },
                            crate::prompt_preflights::with_session_preflights(
                                preflights,
                                CURRENT_CONNECTION.scope(
                                    connection.map(str::to_owned),
                                    CURRENT_PERSON_INPUT
                                        .scope(self.person_input_for(connection, &value), handle),
                                ),
                            ),
                        )
                        .await?;
                        // senpi `createEntrySwitchSession` -> `syncRuntimeMetadata`: a replacement in place moves
                        // the entry's file, durable id and path claim with it.
                        if replaces_session(&value) {
                            self.registry.lock().await.sync_runtime_metadata(
                                crate::session_registry_claims::SessionFileKeyResolution::Fresh,
                            );
                        }
                    }
                    None => self.error(
                        connection,
                        command.id.clone(),
                        value["type"].as_str().unwrap_or_default(),
                        crate::rpc_types::RPC_ERROR_UNKNOWN_SESSION,
                        Some(session_id),
                    ),
                }
            }
        }
        Ok(())
    }

    async fn session_state(&self, handle: &str) -> serde_json::Value {
        let registry = self.registry.lock().await;
        registry
            .get(handle)
            .and_then(|entry| entry.runtime.as_ref())
            .map_or_else(
                || serde_json::json!({}),
                |runtime| {
                    crate::connection_handler::build_rpc_session_state(runtime.session(), None)
                },
            )
    }
    async fn only_session(&self) -> Option<String> {
        if self.session_count().await == 1 {
            self.list_rows(true)
                .await
                .first()
                .and_then(|row| row["sessionId"].as_str().map(str::to_owned))
        } else {
            None
        }
    }
    async fn list_rows(&self, include_workers: bool) -> Vec<serde_json::Value> {
        match &self.workers {
            Some(workers) => workers.list_sessions(include_workers),
            None => self.registry.lock().await.list_sessions(include_workers),
        }
    }
    /// Resident `list_sessions` rows report a live mark (senpi#7577): `retirement: { retiredAt, reason }`. A fault
    /// refuses the whole listing with its typed code, never a row read as unmarked. The store is read once per
    /// listing, not once per row (senpi#8801 `readSessionRetirements`).
    async fn list_rows_with_retirement(
        &self,
        include_workers: bool,
    ) -> Result<Vec<serde_json::Value>, maho_core::session_retirement::RetirementFault> {
        let mut rows = self.list_rows(include_workers).await;
        // Only a row with a session file names a marker.
        let ids: Vec<Option<String>> = rows
            .iter()
            .map(|row| {
                row["sessionPath"]
                    .as_str()
                    .and(row["durableSessionId"].as_str())
                    .map(str::to_owned)
            })
            .collect();
        let retirements = maho_core::session_retirement::read_session_retirements(
            &self.options.agent_dir,
            ids.iter().flatten().map(String::as_str),
        )?;
        for (row, id) in rows.iter_mut().zip(ids) {
            if let Some(retirement) = id.and_then(|id| retirements.get(&id)) {
                row["retirement"] =
                    serde_json::to_value(retirement).unwrap_or_else(|_| serde_json::json!(null));
            }
        }
        Ok(rows)
    }
    async fn has_session(&self, handle: &str) -> bool {
        match &self.workers {
            Some(workers) => workers.worker(handle).is_some(),
            None => self.registry.lock().await.get(handle).is_some(),
        }
    }
    /// The routes a worker's output and lifecycle take back into this host's fanout.
    fn worker_routes(
        &self,
        workers: &std::sync::Arc<crate::worker_session_registry::WorkerSessionRegistry>,
        handle: &str,
    ) -> crate::worker_session_registry::WorkerRoutes {
        let (fanout, writer) = (
            std::sync::Arc::clone(&self.fanout),
            std::sync::Arc::clone(&self.default_writer),
        );
        let (failure_fanout, failure_writer) = (
            std::sync::Arc::clone(&self.fanout),
            std::sync::Arc::clone(&self.default_writer),
        );
        let (terminal_fanout, terminal_writer) = (
            std::sync::Arc::clone(&self.fanout),
            std::sync::Arc::clone(&self.default_writer),
        );
        let (close_fanout, close_writer) = (
            std::sync::Arc::clone(&self.fanout),
            std::sync::Arc::clone(&self.default_writer),
        );
        let (tag, failure_tag, terminal_tag, close_tag) = (
            handle.to_owned(),
            handle.to_owned(),
            handle.to_owned(),
            handle.to_owned(),
        );
        let registry = std::sync::Arc::downgrade(workers);
        crate::worker_session_registry::WorkerRoutes {
            output: Box::new(move |record, owner| {
                route_session_record(&fanout, &writer, &tag, owner.as_deref(), record)
            }),
            failure: Box::new(move |error| {
                route_session_record(
                    &failure_fanout,
                    &failure_writer,
                    &failure_tag,
                    None,
                    serde_json::json!({"type":"session_error","error":error}),
                )
            }),
            terminal_failure: Box::new(move |error| {
                if let Ok(value) = serde_json::to_value(
                    crate::rpc_types::RpcSessionLifecycleEvent::SessionClosed {
                        session_id: terminal_tag.clone(),
                        reason: Some("error".into()),
                        session_path: None,
                    },
                ) {
                    route_session_record(
                        &terminal_fanout,
                        &terminal_writer,
                        &terminal_tag,
                        None,
                        value,
                    );
                }
                eprintln!("senpi rpc session {terminal_tag} closed: {error}");
                terminal_fanout
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .forget_session(&terminal_tag);
                terminal_writer.forget_session(&terminal_tag);
            }),
            // senpi `requestClose` = `router.close({ type: "close_session" })` for the worker's own shutdown.
            request_close: Box::new(move || {
                let Some(registry) = registry.upgrade() else {
                    return;
                };
                if registry.force_close(&close_tag).is_none() {
                    return;
                }
                let (fanout, writer, tag) = (
                    std::sync::Arc::clone(&close_fanout),
                    std::sync::Arc::clone(&close_writer),
                    close_tag.clone(),
                );
                tokio::spawn(async move {
                    let _ = registry.close_marked(&tag).await;
                    if let Ok(value) = serde_json::to_value(
                        crate::rpc_types::RpcSessionLifecycleEvent::SessionClosed {
                            session_id: tag.clone(),
                            reason: Some("client_close".into()),
                            session_path: None,
                        },
                    ) {
                        route_session_record(&fanout, &writer, &tag, None, value);
                    }
                    fanout
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .forget_session(&tag);
                    writer.forget_session(&tag);
                });
            }),
            // senpi `SessionEventWriter`'s grant methods: this host's fanout is the connection view, and the settled
            // dialogs and notice snapshots belong to the security presentations the writer holds.
            security: Some(std::sync::Arc::new(HostSecurityWriter {
                fanout: std::sync::Arc::clone(&self.fanout),
            })
                as std::sync::Arc<
                    dyn crate::session_worker_client::WorkerSecurityWriter,
                >),
            presenters: self
                .presenters
                .enabled()
                .then(|| std::sync::Arc::clone(&self.presenters)),
        }
    }
    /// `open_session` on the worker runtime (senpi `WorkerSessionRegistry.openSession` + the router's
    /// `open`): a new handle spawns and binds its own worker; a known path attaches to the live one.
    /// One open, shared by `open_session` and the successor's parked reopen (senpi `open`): validated, admitted,
    /// attached, and answered as the data of the success response.
    async fn open_session_inner(
        self: &std::sync::Arc<Self>,
        connection: Option<&str>,
        body: &crate::rpc_types::RpcCommandBody,
        overlay: Option<&serde_json::Value>,
        reserved_handle: Option<String>,
        continued: bool,
    ) -> Result<serde_json::Value, OpenRefusal> {
        let crate::rpc_types::RpcCommandBody::OpenSession {
            session_path,
            fork_from,
            cwd,
            provider,
            model_id,
            thinking_level,
            permission_preset,
            retain_on_disconnect,
            expected_host_instance,
            kind,
            context,
            auto_title,
            durable_session_id,
            attended,
            telemetry,
            reopen_retired,
            prompt_surface,
            browser_engine,
            retry_fallback,
            spawned_by,
            env,
            persona,
            persistence,
            designated_answerer,
        } = body
        else {
            return Err(OpenRefusal::plain(
                crate::rpc_types::RPC_ERROR_INVALID_LAUNCH_PROFILE,
            ));
        };
        let invalid = |reason: String| {
            OpenRefusal::plain(format!(
                "{}: {reason}",
                crate::rpc_types::RPC_ERROR_INVALID_LAUNCH_PROFILE
            ))
        };
        if crate::session_router_open_profile::invalid_spawned_by(spawned_by) {
            return Err(OpenRefusal::plain(
                crate::rpc_types::RPC_ERROR_INVALID_SPAWNED_BY,
            ));
        }
        let instance_id = crate::protocol_identity::host_instance_id();
        let attach_only = expected_host_instance.is_some();
        if let Some(expected) = expected_host_instance.as_ref() {
            if let Some(err) =
                crate::rpc_input_validation::expected_host_instance_error(Some(expected))
            {
                let msg = format!(
                    "{}: {err}",
                    crate::rpc_types::RPC_ERROR_INVALID_LAUNCH_PROFILE
                );
                return Err(OpenRefusal::with_data(
                    msg.clone(),
                    msg,
                    serde_json::json!({
                        "reason": "invalid_expected_host_instance",
                        "action": "supply_host_instance",
                    }),
                ));
            }
            let raw_str = expected.as_str().unwrap_or_default();
            if raw_str != instance_id {
                return Err(OpenRefusal::with_data(
                    crate::rpc_types::RPC_ERROR_OWNER_CHANGED,
                    crate::rpc_types::RPC_ERROR_OWNER_CHANGED,
                    serde_json::json!({
                        "reason": "host_instance_mismatch",
                        "action": "rediscover_holder",
                        "expectedHostInstance": raw_str,
                        "hostInstance": instance_id,
                    }),
                ));
            }
        }
        if let Some(att) = attended.as_ref()
            && att != &serde_json::Value::Bool(false)
        {
            return Err(invalid("attended must be false or omitted".to_owned()));
        }
        if let Some(err) = crate::rpc_input_validation::session_kind_error(kind.as_ref()) {
            return Err(OpenRefusal::plain(format!(
                "{}: {err}",
                crate::rpc_types::RPC_ERROR_INVALID_SESSION_KIND
            )));
        }
        if let Some(err) = crate::rpc_input_validation::session_context_error(context.as_ref()) {
            return Err(OpenRefusal {
                message: format!(
                    "{}: {err}",
                    crate::rpc_types::RPC_ERROR_INVALID_SESSION_CONTEXT
                ),
                code: Some(crate::rpc_types::RPC_ERROR_INVALID_SESSION_CONTEXT.to_owned()),
                data: None,
            });
        }
        if let Some(err) =
            crate::rpc_input_validation::session_auto_title_error(auto_title.as_ref())
        {
            return Err(invalid(err.to_owned()));
        }
        if let Some(reason) =
            crate::rpc_input_validation::prompt_surface_error(prompt_surface.as_ref())
        {
            return Err(invalid(reason.to_owned()));
        }
        if let Some(reason) =
            crate::rpc_input_validation::browser_engine_error(browser_engine.as_ref())
        {
            return Err(invalid(reason.to_owned()));
        }
        // senpi#7446: a malformed telemetry answer is refused typed, before anything is opened or recorded.
        let opener_consent = match telemetry.as_ref() {
            Some(value) => {
                match crate::rpc_input_validation::session_telemetry_consent_error(value) {
                    Some(reason) => {
                        return Err(OpenRefusal::with_data(
                            crate::session_router_telemetry::RPC_ERROR_INVALID_TELEMETRY_CONSENT
                                .to_owned(),
                            crate::session_router_telemetry::RPC_ERROR_INVALID_TELEMETRY_CONSENT
                                .to_owned(),
                            serde_json::json!({"reason": reason}),
                        ));
                    }
                    None => crate::rpc_input_validation::telemetry_consent_of(telemetry.as_ref()),
                }
            }
            None => None,
        };
        // An older peer sends no answer: a connection that opens without one is `unanswered`, which never exports
        // events. Only a launch with no connection at all (stdio) leaves the session to the host's own policy.
        let opener_consent = opener_consent.or_else(|| {
            connection.map(|_| maho_core::telemetry_consent::TelemetryConsent::Unanswered)
        });
        // senpi#7577: a retired session is not restored - ordinary opens (including by-reference reads) refuse
        // it `session_retired`, an unreadable store refuses restore and explicit reopen alike, and only an
        // explicit `reopenRetired: true` admits it (the marker is consumed once the open succeeds, below).
        // Admission runs where the durable identity is known; a fresh open has no identity yet but may not claim
        // a working store when the store itself is broken.
        let explicit_reopen = reopen_retired == &Some(true);
        let mut retirement = match maho_core::session_retirement::RetirementAdmission::admit(
            Some(&self.options.agent_dir),
            session_path.as_deref(),
            durable_session_id.as_deref(),
            explicit_reopen,
            Some(maho_core::session_retirement::HostOpens {
                queue: std::sync::Arc::clone(&self.opens_by_durable_id),
                grace: std::time::Duration::from_millis(self.options.close_grace_ms),
            }),
        )
        .await
        {
            Ok(admission) => admission,
            Err(fault) => {
                return Err(OpenRefusal::with_data(
                    fault.code().to_owned(),
                    fault.code().to_owned(),
                    fault.detail(),
                ));
            }
        };
        if provider.is_some() != model_id.is_some() {
            return Err(invalid(
                "provider and modelId must be given together".to_owned(),
            ));
        }
        if fork_from.is_some() && (session_path.is_some() || attach_only) {
            return Err(invalid(
                "forkFrom opens a new session copied from another; sessionPath and expectedHostInstance name a session to open as it is"
                    .to_owned(),
            ));
        }
        if let Some(reason) =
            crate::rpc_input_validation::retry_fallback_error(retry_fallback.as_ref())
        {
            return Err(invalid(reason));
        }
        // senpi#7570: a malformed persona is refused, never ignored.
        if let Some(reason) = crate::session_persona::session_persona_error(persona.as_ref()) {
            return Err(invalid(reason));
        }
        // senpi#7580: a memory-only session names no file and does not outlive its connections.
        if let Some(reason) = crate::session_persistence::ephemeral_open_error(
            persistence.as_ref(),
            session_path.is_some(),
            *retain_on_disconnect,
        ) {
            return Err(invalid(reason));
        }
        if let Some(reason) =
            crate::session_caller_env::session_env_error_from_process(env.as_ref())
        {
            return Err(OpenRefusal {
                message: format!(
                    "{}: {reason}",
                    crate::rpc_types::RPC_ERROR_INVALID_SESSION_ENV
                ),
                code: Some(crate::rpc_types::RPC_ERROR_INVALID_SESSION_ENV.to_owned()),
                data: None,
            });
        }
        let parent_session_env = match spawned_by
            .get("parentSessionId")
            .and_then(serde_json::Value::as_str)
        {
            Some(parent_id) => self.parent_session_env(parent_id).await,
            None => None,
        };
        let requested_env = crate::session_caller_env::parse_session_env(env.as_ref());
        let session_env = crate::session_caller_env::inherited_session_env(
            parent_session_env.as_ref(),
            requested_env.as_ref(),
        );
        let parsed_kind = kind
            .as_ref()
            .and_then(serde_json::Value::as_str)
            .and_then(|s| match s {
                "worker" => Some(maho_ext_api::SessionKind::Worker),
                "interactive" => Some(maho_ext_api::SessionKind::Interactive),
                _ => None,
            });
        let parsed_context = context.as_ref().and_then(|c| {
            c.as_object().map(|obj| {
                obj.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                    .collect::<std::collections::BTreeMap<String, String>>()
            })
        });
        // Session-role policy shape errors are typed `invalid_session_context` before any admission.
        if let Some(error) =
            crate::rpc_input_validation::session_policy_error(parsed_context.as_ref())
        {
            return Err(OpenRefusal::plain(format!(
                "{}: {error}",
                crate::rpc_types::RPC_ERROR_INVALID_SESSION_CONTEXT
            )));
        }
        // omo #13031 (`open_session_fork`): the source is one of this host's sessions, named by its durable id and found
        // the way `find_session` finds it; a fork that names no folder starts in the source's.
        let fork_source = match fork_from.as_deref() {
            Some(source) => {
                let hosted = self.list_rows(true).await;
                let found = crate::host_session_find::find_fork_source(
                    self.options.agent_dir.as_path(),
                    source,
                    &hosted,
                )
                .await
                .map_err(|refusal| fork_refusal(source, refusal.code, refusal.detail))?;
                Some(found)
            }
            None => None,
        };
        let fork_cwd = fork_source
            .as_ref()
            .map(|(_, source_cwd)| source_cwd.clone())
            .filter(|source_cwd| !source_cwd.is_empty());
        let mut profile = crate::session_registry::RpcSessionLaunchProfile {
            runtime: maho_core::agent_session_runtime::AgentSessionLaunchProfile {
                cwd: cwd
                    .clone()
                    .or(fork_cwd)
                    .unwrap_or_else(|| self.options.cwd.clone()),
                permission_preset: permission_preset.clone(),
                creation_model: provider.clone().zip(model_id.clone()),
                initial_thinking_level: thinking_level.clone(),
                auto_title: auto_title.as_ref().and_then(serde_json::Value::as_bool),
                telemetry_consent: opener_consent,
                telemetry_callers: None,
                prompt_size_inventory: None,
            },
            session_path: session_path.clone(),
            durable_session_id: durable_session_id.clone(),
            session_kind: parsed_kind,
            session_context: parsed_context,
            attended: attended
                .as_ref()
                .and_then(serde_json::Value::as_bool)
                .and_then(|b| (!b).then_some(false)),
            prompt_surface: prompt_surface
                .as_ref()
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            browser_engine: browser_engine
                .as_ref()
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            retry_fallback: retry_fallback.clone(),
            session_env,
            holder_endpoint: Some(maho_core::session_holders::SessionHolderEndpoint {
                host_instance: Some(instance_id.to_owned()),
                // senpi `hostSessionContext(...).host_socket`: a socket host names the endpoint its sessions are
                // reachable on, so their holder records and extensions carry it. A stdio host serves no socket.
                host_socket: self.public_socket.get().cloned(),
                host_daemon_dir: std::env::var(crate::host_daemon_paths::HOST_DAEMON_DIR_ENV)
                    .ok()
                    .filter(|dir| !dir.is_empty()),
            }),
            // senpi `open`: `{ ...profile, spawnedBy: ancestry }` once validated.
            spawned_by: serde_json::from_value(spawned_by.clone()).ok(),
            designated_answerer: *designated_answerer,
            session_start_reason: None,
            persona: crate::session_persona::parse_session_persona(persona.as_ref()),
            memory_only: crate::session_persistence::is_memory_only(persistence.as_ref()),
            speculative: false,
            telemetry_consent: opener_consent,
            continued,
        };
        // senpi `dispatchSessionBinding`: a reopen of a path or durable id another process still
        // holds is refused before admission, an early, explained refusal; the holder lease taken when
        // the runtime opens stays the authority. A worker host runs each session in its own child
        // process that holds that session's lease, so the guard runs in the worker's own command
        // boundary instead of here.
        if self.workers.is_none()
            && crate::session_held::requires_session_held_check("open_session")
            && let Err(refusal) = crate::session_held::check_session_held(
                session_path.as_deref(),
                durable_session_id.as_deref(),
                || self.holder_pids(),
            )
            .await
        {
            return Err(OpenRefusal::held(&refusal, session_path.as_deref()));
        }
        let retain = retain_on_disconnect.unwrap_or(false);
        // senpi#6686: a folder that exists but is a file (or a socket) is refused, typed, before anything is opened
        // or created. A missing folder, or one this host cannot stat, keeps today's answer from the registry.
        let open_cwd = profile.runtime.cwd.clone();
        if tokio::fs::metadata(&open_cwd)
            .await
            .is_ok_and(|metadata| !metadata.is_dir())
        {
            return Err(OpenRefusal::with_data(
                crate::rpc_types::RPC_ERROR_SESSION_CWD_NOT_DIRECTORY,
                crate::rpc_types::RPC_ERROR_SESSION_CWD_NOT_DIRECTORY,
                serde_json::json!({"cwd": open_cwd}),
            ));
        }
        let forked = match (fork_from.as_deref(), fork_source) {
            (Some(source), Some((source_path, _))) => {
                let path = self
                    .fork_session_file(source, source_path, &profile)
                    .await?;
                profile.session_path = Some(path.clone());
                Some(path)
            }
            _ => None,
        };
        let admitted_session_id = retirement.as_ref().and_then(|admission| admission.id());
        let opened_path = profile.session_path.clone();
        // senpi#8554 `openUnderDormantHandle`: opening a listed park and ending it exclude each other.
        if let Some(path) = opened_path.as_deref()
            && !self
                .dormant_handles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .begin_open(path)
        {
            return Err(OpenRefusal::plain(
                crate::rpc_types::RPC_ERROR_SESSION_CLOSING,
            ));
        }
        let mut opened = {
            // senpi `openUnderDormantHandle`'s finally: the binding goes when the open ends (loaded or refused), and
            // a future cancelled mid-open releases it on drop too, so a listed park can never stay `Opening`.
            struct ReleaseDormantOnDrop<'a> {
                handles: &'a std::sync::Mutex<crate::session_dormant::DormantHandles>,
                path: &'a str,
            }
            impl Drop for ReleaseDormantOnDrop<'_> {
                fn drop(&mut self) {
                    self.handles
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .release_path(self.path);
                }
            }
            let _dormant_open = opened_path.as_deref().map(|path| ReleaseDormantOnDrop {
                handles: &self.dormant_handles,
                path,
            });
            self.open_admitted(
                connection,
                profile,
                retain,
                overlay,
                attach_only,
                reserved_handle,
                admitted_session_id.clone(),
            )
            .await
        };
        // senpi `open`: the marker is consumed only at the successful reply; a failed open rolls it back.
        if opened.is_ok()
            && let Some(admission) = retirement.as_mut()
        {
            admission.consume().map_err(|fault| {
                OpenRefusal::with_data(
                    fault.code().to_owned(),
                    fault.code().to_owned(),
                    fault.detail(),
                )
            })?;
        } else if let Some(admission) = retirement.take() {
            let _rolled_back = admission.rollback();
        }
        if opened.is_err()
            && let Some(path) = forked.as_deref()
        {
            self.discard_unopened_fork(path).await;
        }
        // senpi#7974 `replyOpen`, applied to the final opened value (after any fork fallback): the reply names
        // the session's durable id beside its routing id, falling back to the id the reply's own state carries.
        if let Ok(data) = opened.as_mut() {
            let handle = data["sessionId"].as_str().map(str::to_owned);
            let id = self
                .opened_durable_session_id(handle.as_deref())
                .await
                .or_else(|| data["state"]["sessionId"].as_str().map(str::to_owned));
            if let Some(id) = id {
                data["durableSessionId"] = id.into();
            }
        }
        // senpi#7446: the opener is a caller of the session it opened - declare its answer before the reply.
        if opened.is_ok()
            && let Ok(data) = &opened
            && let Some(handle) = data["sessionId"].as_str()
        {
            let outcome = self
                .declare_telemetry(
                    handle,
                    connection,
                    opener_consent,
                    crate::session_router_telemetry::TelemetryDeclarationKind::Answer,
                )
                .await;
            if outcome != crate::session_router_telemetry::TelemetryOutcome::Confirmed {
                let (code, detail) =
                    crate::host_telemetry_delivery::telemetry_unconfirmed_refusal(handle, outcome);
                return Err(OpenRefusal::with_data(
                    code.to_owned(),
                    code.to_owned(),
                    detail,
                ));
            }
        }
        // senpi `open`: a successful open of a path drops any park record for it, so a later successor does not
        // reopen a session a client already took back.
        if opened.is_ok()
            && let (Some(path), Some(dir)) = (session_path, self.handover_parked_dir.get())
        {
            crate::host_handover_parked::clear_handover_parked_session(dir, path).await;
        }
        opened
    }
    /// Whether the session was opened with `persistence: "none"` (senpi#7580).
    async fn session_memory_only(&self, session_id: &str) -> bool {
        match &self.workers {
            Some(workers) => workers
                .with_entry(session_id, |entry| entry.profile.memory_only)
                .unwrap_or(false),
            None => self
                .registry
                .lock()
                .await
                .get(session_id)
                .is_some_and(|entry| entry.profile.memory_only),
        }
    }
    /// senpi#6495: reserves the file a routed `switch_session` names (nothing for any other command), given back when
    /// the returned target drops. The file's key is resolved off the host thread before the registry lock is taken
    /// (senpi#4565/#8467), so a registry lock is never held across a filesystem probe.
    async fn reserve_switch_target(
        &self,
        session_id: &str,
        body: &crate::rpc_types::RpcCommandBody,
    ) -> Result<Option<SwitchTarget>, crate::session_registry::RpcSessionRegistryError> {
        let crate::rpc_types::RpcCommandBody::SwitchSession { session_path, .. } = body else {
            return Ok(None);
        };
        let key = crate::session_registry_claims::switch_target_key(session_path).await;
        let key = self
            .registry
            .lock()
            .await
            .reserve_switch_target(session_id, &key)?;
        Ok(key.map(|key| SwitchTarget {
            registry: std::sync::Arc::clone(&self.registry),
            handle: session_id.to_owned(),
            key,
        }))
    }
    /// The durable id (the session file's header id) of an opened handle, from either runtime's registry.
    async fn opened_durable_session_id(&self, handle: Option<&str>) -> Option<String> {
        let handle = handle?;
        match &self.workers {
            Some(workers) => workers
                .with_entry(handle, |entry| entry.durable_session_id.clone())
                .flatten(),
            None => self
                .registry
                .lock()
                .await
                .get(handle)
                .and_then(|entry| entry.durable_session_id.clone()),
        }
    }
    /// Whether the session's own persona chose no tools (senpi#7580 `sessionToolsDisabled`).
    async fn session_tools_disabled(&self, session_id: &str) -> bool {
        match &self.workers {
            Some(workers) => workers
                .with_entry(session_id, |entry| {
                    crate::session_persona::session_tools_disabled(entry.profile.persona.as_ref())
                })
                .unwrap_or(false),
            None => self
                .registry
                .lock()
                .await
                .get(session_id)
                .is_some_and(|entry| {
                    crate::session_persona::session_tools_disabled(entry.profile.persona.as_ref())
                }),
        }
    }
    /// The new session file an `open_session { forkFrom }` opens (omo #13031): the source's entries copied under a new
    /// header (senpi `SessionManager.forkFrom`, as its `session-move/copy.ts` writes a copy) into the folder this host
    /// keeps the open's cwd sessions in, under the open's durable id when it names one. A source whose file holds no
    /// session to copy is refused `fork_source_not_found`.
    async fn fork_session_file(
        &self,
        source: &str,
        source_path: String,
        profile: &crate::session_registry::RpcSessionLaunchProfile,
    ) -> Result<String, OpenRefusal> {
        // Checked here, not left to the session manager, which panics on an id it would not accept.
        crate::session_registry::validate_profile_paths(profile)
            .map_err(|error| OpenRefusal::from_registry(&error))?;
        let cwd = profile.runtime.cwd.clone();
        let agent_dir = self.options.agent_dir.to_string_lossy().into_owned();
        let options = maho_core::session_manager::NewSessionOptions {
            id: profile.durable_session_id.clone(),
            ..Default::default()
        };
        let forked = tokio::task::spawn_blocking(move || {
            let dir = maho_core::session_manager::get_default_session_dir_path(&cwd, &agent_dir);
            maho_core::session_manager::SessionManager::fork_from(
                &source_path,
                &cwd,
                Some(&dir),
                Some(options),
            )
            .and_then(|manager| {
                manager
                    .session_file()
                    .map(str::to_owned)
                    .ok_or_else(|| "Cannot fork: the fork has no session file".to_owned())
            })
        })
        .await
        .map_err(|error| OpenRefusal::plain(error.to_string()))?;
        forked.map_err(|detail| {
            fork_refusal(
                source,
                crate::host_session_find::RPC_ERROR_FORK_SOURCE_NOT_FOUND,
                detail,
            )
        })
    }
    /// A fork whose open was refused started nothing on this host: its file goes, so a retry under the same durable id
    /// forks again instead of leaving a second file that carries it. A file a session holds after all is kept.
    async fn discard_unopened_fork(&self, path: &str) {
        let key = crate::session_path_key::canonical_session_path(std::path::Path::new(path));
        let held = self.list_rows(true).await.iter().any(|row| {
            row["sessionPath"].as_str().is_some_and(|hosted| {
                crate::session_path_key::canonical_session_path(std::path::Path::new(hosted)) == key
            })
        });
        if !held && let Err(error) = tokio::fs::remove_file(path).await {
            eprintln!("senpi rpc host: an unopened fork's session file {path} was kept: {error}");
        }
    }
    fn speculative_profile_key(
        cwd: &str,
        kind: Option<maho_ext_api::SessionKind>,
        context: &Option<std::collections::BTreeMap<String, String>>,
    ) -> String {
        let kind_str = match kind {
            Some(maho_ext_api::SessionKind::Worker) => "worker",
            _ => "interactive",
        };
        let entries: Vec<(&str, &str)> = context
            .as_ref()
            .map(|ctx| ctx.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect())
            .unwrap_or_default();
        serde_json::json!([cwd, kind_str, entries]).to_string()
    }
    async fn validate_speculative_base(
        &self,
        cwd: Option<&str>,
        kind: Option<&serde_json::Value>,
        context: Option<&serde_json::Value>,
    ) -> Result<
        (
            String,
            Option<maho_ext_api::SessionKind>,
            Option<std::collections::BTreeMap<String, String>>,
        ),
        OpenRefusal,
    > {
        let Some(open_cwd) = cwd.map(str::to_owned).filter(|s| !s.is_empty()) else {
            return Err(OpenRefusal::plain("invalid_path"));
        };
        if !std::path::Path::new(&open_cwd).has_root() {
            return Err(OpenRefusal::plain("invalid_path"));
        }
        if let Some(err) = crate::rpc_input_validation::session_kind_error(kind) {
            return Err(OpenRefusal::plain(format!(
                "{}: {err}",
                crate::rpc_types::RPC_ERROR_INVALID_SESSION_KIND
            )));
        }
        if let Some(err) = crate::rpc_input_validation::session_context_error(context) {
            return Err(OpenRefusal {
                message: format!(
                    "{}: {err}",
                    crate::rpc_types::RPC_ERROR_INVALID_SESSION_CONTEXT
                ),
                code: Some(crate::rpc_types::RPC_ERROR_INVALID_SESSION_CONTEXT.to_owned()),
                data: None,
            });
        }
        let parsed_kind = kind
            .and_then(serde_json::Value::as_str)
            .and_then(|s| match s {
                "worker" => Some(maho_ext_api::SessionKind::Worker),
                "interactive" => Some(maho_ext_api::SessionKind::Interactive),
                _ => None,
            });
        let parsed_context = context.and_then(|c| {
            c.as_object().map(|obj| {
                obj.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                    .collect::<std::collections::BTreeMap<String, String>>()
            })
        });
        if let Some(error) =
            crate::rpc_input_validation::session_policy_error(parsed_context.as_ref())
        {
            return Err(OpenRefusal::plain(format!(
                "{}: {error}",
                crate::rpc_types::RPC_ERROR_INVALID_SESSION_CONTEXT
            )));
        }
        if tokio::fs::metadata(&open_cwd)
            .await
            .is_ok_and(|metadata| !metadata.is_dir())
        {
            return Err(OpenRefusal::with_data(
                crate::rpc_types::RPC_ERROR_SESSION_CWD_NOT_DIRECTORY,
                crate::rpc_types::RPC_ERROR_SESSION_CWD_NOT_DIRECTORY,
                serde_json::json!({"cwd": open_cwd}),
            ));
        }
        Ok((open_cwd, parsed_kind, parsed_context))
    }
    async fn build_speculative_park(
        &self,
        cwd: String,
        kind: Option<maho_ext_api::SessionKind>,
        context: Option<std::collections::BTreeMap<String, String>>,
    ) -> Result<String, String> {
        let instance_id = crate::protocol_identity::host_instance_id();
        let profile = crate::session_registry::RpcSessionLaunchProfile {
            runtime: maho_core::agent_session_runtime::AgentSessionLaunchProfile {
                cwd,
                ..Default::default()
            },
            session_kind: kind,
            session_context: context,
            holder_endpoint: Some(maho_core::session_holders::SessionHolderEndpoint {
                host_instance: Some(instance_id.to_owned()),
                // A park is built by this host, so it names this host's endpoint exactly as an open does.
                host_socket: self.public_socket.get().cloned(),
                host_daemon_dir: std::env::var(crate::host_daemon_paths::HOST_DAEMON_DIR_ENV)
                    .ok()
                    .filter(|dir| !dir.is_empty()),
            }),
            speculative: true,
            ..Default::default()
        };
        let handle = {
            let mut registry = self.registry.lock().await;
            match registry.admit_open_with_policy(
                profile.clone(),
                false,
                crate::connection_handler::now_ms(),
                false,
            ) {
                Ok(crate::session_registry::OpenAdmission::Create(handle)) => handle,
                Ok(_) => return Err("park_open_failed".into()),
                Err(error) => return Err(error.to_string()),
            }
        };
        let created = {
            let mut registry = self.registry.lock().await;
            let runtime_profile = registry.take_runtime_profile(&handle).unwrap_or(profile);
            registry
                .create_admitted_runtime(&handle, (self.options.create_runtime)(runtime_profile))
                .await
        };
        if let Err(error) = created {
            return Err(error.to_string());
        }
        Ok(handle)
    }
    async fn park_speculative_session(
        self: &std::sync::Arc<Self>,
        cwd: Option<&str>,
        kind: Option<&serde_json::Value>,
        context: Option<&serde_json::Value>,
    ) -> Result<crate::host_park_ledger::ParkOutcome, OpenRefusal> {
        let (open_cwd, parsed_kind, parsed_context) =
            self.validate_speculative_base(cwd, kind, context).await?;
        let key = Self::speculative_profile_key(&open_cwd, parsed_kind, &parsed_context);
        let core = std::sync::Arc::clone(self);
        self.parks()
            .park(&key, move || {
                Box::pin(async move {
                    core.build_speculative_park(open_cwd, parsed_kind, parsed_context)
                        .await
                })
            })
            .await
            .map_err(OpenRefusal::plain)
    }
    async fn claim_speculative_session(
        self: &std::sync::Arc<Self>,
        connection: Option<&str>,
        command: &crate::rpc_types::RpcCommand,
        raw: &serde_json::Value,
    ) -> Result<serde_json::Value, OpenRefusal> {
        let crate::rpc_types::RpcCommandBody::ClaimSession {
            cwd,
            session_path,
            provider,
            model_id,
            thinking_level,
            permission_preset,
            retain_on_disconnect,
            expected_host_instance,
            kind,
            context,
            auto_title,
            durable_session_id,
            attended,
            prompt_surface,
            browser_engine,
            retry_fallback,
            spawned_by,
            env,
            persona,
            persistence,
        } = &command.body
        else {
            return Err(OpenRefusal::plain(
                crate::rpc_types::RPC_ERROR_INVALID_LAUNCH_PROFILE,
            ));
        };
        let miss = || Ok(serde_json::json!({ "claimed": false }));
        if session_path.is_some()
            || durable_session_id.is_some()
            || expected_host_instance.is_some()
            || attended.as_ref() == Some(&serde_json::Value::Bool(false))
            || raw.get("retry").is_some()
            || (provider.is_some() != model_id.is_some())
            || !spawned_by.is_null()
            || env.is_some()
            || auto_title.is_some()
            || retry_fallback.is_some()
            // A parked session was built without the caller's persona; it is never handed out as one (senpi#7570).
            || persona.is_some()
            // Claiming a park persists it; a memory-only session is always built fresh (senpi#7580). An explicit
            // `"file"` claims as before; any other value is refused by the ephemeral validation below.
            || crate::session_persistence::is_memory_only(persistence.as_ref())
        {
            return miss();
        }
        let invalid = |reason: String| {
            OpenRefusal::plain(format!(
                "{}: {reason}",
                crate::rpc_types::RPC_ERROR_INVALID_LAUNCH_PROFILE
            ))
        };
        if let Some(att) = attended.as_ref()
            && att != &serde_json::Value::Bool(false)
        {
            return Err(invalid("attended must be false or omitted".to_owned()));
        }
        if let Some(reason) =
            crate::rpc_input_validation::prompt_surface_error(prompt_surface.as_ref())
        {
            return Err(invalid(reason.to_owned()));
        }
        if let Some(reason) =
            crate::rpc_input_validation::browser_engine_error(browser_engine.as_ref())
        {
            return Err(invalid(reason.to_owned()));
        }
        // senpi#7580: a `"none"` claim missed above; any other value but `"file"` is refused, never claimed.
        if let Some(reason) = crate::session_persistence::ephemeral_open_error(
            persistence.as_ref(),
            session_path.is_some(),
            *retain_on_disconnect,
        ) {
            return Err(invalid(reason));
        }
        let (open_cwd, parsed_kind, parsed_context) = self
            .validate_speculative_base(cwd.as_deref(), kind.as_ref(), context.as_ref())
            .await?;
        let key = Self::speculative_profile_key(&open_cwd, parsed_kind, &parsed_context);
        let Some(handle) = self.parks().take(&key) else {
            return miss();
        };
        let mut success = false;
        let outcome = async {
            let runtime = {
                let registry = self.registry.lock().await;
                registry
                    .get(&handle)
                    .filter(|e| {
                        e.speculative
                            && e.close.state == crate::session_registry::RpcSessionState::Open
                    })
                    .and_then(|e| e.runtime.clone())
            };
            let Some(runtime) = runtime else {
                return miss();
            };
            if let (Some(prov), Some(mid)) = (provider.as_deref(), model_id.as_deref()) {
                let set_cmd = crate::rpc_types::RpcCommand {
                    id: None,
                    session_id: Some(handle.clone()),
                    body: crate::rpc_types::RpcCommandBody::SetModel {
                        provider: prov.to_owned(),
                        model_id: mid.to_owned(),
                        scope: None,
                        effect_id: None,
                        settings_revision: None,
                        expected_durable_session_id: None,
                    },
                };
                if let Some(resp) =
                    crate::connection_handler::handle_session_command(runtime.session(), &set_cmd)
                        .await
                    && let crate::rpc_types::RpcResponseResult::Error { error, .. } = resp.result
                {
                    return Err(OpenRefusal::plain(error));
                }
            }
            if let Some(level) = thinking_level.as_deref() {
                let set_cmd = crate::rpc_types::RpcCommand {
                    id: None,
                    session_id: Some(handle.clone()),
                    body: crate::rpc_types::RpcCommandBody::SetThinkingLevel {
                        level: level.to_owned(),
                        scope: None,
                    },
                };
                if let Some(resp) =
                    crate::connection_handler::handle_session_command(runtime.session(), &set_cmd)
                        .await
                    && let crate::rpc_types::RpcResponseResult::Error { error, .. } = resp.result
                {
                    return Err(OpenRefusal::plain(error));
                }
            }
            {
                let mut registry = self.registry.lock().await;
                if let Some(entry) = registry.get_mut(&handle) {
                    let attach_profile = crate::session_registry::RpcSessionLaunchProfile {
                        runtime: maho_core::agent_session_runtime::AgentSessionLaunchProfile {
                            permission_preset: permission_preset.clone(),
                            ..Default::default()
                        },
                        prompt_surface: prompt_surface
                            .as_ref()
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned),
                        browser_engine: browser_engine
                            .as_ref()
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned),
                        ..Default::default()
                    };
                    crate::session_registry_attach::apply_attached_profile(entry, &attach_profile);
                }
                if self.is_draining() {
                    return miss();
                }
                registry
                    .claim_park(
                        &handle,
                        retain_on_disconnect.unwrap_or(false),
                        crate::connection_handler::now_ms(),
                    )
                    .map_err(|err| OpenRefusal::from_registry(&err))?;
            }
            if self.is_draining() {
                return miss();
            }
            let state = self.session_state(&handle).await;
            self.attach_connection(connection, &handle)
                .await
                .map_err(|error| OpenRefusal::plain(error.to_string()))?;
            self.sync_status(&handle).await;
            self.prepare_open_worktree(&handle).await;
            self.publish_status(&handle, "open", "client", false).await;
            success = true;
            Ok(serde_json::json!({
                "sessionId": handle,
                "state": state,
            }))
        }
        .await;
        if !success {
            self.close_parked_session(&handle).await;
        }
        self.parks().finish(&key);
        if success {
            let core = std::sync::Arc::clone(self);
            self.parks().replace(&key, move || {
                Box::pin(async move {
                    core.build_speculative_park(open_cwd, parsed_kind, parsed_context)
                        .await
                })
            });
        }
        outcome
    }
    async fn parent_session_env(
        &self,
        parent_session_id: &str,
    ) -> Option<std::collections::BTreeMap<String, String>> {
        if let Some(workers) = &self.workers {
            let rows = workers.list_sessions(true);
            let row = rows.iter().find(|row| {
                row["durableSessionId"].as_str() == Some(parent_session_id)
                    || row["sessionId"].as_str() == Some(parent_session_id)
            })?;
            let sid = row["sessionId"].as_str()?;
            return workers
                .with_entry(sid, |entry| {
                    (entry.close.state == crate::session_registry::RpcSessionState::Open)
                        .then(|| entry.profile.session_env.clone())
                        .flatten()
                })
                .flatten();
        }
        let mut registry = self.registry.lock().await;
        let rows = registry.list_sessions(true);
        let row = rows.iter().find(|row| {
            row["durableSessionId"].as_str() == Some(parent_session_id)
                || row["sessionId"].as_str() == Some(parent_session_id)
        })?;
        let sid = row["sessionId"].as_str()?;
        let entry = registry.get(sid)?;
        (entry.close.state == crate::session_registry::RpcSessionState::Open)
            .then(|| entry.profile.session_env.clone())
            .flatten()
    }
    #[allow(clippy::too_many_arguments)]
    async fn open_admitted(
        &self,
        connection: Option<&str>,
        profile: crate::session_registry::RpcSessionLaunchProfile,
        retain: bool,
        overlay: Option<&serde_json::Value>,
        attach_only: bool,
        reserved_handle: Option<String>,
        admitted_session_id: Option<String>,
    ) -> Result<serde_json::Value, OpenRefusal> {
        if let Some(workers) = self.workers.clone() {
            return self
                .open_worker_session(
                    &workers,
                    connection,
                    profile,
                    retain,
                    overlay,
                    attach_only,
                    admitted_session_id,
                )
                .await;
        }
        let designated_answerer = profile.designated_answerer;
        // senpi `attachToOpenSession`: a path still opening is waited on (bounded, this waiter only) with no
        // registry lock held, then admitted again so the reopen attaches to the session it opened. A handle the
        // caller bound before this open (a listed dormant row's) is used once, by the entry this open creates: a
        // retry that attaches someone else's session never takes it.
        let mut reserved_handle = reserved_handle;
        let admitted = loop {
            let admitted = {
                let mut registry = self.registry.lock().await;
                registry.admit_open_under_handle(
                    profile.clone(),
                    retain,
                    crate::connection_handler::now_ms(),
                    attach_only,
                    reserved_handle.take(),
                    admitted_session_id.clone(),
                )
            };
            match admitted {
                Ok(crate::session_registry::OpenAdmission::Wait {
                    completion,
                    session_path,
                }) => {
                    if let Err(error) = crate::session_registry_attach::wait_open_completion(
                        completion,
                        &session_path,
                    )
                    .await
                    {
                        break Err(error);
                    }
                }
                other => break other,
            }
        };
        match admitted {
            Err(error) => Err(OpenRefusal::from_registry(&error)),
            Ok(crate::session_registry::OpenAdmission::Wait { .. }) => Err(OpenRefusal::plain(
                crate::rpc_types::RPC_ERROR_UNKNOWN_SESSION,
            )),
            Ok(crate::session_registry::OpenAdmission::Attached(handle))
                if self.default_writer.is_session_sealed(&handle) =>
            {
                // A reattach to a session whose output is already sealed undoes only this attachment and keeps the
                // seal intact until an explicit unload parks it for a fresh open by path (senpi#3913).
                let session_path = {
                    let mut registry = self.registry.lock().await;
                    let path = registry
                        .get(&handle)
                        .and_then(|entry| entry.session_path.clone());
                    let _ = registry.mark_close(&handle, true);
                    path
                };
                let mut data = serde_json::json!({"sessionId":handle,"action":"unload_and_reopen"});
                if let Some(path) = session_path {
                    data["sessionPath"] = path.into();
                }
                Err(OpenRefusal::sealed(data))
            }
            Ok(crate::session_registry::OpenAdmission::Attached(handle)) => {
                // senpi session-registry.ts: an attach that ends a retained session's parked
                // (zero-attachment) window tells its extensions `session_resumed`.
                let resumed = {
                    let registry = self.registry.lock().await;
                    registry
                        .get(&handle)
                        .filter(|entry| {
                            entry.close.retain_on_disconnect && entry.close.attachments == 1
                        })
                        .and_then(|entry| entry.runtime.clone())
                };
                if let Some(runtime) = resumed {
                    runtime
                        .emit_attachment_event(
                            maho_core::agent_session_runtime::AttachmentEvent::SessionResumed,
                        )
                        .await;
                }
                // A second client joins the live session: register it with the fanout so it
                // receives the session's records and the in-flight snapshot (senpi `open`).
                self.attach_connection(connection, &handle)
                    .await
                    .map_err(|error| OpenRefusal::plain(error.to_string()))?;
                let state = self.session_state(&handle).await;
                self.publish_status(&handle, "attach", "client", false)
                    .await;
                let mut reply =
                    serde_json::json!({"sessionId":handle,"state":state,"attached":true});
                self.extend_answerer_reply(&mut reply, &handle, connection, None);
                Ok(reply)
            }
            Ok(crate::session_registry::OpenAdmission::Create(handle)) => {
                let created = {
                    let mut registry = self.registry.lock().await;
                    // senpi `runtimeProfile`: a resume drops the create-only model and thinking level and starts
                    // with `session_start { reason: "resume" }`.
                    let runtime_profile = registry.take_runtime_profile(&handle).unwrap_or(profile);
                    registry
                        .create_admitted_runtime(
                            &handle,
                            (self.options.create_runtime)(runtime_profile),
                        )
                        .await
                };
                if let Err(error) = created {
                    return Err(OpenRefusal::from_registry(&error));
                }
                // The in-process post-open recheck (senpi `open` held_recheck): the runtime has published
                // its own durable id, which the pre-check (keyed by the id the open named) may have missed.
                // A refused fresh open closes unconditionally: a detach would keep a retained runtime alive.
                if crate::session_held::requires_session_held_check("open_session") {
                    let identity = {
                        let registry = self.registry.lock().await;
                        match registry.get(&handle) {
                            Some(entry) => (
                                entry
                                    .runtime
                                    .as_ref()
                                    .and_then(|runtime| runtime.session().session_file()),
                                entry
                                    .runtime
                                    .as_ref()
                                    .map(|runtime| runtime.session().session_id()),
                            ),
                            None => (None, None),
                        }
                    };
                    if let Err(refusal) = crate::session_held::check_session_held(
                        identity.0.as_deref(),
                        identity.1.as_deref(),
                        || self.holder_pids(),
                    )
                    .await
                    {
                        // mark_close(detach: false) drops this open's attachment and ignores
                        // retain_on_disconnect, so a fresh runtime only this open holds is always
                        // finalized here. A claim without the finalizer means another opener joined
                        // (it keeps the session) or a close is already finalizing it (upstream 12b0242a9).
                        let finalized = {
                            let mut registry = self.registry.lock().await;
                            match registry.mark_close(&handle, false) {
                                Ok(claim) if claim.finalizer == Some(true) => {
                                    let _ = registry
                                        .close_marked(&handle, self.options.close_grace_ms)
                                        .await;
                                    true
                                }
                                _ => false,
                            }
                        };
                        if finalized {
                            self.forget_session(&handle);
                        }
                        return Err(OpenRefusal::held(&refusal, identity.0.as_deref()));
                    }
                }
                if let Some(overlay) = overlay.and_then(serde_json::Value::as_object) {
                    let overlay = overlay.clone();
                    if let Some(entry) = self.registry.lock().await.get_mut(&handle) {
                        entry.context_overlay = Some(overlay);
                    }
                }
                // senpi#7572: a new run's opener becomes its answerer when the run asked for the rule; the reply
                // carries the key once.
                self.answerers.open(
                    &handle,
                    connection,
                    designated_answerer
                        .unwrap_or(crate::prompt_answerer::DESIGNATED_ANSWERER_BY_DEFAULT),
                );
                let state = self.session_state(&handle).await;
                if let Err(error) = self.attach_connection(connection, &handle).await {
                    // The reply that would carry the key is never sent, so the key is dropped with it.
                    self.answerers.discard_minted(&handle);
                    return Err(OpenRefusal::plain(error.to_string()));
                }
                self.sync_status(&handle).await;
                self.prepare_open_worktree(&handle).await;
                self.publish_status(&handle, "open", "client", false).await;
                let mut reply = serde_json::json!({"sessionId":handle,"state":state});
                self.extend_answerer_reply(&mut reply, &handle, connection, None);
                Ok(reply)
            }
        }
    }
    /// senpi `declareTelemetry`/`telemetryCallerLeft` (senpi#7446): records a caller's answer on the session's
    /// state and hands the session the resulting verdict. A session that is not open yet confirms at once (its
    /// standing answer is seeded on the profile). The standing answer a change moves is kept on the launch
    /// profile, so a restart or a handover reopens the session at it.
    /// How this host hands telemetry verdicts to its sessions (senpi#7446): in-process through the runtime,
    /// workers through their protocol. Built once, shared by every transition.
    fn telemetry_delivery(
        self: &std::sync::Arc<Self>,
    ) -> std::sync::Arc<dyn crate::session_router_telemetry::TelemetryDelivery> {
        self.telemetry_delivery_once
            .get_or_init(|| {
                std::sync::Arc::new(crate::host_telemetry_delivery::HostTelemetryDelivery::new(
                    std::sync::Arc::downgrade(self),
                    self.telemetry_containment.clone(),
                ))
            })
            .clone()
    }

    async fn declare_telemetry(
        self: &std::sync::Arc<Self>,
        session_id: &str,
        connection: Option<&str>,
        consent: Option<maho_core::telemetry_consent::TelemetryConsent>,
        kind: crate::session_router_telemetry::TelemetryDeclarationKind,
    ) -> crate::session_router_telemetry::TelemetryOutcome {
        use crate::session_router_telemetry::TelemetryOutcome;
        if !self.session_open(session_id).await {
            return TelemetryOutcome::Confirmed;
        }
        let delivery: std::sync::Arc<dyn crate::session_router_telemetry::TelemetryDelivery> =
            self.telemetry_delivery();
        // A classic launch (no connection, no answer) has no caller but the host: its own policy decides.
        if connection.is_none() && consent.is_none() {
            return TelemetryOutcome::Confirmed;
        }
        let standing = self.profile_telemetry_consent(session_id).await;
        // One state per session, locked for the whole transition and never taken out of the map: a concurrent
        // declaration or a leaving caller waits its turn instead of starting from a fresh state.
        let state = self
            .telemetry_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(session_id.to_owned())
            .or_insert_with(|| {
                std::sync::Arc::new(tokio::sync::Mutex::new(
                    crate::session_router_telemetry::SessionTelemetryState::new(standing),
                ))
            })
            .clone();
        let mut state = state.lock().await;
        let applied = state
            .declare(&delivery, session_id, connection, consent, kind)
            .await;
        if let Some(keep) = applied.keep_standing {
            self.keep_telemetry_standing(session_id, keep).await;
        }
        applied.outcome
    }

    /// senpi `telemetryCallerLeft` (senpi#7446): a leaving connection takes its live answer with it.
    async fn telemetry_caller_left(&self, session_id: &str, connection: &str) {
        if !self.session_open(session_id).await {
            return;
        }
        // A caller's answer exists only once a declaration built the delivery, so no delivery means nothing to take.
        let Some(delivery) = self.telemetry_delivery_once.get().cloned() else {
            return;
        };
        let Some(state) = self
            .telemetry_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .cloned()
        else {
            return;
        };
        let mut state = state.lock().await;
        let applied = state.leave(&delivery, session_id, connection).await;
        if let Some(keep) = applied.keep_standing {
            self.keep_telemetry_standing(session_id, keep).await;
        }
    }

    /// The standing telemetry answer a session's profile carries (senpi `profile.telemetryConsent`).
    async fn profile_telemetry_consent(
        &self,
        session_id: &str,
    ) -> Option<maho_core::telemetry_consent::TelemetryConsent> {
        if let Some(workers) = &self.workers {
            return workers
                .with_entry(session_id, |entry| entry.telemetry_consent)
                .flatten();
        }
        let registry = self.registry.lock().await;
        registry
            .get(session_id)
            .and_then(|entry| entry.profile.telemetry_consent)
    }

    /// Keeps a changed standing answer on the session's launch profile, so a restart or a handover reopens the
    /// session at it (senpi `keepAnswers`). The profile is written by the transition's caller inline, never
    /// spawned: every outcome path has settled by the time the answer is durable.
    async fn keep_telemetry_standing(
        &self,
        session_id: &str,
        standing: Option<maho_core::telemetry_consent::TelemetryConsent>,
    ) {
        let Some(standing) = standing else {
            return;
        };
        if let Some(workers) = &self.workers {
            workers.with_entry(session_id, |entry| entry.telemetry_consent = Some(standing));
            return;
        }
        let mut registry = self.registry.lock().await;
        if let Some(entry) = registry.get_mut(session_id)
            && entry.profile.telemetry_consent != Some(standing)
        {
            entry.profile.telemetry_consent = Some(standing);
        }
    }

    /// `set_session_context` (senpi `setSessionContext` + `answerSetSessionContext`): any attached connection
    /// may patch; a host with no per-connection identity (stdio) owns every session.
    async fn set_session_context(
        &self,
        connection: Option<&str>,
        id: Option<String>,
        session_id: String,
        patch: &serde_json::Value,
    ) {
        let refusal = |code: &str, reason: &str, action: &str| {
            let mut record = serde_json::json!({
                "type": "response",
                "command": "set_session_context",
                "success": false,
                "error": format!("{code}: {reason}"),
                "errorCode": code,
                "errorData": {"reason": reason, "action": action},
            });
            if let Some(id) = &id {
                record["id"] = id.clone().into();
            }
            self.respond_value(connection, &session_id, record);
        };
        if !self
            .attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .owns(connection, &session_id)
        {
            refusal(
                crate::rpc_types::RPC_ERROR_SESSION_NOT_ATTACHED,
                "this connection is not attached to that session",
                "attach first with open_session { sessionPath }, then patch its context",
            );
            return;
        }
        let now = crate::connection_handler::now_ms();
        let published = if let Some(workers) = &self.workers {
            match workers.get_for_command(&session_id, "set_session_context", now) {
                Err(error) => {
                    self.error(
                        connection,
                        id,
                        "set_session_context",
                        error.to_string(),
                        Some(session_id),
                    );
                    return;
                }
                Ok(_) => workers
                    .with_entry(&session_id, |entry| {
                        crate::session_context_patch::apply_context_patch(
                            entry.context_overlay.as_ref(),
                            patch,
                        )
                        .map(|overlay| {
                            entry.context_overlay = Some(overlay);
                            crate::session_context_patch::published_session_context(
                                &entry.identity.context,
                                entry.context_overlay.as_ref(),
                            )
                        })
                    })
                    .unwrap_or_else(|| {
                        Err(crate::session_context_patch::ContextPatchRefusal {
                            reason: crate::rpc_types::RPC_ERROR_UNKNOWN_SESSION.to_owned(),
                            action: String::new(),
                        })
                    }),
            }
        } else {
            let mut registry = self.registry.lock().await;
            let routed = registry
                .get_for_command(&session_id, "set_session_context", now)
                .map_err(|error| error.to_string());
            match routed {
                Err(message) => {
                    drop(registry);
                    self.error(
                        connection,
                        id,
                        "set_session_context",
                        message,
                        Some(session_id),
                    );
                    return;
                }
                Ok(entry) => crate::session_context_patch::apply_context_patch(
                    entry.context_overlay.as_ref(),
                    patch,
                )
                .map(|overlay| {
                    entry.context_overlay = Some(overlay);
                    crate::session_context_patch::published_session_context(
                        &entry.identity.context,
                        entry.context_overlay.as_ref(),
                    )
                }),
            }
        };
        match published {
            Err(refused) => refusal(
                crate::rpc_types::RPC_ERROR_INVALID_SESSION_CONTEXT,
                &refused.reason,
                &refused.action,
            ),
            Ok(context) => {
                self.publish_status(&session_id, "context", "client", true)
                    .await;
                self.success(
                    connection,
                    id,
                    "set_session_context",
                    Some(serde_json::json!({"context": context})),
                    Some(session_id),
                )
            }
        }
    }
    #[allow(clippy::too_many_arguments)]
    async fn open_worker_session(
        &self,
        workers: &std::sync::Arc<crate::worker_session_registry::WorkerSessionRegistry>,
        connection: Option<&str>,
        profile: crate::session_registry::RpcSessionLaunchProfile,
        retain: bool,
        overlay: Option<&serde_json::Value>,
        attach_only: bool,
        admitted_session_id: Option<String>,
    ) -> Result<serde_json::Value, OpenRefusal> {
        let requested = profile.clone();
        let designated_answerer = profile.designated_answerer;
        let opened = workers
            .open_session(
                profile,
                retain,
                crate::connection_handler::now_ms(),
                attach_only,
                admitted_session_id,
                |handle| self.worker_routes(workers, handle),
            )
            .await;
        // Review MEDIUM 2: a worker session opened without a persona still runs under the one its file records
        // (restored inside the worker), so the host entry adopts it for its own refusals and park records.
        if let Ok(handle) = &opened {
            match handle {
                crate::worker_session_registry::WorkerOpen::Created(handle)
                | crate::worker_session_registry::WorkerOpen::Attached(handle) => {
                    workers.adopt_recorded_persona(handle, &requested)
                }
            }
        }
        let (handle, attached) = match opened {
            Err(error) => return Err(OpenRefusal::from_registry(&error)),
            Ok(crate::worker_session_registry::WorkerOpen::Created(handle)) => (handle, false),
            Ok(crate::worker_session_registry::WorkerOpen::Attached(handle))
                if self.default_writer.is_session_sealed(&handle) =>
            {
                // senpi `open`: lost output cannot be replayed, so a reattach to a sealed session undoes only this
                // attachment and keeps the seal until an explicit unload parks it (senpi#3913).
                let session_path = workers
                    .with_entry(&handle, |entry| entry.session_path.clone())
                    .flatten();
                let _ = workers.mark_close(&handle, true);
                let mut data = serde_json::json!({"sessionId":handle,"action":"unload_and_reopen"});
                if let Some(path) = session_path {
                    data["sessionPath"] = path.into();
                }
                return Err(OpenRefusal::sealed(data));
            }
            Ok(crate::worker_session_registry::WorkerOpen::Attached(handle)) => {
                // senpi worker `attach`: the surface, browser engine and permission preset follow the client.
                if let Err(error) = workers.apply_attach_profile(&handle, &requested).await {
                    eprintln!("senpi rpc session {handle} attach profile failed: {error}");
                }
                (handle, true)
            }
        };
        if !attached && let Some(overlay) = overlay.and_then(serde_json::Value::as_object) {
            let overlay = overlay.clone();
            workers.with_entry(&handle, |entry| entry.context_overlay = Some(overlay));
        }
        // senpi `open` held_recheck: the worker has now published its own lease. Recheck before attaching or
        // replying, so an opener racing the initial lookup is rolled back rather than admitted; this host's own
        // workers are its family, so only a foreign holder refuses.
        if crate::session_held::requires_session_held_check("open_session") {
            let identity = workers
                .with_entry(&handle, |entry| {
                    (entry.session_path.clone(), entry.durable_session_id.clone())
                })
                .unwrap_or_default();
            if let Err(refusal) = crate::session_held::check_session_held(
                identity.0.as_deref(),
                identity.1.as_deref(),
                || self.holder_pids(),
            )
            .await
            {
                // Undo only this open (senpi rolls back an attach with `releaseOwnedSession` and a fresh open with
                // an unconditional close): a fresh worker is torn down even when the open asked to be retained.
                if attached {
                    self.release_owned_session(&handle).await;
                } else {
                    // A second opener that joined meanwhile keeps the session: only a close that finalized
                    // tears it down and forgets its records.
                    if let Ok(claim) = workers.mark_close(&handle, false)
                        && claim.finalizer == Some(true)
                    {
                        let _ = workers.close_marked(&handle).await;
                        self.forget_session(&handle);
                    }
                }
                return Err(OpenRefusal::held(&refusal, identity.0.as_deref()));
            }
        }
        let Some(worker) = workers.worker(&handle) else {
            return Err(OpenRefusal::plain(
                crate::rpc_types::RPC_ERROR_UNKNOWN_SESSION,
            ));
        };
        let kind = workers
            .with_entry(&handle, |entry| entry.identity.kind)
            .unwrap_or_default();
        let capabilities = connection
            .and_then(|connection| {
                self.pending_capabilities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(connection)
                    .cloned()
            })
            .unwrap_or_else(|| self.options.capabilities.clone());
        let mut declared = false;
        {
            let mut fanout = self
                .fanout
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            fanout.set_session_kind(&handle, kind);
            if let Some(connection) = connection {
                if fanout.targets.capabilities(connection).is_none() {
                    if let Err(error) = fanout.set_capabilities(connection, &capabilities) {
                        eprintln!("senpi rpc connection {connection} failed: {error}");
                    }
                    declared = true;
                }
                if let Err(error) =
                    fanout.attach(connection, &handle, crate::connection_handler::now_ms())
                {
                    eprintln!("senpi rpc connection {connection} failed: {error}");
                }
            }
        }
        if let Some(connection) = connection {
            // senpi `setConnectionCapabilities` always withdraws a non-presenting connection's grants.
            if declared {
                self.presenters
                    .capabilities_changed(connection, &capabilities);
            }
            self.attachments
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .attach(connection, &handle);
            self.presenters.attach(connection, &handle);
        }
        worker.set_connection_roles(std::sync::Arc::clone(&self.connection_roles));
        // senpi `SessionWorkerClient.bind`: the host's lane for this worker registers with the writer.
        if !attached && let Some(lane) = worker.acceptance() {
            self.default_writer
                .register_acceptance(&self.fanout, &handle, lane);
        }
        if !attached
            && let Err(error) = worker
                .bind(
                    &handle,
                    capabilities,
                    connection.map(str::to_owned),
                    self.declared_roles(connection),
                )
                .await
        {
            if let Some(connection) = connection {
                self.release_owner_attachment(connection, &handle).await;
            }
            if workers.force_close(&handle).is_some() {
                let _ = workers.close_marked(&handle).await;
            }
            self.forget_session(&handle);
            return Err(OpenRefusal::plain(format!("open_failed: {error}")));
        }
        let state = worker
            .snapshot()
            .map_or_else(|| serde_json::json!({}), |snapshot| snapshot.state);
        // senpi#7572: a worker run's opener becomes its answerer exactly as an in-process run's does, so the
        // answerer gate in front of the worker has a run to admit against; the reply carries the key once.
        if !attached {
            self.answerers.open(
                &handle,
                connection,
                designated_answerer
                    .unwrap_or(crate::prompt_answerer::DESIGNATED_ANSWERER_BY_DEFAULT),
            );
        }
        let mut data = serde_json::json!({"sessionId":handle,"state":state});
        if attached {
            data["attached"] = true.into();
        }
        self.extend_answerer_reply(&mut data, &handle, connection, None);
        if !attached {
            self.sync_status(&handle).await;
            self.prepare_open_worktree(&handle).await;
        }
        self.publish_status(
            &handle,
            if attached { "attach" } else { "open" },
            "client",
            false,
        )
        .await;
        Ok(data)
    }
    /// Records a session's retirement (senpi#7577 `close_session { retire: true }`): from the transcript's durable
    /// header alone, under the identity's own lock, so no host restores it again. The failure stays typed: a client's
    /// answer carries the fault code and its relative detail, never this host's paths (senpi#7626).
    async fn record_retirement(
        &self,
        session_path: &str,
    ) -> Result<(), maho_core::session_retirement::RetirementFailure> {
        maho_core::session_retirement::record_retirement(
            &self.options.agent_dir,
            Some(session_path),
            maho_core::session_retirement::RetirementReason::Requested,
        )
        .await
        .map(|_| ())
        .map_err(|error| match error {
            maho_core::session_retirement::RetirementWriteError::Fault(fault) => {
                maho_core::session_retirement::describe_retirement_failure(&fault)
            }
            // The one other cause this host can meet: the transcript has no durable header to name a marker, so
            // the code names that cause instead of the generic `retirement_write_failed` (senpi#7626).
            error @ maho_core::session_retirement::RetirementWriteError::NoTranscript => {
                maho_core::session_retirement::RetirementFailure {
                    error_data: serde_json::json!({
                        "detail": maho_core::session_retirement::RETIREMENT_TRANSCRIPT_UNAVAILABLE,
                        "action": "repair_session_header",
                    }),
                    host_log: error.to_string(),
                }
            }
        })
    }

    /// `close_session` on the worker runtime: only the LAST attachment ends the worker, whose actual
    /// exit releases its reservations (senpi `WorkerSessionRegistry.beginClose` + `closeMarked`).
    async fn close_worker_session(
        &self,
        workers: &std::sync::Arc<crate::worker_session_registry::WorkerSessionRegistry>,
        connection: Option<&str>,
        id: Option<String>,
        session_id: String,
        retire: bool,
    ) {
        if !self
            .attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .owns(connection, &session_id)
        {
            self.error(
                connection,
                id,
                "close_session",
                crate::rpc_types::RPC_ERROR_UNKNOWN_SESSION,
                Some(session_id),
            );
            return;
        }
        let claim = match workers.mark_close(&session_id, false) {
            Ok(claim) => claim,
            Err(error) => {
                self.error(
                    connection,
                    id,
                    "close_session",
                    error.to_string(),
                    Some(session_id),
                );
                return;
            }
        };
        if let Some(connection) = connection {
            self.attachments
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .release(connection, &session_id);
            self.release_owner_attachment(connection, &session_id).await;
        }
        if claim.finalizer != Some(true) {
            self.publish_status(&session_id, "detach", "client", false)
                .await;
            self.success(connection, id, "close_session", None, Some(session_id));
            return;
        }
        // senpi#7577: only an explicit `retire: true` retires, and only when this close is the session's final
        // one (`claim.finalizer` above); a plain close still reopens from its file with a plain open. A session
        // with no transcript file has nothing to retire and closes as usual.
        if retire {
            let path = workers.with_entry(&session_id, |entry| entry.session_path.clone());
            if let Some(Some(path)) = path
                && let Err(failure) = self.record_retirement(&path).await
            {
                // senpi#7626 `session-router-close.ts`: the close is finished FIRST, then the failed retirement
                // answers the typed fault, so a retry finds the session closed instead of failing again. Raw error
                // text names host paths: the host log keeps it, the client reads the typed fault.
                let result = self.close_worker_marked(workers, &session_id).await;
                if let Err(error) = &result {
                    eprintln!("senpi rpc close_session {session_id} also failed to close: {error}");
                }
                eprintln!(
                    "senpi rpc close_session {session_id} kept no retirement: {}",
                    failure.host_log
                );
                self.refuse(
                    connection,
                    id,
                    "close_session",
                    "retirement_failed",
                    failure.error_data,
                    Some(session_id),
                );
                return;
            }
        }
        let result = self.close_worker_marked(workers, &session_id).await;
        match result {
            Ok(()) => self.success(connection, id, "close_session", None, Some(session_id)),
            Err(error) => self.error(connection, id, "close_session", error, Some(session_id)),
        }
    }
    /// The rest of a close `close_worker_session` owns once its last attachment ended: clear the session's park
    /// record, dispose its worker, complete the registry's teardown, emit the terminal record and forget the
    /// session. BOTH a close that recorded its retirement and one that could not share it (senpi#7626
    /// `finalizeClose`): the session ends either way, and only the answer differs.
    async fn close_worker_marked(
        &self,
        workers: &std::sync::Arc<crate::worker_session_registry::WorkerSessionRegistry>,
        session_id: &str,
    ) -> Result<(), String> {
        if let Some(dir) = self.handover_parked_dir.get() {
            let paths = workers
                .with_entry(session_id, |entry| {
                    [
                        entry.session_path.clone(),
                        entry.profile.session_path.clone(),
                    ]
                })
                .into_iter()
                .flatten()
                .flatten()
                .collect::<std::collections::BTreeSet<_>>();
            for path in &paths {
                crate::host_handover_parked::clear_handover_parked_session(dir, path).await;
            }
        }
        if let Some(worker) = workers.worker(session_id) {
            worker.dispose();
        }
        let result = workers.close_marked(session_id).await;
        if let Ok(value) =
            serde_json::to_value(crate::rpc_types::RpcSessionLifecycleEvent::SessionClosed {
                session_id: session_id.to_owned(),
                reason: Some("client_close".into()),
                session_path: None,
            })
        {
            self.route(session_id, None, value);
        }
        self.forget_session(session_id);
        result.map_err(|error| error.to_string())
    }
    /// The rest of a registry close `handle`'s own path owns once its last attachment ended: the same steps as
    /// [`Self::close_worker_marked`], for a session this host runs in process (senpi `finalizeClose`).
    async fn finish_close(&self, session_id: &str) -> Result<(), String> {
        if let Some(dir) = self.handover_parked_dir.get() {
            let paths = {
                let registry = self.registry.lock().await;
                registry
                    .get(session_id)
                    .map(|entry| {
                        [
                            entry.session_path.clone(),
                            entry.profile.session_path.clone(),
                            entry
                                .runtime
                                .as_ref()
                                .and_then(|runtime| runtime.session().session_file()),
                        ]
                    })
                    .into_iter()
                    .flatten()
                    .flatten()
                    .collect::<std::collections::BTreeSet<_>>()
            };
            for path in &paths {
                crate::host_handover_parked::clear_handover_parked_session(dir, path).await;
            }
        }
        if let Some(binding) = self.bindings.lock().await.remove(session_id) {
            binding.dispose().await;
        }
        let completion = self
            .registry
            .lock()
            .await
            .close_marked(session_id, self.options.close_grace_ms)
            .await;
        let result = match completion {
            Err(error) => Err(error.to_string()),
            Ok(Some(crate::session_teardown::RuntimeCloseCompletion::Settled(result))) => result
                .map_err(|error| error.to_string())
                .and_then(|result| result.map_err(|error| error.to_string())),
            Ok(Some(crate::session_teardown::RuntimeCloseCompletion::Draining(task))) => task
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result.map_err(|error| error.to_string())),
            Ok(None) => Ok(()),
        };
        // The terminal record precedes the close answer, and follows the lifecycle visibility rule (senpi
        // `reply.complete(true,"client_close")`).
        if let Ok(value) =
            serde_json::to_value(crate::rpc_types::RpcSessionLifecycleEvent::SessionClosed {
                session_id: session_id.to_owned(),
                reason: Some("client_close".into()),
                session_path: None,
            })
        {
            self.route(session_id, None, value);
        }
        self.forget_session(session_id);
        result
    }
    /// Attaches one opening connection to a session (senpi `open`): ownership, the fanout target
    /// with its capabilities and late-joiner replay, the session's visibility class, and the shared
    /// binding the first opener creates. A stdio open owns no connection but still gets the binding: a
    /// host with no per-connection identity owns every session (senpi `ownOpen`), and routed commands
    /// reach the session only through it.
    async fn attach_connection(
        &self,
        connection: Option<&str>,
        session_id: &str,
    ) -> Result<(), maho_core::structured_session_lane::StructuredLaneUnavailableError> {
        let (runtime, kind, lane, scope, memory_only) = {
            let registry = self.registry.lock().await;
            match registry.get(session_id) {
                Some(entry) => (
                    entry.runtime.as_ref().map(std::sync::Arc::clone),
                    entry.identity.kind,
                    entry.acceptance.clone(),
                    entry.scope.clone(),
                    entry.profile.memory_only,
                ),
                None => return Ok(()),
            }
        };
        let capabilities = connection
            .and_then(|connection| {
                self.pending_capabilities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(connection)
                    .cloned()
            })
            .unwrap_or_else(|| self.options.capabilities.clone());
        let mut declared = false;
        {
            let mut fanout = self
                .fanout
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            fanout.set_session_kind(session_id, kind);
            if let Some(connection) = connection {
                if fanout.targets.capabilities(connection).is_none() {
                    if let Err(error) = fanout.set_capabilities(connection, &capabilities) {
                        eprintln!("senpi rpc connection {connection} failed: {error}");
                    }
                    declared = true;
                }
                if let Err(error) =
                    fanout.attach(connection, session_id, crate::connection_handler::now_ms())
                {
                    eprintln!("senpi rpc connection {connection} failed: {error}");
                }
            }
        }
        if let Some(connection) = connection {
            // senpi `setConnectionCapabilities` always withdraws a non-presenting connection's grants.
            if declared {
                self.presenters
                    .capabilities_changed(connection, &capabilities);
            }
            self.attachments
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .attach(connection, session_id);
            self.presenters.attach(connection, session_id);
        }
        // senpi#7212 `attachWithState`: an attach joins a session whose extension-event subscription already
        // exists, so the attaching connection, when it takes extension events, gets that state for itself.
        //
        // Lane/order note (review LOW): this replay is enqueued on the attaching connection's control lane
        // (`enqueue_control` → the connection's one `SocketEventSinkActor` FIFO; every session-stream record
        // for that connection is enqueued on the same FIFO — see `deliver_to_attached`/`enqueue` in
        // session_event_fanout.rs, both `actor.enqueue(...)` on `self.actors[connection]`), so replay and
        // live records share one FIFO and cannot overtake each other on that connection. It still runs
        // synchronously inside `attach_connection`, i.e. before the `attach_session` success reply is
        // written by the caller, so a replay frame can precede that reply on the wire; senpi's
        // `attachWithState` has the same shape (the state is attached before the answer). A strictly
        // after-reply, session-stream-ordered send would need the reply site to drive the replay, which
        // cannot be verified without a compiler here — left as this comment, not a restructuring.
        // Multi-session attach has no second replay path through `RpcConnectionHandler`: grep
        // `replay_extension_events` shows exactly two callers — this one, and the single-session
        // subscription site in connection_handler.rs (a late subscriber to an already-bound session).
        if let Some(connection) = connection
            && capabilities.iter().any(|capability| {
                capability == crate::custom_capability::EXTENSION_EVENTS_CAPABILITY
            })
            && let Some(runtime) = runtime.as_ref()
        {
            let fanout = std::sync::Arc::clone(&self.fanout);
            let writer = std::sync::Arc::clone(&self.default_writer);
            let replay_session_id = session_id.to_owned();
            let replay_connection = connection.to_owned();
            runtime
                .session()
                .replay_extension_events(std::sync::Arc::new(move |name, data| {
                    let record = serde_json::json!({
                        "type":"extension_event","name":name,"data":data, "sessionId":replay_session_id
                    });
                    let (enqueued, attached) = {
                        let guard = fanout
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let attached = guard.attached_to(&replay_connection, &replay_session_id);
                        let enqueued = guard.enqueue_for_attachment(
                            &replay_session_id,
                            &replay_connection,
                            &record,
                        );
                        (enqueued, attached)
                    };
                    match enqueued {
                        Ok(false) if attached => {
                            let _ = writer.enqueue(&replay_session_id, record);
                        }
                        Ok(false) => {
                            eprintln!(
                                "senpi rpc replay to {replay_connection} for {replay_session_id} dropped: connection is not attached to the session"
                            );
                        }
                        Ok(_) => {}
                        Err(error) => {
                            eprintln!(
                                "senpi rpc replay to {replay_connection} for {replay_session_id} failed: {error}"
                            );
                        }
                    }
                }));
        }
        let Some(runtime) = runtime else {
            return Ok(());
        };
        let mut bindings = self.bindings.lock().await;
        if bindings.contains_key(session_id) {
            return Ok(());
        }
        let fanout = std::sync::Arc::clone(&self.fanout);
        let writer = std::sync::Arc::clone(&self.default_writer);
        let tag = session_id.to_owned();
        // senpi `createRpcSessionBinding`: the lane registers with the writer and sees every record first.
        let acceptance = lane.map(|lane| {
            self.default_writer.register_acceptance(
                &self.fanout,
                session_id,
                std::sync::Arc::clone(&lane),
            );
            crate::session_binding::BindingAcceptance::new(lane, runtime.session().clone())
        });
        let sink: std::sync::Arc<dyn Fn(serde_json::Value) + Send + Sync> =
            std::sync::Arc::new(move |value: serde_json::Value| {
                if let Some(acceptance) = &acceptance {
                    acceptance.accept(&value);
                }
                let owner = CURRENT_CONNECTION.try_with(Clone::clone).ok().flatten();
                route_session_record(&fanout, &writer, &tag, owner.as_deref(), value);
            });
        let structured_scope = scope.clone();
        let sink =
            crate::session_binding::closed_scope_record_sink(session_id.to_owned(), scope, sink);
        let binding = std::sync::Arc::new(
            crate::session_binding::create_rpc_session_binding(
                session_id.to_owned(),
                runtime.session().clone(),
                sink,
                capabilities,
                Some(std::sync::Arc::clone(&self.connection_roles)),
                // A memory-only session never acquires a control inbox, even on a socket host (senpi 655206c938).
                if memory_only {
                    None
                } else {
                    crate::host_session_control::profile_host_socket(&runtime)
                        .or_else(|| self.public_socket.get().cloned())
                },
            )
            .await
            .with_answerers(std::sync::Arc::clone(&self.answerers), {
                let attachments = self.attachments.clone();
                let session_id = session_id.to_owned();
                std::sync::Arc::new(move |connection: Option<&str>| {
                    connection.is_none_or(|connection| {
                        attachments
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .owns(Some(connection), &session_id)
                    })
                }) as std::sync::Arc<dyn Fn(Option<&str>) -> bool + Send + Sync>
            }),
        );
        // senpi session-binding.ts: `writeStructured` only when `structuredLaneEnabled()`.
        if crate::structured_session_records::structured_lane_enabled()
            && let Err(error) = binding.install_structured_lane(
                runtime.session(),
                self.default_writer.structured_lanes.clone(),
                structured_scope,
            )
        {
            drop(bindings);
            binding.dispose().await;
            if let Some(connection) = connection {
                self.attachments
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .release(connection, session_id);
                self.release_owner_attachment(connection, session_id).await;
            }
            self.release_owned_session(session_id).await;
            return Err(error);
        }
        // senpi session-binding `bindMcpForms(session, ui)`, only when the deployment enforces presenters.
        if self.presenters.enabled() {
            let attached = self
                .fanout
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .targets
                .attached_connections(session_id);
            let (fanout, writer, presenters) = (
                std::sync::Arc::downgrade(&self.fanout),
                std::sync::Arc::clone(&self.default_writer),
                std::sync::Arc::downgrade(&self.presenters),
            );
            binding.bind_mcp_forms(
                &self.presenters,
                runtime.session(),
                &attached,
                std::sync::Arc::new(move |connection, reply| {
                    write_presenter_reply(&fanout, &writer, &presenters, connection, reply)
                }),
            );
        }
        bindings.insert(session_id.to_owned(), binding);
        Ok(())
    }
    /// Releases every session a dropped connection still owned (senpi `releaseConnection`). Each
    /// attachment goes through the refcounted detach a close uses, so a session another connection
    /// still holds keeps running, a retained one stays open at zero attachments, and only the last
    /// owner tears it down. A turn in flight runs to settlement first; a drain owns teardown itself.
    ///
    /// Answers senpi `releaseConnection`'s `deferred`: the sessions still counting the connection, one whose
    /// running turn this release would end, or every owned session while the host drains.
    pub async fn release_connection(self: &std::sync::Arc<Self>, connection: &str) -> Vec<String> {
        let deferred = self.release_connection_attachments(connection).await;
        // senpi `releaseConnection`: the release settles only after the connection's opens did.
        self.opens_settled(connection).await;
        if let Some(admissions) = self.admission.get() {
            admissions.release(connection);
        }
        deferred
    }
    async fn release_connection_attachments(
        self: &std::sync::Arc<Self>,
        connection: &str,
    ) -> Vec<String> {
        let mut deferred = Vec::<String>::new();
        let mut defer = |session_id: &str| {
            if !deferred.iter().any(|held| held == session_id) {
                deferred.push(session_id.to_owned());
            }
        };
        let owned = self
            .attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take(connection);
        for session_id in owned.keys() {
            self.connection_left(session_id, connection).await;
        }
        if self
            .drain
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_draining()
        {
            return owned.into_keys().collect();
        }
        if let Some(workers) = self.workers.clone() {
            for (session_id, count) in owned {
                for _ in 0..count {
                    let retained = workers
                        .with_entry(&session_id, |entry| entry.close.retain_on_disconnect)
                        .unwrap_or(false);
                    // A turn in flight runs to settlement first (the worker reports `settled` snapshots).
                    if !retained
                        && let Some(worker) =
                            workers.worker(&session_id).filter(|worker| worker.busy())
                    {
                        defer(&session_id);
                        self.release_worker_after_settle(worker, session_id.clone());
                        continue;
                    }
                    self.release_owned_session(&session_id).await;
                }
            }
            return deferred;
        }
        for (session_id, count) in owned {
            for _ in 0..count {
                let (retained, session) = {
                    let registry = self.registry.lock().await;
                    match registry.get(&session_id) {
                        Some(entry) => (
                            entry.close.retain_on_disconnect,
                            entry
                                .runtime
                                .as_ref()
                                .filter(|_| {
                                    entry.close.state
                                        == crate::session_registry::RpcSessionState::Open
                                })
                                .map(|runtime| runtime.session().clone()),
                        ),
                        None => (false, None),
                    }
                };
                if !retained
                    && let Some(session) =
                        session.filter(maho_core::agent_session::AgentSession::is_streaming)
                {
                    defer(&session_id);
                    self.release_after_settle(session, session_id.clone());
                    continue;
                }
                self.release_owned_session(&session_id).await;
            }
        }
        deferred
    }
    /// senpi `openWithBarrier`: registers the open under its connection and, for an open with an id, tells the
    /// connection where it was queued before the open runs - every open accepted anywhere on this host counts,
    /// since one runtime serves them all (senpi#1844). A stdio open has no connection and no barrier.
    fn open_barrier(
        &self,
        connection: Option<&str>,
        request_id: Option<&str>,
    ) -> Option<OpenBarrier<'_>> {
        let owner = connection?;
        let (settle, settled) = tokio::sync::watch::channel(false);
        let in_flight = {
            let mut opens = self
                .opens_by_connection
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let in_flight = opens.values().map(Vec::len).sum::<usize>();
            opens.entry(owner.to_owned()).or_default().push(settled);
            in_flight
        };
        if let Some(request_id) = request_id {
            let queued = crate::rpc_types::RpcOpenQueuedEvent {
                record_type: crate::rpc_types::OpenQueuedType::Queued,
                for_request: request_id.to_owned(),
                position: (in_flight + 1) as f64,
                in_flight: in_flight as f64,
            };
            if let Ok(value) = serde_json::to_value(&queued)
                && let Err(error) = self
                    .fanout
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .enqueue_control(owner, &value)
            {
                eprintln!("senpi rpc connection {owner} failed: {error}");
            }
        }
        Some(OpenBarrier {
            host: self,
            owner: owner.to_owned(),
            settle,
        })
    }
    /// Resolves once every open `connection` had in flight has answered.
    async fn opens_settled(&self, connection: &str) {
        let pending = self
            .opens_by_connection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(connection)
            .cloned()
            .unwrap_or_default();
        for mut settled in pending {
            let _ = settled.wait_for(|done| *done).await;
        }
    }
    /// senpi `releaseDisconnectAttachment`'s deferral: subscribes to the turn's settlement and releases the handle
    /// from a detached task, so neither a dropped connection nor a cancelled command future can skip the release.
    fn release_after_settle(
        self: &std::sync::Arc<Self>,
        session: maho_core::agent_session::AgentSession,
        session_id: String,
    ) {
        let (settled_tx, settled_rx) = tokio::sync::oneshot::channel::<()>();
        let settled = std::sync::Arc::new(std::sync::Mutex::new(Some(settled_tx)));
        let notify = std::sync::Arc::clone(&settled);
        let subscription = session.subscribe(std::sync::Arc::new(
            move |event: &maho_ext_api::AgentSessionEvent| {
                if matches!(
                    event,
                    maho_ext_api::AgentSessionEvent::AgentSettled
                        | maho_ext_api::AgentSessionEvent::AgentIdle
                ) && let Some(sender) = notify
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
                {
                    let _ = sender.send(());
                }
            },
        ));
        // The turn may have settled between the check and the subscription.
        if !session.is_streaming()
            && let Some(sender) = settled
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
        {
            let _ = sender.send(());
        }
        let core = std::sync::Arc::clone(self);
        tokio::spawn(async move {
            let _ = settled_rx.await;
            drop(subscription);
            core.release_owned_session(&session_id).await;
        });
    }
    /// The worker form of [`Self::release_after_settle`] (senpi `worker.subscribeSettled`).
    fn release_worker_after_settle(
        self: &std::sync::Arc<Self>,
        worker: std::sync::Arc<crate::session_worker_client::SessionWorkerClient>,
        session_id: String,
    ) {
        let mut settled = worker.settled();
        let core = std::sync::Arc::clone(self);
        tokio::spawn(async move {
            while worker.busy() && !worker.is_stopped() {
                if settled.changed().await.is_err() {
                    break;
                }
            }
            core.release_owned_session(&session_id).await;
        });
    }
    /// One owned handle's refcounted detach (senpi `releaseOwnedSession`): tolerant of a lost race,
    /// and only the LAST attachment disposes the binding and closes the runtime.
    async fn release_owned_session(&self, session_id: &str) {
        if let Some(workers) = &self.workers {
            let Ok(claim) = workers.mark_close(session_id, true) else {
                return;
            };
            if claim.finalizer != Some(true) {
                self.publish_status(session_id, "detach", "client", false)
                    .await;
                return;
            }
            if let Some(worker) = workers.worker(session_id) {
                worker.cancel_pending_extension_ui_requests();
            }
            if let Err(error) = workers.close_marked(session_id).await {
                eprintln!("senpi rpc close for session {session_id} failed: {error}");
            }
            self.seal_last_detach(session_id);
            self.forget_session(session_id);
            return;
        }
        let claim = {
            let mut registry = self.registry.lock().await;
            registry.mark_close(session_id, true)
        };
        let Ok(claim) = claim else {
            return;
        };
        // senpi `releaseOwnedSession`: only a release that leaves the session running is a detach.
        if claim.finalizer != Some(true) {
            self.publish_status(session_id, "detach", "client", false)
                .await;
            return;
        }
        if let Some(binding) = self.bindings.lock().await.remove(session_id) {
            binding.cancel_pending_extension_ui_requests();
            binding.dispose().await;
        }
        let closed = {
            let mut registry = self.registry.lock().await;
            registry
                .close_marked(session_id, self.options.close_grace_ms)
                .await
        };
        if let Err(error) = closed {
            eprintln!("senpi rpc close for session {session_id} failed: {error}");
        }
        self.seal_last_detach(session_id);
        self.forget_session(session_id);
    }
    /// The last hold ended the handle, not the transcript (senpi#8721): sealed `session_closed { reason:
    /// "last_detach" }` before the writer forgets the subscribers' last view. Neither a disconnect nor a release owes a
    /// close reply.
    fn seal_last_detach(&self, session_id: &str) {
        if let Ok(value) =
            serde_json::to_value(crate::rpc_types::RpcSessionLifecycleEvent::SessionClosed {
                session_id: session_id.into(),
                reason: Some(crate::session_status::LAST_DETACH_REASON.into()),
                session_path: None,
            })
        {
            self.route(session_id, None, value);
        }
    }
    /// Idle eviction (senpi `evictIdleSession`): drains every attachment because eviction ends the
    /// shared session. A RETAINED session with a file is PARKED - `session_parked` names the path it
    /// reopens by - and anything else ends as `session_closed { reason: "idle_evicted" }`.
    async fn evict_idle_session(&self, session_id: &str, decided_last_command_at: f64) {
        if let Some(workers) = &self.workers {
            let (record, incomplete) = workers
                .with_entry(session_id, |entry| {
                    let live = worker_live_choices(entry);
                    let record = self.park_record(
                        entry.close.retain_on_disconnect,
                        entry.session_path.as_deref(),
                        entry.durable_session_id.as_deref(),
                        &entry.profile,
                        entry.context_overlay.as_ref(),
                        live.as_ref(),
                    );
                    let incomplete = incomplete_park_record(record.as_ref());
                    (record, incomplete)
                })
                .unwrap_or((None, false));
            // senpi#7380: a park whose record could not be completed would reopen under this host's defaults; the
            // session stays resident and the next sweep tries again.
            if incomplete {
                return;
            }
            let Some(parked) = workers.force_close_if_idle(session_id, decided_last_command_at)
            else {
                return;
            };
            self.write_park_record(record.filter(|_| parked.is_some()))
                .await;
            if let Err(error) = workers.close_marked(session_id).await {
                eprintln!("senpi rpc close for session {session_id} failed: {error}");
            }
            self.publish_eviction(session_id, parked);
            return;
        }
        let (parked, record) = {
            let mut registry = self.registry.lock().await;
            let Some(entry) = registry.get_mut(session_id) else {
                return;
            };
            if entry.close.state != crate::session_registry::RpcSessionState::Open {
                return;
            }
            // The sweep's decision can be older than a command that already reached this session or a
            // turn that is now running: never close over it (#989).
            if entry.last_command_at != decided_last_command_at
                || entry
                    .runtime
                    .as_ref()
                    .is_some_and(|runtime| runtime.session().is_session_busy())
            {
                return;
            }
            let parked = if entry.close.retain_on_disconnect {
                entry.session_path.clone()
            } else {
                None
            };
            let live = entry
                .runtime
                .as_deref()
                .map(crate::host_handover_parked_open::LiveLaunchChoices::from_runtime);
            let record = self.park_record(
                entry.close.retain_on_disconnect,
                entry.session_path.as_deref(),
                entry.durable_session_id.as_deref(),
                &entry.profile,
                entry.context_overlay.as_ref(),
                live.as_ref(),
            );
            // senpi#7380: an idle park whose record could not be completed stays resident; the next sweep retries.
            if incomplete_park_record(record.as_ref()) {
                return;
            }
            entry.close.attachments = 0;
            entry.close.state = crate::session_registry::RpcSessionState::Closing;
            (parked, record)
        };
        self.write_park_record(record).await;
        if let Some(binding) = self.bindings.lock().await.remove(session_id) {
            binding.cancel_pending_extension_ui_requests();
            binding.dispose().await;
        }
        let closed = {
            let mut registry = self.registry.lock().await;
            registry
                .close_marked(session_id, self.options.close_grace_ms)
                .await
        };
        if let Err(error) = closed {
            eprintln!("senpi rpc close for session {session_id} failed: {error}");
        }
        self.publish_eviction(session_id, parked);
    }
    /// The eviction's terminal record: a retained file parks, anything else closes as `idle_evicted`.
    fn publish_eviction(&self, session_id: &str, parked: Option<String>) {
        let record = match parked {
            Some(session_path) => {
                serde_json::to_value(crate::rpc_types::RpcSessionLifecycleEvent::SessionParked {
                    session_id: session_id.into(),
                    session_path,
                    reason: Some("idle".into()),
                })
            }
            None => {
                serde_json::to_value(crate::rpc_types::RpcSessionLifecycleEvent::SessionClosed {
                    session_id: session_id.into(),
                    reason: Some("idle_evicted".into()),
                    session_path: None,
                })
            }
        };
        if let Ok(value) = record {
            self.route(session_id, None, value);
        }
        self.forget_session(session_id);
    }
    /// The occupancy sweep (senpi `sweepIdleSessions` on the router's interval): evicts open
    /// sessions idle past the window (halved under memory pressure; busy work restarts the clock),
    /// and answers `true` once the registry stayed empty for the empty-exit window with the exit
    /// permitted. `false` means the host stopped it.
    pub async fn run_idle_policy(
        self: &std::sync::Arc<Self>,
        policy: HostIdlePolicy,
        can_exit: impl Fn() -> bool,
        mut stopped: tokio::sync::watch::Receiver<bool>,
    ) -> bool {
        let mut idle = crate::session_command_router::SessionIdlePolicy::new(
            policy.idle_eviction_ms,
            policy.empty_exit_ms,
        );
        if !policy.idle_eviction_ms.is_finite() && !policy.empty_exit_ms.is_finite() {
            let _ = stopped.wait_for(|stop| *stop).await;
            return false;
        }
        let period = std::time::Duration::from_secs_f64(
            (policy.idle_eviction_ms.min(policy.empty_exit_ms) / 4.).clamp(20., 5000.) / 1000.,
        );
        let mut timer = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            if *stopped.borrow() {
                return false;
            }
            tokio::select! {
                changed=stopped.changed()=>{if changed.is_err(){return false;}},
                _=timer.tick()=>{
                    idle.memory_pressure=self.memory_pressure.load(std::sync::atomic::Ordering::SeqCst);
                    let now=crate::connection_handler::now_ms();
                    let(mut sessions,size)=if let Some(workers)=&self.workers{
                        let sessions=workers.list_sessions(true).iter().filter_map(|row|{let id=row["sessionId"].as_str()?;workers.with_entry(id,|entry|crate::session_command_router::IdleSession{session_id:id.to_owned(),open:entry.close.state==crate::session_registry::RpcSessionState::Open,busy:entry.worker.busy(),last_command_at:entry.last_command_at})}).collect::<Vec<_>>();
                        (sessions,workers.size())
                    }else{let mut registry=self.registry.lock().await;
                        let sessions=registry.list_sessions(true).iter().filter_map(|row|{let id=row["sessionId"].as_str()?;let entry=registry.get(id)?;Some(crate::session_command_router::IdleSession{session_id:id.to_owned(),open:entry.close.state==crate::session_registry::RpcSessionState::Open,busy:entry.runtime.as_ref().is_some_and(|runtime|runtime.session().is_session_busy()),last_command_at:entry.last_command_at})}).collect::<Vec<_>>();
                        (sessions,registry.size())};
                    let decided = sessions.iter().map(|session|(session.session_id.clone(),session.last_command_at)).collect::<std::collections::HashMap<_,_>>();
                    let sweep=idle.sweep(now,&mut sessions,size,can_exit());
                    if let Some(workers)=&self.workers{for session in sessions.iter().filter(|session|session.busy){workers.with_entry(&session.session_id,|entry|entry.last_command_at=session.last_command_at);}}
                    else{let mut registry=self.registry.lock().await;for session in sessions.iter().filter(|session|session.busy){if let Some(entry)=registry.get_mut(&session.session_id){entry.last_command_at=session.last_command_at;}}}
                    for session_id in sweep.evict{let Some(decided_last_command_at)=decided.get(&session_id).copied() else {continue;};let core=std::sync::Arc::clone(self);tokio::spawn(async move{core.evict_idle_session(&session_id, decided_last_command_at).await;});}
                    if sweep.exit{return true;}
                }
            }
        }
    }
    /// senpi `router.releaseSettledMemory()` (senpi#7966): each open in-process session that is settled sheds
    /// its cached and resident history; a busy one is left alone. A session worker is its own process, and
    /// as upstream (whose worker registry has no such call) it releases when its runs settle. Returns how
    /// many sessions were asked.
    pub async fn release_settled_memory(&self) -> usize {
        let sessions = self.registry.lock().await.open_sessions();
        for session in &sessions {
            session.release_settled_session_memory().await;
        }
        sessions.len()
    }
    /// Arms the host's self-observation (senpi `startHostObservers`): loop-stall records blame the
    /// attributed session, RSS pressure halves idle parking and releases settled session memory, as does
    /// each trim, and above the refuse watermark the registry declines NEW worker sessions until a later
    /// sample clears it.
    pub fn start_host_observers(
        self: &std::sync::Arc<Self>,
        stopped: tokio::sync::watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        self.observe_with_trim(stopped, create_zero_session_trim)
    }
    /// `start_host_observers` around the trimmer `create` builds from the record sink and the session count.
    fn observe_with_trim(
        self: &std::sync::Arc<Self>,
        stopped: tokio::sync::watch::Receiver<bool>,
        create: impl FnOnce(
            Box<dyn FnMut(serde_json::Value) + Send>,
            Box<dyn FnMut() -> usize + Send>,
        ) -> crate::host_zero_session_trim::ZeroSessionTrimmer
        + Send
        + 'static,
    ) -> tokio::task::JoinHandle<()> {
        let core = std::sync::Arc::clone(self);
        tokio::spawn(async move {
            let env: HashMap<String, String> = maho_support::env_vars().collect();
            let reader = std::sync::Arc::clone(&core);
            let publisher = std::sync::Arc::clone(&core);
            let memory = move || {
                // Only RSS is consumed, so skip the per-process fd walk of `read_host_process_metrics`.
                let rows =
                    crate::host_process_table::load_process_table_reader(std::env::consts::OS)
                        .and_then(|read| read());
                let rss_mb = rows
                    .map_or_else(
                        crate::host_process_metrics::HostProcessMetrics::default,
                        |rows| {
                            crate::host_process_metrics::metrics_from_rows(
                                &rows,
                                std::process::id(),
                                None,
                            )
                        },
                    )
                    .rss_mb
                    .and_then(|mb| u64::try_from(mb).ok())
                    .unwrap_or(0);
                // A held registry lock means the host is serving sessions right now.
                let sessions = match &reader.workers {
                    Some(workers) => workers.size() as u64,
                    None => reader
                        .registry
                        .try_lock()
                        .map_or(1, |registry| registry.size() as u64),
                };
                (
                    rss_mb * 1_048_576,
                    sessions,
                    crate::connection_handler::now_ms() as u64,
                )
            };
            // senpi `createZeroSessionTrim` + `onSessionCountChange: (size) => trim.observe(size)`.
            let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(
                core.session_count().await,
            ));
            // The record leaves through a channel: `check` emits under the trimmer lock, which a registry size
            // change takes while it holds its own state, so the broadcast never runs under either.
            let (trimmed, mut trimmed_records) = tokio::sync::mpsc::unbounded_channel();
            let trimmer = std::sync::Arc::new(std::sync::Mutex::new(create(
                Box::new(move |record| {
                    let _ = trimmed.send(record);
                }),
                {
                    let count = std::sync::Arc::clone(&count);
                    Box::new(move || count.load(std::sync::atomic::Ordering::SeqCst))
                },
            )));
            // senpi `trim.setBeforeTrim` and `onPressure` both call `releaseSettledMemory`. Both callers are
            // synchronous, so they ask here and the release runs on this task; a trim's collection waits for it.
            let release = std::sync::Arc::new(tokio::sync::Notify::new());
            {
                let release = std::sync::Arc::clone(&release);
                let mut trimmer = trimmer
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                trimmer.set_before_trim(Box::new(move || {
                    release.notify_one();
                    true
                }));
                trimmer.start();
            }
            let pressure_release = std::sync::Arc::clone(&release);
            let trim_wake = std::sync::Arc::new(tokio::sync::Notify::new());
            let hook: crate::session_registry::SizeChangeHook = {
                let (count, trimmer, wake) = (
                    std::sync::Arc::clone(&count),
                    std::sync::Arc::clone(&trimmer),
                    std::sync::Arc::clone(&trim_wake),
                );
                std::sync::Arc::new(move |size| {
                    count.store(size, std::sync::atomic::Ordering::SeqCst);
                    trimmer
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .observe(size);
                    wake.notify_one();
                })
            };
            match &core.workers {
                Some(workers) => workers.set_on_size_change(hook),
                None => core.registry.lock().await.on_size_change = Some(hook),
            }
            // senpi `onFootprint`: every memory reading feeds the busy-host trim, whatever the threshold says
            // (senpi#8168). It is read the way the trimmer reads its baseline, and a collection it starts owes its
            // record a tick, so the one-shot timer is woken.
            let (sampled_trim, sampled_wake) = (
                std::sync::Arc::clone(&trimmer),
                std::sync::Arc::clone(&trim_wake),
            );
            let publish = move |sample: HostMonitorSample| match sample {
                HostMonitorSample::Lag(sample) => {
                    if let Some(record) = sample.record {
                        publisher.broadcast_record(&record);
                    }
                    if let Some(log) = sample.log {
                        eprint!("{log}");
                    }
                }
                HostMonitorSample::Memory(sample) => {
                    sampled_trim
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .sampled(maho_core::process_footprint::read_own_footprint().bytes);
                    sampled_wake.notify_one();
                    if let Some(pressure) = sample.pressure_change {
                        publisher
                            .memory_pressure
                            .store(pressure, std::sync::atomic::Ordering::SeqCst);
                        if pressure {
                            pressure_release.notify_one();
                        }
                    }
                    if let Some(rss_mb) = sample.idle_pressure {
                        eprintln!(
                            "senpi rpc host: memory pressure with no sessions: rssMb={rss_mb}"
                        );
                    }
                    if let Some(record) = sample.record {
                        publisher.broadcast_record(&record);
                    }
                    if let Some(log) = sample.log {
                        eprint!("{log}");
                    }
                }
            };
            let collected_wake = std::sync::Arc::clone(&trim_wake);
            let trim = crate::host_zero_session_trim::run_zero_session_trimmer(
                std::sync::Arc::clone(&trimmer),
                trim_wake,
                stopped.clone(),
            );
            let broadcaster = std::sync::Arc::downgrade(&core);
            let mut broadcast_stopped = stopped.clone();
            let broadcast = async move {
                loop {
                    tokio::select! {
                        record = trimmed_records.recv() => match (record, broadcaster.upgrade()) {
                            (Some(record), Some(core)) => core.broadcast_record(&record),
                            _ => break,
                        },
                        changed = broadcast_stopped.wait_for(|stop| *stop) => {
                            let _ = changed;
                            break;
                        }
                    }
                }
            };
            let mut release_stopped = stopped.clone();
            let releaser = async {
                while !*release_stopped.borrow() {
                    tokio::select! {
                        changed = release_stopped.changed() => {
                            if changed.is_err() {
                                break;
                            }
                        }
                        () = release.notified() => {
                            core.release_settled_memory().await;
                            trimmer
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .collect_deferred();
                            // The collection's record is owed a tick.
                            collected_wake.notify_one();
                        }
                    }
                }
            };
            let monitors = run_host_monitors(
                &env,
                &core.activity,
                &core.blocked,
                memory,
                crate::connection_handler::now_ms,
                publish,
                stopped,
            );
            tokio::join!(monitors, trim, broadcast, releaser);
            trimmer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .stop();
        })
    }
    /// Detaches the closing connection's UI/width state (senpi `releaseOwnerAttachment`); the
    /// ownership count itself was released by the close claim.
    /// Whether the registry holds this handle in the `open` state (senpi `registry.peek(id)?.state === "open"`).
    async fn session_open(&self, session_id: &str) -> bool {
        let open = |state| state == crate::session_registry::RpcSessionState::Open;
        match &self.workers {
            Some(workers) => workers
                .with_entry(session_id, |entry| open(entry.close.state))
                .unwrap_or(false),
            None => self
                .registry
                .lock()
                .await
                .get(session_id)
                .is_some_and(|entry| open(entry.close.state)),
        }
    }
    /// The durable id an open handle runs now and whether it is open with a live binding (senpi
    /// `entry.runtime?.session.sessionId ?? entry.worker?.snapshot?.state.sessionId ?? entry.durableSessionId`).
    async fn live_identity(&self, session_id: &str) -> Option<(bool, Option<String>, i64)> {
        if let Some(workers) = &self.workers {
            return workers.with_entry(session_id, |entry| {
                let durable = entry
                    .worker
                    .snapshot()
                    .and_then(|snapshot| snapshot.state["sessionId"].as_str().map(str::to_owned))
                    .or_else(|| entry.durable_session_id.clone());
                (
                    entry.close.state == crate::session_registry::RpcSessionState::Open,
                    durable,
                    entry.close.attachments,
                )
            });
        }
        let bound = self.bindings.lock().await.contains_key(session_id);
        let registry = self.registry.lock().await;
        registry.get(session_id).map(|entry| {
            let durable = entry
                .runtime
                .as_ref()
                .map(|runtime| runtime.session().session_id())
                .or_else(|| entry.durable_session_id.clone());
            (
                bound && entry.close.state == crate::session_registry::RpcSessionState::Open,
                durable,
                entry.close.attachments,
            )
        })
    }
    /// The handle of the session loaded here that `durable_session_id` names.
    async fn handle_by_durable_id(&self, durable_session_id: &str) -> Option<String> {
        self.registry
            .lock()
            .await
            .list_sessions(true)
            .iter()
            .find(|row| row["durableSessionId"].as_str() == Some(durable_session_id))
            .and_then(|row| row["sessionId"].as_str().map(str::to_owned))
    }
    /// senpi `wakeByDurableId`: the handle of the parked session `durable_session_id` names once it is loaded here,
    /// under its listed dormant handle when it has one; `None` when neither a park nor a loaded session has it, or the
    /// wake was refused. Without a park to load, this waits for a running open of the session to end, whether another
    /// attach, an `open_session` or the host's own restore started it (senpi#9599).
    async fn wake_by_durable_id(
        self: &std::sync::Arc<Self>,
        durable_session_id: &str,
    ) -> Option<String> {
        if self.workers.is_some() || self.is_draining() {
            return None;
        }
        let listed = crate::session_dormant::listable_parks(
            self.handover_parked_dir
                .get()
                .map(std::path::PathBuf::as_path),
            Some(self.options.agent_dir.as_path()),
            false,
            crate::session_dormant::ParkFaults::Skip,
            None,
        )
        .await
        .unwrap_or_default();
        let rows = self.registry.lock().await.list_sessions(true);
        let loaded: std::collections::HashSet<std::path::PathBuf> = rows
            .iter()
            .filter_map(|row| row["sessionPath"].as_str())
            .map(|path| crate::session_path_key::canonical_session_path(std::path::Path::new(path)))
            .collect();
        let park = listed.into_iter().map(|listed| listed.park).find(|park| {
            park.durable_session_id.as_deref() == Some(durable_session_id)
                && !loaded.contains(&crate::session_path_key::canonical_session_path(
                    std::path::Path::new(&park.session_path),
                ))
        });
        let Some(park) = park else {
            let wait = crate::session_registry_attach::open_in_progress_wait_ms();
            self.opens_by_durable_id
                .after_running_open(durable_session_id, std::time::Duration::from_millis(wait))
                .await;
            return self.handle_by_durable_id(durable_session_id).await;
        };
        let reserved = self
            .dormant_handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .listed_handle(&park.session_path);
        let handle = match reserved.clone() {
            Some(handle) => Some(handle),
            None => Some({
                let mut registry = self.registry.lock().await;
                registry.reserve_handle()
            }),
        };
        if let Err(failure) =
            Box::pin(self.reopen_parked_under_handle(park.clone(), handle.clone(), true)).await
        {
            maho_core::output_guard::maho_write_stderr(&format!(
                "senpi rpc attach could not load parked session {}: {}\n",
                park.session_path, failure.message
            ));
            return None;
        }
        self.handle_by_durable_id(durable_session_id)
            .await
            .or(handle)
    }
    /// senpi `attachLiveSession` + `recordAttachment`: a synchronous refcount change that never opens a path and
    /// never applies a launch profile; ending a retained session's parked window tells it `session_resumed`.
    async fn attach_live(&self, owner: &str, session_id: &str) -> Result<(), &'static str> {
        let now = crate::connection_handler::now_ms();
        if let Some(workers) = &self.workers {
            workers
                .attach_session(session_id, now)
                .map_err(|_| crate::rpc_types::RPC_ERROR_UNKNOWN_SESSION)?;
        } else {
            let resumed = self
                .registry
                .lock()
                .await
                .attach_session(session_id, now)
                .map_err(|_| crate::rpc_types::RPC_ERROR_UNKNOWN_SESSION)?;
            if let Some(runtime) = resumed {
                runtime
                    .emit_attachment_event(
                        maho_core::agent_session_runtime::AttachmentEvent::SessionResumed,
                    )
                    .await;
            }
        }
        if self.workers.is_some() {
            let mut fanout = self
                .fanout
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut declared = None;
            if fanout.targets.capabilities(owner).is_none() {
                let capabilities = self
                    .pending_capabilities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(owner)
                    .cloned()
                    .unwrap_or_else(|| self.options.capabilities.clone());
                if let Err(error) = fanout.set_capabilities(owner, &capabilities) {
                    eprintln!("senpi rpc connection {owner} failed: {error}");
                }
                declared = Some(capabilities);
            }
            if let Err(error) = fanout.attach(owner, session_id, now) {
                eprintln!("senpi rpc connection {owner} failed: {error}");
            }
            drop(fanout);
            // senpi `setConnectionCapabilities` always withdraws a non-presenting connection's grants.
            if let Some(capabilities) = declared {
                self.presenters.capabilities_changed(owner, &capabilities);
            }
            self.attachments
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .attach(owner, session_id);
            self.presenters.attach(owner, session_id);
        } else {
            self.attach_connection(Some(owner), session_id)
                .await
                .map_err(|_| "structured_lane_unavailable")?;
        }
        Ok(())
    }
    /// The answerer fields of an open or attach reply; a run that did not ask stays byte for byte as before.
    fn answerer_fields(
        &self,
        session_id: &str,
        connection: Option<&str>,
        answer_key: Option<&str>,
    ) -> serde_json::Map<String, serde_json::Value> {
        if !self.answerers.tracks(session_id) {
            return serde_json::Map::new();
        }
        let answerer = self.answerers.present(
            session_id,
            connection,
            answer_key,
            self.connection_attached_to(connection, session_id),
        );
        self.sync_answerer_presence(session_id);
        let mut fields = serde_json::Map::new();
        fields.insert("answerer".into(), answerer.into());
        if let Some(unavailable) = self.answerers.unavailable(session_id) {
            fields.insert("answererUnavailable".into(), unavailable.as_str().into());
        }
        fields
    }

    /// Extends an open reply with the answerer fields senpi#7572 puts there: `answerer`, its one-time `answerKey`,
    /// and `answererUnavailable` for a run a handover reopened. A run that did not ask stays byte for byte as before.
    fn extend_answerer_reply(
        &self,
        reply: &mut serde_json::Value,
        session_id: &str,
        connection: Option<&str>,
        answer_key: Option<&str>,
    ) {
        let Some(object) = reply.as_object_mut() else {
            return;
        };
        object.extend(self.answerer_fields(session_id, connection, answer_key));
        if let Some(key) = self.answerers.take_minted(session_id, connection) {
            object.insert("answerKey".into(), key.into());
        }
    }

    /// senpi#7572 `syncAnswererPresence`: tells the session's binding (and its worker) whether one of the run's
    /// designated answerers is attached now.
    fn sync_answerer_presence(&self, session_id: &str) {
        if !self.answerers.tracks(session_id) {
            return;
        }
        let attached: Vec<String> = self
            .fanout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .targets
            .attached_connections(session_id);
        let present = self.answerers.answerer_attached(
            session_id,
            attached
                .iter()
                .map(|id| Some(id.as_str()))
                .chain(std::iter::once(None)),
        );
        match self.bindings.try_lock() {
            Ok(bindings) => {
                if let Some(binding) = bindings.get(session_id) {
                    binding.set_answerer_presence(present);
                }
            }
            Err(_) => {
                let bindings = std::sync::Arc::clone(&self.bindings);
                let fanout = std::sync::Arc::clone(&self.fanout);
                let answerers = std::sync::Arc::clone(&self.answerers);
                let session_id = session_id.to_owned();
                tokio::spawn(async move {
                    let bindings = bindings.lock().await;
                    if let Some(binding) = bindings.get(&session_id)
                        && answerers.tracks(&session_id)
                    {
                        let attached = fanout
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .targets
                            .attached_connections(&session_id);
                        let present = answerers.answerer_attached(
                            &session_id,
                            attached
                                .iter()
                                .map(|id| Some(id.as_str()))
                                .chain(std::iter::once(None)),
                        );
                        binding.set_answerer_presence(present);
                    }
                });
            }
        }
        if let Some(workers) = &self.workers
            && let Some(worker) = workers.worker(session_id)
        {
            worker.set_answerer_presence(present);
        }
    }

    /// Whether `connection` is attached to `session_id` (a caller without one is attached by definition).
    fn connection_attached_to(&self, connection: Option<&str>, session_id: &str) -> bool {
        let Some(connection) = connection else {
            return true;
        };
        self.attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .owns(Some(connection), session_id)
    }

    /// senpi `attachSession`.
    #[allow(
        clippy::too_many_arguments,
        reason = "senpi attachSession's inputs, one per attach field"
    )]
    async fn attach_session(
        self: &std::sync::Arc<Self>,
        connection: Option<&str>,
        session_id: &str,
        durable_session_id: &serde_json::Value,
        expected_host_instance: &serde_json::Value,
        takeover: &serde_json::Value,
        holder: &serde_json::Value,
        telemetry: &Option<serde_json::Value>,
    ) -> Result<serde_json::Value, (&'static str, serde_json::Value)> {
        if self.is_draining() {
            return Err((
                crate::rpc_types::RPC_ERROR_SESSION_BUSY_LIFECYCLE,
                crate::session_attachment_commands::draining_refusal_detail(),
            ));
        }
        let unknown = || {
            (
                crate::rpc_types::RPC_ERROR_UNKNOWN_SESSION,
                serde_json::json!({}),
            )
        };
        let names = |durable: Option<&str>| {
            crate::session_attachment_commands::identity_matches(
                durable,
                durable_session_id,
                expected_host_instance,
                crate::protocol_identity::host_instance_id(),
            )
        };
        // senpi `answerAttachSession` -> `wakeByDurableId`: a handle from another generation names nothing here, or
        // another session. The durable id then resolves the handle, loading a parked session it names (senpi#7609),
        // and the checks below apply to that session. When it resolves nothing, the first refusal stands.
        let mut live = self.live_identity(session_id).await;
        let named = matches!(&live, Some((true, durable, _)) if names(durable.as_deref()));
        let woken = match durable_session_id.as_str() {
            Some(durable) if !named && names(Some(durable)) => {
                Box::pin(self.wake_by_durable_id(durable)).await
            }
            _ => None,
        };
        let session_id = match woken.as_deref() {
            Some(handle) => {
                live = self.live_identity(handle).await;
                handle
            }
            None => session_id,
        };
        let Some((true, durable, _)) = live else {
            return Err(unknown());
        };
        if !names(durable.as_deref()) {
            return Err((
                crate::rpc_types::RPC_ERROR_SESSION_IDENTITY_MISMATCH,
                serde_json::json!({}),
            ));
        }
        let Some(owner) = connection else {
            return Err((
                crate::rpc_types::RPC_ERROR_SESSION_NOT_ATTACHED,
                serde_json::json!({"reason":"no_connection"}),
            ));
        };
        // senpi#7446: a malformed telemetry answer is refused typed, before anything is attached.
        let attacher_consent = match telemetry {
            Some(value) => {
                match crate::rpc_input_validation::session_telemetry_consent_error(value) {
                    Some(reason) => {
                        return Err((
                            crate::session_router_telemetry::RPC_ERROR_INVALID_TELEMETRY_CONSENT,
                            serde_json::json!({"reason": reason}),
                        ));
                    }
                    None => crate::rpc_input_validation::telemetry_consent_of(Some(value)),
                }
            }
            None => None,
        };
        if takeover == &serde_json::Value::Bool(true) {
            let Some(ledger) = self
                .session_takeover
                .as_ref()
                .filter(|_| self.session_owner.as_deref() == Some("machine"))
            else {
                return Err((
                    crate::attach_takeover::RPC_ERROR_TAKEOVER_UNSUPPORTED,
                    crate::attach_takeover::takeover_unsupported_detail(),
                ));
            };
            let Some(holder_id) = holder.as_str().filter(|id| !id.is_empty()) else {
                return Err((
                    crate::attach_takeover::RPC_ERROR_TAKEOVER_HOLDER_REQUIRED,
                    serde_json::json!({}),
                ));
            };
            let durable_id = durable_session_id.as_str().unwrap_or_default();
            let record = ledger
                .take_over(durable_id, holder_id)
                .await
                .map_err(|reason| {
                    (
                        crate::attach_takeover::RPC_ERROR_TAKEOVER_FAILED,
                        serde_json::json!({"reason": reason}),
                    )
                })?;
            if self.is_draining() {
                return Err((
                    crate::rpc_types::RPC_ERROR_SESSION_BUSY_LIFECYCLE,
                    crate::session_attachment_commands::draining_refusal_detail(),
                ));
            }
            if !self
                .fanout
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_registered(owner)
            {
                return Err((
                    crate::rpc_types::RPC_ERROR_SESSION_NOT_ATTACHED,
                    serde_json::json!({"reason":"no_connection"}),
                ));
            }
            if !self
                .live_identity(session_id)
                .await
                .is_some_and(|(open, _, _)| open)
            {
                return Err(unknown());
            }
            self.attach_live(owner, session_id)
                .await
                .map_err(|code| (code, serde_json::json!({})))?;
            let outcome = self
                .declare_telemetry(
                    session_id,
                    Some(owner),
                    attacher_consent,
                    crate::session_router_telemetry::TelemetryDeclarationKind::Attach,
                )
                .await;
            if outcome != crate::session_router_telemetry::TelemetryOutcome::Confirmed {
                // senpi#7446: the answer is not in effect, so the caller is not reported attached.
                self.release_owner_attachment(owner, session_id).await;
                let (code, detail) = crate::host_telemetry_delivery::telemetry_unconfirmed_refusal(
                    session_id, outcome,
                );
                return Err((code, detail));
            }
            let taken = self
                .attachments
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take_other_holds(session_id, owner);
            let released_record = crate::attach_takeover::session_released_record(session_id);
            for (other, holds) in &taken {
                self.release_owner_attachment(other, session_id).await;
                let still_connected = self
                    .fanout
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_registered(other);
                if still_connected {
                    self.respond_record(Some(other), "", released_record.clone());
                }
                for _ in 0..*holds {
                    let _ = self.release_disconnect_attachment(session_id).await;
                }
            }
            self.publish_status(session_id, "attach", "client", false)
                .await;
            return Ok(crate::attach_takeover::takeover_reply(
                session_id,
                &record,
                taken.len(),
            ));
        }
        self.attach_live(owner, session_id)
            .await
            .map_err(|code| (code, serde_json::json!({})))?;
        // senpi#7446: the attacher is a caller of the session for as long as it stays attached.
        let outcome = self
            .declare_telemetry(
                session_id,
                Some(owner),
                attacher_consent,
                crate::session_router_telemetry::TelemetryDeclarationKind::Attach,
            )
            .await;
        if outcome != crate::session_router_telemetry::TelemetryOutcome::Confirmed {
            self.release_owner_attachment(owner, session_id).await;
            let (code, detail) =
                crate::host_telemetry_delivery::telemetry_unconfirmed_refusal(session_id, outcome);
            return Err((code, detail));
        }
        // senpi `attach`: every live attachment is published.
        self.publish_status(session_id, "attach", "client", false)
            .await;
        Ok(crate::session_attachment_commands::attach_reply(session_id))
    }
    /// senpi `setTelemetryConsent` (senpi#7446): only a connection attached to the session answers for it; a
    /// stdio host's client owns every session. A malformed answer is `invalid_telemetry_consent`, an unattached
    /// one `session_not_attached`, and an answer the session did not confirm `telemetry_update_unconfirmed`.
    async fn set_telemetry_consent(
        self: &std::sync::Arc<Self>,
        connection: Option<&str>,
        id: Option<String>,
        session_id: String,
        consent: &Option<serde_json::Value>,
    ) {
        let answer =
            match crate::rpc_input_validation::set_telemetry_consent_answer(consent.as_ref()) {
                Ok(answer) => answer,
                Err(reason) => {
                    self.refuse(
                        connection,
                        id,
                        "set_telemetry_consent",
                        crate::session_router_telemetry::RPC_ERROR_INVALID_TELEMETRY_CONSENT,
                        serde_json::json!({"reason": reason}),
                        Some(session_id),
                    );
                    return;
                }
            };
        let attached = connection.is_none()
            || self
                .attachments
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .owns(connection, &session_id);
        if !attached {
            self.refuse(
                connection,
                id,
                "set_telemetry_consent",
                crate::rpc_types::RPC_ERROR_SESSION_NOT_ATTACHED,
                serde_json::json!({
                    "reason": "this connection is not attached to that session",
                    "action": "attach first with attach_session or open_session, then answer",
                }),
                Some(session_id),
            );
            return;
        }
        if !self.session_open(&session_id).await {
            self.error(
                connection,
                id,
                "set_telemetry_consent",
                crate::rpc_types::RPC_ERROR_UNKNOWN_SESSION,
                Some(session_id),
            );
            return;
        }
        let outcome = self
            .declare_telemetry(
                &session_id,
                connection,
                Some(answer),
                crate::session_router_telemetry::TelemetryDeclarationKind::Answer,
            )
            .await;
        if outcome != crate::session_router_telemetry::TelemetryOutcome::Confirmed {
            let (code, detail) =
                crate::host_telemetry_delivery::telemetry_unconfirmed_refusal(&session_id, outcome);
            self.refuse(
                connection,
                id,
                "set_telemetry_consent",
                code,
                detail,
                Some(session_id),
            );
            return;
        }
        self.success(
            connection,
            id,
            "set_telemetry_consent",
            None,
            Some(session_id),
        );
    }

    /// senpi `releaseAttachment`: gives up one of the caller's attachments; the session ends only when that was the
    /// last one, and a turn in flight runs to settlement first (`deferred: true`). A drain owns every outstanding
    /// physical hold until its park, so it is never preempted.
    async fn release_attachment(
        self: &std::sync::Arc<Self>,
        connection: Option<&str>,
        id: Option<String>,
        session_id: String,
    ) {
        let owned = connection.is_some_and(|owner| {
            self.attachments
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .owned_by(owner)
                .iter()
                .any(|(owned, _)| *owned == session_id)
        });
        let (Some(owner), true) = (connection, owned) else {
            self.refuse(
                connection,
                id,
                "release_attachment",
                crate::rpc_types::RPC_ERROR_SESSION_NOT_ATTACHED,
                serde_json::json!({"reason":"not_attached"}),
                Some(session_id),
            );
            return;
        };
        let last = self
            .attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .owned_by(owner)
            .iter()
            .any(|(owned, count)| *owned == session_id && *count == 1);
        self.attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .release(owner, &session_id);
        if last {
            self.release_owner_attachment(owner, &session_id).await;
        }
        // The drain owns every outstanding physical hold until its park; never preempt it.
        let deferred = !self.is_draining() && self.release_disconnect_attachment(&session_id).await;
        self.success(
            connection,
            id,
            "release_attachment",
            Some(crate::session_attachment_commands::release_reply(deferred)),
            Some(session_id),
        );
    }
    /// senpi `releaseDisconnectAttachment`: only the release that would end the session can abort its turn, so that
    /// one is deferred - never skipped - until the turn settles, from a task no connection owns. `true` means the
    /// settlement owns the final release; otherwise the release has completed before this returns.
    async fn release_disconnect_attachment(self: &std::sync::Arc<Self>, session_id: &str) -> bool {
        let ends_session = |retained: bool, attachments: i64| !retained && attachments <= 1;
        if let Some(workers) = self.workers.clone() {
            let busy = workers
                .with_entry(session_id, |entry| {
                    entry.close.state == crate::session_registry::RpcSessionState::Open
                        && ends_session(entry.close.retain_on_disconnect, entry.close.attachments)
                })
                .unwrap_or(false)
                .then(|| workers.worker(session_id))
                .flatten()
                .filter(|worker| worker.busy());
            if let Some(worker) = busy {
                self.release_worker_after_settle(worker, session_id.to_owned());
                return true;
            }
            self.release_owned_session(session_id).await;
            return false;
        }
        let streaming = {
            let registry = self.registry.lock().await;
            registry
                .get(session_id)
                .filter(|entry| {
                    entry.close.state == crate::session_registry::RpcSessionState::Open
                        && ends_session(entry.close.retain_on_disconnect, entry.close.attachments)
                })
                .and_then(|entry| entry.runtime.as_ref())
                .map(|runtime| runtime.session().clone())
                .filter(maho_core::agent_session::AgentSession::is_streaming)
        };
        if let Some(session) = streaming {
            self.release_after_settle(session, session_id.to_owned());
            return true;
        }
        self.release_owned_session(session_id).await;
        false
    }
    /// senpi `reclaimSession`: ends the live session holding `sessionPath` for a caller that names its durable id
    /// and this host, once no other connection is attached. Admission, the visible attach and the claim of ALL the
    /// caller's holds happen without an await between them that another command could interleave with.
    async fn reclaim_session(
        &self,
        connection: Option<&str>,
        session_path: &serde_json::Value,
        durable_session_id: &serde_json::Value,
        expected_host_instance: &serde_json::Value,
    ) -> Result<String, (&'static str, serde_json::Value)> {
        if self.is_draining() {
            return Err((
                crate::rpc_types::RPC_ERROR_SESSION_BUSY_LIFECYCLE,
                crate::session_attachment_commands::draining_refusal_detail(),
            ));
        }
        let unknown = || {
            (
                crate::rpc_types::RPC_ERROR_UNKNOWN_SESSION,
                serde_json::json!({}),
            )
        };
        let Some(path) = session_path.as_str().filter(|path| !path.is_empty()) else {
            return Err(unknown());
        };
        let canonical = |path: &str| {
            crate::session_registry::canonical_path(std::path::Path::new(path))
                .unwrap_or_else(|_| std::path::PathBuf::from(path))
        };
        let key = canonical(path);
        let session_id = self
            .list_rows(true)
            .await
            .into_iter()
            .find(|row| {
                row["sessionPath"]
                    .as_str()
                    .is_some_and(|path| canonical(path) == key)
            })
            .and_then(|row| row["sessionId"].as_str().map(str::to_owned))
            .ok_or_else(unknown)?;
        let Some((open, durable, attachments)) = self.live_identity(&session_id).await else {
            return Err(unknown());
        };
        if !open {
            return Err((
                crate::rpc_types::RPC_ERROR_SESSION_BUSY_LIFECYCLE,
                serde_json::json!({}),
            ));
        }
        if !expected_host_instance.is_string()
            || !crate::session_attachment_commands::identity_matches(
                durable.as_deref(),
                durable_session_id,
                expected_host_instance,
                crate::protocol_identity::host_instance_id(),
            )
        {
            return Err((
                crate::rpc_types::RPC_ERROR_SESSION_IDENTITY_MISMATCH,
                serde_json::json!({}),
            ));
        }
        let Some(owner) = connection else {
            return Err((
                crate::rpc_types::RPC_ERROR_SESSION_NOT_ATTACHED,
                serde_json::json!({"reason":"no_connection"}),
            ));
        };
        let own = self
            .attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .owned_by(owner)
            .into_iter()
            .find_map(|(owned, count)| (owned == session_id).then_some(count))
            .unwrap_or(0);
        let elsewhere = crate::session_attachment_commands::attached_elsewhere(attachments, own);
        if elsewhere > 0 {
            return Err((
                crate::rpc_types::RPC_ERROR_ATTACHED_ELSEWHERE,
                serde_json::json!({"attachments":elsewhere}),
            ));
        }
        self.attach_live(owner, &session_id)
            .await
            .map_err(|code| (code, serde_json::json!({})))?;
        self.publish_status(&session_id, "attach", "client", false)
            .await;
        // claimClose { drainAttachments }: every outstanding hold of the caller goes with this one claim.
        let finalizer = loop {
            let claim = match &self.workers {
                Some(workers) => workers.mark_close(&session_id, false),
                None => self.registry.lock().await.mark_close(&session_id, false),
            };
            match claim {
                Ok(claim) => {
                    if let Some(finalizer) = claim.finalizer {
                        break finalizer;
                    }
                }
                Err(_) => break false,
            }
        };
        {
            let mut attachments = self
                .attachments
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while attachments.owns(Some(owner), &session_id) {
                attachments.release(owner, &session_id);
            }
        }
        // The caller stays in the fanout until the seal: the terminal record is delivered to attached connections.
        self.connection_left(&session_id, owner).await;
        self.widths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear_width(&session_id, Some(owner));
        if let Some(dir) = self.handover_parked_dir.get() {
            crate::host_handover_parked::clear_handover_parked_session(dir, path).await;
        }
        if finalizer {
            if let Some(workers) = &self.workers {
                if let Some(worker) = workers.worker(&session_id) {
                    worker.cancel_pending_extension_ui_requests();
                    worker.dispose();
                }
                if let Err(error) = workers.close_marked(&session_id).await {
                    eprintln!("senpi rpc close for session {session_id} failed: {error}");
                }
            } else {
                if let Some(binding) = self.bindings.lock().await.remove(&session_id) {
                    binding.cancel_pending_extension_ui_requests();
                    binding.dispose().await;
                }
                let closed = self
                    .registry
                    .lock()
                    .await
                    .close_marked(&session_id, self.options.close_grace_ms)
                    .await;
                if let Err(error) = closed {
                    eprintln!("senpi rpc close for session {session_id} failed: {error}");
                }
            }
            if let Ok(value) =
                serde_json::to_value(crate::rpc_types::RpcSessionLifecycleEvent::SessionClosed {
                    session_id: session_id.clone(),
                    reason: Some("client_close".into()),
                    session_path: None,
                })
            {
                // senpi `sealLifecycle(..., attachedOnly = true)`: never broadcast to unattached connections.
                let stdio = self
                    .fanout
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .deliver_to_attached(&session_id, value);
                match stdio {
                    Ok(Some(record)) => {
                        let _ = self.default_writer.enqueue(&session_id, record);
                    }
                    Ok(None) => {}
                    Err(error) => {
                        eprintln!("senpi rpc session {session_id} output failed: {error}")
                    }
                }
            }
            // Only the finalizer knows the runtime is gone and the terminal record is queued; a close it did not
            // finalize keeps the surviving owner's view intact (senpi `finalizeClose`).
            self.forget_session(&session_id);
        }
        self.fanout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .detach(owner, &session_id);
        Ok(session_id)
    }
    /// senpi `connectionLeft`: whenever a connection stops attaching (owner release, socket drop, reclaim), a
    /// relocation request asked of that connection ends with it.
    async fn connection_left(&self, session_id: &str, connection: &str) {
        let binding = self.bindings.lock().await.get(session_id).cloned();
        if let Some(binding) = binding {
            binding.connection_detached(connection);
        }
    }
    async fn release_owner_attachment(&self, owner: &str, session_id: &str) {
        // senpi#7446: a connection that stops being attached takes its live telemetry answer with it.
        self.telemetry_caller_left(session_id, owner).await;
        self.presenters.detach(owner, session_id);
        self.connection_left(session_id, owner).await;
        self.widths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear_width(session_id, Some(owner));
        self.fanout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .detach(owner, session_id);
        self.sync_answerer_presence(session_id);
    }
}
#[derive(Clone, Copy)]
enum OccupancyChange<'a> {
    Watch(&'a str, &'a str),
    Begin(&'a str, &'a str),
    End(&'a str),
    Forget(&'a str),
    Refresh,
}

type OpensByConnection =
    std::collections::BTreeMap<String, Vec<tokio::sync::watch::Receiver<bool>>>;
/// One open's barrier (senpi `openWithBarrier`'s `finally`): dropping it settles the open and forgets it.
struct OpenBarrier<'a> {
    host: &'a HostCore,
    owner: String,
    settle: tokio::sync::watch::Sender<bool>,
}
impl Drop for OpenBarrier<'_> {
    fn drop(&mut self) {
        let _ = self.settle.send(true);
        let mut opens = self
            .host
            .opens_by_connection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let own = self.settle.subscribe();
        if let Some(pending) = opens.get_mut(&self.owner) {
            pending.retain(|settled| !settled.same_channel(&own));
            if pending.is_empty() {
                opens.remove(&self.owner);
            }
        }
    }
}
/// The writer's side of the worker grant bridge (senpi `SessionEventWriter`'s `settleGrantDialog` /
/// `acceptWorkerSecuritySnapshot` over `SessionEventFanout`): a worker's grant dialog is routed by the connections
/// this host has attached to the session, never by the worker.
struct HostSecurityWriter {
    fanout: std::sync::Arc<std::sync::Mutex<crate::session_event_fanout::SessionEventFanout>>,
}

impl crate::session_worker_client::WorkerSecurityWriter for HostSecurityWriter {
    fn attached(&self, session_id: &str) -> Vec<String> {
        self.fanout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .targets
            .attached_connections(session_id)
    }
    fn has_capability(&self, connection: &str, capability: &str) -> bool {
        self.fanout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .targets
            .connection_has(connection, capability)
    }
    fn is_empty(&self) -> bool {
        self.fanout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .targets
            .is_empty()
    }
    fn settle_grant_dialog(&self, _session_id: &str, _id: &str) {
        // The dialog this settles lives in the security presentations (senpi `security-presentations.ts`), which
        // this host does not hold yet; the worker's own settle is what ends it until that port lands.
    }
    fn accept_worker_security_snapshot(&self, _session_id: &str, _snapshot: &serde_json::Value) {
        // Same seam: the snapshot becomes presentation state (and a replayed `notify` per notice) once the security
        // presentations are ported; validating it here is what keeps an unreadable one out of this host.
    }
}

/// Whether `other` is the asking connection or another connection of the same declared client (senpi#6443). A
/// connection that declared no `client_id` is its own client.
fn is_own_client_connection(
    client_ids: &std::collections::BTreeMap<String, String>,
    caller: Option<&str>,
    other: &str,
) -> bool {
    let Some(caller) = caller else {
        return false;
    };
    caller == other
        || client_ids
            .get(caller)
            .is_some_and(|client| client_ids.get(other) == Some(client))
}
/// The router's side of `release_session` (senpi `releaseSession(port, command)` wiring in `handle`).
struct HostReleasePort<'a> {
    core: &'a HostCore,
    /// The connection that asked, so its own attachment never counts as another client.
    connection: Option<&'a str>,
}
#[async_trait::async_trait]
impl crate::session_release_interrupt::ReleaseSettlePort for HostReleasePort<'_> {
    async fn other_requests_settled(&self, session_id: &str) {
        loop {
            let notified = self.core.request_settled.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.core.active_request_count(session_id) <= 1 {
                return;
            }
            notified.await;
        }
    }
    fn pending_prompts(
        &self,
        _session_id: &str,
    ) -> Vec<crate::session_release_interrupt::BoxFuture<'static, ()>> {
        // The binding does not track `prompt` calls apart from the session's own in-flight count, which
        // `activity_snapshot` and `wait_for_idle` already cover.
        Vec::new()
    }
}
#[async_trait::async_trait]
impl crate::session_release::SessionReleasePort for HostReleasePort<'_> {
    fn draining(&self) -> bool {
        self.core.is_draining()
    }
    fn host_instance(&self) -> Option<String> {
        Some(crate::protocol_identity::host_instance_id().to_owned())
    }
    async fn lookup(
        &self,
        session_id: &str,
    ) -> Result<crate::session_release::ReleaseEntry, crate::session_release::LookupFailure> {
        let now = crate::connection_handler::now_ms();
        let lookup_failure = |error: crate::session_registry::RpcSessionRegistryError| {
            crate::session_release::LookupFailure(error.code)
        };
        let attachments = |count: i64| u64::try_from(count.max(0)).unwrap_or(0);
        if let Some(workers) = &self.core.workers {
            workers
                .get_for_command(session_id, "release_session", now)
                .map_err(lookup_failure)?;
            return workers
                .with_entry(session_id, |entry| crate::session_release::ReleaseEntry {
                    open: entry.close.state == crate::session_registry::RpcSessionState::Open,
                    session: None,
                    session_path: entry.session_path.clone(),
                    attachments: attachments(entry.close.attachments),
                })
                .ok_or_else(|| {
                    crate::session_release::LookupFailure(
                        crate::rpc_types::RPC_ERROR_UNKNOWN_SESSION.to_owned(),
                    )
                });
        }
        let mut registry = self.core.registry.lock().await;
        let entry = registry
            .get_for_command(session_id, "release_session", now)
            .map_err(lookup_failure)?;
        let session = entry.runtime.as_ref().map(|runtime| {
            std::sync::Arc::new(crate::session_release_adapter::AgentSessionRelease::new(
                runtime.session().clone(),
            ))
                as std::sync::Arc<dyn crate::session_release_interrupt::ReleasableSession>
        });
        // The file of the session this release acts on, read from that session and never from the host's record of the
        // handle (senpi#6484): the answer, the staged state and the teardown name what was sealed.
        let session_path = entry
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.session().session_file());
        Ok(crate::session_release::ReleaseEntry {
            open: entry.close.state == crate::session_registry::RpcSessionState::Open,
            session,
            session_path,
            attachments: attachments(entry.close.attachments),
        })
    }
    fn other_requests(&self, session_id: &str) -> usize {
        // The release is itself one of the session's in-flight requests.
        self.core.active_request_count(session_id).saturating_sub(1)
    }
    fn other_attachments(&self, session_id: &str) -> u64 {
        // The requesting connection's own attachment is not another client: it is drained with the rest. Neither is
        // any other connection of the caller's own client (senpi#6443).
        let client_ids = self
            .core
            .client_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let fanout = self
            .core
            .fanout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        u64::try_from(
            fanout
                .targets
                .attached_connections(session_id)
                .iter()
                .filter(|id| !is_own_client_connection(&client_ids, self.connection, id))
                .count(),
        )
        .unwrap_or(u64::MAX)
    }
    async fn prepare_outgoing_state(
        &self,
        session_path: &str,
        move_id: &str,
    ) -> Result<
        crate::session_release::StagedState,
        crate::session_release_interrupt::ReleaseWriteError,
    > {
        // senpi `await prepareOutgoingState`: the staging walk runs off the async workers.
        let (session_path, move_id) = (session_path.to_owned(), move_id.to_owned());
        tokio::task::spawn_blocking(move || {
            crate::session_release::prepare_outgoing_state(&session_path, &move_id)
        })
        .await
        .map_err(|error| error.to_string())
        .and_then(|result| result)
        .map_err(crate::session_release_interrupt::ReleaseWriteError::Other)
    }
    fn discard_outgoing_state(&self, dir: &str) {
        // senpi `await rm(dir, { recursive, force })`. SAFETY-DIVERGENCE(senpi releaseSession): the discard runs from a
        // drop guard that cannot await, so the removal is detached; a retry stages a fresh attempt folder and
        // `prepare_outgoing_state` removes any dead attempt left behind, treating one this discard already removed
        // as gone (senpi `force: true`), so the reply never depends on it.
        let dir = dir.to_owned();
        tokio::task::spawn_blocking(move || crate::session_release::discard_outgoing_state(&dir));
    }
    async fn tear_down(&self, session_id: &str, session_path: &str) -> bool {
        self.core.tear_down_released(session_id, session_path).await
    }
}
/// The router's side of `unload_session` (senpi `unloadSession(port, command)` wiring in `handle`): the release port's
/// request and attachment counts, plus the unload's own lookup, child count and park teardown.
struct HostUnloadPort<'a> {
    release: HostReleasePort<'a>,
}
#[async_trait::async_trait]
impl crate::session_release_interrupt::ReleaseSettlePort for HostUnloadPort<'_> {
    async fn other_requests_settled(&self, session_id: &str) {
        crate::session_release_interrupt::ReleaseSettlePort::other_requests_settled(
            &self.release,
            session_id,
        )
        .await;
    }
    fn pending_prompts(
        &self,
        session_id: &str,
    ) -> Vec<crate::session_release_interrupt::BoxFuture<'static, ()>> {
        crate::session_release_interrupt::ReleaseSettlePort::pending_prompts(
            &self.release,
            session_id,
        )
    }
}
#[async_trait::async_trait]
impl crate::session_unload::SessionUnloadPort for HostUnloadPort<'_> {
    fn draining(&self) -> bool {
        self.release.core.is_draining()
    }
    fn by(&self) -> crate::effect_record::EffectActor {
        crate::effect_record::EffectActor {
            connection_id: self.release.connection.unwrap_or("host").to_owned(),
        }
    }
    async fn lookup(&self, session_id: &str) -> Result<crate::session_unload::UnloadEntry, String> {
        let now = crate::connection_handler::now_ms();
        if let Some(workers) = &self.release.core.workers {
            workers
                .get_for_command(session_id, "unload_session", now)
                .map_err(|error| error.code)?;
            return workers
                .with_entry(session_id, |entry| crate::session_unload::UnloadEntry {
                    open: entry.close.state == crate::session_registry::RpcSessionState::Open,
                    session: None,
                })
                .ok_or_else(|| crate::rpc_types::RPC_ERROR_UNKNOWN_SESSION.to_owned());
        }
        let pending_requests = self
            .release
            .core
            .bindings
            .lock()
            .await
            .get(session_id)
            .map(|binding| binding.pending_requests());
        let mut registry = self.release.core.registry.lock().await;
        let entry = registry
            .get_for_command(session_id, "unload_session", now)
            .map_err(|error| error.code)?;
        let session = entry.runtime.as_ref().map(|runtime| {
            std::sync::Arc::new(
                crate::session_release_adapter::AgentSessionRelease::with_pending_requests(
                    runtime.session().clone(),
                    pending_requests,
                ),
            ) as std::sync::Arc<dyn crate::session_unload::UnloadableSession>
        });
        Ok(crate::session_unload::UnloadEntry {
            open: entry.close.state == crate::session_registry::RpcSessionState::Open,
            session,
        })
    }
    fn other_requests(&self, session_id: &str) -> usize {
        crate::session_release::SessionReleasePort::other_requests(&self.release, session_id)
    }
    fn other_attachments(&self, session_id: &str) -> u64 {
        crate::session_release::SessionReleasePort::other_attachments(&self.release, session_id)
    }
    async fn open_child_session_count(&self, durable_session_id: &str) -> usize {
        let rows = match &self.release.core.workers {
            Some(workers) => workers.list_sessions(true),
            None => self.release.core.registry.lock().await.list_sessions(true),
        };
        open_child_session_count(&rows, durable_session_id)
    }
    async fn open_child_sessions(&self, durable_session_id: &str) -> Vec<String> {
        let rows = match &self.release.core.workers {
            Some(workers) => workers.list_sessions(true),
            None => self.release.core.registry.lock().await.list_sessions(true),
        };
        open_child_session_ids(&rows, durable_session_id)
    }
    async fn tear_down(&self, session_id: &str, session_path: &str) -> bool {
        self.release
            .core
            .tear_down_unloaded(session_id, session_path)
            .await
    }
}
/// The session commands that replace the live session in place (senpi `SessionRuntime` new/switch/fork/import).
fn replaces_session(command: &serde_json::Value) -> bool {
    matches!(
        command["type"].as_str(),
        Some("new_session" | "switch_session" | "fork" | "clone" | "import_jsonl")
    )
}
/// The file a routed `switch_session` reserved (senpi#6495). Dropped once the command and the sync after it are done,
/// on every way out of them, it gives the reservation back unless the switch left the entry on that file.
struct SwitchTarget {
    registry: std::sync::Arc<tokio::sync::Mutex<crate::session_registry::RpcSessionRegistry>>,
    handle: String,
    key: String,
}
impl Drop for SwitchTarget {
    fn drop(&mut self) {
        let (handle, key) = (
            std::mem::take(&mut self.handle),
            std::mem::take(&mut self.key),
        );
        crate::session_registry::when_unlocked(
            std::sync::Arc::clone(&self.registry),
            move |registry| registry.give_back_switch_target(&handle, &key),
        );
    }
}
/// A worker session's live launch choices, from its last snapshot (senpi#7380 `liveChoices`).
fn worker_live_choices(
    entry: &crate::worker_session_registry::WorkerSessionEntry,
) -> Option<crate::host_handover_parked_open::LiveLaunchChoices> {
    entry.worker.snapshot().map(|snapshot| {
        crate::host_handover_parked_open::LiveLaunchChoices::from_state(
            &snapshot.state,
            entry.profile.runtime.permission_preset.clone(),
        )
    })
}
/// Whether a park would write a record lacking a launch choice the live session could not supply (senpi#7380).
fn incomplete_park_record(
    record: Option<&crate::host_handover_parked::HandoverParkedEntry>,
) -> bool {
    record.is_some_and(|record| {
        !crate::host_handover_parked_open::missing_launch_choices(record).is_empty()
    })
}
/// How many listed sessions other than `durable_session_id` itself name it as parent or root, rows with no
/// session id included (the `children_live` refusal's count, senpi#7480 review LOW 7).
fn open_child_session_count(rows: &[serde_json::Value], durable_session_id: &str) -> usize {
    rows.iter()
        .filter(|row| {
            row["durableSessionId"] != durable_session_id
                && (row["context"]["parent_session_id"] == durable_session_id
                    || row["context"]["root_session_id"] == durable_session_id)
        })
        .count()
}
/// The routing ids of the listed sessions other than `durable_session_id` itself whose context names it as parent
/// or root (senpi#7480 `openChildSessions`).
fn open_child_session_ids(rows: &[serde_json::Value], durable_session_id: &str) -> Vec<String> {
    rows.iter()
        .filter(|row| {
            row["durableSessionId"] != durable_session_id
                && (row["context"]["parent_session_id"] == durable_session_id
                    || row["context"]["root_session_id"] == durable_session_id)
        })
        .filter_map(|row| row["sessionId"].as_str().map(str::to_owned))
        .collect()
}
tokio::task_local! {pub(crate) static CURRENT_CONNECTION:Option<String>;}
// Whether the connection dispatching this command declared `interactive_user` or `person_inputs` and so its
// queued input is a person's (senpi#7985).
tokio::task_local! {pub(crate) static CURRENT_PERSON_INPUT: bool;}
/// The presenter control endpoint's view of this host's writer (senpi `SessionEventWriter` presenter getters).
#[cfg(unix)]
struct PresenterWriter {
    presenters: std::sync::Arc<crate::session_event_writer::SessionMcpPresenters>,
    fanout: std::sync::Arc<std::sync::Mutex<crate::session_event_fanout::SessionEventFanout>>,
}
#[cfg(unix)]
impl crate::mcp_presenter_control::McpPresenterWriter for PresenterWriter {
    fn mcp_form_binding(
        &self,
        session_id: &str,
    ) -> Option<std::sync::Arc<crate::mcp_form_types::McpFormBinding>> {
        self.presenters.binding(session_id)
    }
    fn find_mcp_presenter_connection(
        &self,
        nonce: &str,
    ) -> Option<crate::mcp_presenter_authority::McpPresenterConnection> {
        self.presenters.find_connection(nonce)
    }
    fn connection_capabilities(&self, connection_id: &str) -> Option<Vec<String>> {
        self.fanout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .targets
            .capabilities(connection_id)
            .map(<[String]>::to_vec)
    }
}
#[cfg(unix)]
mod tempfile_dir {
    /// senpi `mkdtemp(join(tmpdir(), "senpi-presenter-"))`, removed with the host.
    pub struct PresenterDir {
        pub path: std::path::PathBuf,
    }
    impl PresenterDir {
        pub fn create() -> Option<Self> {
            let path =
                std::env::temp_dir().join(format!("senpi-presenter-{}", uuid::Uuid::new_v4()));
            crate::host_daemon_paths::create_private_directory(&path).ok()?;
            Some(Self { path })
        }
    }
    impl Drop for PresenterDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}
/// Writes one `mcp_form_reply` raw to the sender's control lane; a failed write detaches its presenter (senpi
/// `handleMcpForm`). A stdio host (no connection) answers on its default writer.
fn write_presenter_reply(
    fanout: &std::sync::Weak<std::sync::Mutex<crate::session_event_fanout::SessionEventFanout>>,
    writer: &crate::session_event_writer::SessionWriterActor,
    presenters: &std::sync::Weak<crate::session_event_writer::SessionMcpPresenters>,
    connection: Option<&str>,
    reply: &serde_json::Value,
) {
    let Some(connection) = connection else {
        let _ = writer.enqueue("", reply.clone());
        return;
    };
    let written = fanout.upgrade().is_some_and(|fanout| {
        fanout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .enqueue_raw(connection, reply)
    });
    if !written && let Some(presenters) = presenters.upgrade() {
        presenters.reply_failed(connection);
    }
}
/// Routes one session record (senpi `SessionEventWriter.enqueue`): responses, bash updates and
/// blocking UI requests go to their requester only; content goes to the connections attached to
/// the session and is remembered for late joiners; lifecycle records follow their visibility
/// rule. With no registered connection the record takes the shared stdio lane.
fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Which requests in flight already had an answer taken for writing, so the host does not give a request a second
/// answer when its handler then fails (senpi#6545 `AnsweredRequests`).
#[derive(Default)]
pub(crate) struct AnsweredRequests {
    watching: std::sync::Mutex<Vec<(String, String, bool)>>,
}
struct AnsweredWatch<'a> {
    ledger: &'a AnsweredRequests,
    connection: String,
    id: String,
}
impl AnsweredRequests {
    /// Watches one request; a request sent without an id is owed no answer and is not watched.
    fn watch(&self, connection: Option<&str>, id: Option<&str>) -> Option<AnsweredWatch<'_>> {
        let id = id?;
        let connection = connection.unwrap_or_default().to_owned();
        lock(&self.watching).push((connection.clone(), id.to_owned(), false));
        Some(AnsweredWatch {
            ledger: self,
            connection,
            id: id.to_owned(),
        })
    }
    /// Whether the watched request already took an answer (asked by the one place that answers a throw).
    #[cfg(test)]
    fn answered(&self, watch: &AnsweredWatch<'_>) -> bool {
        lock(&self.watching)
            .iter()
            .any(|(connection, id, answered)| {
                connection == &watch.connection && id == &watch.id && *answered
            })
    }
    /// Claims `connection`'s answer slot for `id` in the same lock acquisition that checks it: the one place
    /// that answers a throw takes the slot atomically, so a handler answer racing the failure answer cannot both
    /// be written. `false` when the slot was already taken.
    fn claim_answer(&self, connection: Option<&str>, id: &str) -> bool {
        let connection = connection.unwrap_or_default();
        let mut watching = lock(&self.watching);
        for (watched, watched_id, answered) in watching.iter_mut() {
            if watched.as_str() == connection && watched_id == id {
                if *answered {
                    return false;
                }
                *answered = true;
                return true;
            }
        }
        // No watch is live for this id (the caller is outside `handle`'s watch span): nothing was taken, and the
        // failure answer is the only one, so claim it outright.
        true
    }
    /// `connection` took a `type:"response"` value under `id` for writing.
    fn taken(&self, connection: Option<&str>, id: Option<&str>) {
        let Some(id) = id.filter(|id| !id.is_empty()) else {
            return;
        };
        let connection = connection.map(str::to_owned);
        let mut watching = lock(&self.watching);
        for (watched, watched_id, answered) in watching.iter_mut() {
            if Some(watched.as_str()) == connection.as_deref().or(Some("")) && watched_id == id {
                *answered = true;
            }
        }
    }
}
impl Drop for AnsweredWatch<'_> {
    fn drop(&mut self) {
        lock(&self.ledger.watching)
            .retain(|(connection, id, _)| !(connection == &self.connection && id == &self.id));
    }
}

/// Whether `route_session_record` delivers `record` to its owner alone: a `response` or
/// `bash_execution_update`, or an `extension_ui_request` of one of the claimable methods; every other
/// record (a live `extension_event` included) keeps the untargeted, capability-filtered broadcast.
fn session_record_targeted(record: &serde_json::Value) -> bool {
    matches!(
        record["type"].as_str(),
        Some("response" | "bash_execution_update")
    ) || (record["type"] == "extension_ui_request"
        && matches!(
            record["method"].as_str(),
            Some("select" | "confirm" | "input" | "editor")
        ))
}
fn route_session_record(
    fanout: &std::sync::Mutex<crate::session_event_fanout::SessionEventFanout>,
    writer: &crate::session_event_writer::SessionWriterActor,
    session_id: &str,
    owner: Option<&str>,
    mut record: serde_json::Value,
) {
    // Every copy, socket or stdio, is stamped where the host enqueues it (senpi `observeLifecycleDelivery`).
    crate::lifecycle_delivery::observe_lifecycle_delivery(&mut record);
    let targeted = session_record_targeted(&record);
    let delivered = fanout
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .deliver_owned(session_id, owner, targeted, record);
    match delivered {
        Ok(stdio) => {
            for record in stdio {
                if let Err(error) = writer.enqueue(session_id, record) {
                    eprintln!("senpi rpc session {session_id} output failed: {error}");
                }
            }
        }
        Err(error) => eprintln!("senpi rpc session {session_id} output failed: {error}"),
    }
}
#[cfg(test)]
mod handoff_tests {
    use super::*;
    /// senpi#7212: through `route_session_record`, a live `extension_event` stays an untargeted,
    /// capability-filtered broadcast: it reaches every attached connection of the session.
    #[tokio::test]
    async fn route_session_record_broadcasts_a_live_extension_event_to_every_attached_connection() {
        let core = idle_core();
        let mut owner = peer(&core, "owner");
        let mut other = peer(&core, "other");
        for connection in ["owner", "other"] {
            core.fanout
                .lock()
                .unwrap()
                .attach(connection, "s", 0.)
                .unwrap();
        }
        route_session_record(
            &core.fanout,
            &core.default_writer,
            "s",
            None,
            serde_json::json!({"type":"extension_event","name":"omo.memory.updated","data":{"n":1}}),
        );
        assert_eq!(next(&mut owner).await["name"], "omo.memory.updated");
        assert_eq!(
            next(&mut other).await["name"],
            "omo.memory.updated",
            "a live extension_event still broadcasts to every attached connection"
        );
    }
    #[test]
    fn presenter_pipe_paths_are_private_random_pipe_names() {
        let first = presenter_pipe_path();
        assert!(first.starts_with(r"\\.\pipe\senpi-presenter-"));
        assert_eq!(first.len(), r"\\.\pipe\senpi-presenter-".len() + 36);
        assert_ne!(first, presenter_pipe_path());
        assert!(!first.contains(crate::protocol_identity::host_instance_id()));
    }
    fn idle_core() -> std::sync::Arc<HostCore> {
        idle_core_in(std::path::PathBuf::from("/tmp"))
    }
    fn idle_core_in(agent_dir: std::path::PathBuf) -> std::sync::Arc<HostCore> {
        let create_runtime: HostRuntimeFactory = std::sync::Arc::new(
            |_profile: crate::session_registry::RpcSessionLaunchProfile| -> std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = Result<
                                maho_core::agent_session_runtime::AgentSessionRuntime,
                                String,
                            >,
                        > + Send,
                >,
            > {
                Box::pin(async { Err("this host opens no session in this test".to_owned()) })
            },
        );
        let writer = std::sync::Arc::new(crate::session_event_writer::SessionWriterActor::new(
            tokio::io::sink(),
        ));
        std::sync::Arc::new(HostCore::new(
            HostCoreOptions {
                agent_dir,
                cwd: "/tmp".to_owned(),
                create_runtime,
                capabilities: vec![
                    crate::custom_capability::EXTENSION_EVENTS_CAPABILITY.to_owned(),
                ],
                close_grace_ms: 10_000,
                on_telemetry_containment_lost: None,
            },
            writer,
        ))
    }
    /// A host that admits handoffs, still answering its own public socket with no session, and the drains it starts.
    fn admitting_core() -> (
        std::sync::Arc<HostCore>,
        tokio::sync::mpsc::UnboundedReceiver<crate::host_handoff_admission::AdmittedDrain>,
    ) {
        let core = idle_core();
        let (drains_tx, drains) = tokio::sync::mpsc::unbounded_channel();
        core.enable_handoff_admission(crate::host_handoff_admission::HandoffAdmissionHooks {
            engine: maho_core::engine_build_identity::engine_identity_of(
                "2026.12.20",
                [2026.0, 12.0, 20.0, 0.0, 0.0],
            ),
            drain: Box::new(move |admitted| {
                let _ = drains_tx.send(admitted);
            }),
            log: Box::new(|_| {}),
            consent: Box::new(|_| false),
            public_owner: Box::new(|| {
                Box::pin(async {
                    Some((
                        crate::host_public_owner::PublicSocketOwner {
                            instance_id: None,
                            engine: None,
                        },
                        true,
                    ))
                })
            }),
            session_count: Box::new(|| Box::pin(async { 0 })),
            now: None,
        });
        (core, drains)
    }
    async fn ask(
        core: &std::sync::Arc<HostCore>,
        client: &mut tokio::io::BufReader<tokio::io::DuplexStream>,
        connection: &str,
        command: serde_json::Value,
    ) -> serde_json::Value {
        core.handle(Some(connection), &command.to_string())
            .await
            .unwrap();
        reply_to(client, command["id"].as_str().unwrap()).await
    }
    fn admit_handoff() -> serde_json::Value {
        serde_json::json!({"id":"a","type":"admit_handoff","successor_engine":{"text":"2026.12.21","ordinal":[2026,12,21,0,0]}})
    }
    // senpi#7044: the handshake over the wire. The grant drains for the connection it was issued on, once.
    #[tokio::test]
    async fn an_admitted_handoff_drains_only_for_the_connection_that_asked() {
        let (core, mut drains) = admitting_core();
        let mut owner = peer(&core, "owner");
        let mut other = peer(&core, "other");
        let granted = ask(&core, &mut owner, "owner", admit_handoff()).await;
        assert_eq!(granted["data"]["admitted"], true, "{granted}");
        let drain = serde_json::json!({"id":"d","type":"drain_for_handoff","admission_id":granted["data"]["admission_id"]});

        let refused = ask(&core, &mut other, "other", drain.clone()).await;
        assert_eq!(refused["success"], true, "{refused}");
        assert_eq!(refused["data"]["refused"], "unknown_admission");
        assert!(drains.try_recv().is_err(), "a refused drain starts nothing");

        let draining = ask(&core, &mut owner, "owner", drain.clone()).await;
        assert_eq!(draining["data"]["draining"], true, "{draining}");
        assert_eq!(
            drains.try_recv().unwrap().id,
            granted["data"]["admission_id"].as_str().unwrap()
        );
        let replayed = ask(&core, &mut owner, "owner", drain).await;
        assert_eq!(replayed["data"]["refused"], "unknown_admission");
        assert!(drains.try_recv().is_err());
    }
    #[tokio::test]
    async fn a_connection_that_ends_takes_its_handoff_grant_with_it() {
        let (core, mut drains) = admitting_core();
        let mut client = peer(&core, "c");
        let granted = ask(&core, &mut client, "c", admit_handoff()).await;
        core.release_connection("c").await;

        let mut client = peer(&core, "c");
        let refused = ask(
            &core,
            &mut client,
            "c",
            serde_json::json!({"id":"d","type":"drain_for_handoff","admission_id":granted["data"]["admission_id"]}),
        )
        .await;
        assert_eq!(refused["data"]["refused"], "unknown_admission", "{refused}");
        assert!(drains.try_recv().is_err());
    }
    #[tokio::test]
    async fn a_host_without_admission_hooks_refuses_both_handoff_records() {
        let core = idle_core();
        let mut client = peer(&core, "c");
        for command in [
            admit_handoff(),
            serde_json::json!({"id":"d","type":"drain_for_handoff","admission_id":"x"}),
        ] {
            let refused = ask(&core, &mut client, "c", command).await;
            assert_eq!(refused["success"], true, "{refused}");
            assert_eq!(refused["data"]["refused"], "handoff_unsupported");
        }
    }
    #[derive(Clone, Copy)]
    enum AnswererDeparture {
        Socket,
        Attachment,
        LockedBinding,
        AnotherAnswerer,
        UnownedSocket,
    }

    async fn assert_answerer_departure_settles_prompt(departure: AnswererDeparture) {
        use maho_ext_api::ExtensionUi;

        let directory = tempfile::tempdir().expect("temporary session");
        let core = idle_core_in(directory.path().to_owned());
        let session = crate::structured_session_records::tests::session_of(
            maho_agent::Agent::new(maho_agent::AgentOptions {
                stream_fn: Some(std::sync::Arc::new(|_, _, _| {
                    maho_ai::types::AssistantMessageEventStream::assistant()
                })),
                ..Default::default()
            }),
            None,
            directory.path(),
        );
        let (requests, mut received) = tokio::sync::mpsc::unbounded_channel();
        let binding = std::sync::Arc::new(
            crate::session_binding::create_rpc_session_binding(
                "rpc-1".into(),
                session,
                std::sync::Arc::new(move |record| {
                    if record["type"] == "extension_ui_request" && record["method"] == "confirm" {
                        requests.send(()).expect("request receiver");
                    }
                }),
                Vec::new(),
                None,
                None,
            )
            .await,
        );
        core.bindings
            .lock()
            .await
            .insert("rpc-1".into(), binding.clone());
        let _socket = peer(&core, "owner");
        core.fanout
            .lock()
            .expect("fanout")
            .attach("owner", "rpc-1", 0.0)
            .expect("attach socket");
        if !matches!(departure, AnswererDeparture::UnownedSocket) {
            core.attachments
                .lock()
                .expect("attachments")
                .attach("owner", "rpc-1");
        }
        let key = core
            .answerers
            .open("rpc-1", Some("owner"), true)
            .expect("answer key");
        let _other_socket = if matches!(departure, AnswererDeparture::AnotherAnswerer) {
            let socket = peer(&core, "other");
            core.fanout
                .lock()
                .expect("fanout")
                .attach("other", "rpc-1", 0.0)
                .expect("attach other socket");
            core.attachments
                .lock()
                .expect("attachments")
                .attach("other", "rpc-1");
            assert!(
                core.answerers
                    .present("rpc-1", Some("other"), Some(&key), true)
            );
            Some(socket)
        } else {
            None
        };
        core.sync_answerer_presence("rpc-1");
        let ui = binding.ui().clone();
        assert_eq!(ui.answerer(), None);
        let confirmation = ui.confirm(
            "approval",
            "continue",
            maho_ext_api::ExtensionUiDialogOptions::default(),
        );
        tokio::pin!(confirmation);
        assert!(futures::poll!(confirmation.as_mut()).is_pending());
        tokio::time::timeout(std::time::Duration::from_secs(1), received.recv())
            .await
            .expect("confirm request")
            .expect("request event");
        match departure {
            AnswererDeparture::Socket => core.unregister_connection("owner"),
            AnswererDeparture::Attachment => {
                core.release_owner_attachment("owner", "rpc-1").await;
            }
            AnswererDeparture::LockedBinding => {
                let _bindings = core.bindings.lock().await;
                core.unregister_connection("owner");
            }
            AnswererDeparture::AnotherAnswerer => core.unregister_connection("owner"),
            AnswererDeparture::UnownedSocket => core.unregister_connection("owner"),
        }
        if matches!(departure, AnswererDeparture::AnotherAnswerer) {
            tokio::time::advance(std::time::Duration::from_millis(
                crate::answerer_presence::ANSWERER_GRACE_MS,
            ))
            .await;
            assert_eq!(ui.answerer(), None);
            assert!(futures::poll!(confirmation.as_mut()).is_pending());
            binding.cancel_pending_extension_ui_requests();
        }
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(2 * crate::answerer_presence::ANSWERER_GRACE_MS),
            confirmation,
        )
        .await
        .expect("unanswerable prompt settles");
        assert!(!result);
        if !matches!(departure, AnswererDeparture::AnotherAnswerer) {
            assert_eq!(ui.answerer(), Some("absent"));
        }
        binding.dispose().await;
    }

    #[tokio::test(start_paused = true)]
    async fn disconnected_answerer_settles_a_pending_prompt() {
        assert_answerer_departure_settles_prompt(AnswererDeparture::Socket).await;
    }

    #[tokio::test(start_paused = true)]
    async fn detached_answerer_settles_a_pending_prompt() {
        assert_answerer_departure_settles_prompt(AnswererDeparture::Attachment).await;
    }

    #[tokio::test(start_paused = true)]
    async fn disconnected_answerer_sync_waits_for_a_busy_binding_store() {
        assert_answerer_departure_settles_prompt(AnswererDeparture::LockedBinding).await;
    }

    #[tokio::test(start_paused = true)]
    async fn disconnect_keeps_the_prompt_when_another_answerer_remains() {
        assert_answerer_departure_settles_prompt(AnswererDeparture::AnotherAnswerer).await;
    }

    #[tokio::test(start_paused = true)]
    async fn disconnect_syncs_a_designated_answerer_before_ownership_is_recorded() {
        assert_answerer_departure_settles_prompt(AnswererDeparture::UnownedSocket).await;
    }

    /// The host advertises `move_session`, so the command reaches `session_move_commands` instead of the typed
    /// parse that answered `Unknown command: move_session`.
    #[tokio::test]
    async fn move_session_is_answered_by_the_move_transaction() {
        use tokio::io::AsyncBufReadExt;
        let agent_dir = tempfile::tempdir().unwrap();
        let core = idle_core_in(agent_dir.path().to_owned());
        let (write, read) = tokio::io::duplex(1 << 16);
        core.register_connection(
            "c",
            crate::socket_event_fanout::SocketEventSinkActor::new(
                write,
                crate::socket_event_fanout::DEFAULT_QUEUE_BYTES,
                crate::socket_event_fanout::DEFAULT_STALL_MS,
                std::sync::Arc::clone(&core.blocked),
                |_| {},
            ),
        );
        let mut lines = tokio::io::BufReader::new(read).lines();
        let mut ask = async |command: serde_json::Value| -> serde_json::Value {
            core.handle(Some("c"), &command.to_string()).await.unwrap();
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap()
        };
        let prepared =
            ask(serde_json::json!({"type":"move_session","id":"a","op":"prepare","moveId":"m1"}))
                .await;
        assert_eq!(prepared["id"], "a");
        assert_eq!(prepared["command"], "move_session");
        assert_eq!(prepared["success"], true);
        assert_eq!(prepared["data"]["state"], "ready");
        let refused = ask(serde_json::json!({"type":"move_session","id":"b","op":"export","moveId":"bad id","sessionPath":"/s","target":"t"})).await;
        assert_eq!(refused["success"], false);
        assert_eq!(refused["errorCode"], "invalid_move_request");
    }
    #[tokio::test]
    async fn handoff_is_advertised_only_after_its_handler_is_installed() {
        let core = idle_core();
        assert!(
            !core
                .advertised_capabilities()
                .iter()
                .any(|capability| capability == crate::host_decision::HANDOFF_ADMISSION_CAPABILITY)
        );
        core.enable_handoff();
        assert!(
            core.advertised_capabilities()
                .iter()
                .any(|capability| capability == crate::host_decision::HANDOFF_ADMISSION_CAPABILITY)
        );
        assert!(!core.advertised_capabilities().iter().any(|capability|capability==crate::host_decision::GENERATION_HANDOFF_CAPABILITY));
    }
    /// senpi `HostCoreGate.answered`: shutdown waits for a `begin_handover` still being answered, and settles at once
    /// when none is.
    #[tokio::test]
    async fn handover_answered_waits_for_an_answer_in_flight() {
        let core = idle_core();
        core.handover_answered().await;
        let answering = HandoverAnswering::new(&core);
        let mut waiting = Box::pin(core.handover_answered());
        assert!(futures::poll!(waiting.as_mut()).is_pending());
        drop(answering);
        waiting.await;
    }
    // senpi#6819: a conditional drain of this generation is judged by the host itself: an idle one drains, a generation
    // it is not refuses unknown_owner, and a refused drain leaves admission untouched (nothing drains).
    #[tokio::test]
    async fn a_conditional_drain_judges_this_generation_itself() {
        use tokio::io::AsyncBufReadExt;
        let core = idle_core();
        let (write, read) = tokio::io::duplex(1 << 16);
        core.register_connection(
            "c",
            crate::socket_event_fanout::SocketEventSinkActor::new(
                write,
                crate::socket_event_fanout::DEFAULT_QUEUE_BYTES,
                crate::socket_event_fanout::DEFAULT_STALL_MS,
                std::sync::Arc::clone(&core.blocked),
                |_| {},
            ),
        );
        let mut lines = tokio::io::BufReader::new(read).lines();
        let own = crate::protocol_identity::host_instance_id().to_owned();
        let ask = |instance_id: &str| {
            serde_json::json!({"type":"drain_if_idle","id":"d","instanceId":instance_id})
                .to_string()
        };
        core.handle(Some("c"), &ask("someone-else")).await.unwrap();
        let refused: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(refused["data"]["reason"], "unknown_owner");
        assert!(!core.is_draining());
        assert!(
            !core
                .drain
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .exit_requested(),
            "a refused drain sweeps nothing"
        );
        core.handle(Some("c"), &ask(&own)).await.unwrap();
        let drained: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(drained["command"], "drain_if_idle");
        assert_eq!(drained["data"]["action"], "drained");
        assert!(core.is_draining());
        // Closing admission alone also makes the host draining; the drain itself ran when its sweep found the empty
        // host and asked it to leave (`handle` returns only after `begin_drain`'s sweep).
        assert!(
            core.drain
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .exit_requested(),
            "the drain a drained answer promises must have swept the host"
        );
    }
    #[tokio::test]
    async fn begin_handover_reaches_the_gate_and_a_foreign_agent_dir_is_refused() {
        use tokio::io::AsyncBufReadExt;
        let core = idle_core();
        let (write, read) = tokio::io::duplex(1 << 16);
        core.register_connection(
            "c",
            crate::socket_event_fanout::SocketEventSinkActor::new(
                write,
                crate::socket_event_fanout::DEFAULT_QUEUE_BYTES,
                crate::socket_event_fanout::DEFAULT_STALL_MS,
                std::sync::Arc::clone(&core.blocked),
                |_| {},
            ),
        );
        let mut lines = tokio::io::BufReader::new(read).lines();
        let request = |agent_dir: &str| {
            serde_json::json!({"type":"begin_handover","id":"h","operation_id":"op","if_instance_id":"i","if_generation":0,"target_runtime_build_id":"sha256:t","launch":{"command":"x","args":[]},"host_args":[],"env":{},"agent_dir":agent_dir}).to_string()
        };
        // Without the gate the request is refused as unsupported.
        core.handle(Some("c"), &request("/tmp")).await.unwrap();
        let answer: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(answer["data"]["refused"], "handover_unsupported");
        assert!(
            !core
                .advertised_capabilities()
                .iter()
                .any(|capability| capability
                    == crate::host_handover_request::RUNTIME_IDENTITY_HANDOVER_CAPABILITY)
        );
        let temp = tempfile::tempdir().unwrap();
        let ours = temp.path().join("ours");
        let theirs = temp.path().join("theirs");
        std::fs::create_dir_all(&ours).unwrap();
        std::fs::create_dir_all(&theirs).unwrap();
        core.enable_idle_handover(
            crate::host_handover_wire::HostEndpoint {
                agent_dir: ours,
                socket: temp.path().join("s.sock").to_string_lossy().into_owned(),
            },
            "sha256:loaded".into(),
        );
        assert!(
            core.advertised_capabilities()
                .iter()
                .any(|capability| capability
                    == crate::host_handover_request::RUNTIME_IDENTITY_HANDOVER_CAPABILITY)
        );
        core.handle(Some("c"), &request(&theirs.to_string_lossy()))
            .await
            .unwrap();
        let answer: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(answer["id"], "h");
        assert_eq!(answer["success"], true);
        assert_eq!(answer["data"]["refused"], "foreign_agent_dir");
        assert!(core.handover.get().unwrap().handover.view().is_none());
    }
    type ClientLines = tokio::io::Lines<tokio::io::BufReader<tokio::io::DuplexStream>>;
    fn connect(core: &std::sync::Arc<HostCore>, id: &str) -> ClientLines {
        use tokio::io::AsyncBufReadExt;
        let (write, read) = tokio::io::duplex(1 << 16);
        core.register_connection(
            id,
            crate::socket_event_fanout::SocketEventSinkActor::new(
                write,
                crate::socket_event_fanout::DEFAULT_QUEUE_BYTES,
                crate::socket_event_fanout::DEFAULT_STALL_MS,
                std::sync::Arc::clone(&core.blocked),
                |_| {},
            ),
        );
        tokio::io::BufReader::new(read).lines()
    }
    async fn declare(core: &std::sync::Arc<HostCore>, connection: &str, fields: serde_json::Value) {
        let mut command = serde_json::json!({"type":"set_client_info","width":80});
        for (key, value) in fields.as_object().into_iter().flatten() {
            command[key] = value.clone();
        }
        core.handle(Some(connection), &command.to_string())
            .await
            .expect("set_client_info");
    }
    fn attach(core: &std::sync::Arc<HostCore>, connection: &str, session: &str) {
        core.fanout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .targets
            .attach(connection, session);
    }
    /// The clients other than `caller` that `release_session` and `unload_session` would find attached.
    fn others(core: &std::sync::Arc<HostCore>, caller: &str, session: &str) -> (u64, u64) {
        use crate::session_release::SessionReleasePort;
        use crate::session_unload::SessionUnloadPort;
        let release = HostReleasePort {
            core,
            connection: Some(caller),
        };
        let released = release.other_attachments(session);
        let unload = HostUnloadPort { release };
        (released, unload.other_attachments(session))
    }
    fn named(core: &std::sync::Arc<HostCore>, connection: &str) -> Option<String> {
        core.client_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(connection)
            .cloned()
    }
    async fn line_containing(lines: &mut ClientLines, needle: &str) -> String {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(line) = lines.next_line().await.expect("read") {
                if line.contains(needle) {
                    return line;
                }
            }
            panic!("the connection closed before a line named {needle}")
        })
        .await
        .unwrap_or_else(|_| panic!("no line named {needle} arrived"))
    }
    // senpi#6443: holds are counted per client, so one client's second connection is not another client's hold.
    #[tokio::test]
    async fn connections_that_declared_one_client_are_not_each_others_other_attachments() {
        let core = idle_core();
        let _lines = ["c1", "c2", "c3"].map(|id| connect(&core, id));
        for id in ["c1", "c2", "c3"] {
            attach(&core, id, "s1");
        }
        assert_eq!(others(&core, "c1", "s1"), (2, 2));
        declare(&core, "c1", serde_json::json!({"client_id": "app"})).await;
        declare(&core, "c2", serde_json::json!({"client_id": "app"})).await;
        assert_eq!(others(&core, "c1", "s1"), (1, 1));
        assert_eq!(others(&core, "c2", "s1"), (1, 1));
        assert_eq!(others(&core, "c3", "s1"), (2, 2));
        // A later declaration that names no client keeps the name this connection declared.
        declare(&core, "c1", serde_json::json!({})).await;
        assert_eq!(named(&core, "c1").as_deref(), Some("app"));
        assert_eq!(others(&core, "c1", "s1"), (1, 1));
    }

    // senpi#8900 (f53c692dc0) second holders case through the real host wiring. conn-a opens and holds the hosted
    // session; conn-b is a different connection that never attached and asks to export it. The refusal counts
    // conn-b's own attachments as `self: 0` and conn-a's hold as `other: 1`, and names the hosted session id
    // (95b9b33831). The hold is seeded with the real registry admission (one non-speculative attachment, path
    // reserved) and the real fanout attach; the move_session message then runs list_rows -> other_attachments ->
    // HostedOpenSession -> move_session and is answered on conn-b's own lines.
    #[tokio::test]
    async fn another_connections_hold_counts_as_other_in_the_move_session_open_here_refusal() {
        let temp = tempfile::tempdir().unwrap();
        // Admission and the export arm both canonicalize the session path, so the held file must really exist.
        let session_file = temp.path().join("held-session.jsonl");
        std::fs::write(
            &session_file,
            format!(
                "{}\n",
                serde_json::json!({"type": "session", "id": "held-sid", "cwd": temp.path().to_string_lossy()})
            ),
        )
        .unwrap();
        let session_path = std::fs::canonicalize(&session_file)
            .unwrap()
            .to_string_lossy()
            .into_owned();

        let core = idle_core_in(temp.path().to_owned());
        // conn-a opens/holds the session; conn-b is the asking connection and never attaches.
        let _lines_a = connect(&core, "conn-a");
        let mut lines_b = connect(&core, "conn-b");

        let handle = {
            let mut registry = core.registry.lock().await;
            let mut profile = crate::session_registry::RpcSessionLaunchProfile::default();
            profile.runtime.cwd = temp.path().to_string_lossy().into_owned();
            profile.session_path = Some(session_path.clone());
            let admission = registry
                .admit_open(profile, true, 0.)
                .expect("admit_open creates a hosted row");
            let crate::session_registry::OpenAdmission::Create(handle) = admission else {
                panic!(
                    "admit_open attached to an in-flight or existing row instead of creating one"
                );
            };
            handle
        };
        // conn-a's fanout attachment is what `other_attachments` counts. Admission already recorded the row's single
        // registry attachment, so the low-level fanout attach keeps fanout and the attachment total consistent rather
        // than incrementing the registry count a second time.
        attach(&core, "conn-a", handle.as_str());

        let command = serde_json::json!({
            "type": "move_session",
            "id": "mv-other-hold",
            "op": "export",
            "sessionPath": session_path,
            "moveId": "m-1",
            "target": "device-b",
        });
        core.handle(Some("conn-b"), &command.to_string())
            .await
            .expect("move_session is handled");

        let line = line_containing(&mut lines_b, "session_open_here").await;
        let response: serde_json::Value =
            serde_json::from_str(&line).expect("the move_session answer is JSON");

        assert_eq!(response["id"], "mv-other-hold");
        assert_eq!(response["command"], "move_session");
        assert_eq!(response["success"], false);
        assert_eq!(response["error"], "session_open_here");
        assert_eq!(response["errorData"]["holders"]["self"], 0);
        assert_eq!(response["errorData"]["holders"]["other"], 1);
        assert_eq!(response["errorData"]["sessionId"], handle.as_str());
    }

    // An in-flight Opening session has attachments=1 in the registry before any fanout attach lands;
    // another connection asking to export it must see self=0, other=1 rather than claiming ownership.
    #[tokio::test]
    async fn an_opening_session_without_fanout_attach_counts_as_other_in_move_session_export() {
        let temp = tempfile::tempdir().unwrap();
        let session_file = temp.path().join("opening-session.jsonl");
        std::fs::write(
            &session_file,
            format!(
                "{}\n",
                serde_json::json!({"type": "session", "id": "opening-sid", "cwd": temp.path().to_string_lossy()})
            ),
        )
        .unwrap();
        let session_path = std::fs::canonicalize(&session_file)
            .unwrap()
            .to_string_lossy()
            .into_owned();

        let core = idle_core_in(temp.path().to_owned());
        let mut lines_b = connect(&core, "conn-b");

        let handle = {
            let mut registry = core.registry.lock().await;
            let mut profile = crate::session_registry::RpcSessionLaunchProfile::default();
            profile.runtime.cwd = temp.path().to_string_lossy().into_owned();
            profile.session_path = Some(session_path.clone());
            let crate::session_registry::OpenAdmission::Create(handle) = registry
                .admit_open(profile, true, 0.)
                .expect("admit_open creates an Opening row")
            else {
                panic!("expected Opening row");
            };
            handle
        };

        let command = serde_json::json!({
            "type": "move_session",
            "id": "mv-opening-hold",
            "op": "export",
            "sessionPath": session_path,
            "moveId": "m-open",
            "target": "device-b",
        });
        core.handle(Some("conn-b"), &command.to_string())
            .await
            .expect("move_session is handled");

        let line = line_containing(&mut lines_b, "session_open_here").await;
        let response: serde_json::Value =
            serde_json::from_str(&line).expect("the move_session answer is JSON");
        assert_eq!(response["success"], false);
        assert_eq!(response["error"], "session_open_here");
        assert_eq!(response["errorData"]["holders"]["self"], 0);
        assert_eq!(response["errorData"]["holders"]["other"], 1);
        assert_eq!(response["errorData"]["sessionId"], handle.as_str());
    }

    #[tokio::test]
    async fn a_declaration_the_host_refused_names_no_client() {
        let core = idle_core();
        let mut lines = connect(&core, "c1");
        let role = serde_json::json!({"capabilities": [crate::custom_capability::INTERACTIVE_USER_CAPABILITY]});
        declare(&core, "c1", role).await;
        declare(
            &core,
            "c1",
            serde_json::json!({"capabilities": [], "client_id": "app"}),
        )
        .await;
        line_containing(&mut lines, "connection_role_fixed").await;
        assert_eq!(named(&core, "c1"), None);
        declare(&core, "c1", serde_json::json!({"client_id": "app"})).await;
        assert_eq!(named(&core, "c1").as_deref(), Some("app"));
    }
    #[tokio::test]
    async fn a_connection_that_closes_or_detaches_forgets_its_client_and_is_counted_again() {
        let core = idle_core();
        let mut lines = connect(&core, "c2");
        let _other = connect(&core, "c1");
        for id in ["c1", "c2"] {
            declare(&core, id, serde_json::json!({"client_id": "app"})).await;
            attach(&core, id, "s1");
        }
        assert_eq!(others(&core, "c2", "s1"), (0, 0));
        core.unregister_connection("c1");
        assert_eq!(named(&core, "c1"), None);
        let _reconnected = connect(&core, "c1");
        attach(&core, "c1", "s1");
        assert_eq!(others(&core, "c2", "s1"), (1, 1));
        core.handle(
            Some("c2"),
            &serde_json::json!({"type":"detach_connection","id":"d"}).to_string(),
        )
        .await
        .expect("detach_connection");
        line_containing(&mut lines, "\"command\":\"detach_connection\"").await;
        assert_eq!(named(&core, "c2"), None);
    }
    /// senpi `withHostIdentity(response, runtimeBuildId, ...)`: the loaded runtime is reported with no idle handover
    /// installed (a Windows host has none).
    #[tokio::test]
    async fn protocol_info_reports_the_runtime_build_id_without_a_handover_gate() {
        use tokio::io::AsyncBufReadExt;
        let core = idle_core();
        let (write, read) = tokio::io::duplex(1 << 16);
        core.register_connection(
            "c",
            crate::socket_event_fanout::SocketEventSinkActor::new(
                write,
                crate::socket_event_fanout::DEFAULT_QUEUE_BYTES,
                crate::socket_event_fanout::DEFAULT_STALL_MS,
                std::sync::Arc::clone(&core.blocked),
                |_| {},
            ),
        );
        let mut lines = tokio::io::BufReader::new(read).lines();
        core.set_runtime_build_id("sha256:loaded".into());
        core.handle(Some("c"), r#"{"id":"p","type":"get_protocol_info"}"#)
            .await
            .unwrap();
        let answer: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(answer["command"], "get_protocol_info");
        assert_eq!(answer["data"]["runtimeBuildId"], "sha256:loaded");
        assert!(answer["data"].get("handover").is_none());
    }
    /// senpi#7889: a multi-session host advertises that its session state carries `streamStartTimeoutMs`.
    #[tokio::test]
    async fn advertises_stream_start_timeout_state() {
        assert!(
            idle_core()
                .advertised_capabilities()
                .iter()
                .any(|capability| capability == "stream_start_timeout_state")
        );
    }
    /// senpi `detachConnection`: the asking connection's attachments are gone before the answer, which names
    /// no session when nothing waits on a turn; a stdio caller is refused.
    #[tokio::test]
    async fn detach_connection_releases_the_callers_attachments_before_answering() {
        use tokio::io::AsyncBufReadExt;
        let core = idle_core();
        assert!(
            core.advertised_capabilities()
                .iter()
                .any(|capability| capability == "detach_connection")
        );
        let (write, read) = tokio::io::duplex(1 << 16);
        core.register_connection(
            "c",
            crate::socket_event_fanout::SocketEventSinkActor::new(
                write,
                crate::socket_event_fanout::DEFAULT_QUEUE_BYTES,
                crate::socket_event_fanout::DEFAULT_STALL_MS,
                std::sync::Arc::clone(&core.blocked),
                |_| {},
            ),
        );
        let mut lines = tokio::io::BufReader::new(read).lines();
        core.attachments.lock().unwrap().attach("c", "gone-session");
        core.handle(Some("c"), r#"{"id":"d","type":"detach_connection"}"#)
            .await
            .unwrap();
        let answer: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(
            answer,
            serde_json::json!({"id":"d","type":"response","command":"detach_connection","success":true,"data":{"deferred":[]}})
        );
        assert!(
            !core
                .attachments
                .lock()
                .unwrap()
                .owns(Some("c"), "gone-session")
        );
    }
    /// senpi router: a host without a prepare-only factory answers `warm` as unsupported and never advertises it.
    #[tokio::test]
    async fn warm_answers_unsupported_without_a_prepare_factory() {
        use tokio::io::AsyncBufReadExt;
        let core = idle_core();
        assert!(
            !core
                .advertised_capabilities()
                .iter()
                .any(|capability| capability == "warm")
        );
        let (write, read) = tokio::io::duplex(1 << 16);
        core.register_connection(
            "c",
            crate::socket_event_fanout::SocketEventSinkActor::new(
                write,
                crate::socket_event_fanout::DEFAULT_QUEUE_BYTES,
                crate::socket_event_fanout::DEFAULT_STALL_MS,
                std::sync::Arc::clone(&core.blocked),
                |_| {},
            ),
        );
        let mut lines = tokio::io::BufReader::new(read).lines();
        core.handle(Some("c"), r#"{"id":"w","type":"warm"}"#)
            .await
            .unwrap();
        let answer: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(
            answer,
            serde_json::json!({"id":"w","type":"response","command":"warm","success":true,"data":{"state":"unsupported"}})
        );
    }
    #[tokio::test]
    async fn protocol_info_advertises_host_capabilities_the_decision_requires() {
        let capabilities = idle_core().advertised_capabilities();
        for required in crate::host_decision::REQUIRED_HOST_CAPABILITIES {
            assert!(
                capabilities.iter().any(|capability| capability == required),
                "{required}"
            );
        }
        assert_eq!(
            capabilities
                .iter()
                .filter(|capability| *capability == "multi_session")
                .count(),
            1
        );
    }
    /// Every capability the Ferryx supervisor requires is advertised exactly once.
    #[tokio::test]
    async fn protocol_info_advertises_every_supervisor_capability() {
        let capabilities = idle_core().advertised_capabilities();
        for required in [
            "multi_session",
            "session_context",
            "durable_session_id",
            "memory_write_deny",
            "memory_write_deny_effects",
            "effect_tools_deny",
            "tools_exclude",
            "supervisor_work_tools",
            "memory_receipts",
            "memory_forget",
            crate::session_move_wire::RELEASE_SESSION_EXPECT_ID_CAPABILITY,
            crate::host_capabilities::UNLOAD_SESSION_DRY_RUN_CAPABILITY,
            crate::host_capabilities::CLIENT_IDENTITY_CAPABILITY,
        ] {
            assert_eq!(
                capabilities
                    .iter()
                    .filter(|capability| *capability == required)
                    .count(),
                1,
                "{required}: {capabilities:?}"
            );
        }
    }
    #[tokio::test]
    async fn presenter_capability_is_advertised_only_under_enforcement_and_private_records_never_echo()
     {
        let core = idle_core();
        assert!(!core.advertised_capabilities().iter().any(
            |capability| capability == crate::host_capabilities::MCP_FORM_PRESENTER_CAPABILITY
        ));
        let Some(core) = std::sync::Arc::try_unwrap(core).ok() else {
            panic!("the idle core is uniquely owned");
        };
        let core = std::sync::Arc::new(core.with_mcp_presenter_enforcement(true));
        let capabilities = core.advertised_capabilities();
        assert_eq!(
            capabilities
                .iter()
                .filter(|capability| *capability
                    == crate::host_capabilities::MCP_FORM_PRESENTER_CAPABILITY)
                .count(),
            1
        );
        // With presenters on, a private record is answered by the writer and a parse error echoes nothing.
        core.handle(
            None,
            r#"{"type":"mcp_form_sync","id":"p","sessionId":"none"}"#,
        )
        .await
        .unwrap();
        core.handle(None, "{not json").await.unwrap();
    }
    /// senpi presenter-rpc "private resolution and the next form survive an outstanding socket drain": private
    /// frames ride the raw lane, so a peer shed into recovery by an overflowing backlog still receives the request,
    /// its resolution and the next request, and no overflow error ever previews them.
    #[tokio::test]
    async fn private_frames_survive_an_outstanding_socket_drain_recovery_and_overflow() {
        use tokio::io::AsyncBufReadExt;
        let Some(core) = std::sync::Arc::try_unwrap(idle_core()).ok() else {
            panic!("the idle core is uniquely owned");
        };
        let core = core.with_mcp_presenter_enforcement(true);
        let failures = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let failed = std::sync::Arc::clone(&failures);
        // A 64-byte pipe nobody reads until the backlog is queued: the drain stays outstanding.
        let (write, read) = tokio::io::duplex(64);
        core.register_connection(
            "human",
            crate::socket_event_fanout::SocketEventSinkActor::new(
                write,
                256,
                30_000,
                std::sync::Arc::clone(&core.blocked),
                move |error| failed.lock().unwrap().push(error),
            ),
        );
        core.fanout
            .lock()
            .unwrap()
            .set_capabilities(
                "human",
                &[crate::socket_peer_recovery::EVENT_RESYNC_CAPABILITY.to_owned()],
            )
            .unwrap();
        let unbind = core
            .presenters
            .bind(
                "session",
                "durable-socket-drain",
                std::sync::Arc::new(|| {}),
                &["human".to_owned()],
            )
            .unwrap();
        let authority = core.presenters.authority().unwrap().clone();
        let sender = core.presenters.connection("human").unwrap();
        let owner = authority.enroll(None);
        let registration = owner
            .register(
                unbind.binding(),
                &sender,
                crate::mcp_form_types::McpPresenterKind::Desktop,
            )
            .unwrap();
        owner.acquire(&registration).unwrap();
        // Overflow the 256-byte budget: the resync peer is shed and every later event is dropped until it resyncs.
        for _ in 0..8 {
            core.fanout
                .lock()
                .unwrap()
                .enqueue_control(
                    "human",
                    &serde_json::json!({"type":"notice","text":"backlog".repeat(10)}),
                )
                .unwrap();
        }
        let mut lines = tokio::io::BufReader::new(read).lines();
        let mut seen = Vec::<serde_json::Value>::new();
        async fn until(
            lines: &mut tokio::io::Lines<tokio::io::BufReader<tokio::io::DuplexStream>>,
            seen: &mut Vec<serde_json::Value>,
            kind: &str,
        ) -> serde_json::Value {
            loop {
                let line =
                    tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
                        .await
                        .unwrap()
                        .unwrap()
                        .unwrap();
                let value: serde_json::Value = serde_json::from_str(&line).unwrap();
                seen.push(value.clone());
                if value["type"] == kind {
                    return value;
                }
            }
        }
        let operation = maho_ai::utils::abort::AbortController::new();
        // This authority runs on the real clock: give the forms a deadline the test cannot reach.
        let form = || {
            let mut input = crate::mcp_form_dialog::tests::input(&operation);
            input.wire.deadline_ms = 60_000.;
            input
        };
        let presentation = unbind.binding().capture().unwrap();
        let first = tokio::spawn((presentation.present)(form()));
        let frame = until(&mut lines, &mut seen, "mcp_form_request").await;
        let mut envelope = serde_json::json!({});
        for key in [
            "sessionId",
            "bindingEpoch",
            "attachmentEpoch",
            "grantId",
            "dialogId",
            "dialogToken",
            "formRevision",
        ] {
            envelope[key] = frame[key].clone();
        }
        let mut presented = envelope.clone();
        presented["type"] = "mcp_form_presented".into();
        authority.receive(&sender, &presented);
        let mut response = envelope;
        response["type"] = "mcp_form_response".into();
        response["action"] = "accept".into();
        response["content"] = serde_json::json!({"value":"x"});
        authority.receive(&sender, &response);
        assert!(first.await.unwrap().human_admission());
        until(&mut lines, &mut seen, "mcp_form_resolved").await;
        let second = tokio::spawn((presentation.present)(form()));
        until(&mut lines, &mut seen, "mcp_form_request").await;
        unbind.binding().dispose();
        assert_eq!(
            second.await.unwrap().kind,
            crate::mcp_form_types::McpFormOutcomeKind::OperationAborted
        );
        let private: Vec<_> = seen
            .iter()
            .filter_map(|value| value["type"].as_str())
            .filter(|kind| kind.starts_with("mcp_form_"))
            .collect();
        assert_eq!(
            private,
            ["mcp_form_request", "mcp_form_resolved", "mcp_form_request"]
        );
        // The backlog was shed (at most the one notice already in flight reached the pipe).
        assert!(
            seen.iter()
                .filter(|value| value["type"] == "notice")
                .count()
                <= 1
        );
        let token = frame["dialogToken"].as_str().unwrap();
        assert!(
            failures
                .lock()
                .unwrap()
                .iter()
                .all(|error| !error.contains(token))
        );
        unbind.unbind(&core.presenters);
        core.unregister_connection("human");
    }
    /// A presenting connection enrolled on `session`, its grant live (`binding.capture()` is `Some`).
    fn presenting(
        core: &HostCore,
        id: &str,
        session: &str,
    ) -> crate::session_event_writer::McpFormsUnbind {
        let unbind = core
            .presenters
            .bind(
                session,
                &format!("durable-{id}-{session}"),
                std::sync::Arc::new(|| {}),
                &[id.to_owned()],
            )
            .unwrap();
        let authority = core.presenters.authority().unwrap().clone();
        let owner = authority.enroll(None);
        let registration = owner
            .register(
                unbind.binding(),
                &core.presenters.connection(id).unwrap(),
                crate::mcp_form_types::McpPresenterKind::Desktop,
            )
            .unwrap();
        owner.acquire(&registration).unwrap();
        assert!(unbind.binding().capture().is_some());
        unbind
    }
    fn enforcing_core() -> HostCore {
        let Some(core) = std::sync::Arc::try_unwrap(idle_core()).ok() else {
            panic!("the idle core is uniquely owned");
        };
        core.with_mcp_presenter_enforcement(true)
    }
    /// senpi `setConnectionCapabilities` withdraws on every capability write: the first attach records the
    /// connection's capabilities, and one without `interactive_user` + `mcp_form_presenter_v1` loses its grants.
    #[tokio::test]
    async fn attaching_without_presenter_capabilities_withdraws_the_connections_grants() {
        let core = enforcing_core();
        let _client = peer(&core, "c");
        let unbind = presenting(&core, "c", "rpc-1");
        {
            let mut registry = core.registry.lock().await;
            let mut profile = crate::session_registry::RpcSessionLaunchProfile::default();
            profile.runtime.cwd = "/tmp".to_owned();
            assert!(matches!(
                registry.admit_open(profile, false, 0.),
                Ok(crate::session_registry::OpenAdmission::Create(handle)) if handle == "rpc-1"
            ));
        }
        core.attach_connection(Some("c"), "rpc-1").await.unwrap();
        assert!(
            core.fanout
                .lock()
                .unwrap()
                .targets
                .capabilities("c")
                .is_some()
        );
        assert!(unbind.binding().capture().is_none());
        unbind.unbind(&core.presenters);
    }
    /// senpi `onConnectionClosed`: a connection the fanout reaps after its queue failed is detached from the
    /// presenter authority, so its grant no longer presents.
    #[tokio::test]
    async fn a_connection_reaped_on_a_failed_queue_loses_its_presenter() {
        let core = enforcing_core();
        let (write, read) = tokio::io::duplex(64);
        drop(read);
        let (failed_tx, failed_rx) = tokio::sync::oneshot::channel();
        let failed_tx = std::sync::Mutex::new(Some(failed_tx));
        core.register_connection(
            "gone",
            crate::socket_event_fanout::SocketEventSinkActor::new(
                write,
                4096,
                30_000,
                std::sync::Arc::clone(&core.blocked),
                move |_| {
                    if let Some(failed) = failed_tx.lock().unwrap().take() {
                        let _ = failed.send(());
                    }
                },
            ),
        );
        let unbind = presenting(&core, "gone", "s");
        core.fanout
            .lock()
            .unwrap()
            .enqueue_control("gone", &serde_json::json!({"type":"notice"}))
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), failed_rx)
            .await
            .unwrap()
            .unwrap();
        core.broadcast_record(&serde_json::json!({"type":"host_notice"}));
        assert!(!core.fanout.lock().unwrap().is_registered("gone"));
        assert!(core.presenters.connection("gone").is_none());
        assert!(unbind.binding().capture().is_none());
        unbind.unbind(&core.presenters);
    }
    #[tokio::test]
    async fn protocol_info_names_the_hosts_tool_runtime_and_drops_a_negotiated_one() {
        let core = std::sync::Arc::try_unwrap(idle_core())
            .ok()
            .map(|core| core.with_tool_runtime(crate::host_capabilities::ToolRuntimeKind::Child));
        let Some(core) = core else {
            panic!("the idle core is uniquely owned");
        };
        let owned = core
            .advertised_capabilities()
            .into_iter()
            .filter(|capability| {
                crate::host_capabilities::is_host_owned_tool_runtime_capability(capability)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            owned,
            crate::host_capabilities::tool_runtime_capabilities(
                crate::host_capabilities::ToolRuntimeKind::Child
            )
        );
    }
    #[tokio::test]
    async fn an_empty_host_drains_to_exit_once() {
        let core = idle_core();
        assert!(!core.drain_sweep().await);
        core.begin_drain().await;
        assert!(core.drain_sweep().await);
    }
    #[tokio::test]
    async fn the_drain_holds_automatic_turns_of_every_open_session() {
        let temp = tempfile::tempdir().unwrap();
        let (core, gate, mut calls, _disposed) = gated_core(temp.path());
        let mut gone = peer(&core, "gone");
        let mut live = peer(&core, "live");
        let cwd = temp.path().to_string_lossy().into_owned();
        let child_path = temp
            .path()
            .join("child.jsonl")
            .to_string_lossy()
            .into_owned();
        let top_path = temp.path().join("top.jsonl").to_string_lossy().into_owned();
        core.handle(
            Some("gone"),
            &serde_json::json!({
                "id": "o-child",
                "type": "open_session",
                "cwd": cwd,
                "sessionPath": child_path,
                "retain_on_disconnect": true
            })
            .to_string(),
        )
        .await
        .unwrap();
        let unattended = reply_to(&mut gone, "o-child").await["data"]["sessionId"]
            .as_str()
            .unwrap()
            .to_owned();
        core.handle(
            Some("live"),
            &serde_json::json!({
                "id": "o-top",
                "type": "open_session",
                "cwd": cwd,
                "sessionPath": top_path
            })
            .to_string(),
        )
        .await
        .unwrap();
        let attended = reply_to(&mut live, "o-top").await["data"]["sessionId"]
            .as_str()
            .unwrap()
            .to_owned();
        let child_prompt = serde_json::json!({
            "id": "p-child",
            "type": "prompt",
            "sessionId": unattended,
            "message": "hi"
        })
        .to_string();
        let top_prompt = serde_json::json!({
            "id": "p-top",
            "type": "prompt",
            "sessionId": attended,
            "message": "hi"
        })
        .to_string();
        let c1 = std::sync::Arc::clone(&core);
        let t1 = tokio::spawn(async move { c1.handle(Some("gone"), &child_prompt).await });
        let c2 = std::sync::Arc::clone(&core);
        let t2 = tokio::spawn(async move { c2.handle(Some("live"), &top_prompt).await });
        for _ in 0..2 {
            tokio::time::timeout(std::time::Duration::from_secs(10), calls.recv())
                .await
                .expect("both turns reach the provider")
                .expect("the provider stays alive");
        }
        core.release_connection("gone").await;
        core.unregister_connection("gone");
        {
            let registry = core.registry.lock().await;
            assert_eq!(registry.get(&unattended).unwrap().close.attachments, 0);
            assert_eq!(registry.get(&attended).unwrap().close.attachments, 1);
        }

        core.begin_drain().await;

        let (unattended_held, attended_held) = {
            let registry = core.registry.lock().await;
            let has_drain_hold = |id: &str| {
                registry
                    .get(id)
                    .and_then(|entry| entry.runtime.as_ref())
                    .is_some_and(|runtime| {
                        runtime.session().holds().iter().any(|hold| {
                            hold.key == maho_core::host_restart_continuation::HOST_DRAIN_HOLD_KEY
                        })
                    })
            };
            (has_drain_hold(&unattended), has_drain_hold(&attended))
        };
        assert!(unattended_held);
        assert!(attended_held);
        assert!(core.has_session(&unattended).await);
        assert!(core.has_session(&attended).await);

        gate.send(true).unwrap();
        let _ = t1.await.unwrap();
        let _ = t2.await.unwrap();
    }
    #[tokio::test]
    async fn a_stale_idle_decision_skips_a_session_that_moved_on_or_is_busy() {
        let temp = tempfile::tempdir().unwrap();
        let (core, gate, mut calls, _disposed) = gated_core(temp.path());
        let mut client = peer(&core, "idle-peer");
        let cwd = temp.path().to_string_lossy().into_owned();
        core.handle(
            Some("idle-peer"),
            &serde_json::json!({"id":"open","type":"open_session","cwd":cwd}).to_string(),
        )
        .await
        .unwrap();
        let opened = reply_to(&mut client, "open").await;
        let session_id = opened["data"]["sessionId"].as_str().unwrap().to_owned();
        let decided_at = {
            let registry = core.registry.lock().await;
            registry.get(&session_id).unwrap().last_command_at
        };
        // A routed command moved the clock after the sweep snapshot.
        {
            let mut registry = core.registry.lock().await;
            registry.get_mut(&session_id).unwrap().last_command_at = decided_at + 1000.0;
        }
        core.evict_idle_session(&session_id, decided_at).await;
        assert!(
            core.has_session(&session_id).await,
            "a decision older than the session's latest command must not evict it"
        );
        // A running turn makes the session busy even with the latest timestamp.
        let prompt = serde_json::json!({
            "id":"p","type":"prompt","sessionId":session_id,"message":"hi"
        })
        .to_string();
        let prompt_core = std::sync::Arc::clone(&core);
        let turn =
            tokio::spawn(async move { prompt_core.handle(Some("idle-peer"), &prompt).await });
        tokio::time::timeout(std::time::Duration::from_secs(10), calls.recv())
            .await
            .expect("the turn reaches the provider")
            .expect("the provider stays alive");
        let latest = {
            let registry = core.registry.lock().await;
            registry.get(&session_id).unwrap().last_command_at
        };
        core.evict_idle_session(&session_id, latest).await;
        assert!(
            core.has_session(&session_id).await,
            "a busy session must not be evicted by a concurrent sweep"
        );
        gate.send(true).unwrap();
        let _ = turn.await.unwrap();
    }
    /// senpi#7212 (merge-gate MEDIUM A): a SECOND connection's `attach_session` replays the session's
    /// current extension state to that connection alone — tagged with `"sessionId"` — and the first
    /// connection receives nothing. A stdio attach (no actor) takes the writer fallback branch.
    #[tokio::test]
    async fn an_attaching_second_connection_alone_is_replayed_the_extension_state() {
        let temp = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(temp.path());
        let mut first = peer(&core, "first");
        let mut second = peer(&core, "second");
        // First connection opens the session (its own reader is `first`).
        core.handle(
            Some("first"),
            &serde_json::json!({
                "id": "o1",
                "type": "open_session",
                "cwd": temp.path().to_string_lossy(),
                "sessionPath": temp.path().join("s1.jsonl").to_string_lossy()
            })
            .to_string(),
        )
        .await
        .unwrap();
        let open_reply = reply_to(&mut first, "o1").await;
        let handle = open_reply["data"]["sessionId"]
            .as_str()
            .expect("open reply names the session")
            .to_owned();
        let durable = runtime_of(&core, &handle).await.session().session_id();
        // Give the live session a runner whose replay answers with a terminal snapshot, as the terminal
        // extension does on `EXTENSION_RPC_SUBSCRIBED_CHANNEL`.
        let session = runtime_of(&core, &handle).await.session().clone();
        let ui = std::sync::Arc::new(crate::connection_handler::RpcExtensionUi::new(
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
        let events = runner.events.clone();
        session.set_extension_runner(runner).await;
        let _subscription = events.on_native::<std::sync::Arc<
            std::sync::Mutex<Option<maho_ext_host::RpcReplayReceiver>>,
        >>(
            maho_ext_api::EXTENSION_RPC_SUBSCRIBED_CHANNEL,
            std::sync::Arc::new(move |reply| {
                let Some(send) = reply
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
                else {
                    return;
                };
                send(
                    "terminal_monitor_state",
                    &serde_json::json!({"activeCount":1,"monitors":[{"id":"m1"}]}),
                );
            }),
        );
        // The second connection advertises `extension_events` and attaches; the host capabilities of
        // `gated_core` are empty, so the declaration is what makes it a replay recipient.
        declare(
            &core,
            "second",
            serde_json::json!({"capabilities":[crate::custom_capability::EXTENSION_EVENTS_CAPABILITY]}),
        )
        .await;
        core.handle(
            Some("second"),
            &serde_json::json!({
                "id": "a1",
                "type": "attach_session",
                "sessionId": handle,
                "durableSessionId": durable
            })
            .to_string(),
        )
        .await
        .unwrap();
        // The replay runs inside `attach_connection`, before the caller writes the attach reply, so it
        // can precede that reply on the wire; read until both have arrived, in either order.
        let (mut attach_reply, mut replay) = (None, None);
        while attach_reply.is_none() || replay.is_none() {
            let record = next(&mut second).await;
            if record["id"] == "a1" {
                attach_reply = Some(record);
            } else if record["type"] == "extension_event" {
                replay = Some(record);
            }
        }
        let (attach_reply, replay) = (
            attach_reply.expect("attach reply"),
            replay.expect("replay record"),
        );
        assert_eq!(attach_reply["success"], true, "{attach_reply}");
        assert_eq!(
            replay,
            serde_json::json!({
                "type": "extension_event",
                "name": "terminal_monitor_state",
                "data": {"activeCount":1,"monitors":[{"id":"m1"}]},
                "sessionId": handle
            })
        );
        // The first connection got no replay record: its next line is not an extension event. Read with
        // a bounded timeout and require the absence of a replay rather than a fixed sleep.
        use tokio::io::AsyncBufReadExt;
        let mut first_line = String::new();
        let arrived = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            first.read_line(&mut first_line),
        )
        .await;
        assert!(
            arrived.is_err() || !first_line.contains("terminal_monitor_state"),
            "the opener must not receive the attach replay: {first_line:?}"
        );
        // Stdio fallback: `attach_connection` with no connection takes no replay branch at all (the
        // replay is scoped to a named connection); the writer fallback (`Ok(false) if attached`) is the
        // same code path the fanout test covers when the actor is gone — here we assert the host-level
        // invariant that a connectionless attach answers without panicking.
        core.handle(
            None,
            &serde_json::json!({
                "id": "a2",
                "type": "attach_session",
                "sessionId": handle,
                "durableSessionId": durable
            })
            .to_string(),
        )
        .await
        .unwrap();
    }
    pub(super) fn peer(core: &HostCore, id: &str) -> tokio::io::BufReader<tokio::io::DuplexStream> {
        let (write, read) = tokio::io::duplex(64 * 1024);
        core.register_connection(
            id,
            crate::socket_event_fanout::SocketEventSinkActor::new(
                write,
                4096,
                30_000,
                std::sync::Arc::clone(&core.blocked),
                |error| panic!("{error}"),
            ),
        );
        tokio::io::BufReader::new(read)
    }
    async fn next(reader: &mut tokio::io::BufReader<tokio::io::DuplexStream>) -> serde_json::Value {
        use tokio::io::AsyncBufReadExt;
        let mut line = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            reader.read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        serde_json::from_str(&line).unwrap()
    }
    /// A host whose in-process sessions run one faux turn held at its first chunk until `gate` opens; `disposed`
    /// fires when a runtime is torn down. An open naming a `sessionPath` persists the session at that path.
    pub(super) fn gated_core(
        dir: &std::path::Path,
    ) -> (
        std::sync::Arc<HostCore>,
        tokio::sync::watch::Sender<bool>,
        tokio::sync::mpsc::UnboundedReceiver<()>,
        tokio::sync::mpsc::UnboundedReceiver<()>,
    ) {
        gated_core_writing(dir, tokio::io::sink())
    }
    /// `gated_core` whose stdio (connection-less) records go to `out`.
    fn gated_core_writing(
        dir: &std::path::Path,
        out: impl tokio::io::AsyncWrite + Unpin + Send + 'static,
    ) -> (
        std::sync::Arc<HostCore>,
        tokio::sync::watch::Sender<bool>,
        tokio::sync::mpsc::UnboundedReceiver<()>,
        tokio::sync::mpsc::UnboundedReceiver<()>,
    ) {
        let (gate, gate_rx) = tokio::sync::watch::channel(false);
        let (calls_tx, calls) = tokio::sync::mpsc::unbounded_channel();
        let (disposed_tx, disposed) = tokio::sync::mpsc::unbounded_channel();
        let cwd = dir.to_string_lossy().into_owned();
        let factory_cwd = cwd.clone();
        let create_runtime: HostRuntimeFactory = std::sync::Arc::new(
            move |profile: crate::session_registry::RpcSessionLaunchProfile| {
                let cwd = factory_cwd.clone();
                let session_path = profile.session_path;
                let gate_rx = gate_rx.clone();
                let calls_tx = calls_tx.clone();
                let disposed_tx = disposed_tx.clone();
                Box::pin(async move {
                    use maho_ai::providers::faux::{
                        FauxAssistantMessageOptions, FauxTokenSize, RegisterFauxProviderOptions,
                        faux_assistant_message, faux_provider,
                    };
                    use maho_core::settings_manager::{InMemorySettingsStorage, SettingsManager};
                    let provider = faux_provider(RegisterFauxProviderOptions {
                        api: Some("faux".to_owned()),
                        token_size: Some(FauxTokenSize {
                            min: Some(1),
                            max: Some(1),
                        }),
                        scheduler_hook: Some(std::sync::Arc::new(move || {
                            let _ = calls_tx.send(());
                            let mut gate = gate_rx.clone();
                            Box::pin(async move {
                                while !*gate.borrow_and_update() {
                                    if gate.changed().await.is_err() {
                                        break;
                                    }
                                }
                            })
                        })),
                        ..Default::default()
                    })
                    .map_err(|error| error.to_string())?;
                    let model = provider
                        .get_model(Some("faux-1"))
                        .ok_or("the faux provider registers faux-1")?;
                    provider.set_responses(vec![
                        faux_assistant_message("done", FauxAssistantMessageOptions::default())
                            .into(),
                    ]);
                    let credentials =
                        maho_core::auth_storage::AuthStorage::in_memory(Default::default());
                    credentials.set(
                        &model.provider,
                        Some(serde_json::json!({"type":"api_key","key":"faux-test"})),
                    )?;
                    let dir = std::path::PathBuf::from(&cwd);
                    let mut models = maho_core::model_runtime::ModelRuntime::create_sync(
                        maho_core::model_runtime::CreateModelRuntimeOptions {
                            models_path: Some(dir.join("models.json")),
                            auth_path: Some(dir.join("auth.json")),
                            credentials: Some(std::sync::Arc::new(credentials)),
                            providers: Some(vec![provider.provider.clone()]),
                            ..Default::default()
                        },
                    )
                    .map_err(|error| error.to_string())?;
                    models.register_provider(
                        &model.provider,
                        maho_core::provider_composer::ProviderConfigInput {
                            config: maho_core::model_config_schema::ModelsJsonProvider {
                                api_key: Some("faux-test".into()),
                                ..Default::default()
                            },
                            ..Default::default()
                        },
                    )?;
                    let session = maho_core::sdk::create_agent_session(
                        maho_core::sdk::CreateAgentSessionOptions {
                            cwd: Some(cwd.clone()),
                            agent_dir: Some(cwd.clone()),
                            model_runtime: Some(models),
                            model: Some(model),
                            // A profile naming a path gets a persisted manager there, so the registry entry
                            // keeps its sessionPath (as the CLI factory does); otherwise the session stays in memory.
                            session_manager: Some(match session_path.as_deref() {
                                Some(path) => maho_core::session_manager::SessionManager::open(
                                    path,
                                    None,
                                    Some(cwd.as_str()),
                                    None,
                                )?,
                                None => maho_core::session_manager::SessionManager::in_memory(
                                    &cwd, None, None,
                                ),
                            }),
                            settings_manager: Some(SettingsManager::from_storage(
                                Box::new(InMemorySettingsStorage::default()),
                                false,
                            )),
                            no_tools: Some(maho_core::sdk::NoToolsMode::All),
                            auto_title_sessions: Some(false),
                            ..Default::default()
                        },
                    )
                    .await
                    .map_err(|error| error.to_string())?
                    .session;
                    let registry = session.model_registry().clone();
                    let services = maho_core::agent_session_services::AgentSessionServices {
                        cwd: cwd.clone(),
                        agent_dir: cwd,
                        auth_storage: std::sync::Arc::clone(&registry.auth_storage),
                        model_registry: registry,
                        settings_manager: SettingsManager::from_storage(
                            Box::new(InMemorySettingsStorage::default()),
                            false,
                        ),
                        diagnostics: vec![],
                    };
                    let mut runtime = maho_core::agent_session_runtime::AgentSessionRuntime::new(
                        session,
                        services,
                        vec![],
                        None,
                        None,
                    );
                    runtime.set_before_session_invalidate(Some(Box::new(move || {
                        let _ = disposed_tx.send(());
                    })));
                    Ok(runtime)
                })
                    as std::pin::Pin<
                        Box<
                            dyn std::future::Future<
                                    Output = Result<
                                        maho_core::agent_session_runtime::AgentSessionRuntime,
                                        String,
                                    >,
                                > + Send,
                        >,
                    >
            },
        );
        let writer = std::sync::Arc::new(crate::session_event_writer::SessionWriterActor::new(out));
        let core = std::sync::Arc::new(HostCore::new(
            HostCoreOptions {
                agent_dir: dir.to_path_buf(),
                cwd,
                create_runtime,
                capabilities: Vec::new(),
                close_grace_ms: 10_000,
                on_telemetry_containment_lost: None,
            },
            writer,
        ));
        (core, gate, calls, disposed)
    }
    pub(super) async fn reply_to(
        reader: &mut tokio::io::BufReader<tokio::io::DuplexStream>,
        id: &str,
    ) -> serde_json::Value {
        loop {
            let record = next(reader).await;
            if record["id"] == id {
                return record;
            }
        }
    }
    #[tokio::test]
    async fn a_deferred_release_attachment_survives_its_connection_dropping_mid_turn() {
        let temp = tempfile::tempdir().unwrap();
        let (core, gate, mut calls, mut disposed) = gated_core(temp.path());
        let mut client = peer(&core, "c");
        let cwd = temp.path().to_string_lossy().into_owned();
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"o","type":"open_session","cwd":cwd}).to_string(),
        )
        .await
        .unwrap();
        let opened = reply_to(&mut client, "o").await;
        let session_id = opened["data"]["sessionId"].as_str().unwrap().to_owned();
        let prompt =
            serde_json::json!({"id":"p","type":"prompt","sessionId":session_id,"message":"hi"})
                .to_string();
        let prompting = std::sync::Arc::clone(&core);
        let turn = tokio::spawn(async move { prompting.handle(Some("c"), &prompt).await });
        tokio::time::timeout(std::time::Duration::from_secs(10), calls.recv())
            .await
            .expect("the turn reaches the provider")
            .expect("the provider stays alive");
        let in_flight = core.active_request_count(&session_id);
        let release =
            serde_json::json!({"id":"r","type":"release_attachment","sessionId":session_id})
                .to_string();
        // The command answers and completes without waiting for the turn: a disconnect can no longer cancel the
        // deferred release, and its request guard is gone before the wait.
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            core.handle(Some("c"), &release),
        )
        .await
        .expect("release_attachment completes while the turn is still running")
        .unwrap();
        let reply = reply_to(&mut client, "r").await;
        assert_eq!(reply["data"]["deferred"], true);
        assert_eq!(core.active_request_count(&session_id), in_flight);
        assert!(
            core.has_session(&session_id).await,
            "the release waits for the turn"
        );
        gate.send(true).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), disposed.recv())
            .await
            .expect("the deferred release ends the session once its turn settles")
            .expect("the runtime reports its disposal");
        let _ = turn.await.unwrap();
    }
    // senpi#7974 (omo#13600): open_session's reply names the session's durable id, the one its state and file carry.
    #[tokio::test]
    async fn open_session_reply_names_the_durable_session_id() {
        let temp = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(temp.path());
        let mut client = peer(&core, "c");
        let cwd = temp.path().to_string_lossy().into_owned();
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"o","type":"open_session","cwd":cwd}).to_string(),
        )
        .await
        .unwrap();
        let reply = reply_to(&mut client, "o").await;
        assert_eq!(reply["success"], true);
        let data = &reply["data"];
        assert!(data["durableSessionId"].is_string());
        assert_eq!(data["durableSessionId"], data["state"]["sessionId"]);
        assert_ne!(data["durableSessionId"], data["sessionId"]);
    }

    // senpi#8879 (port of test/suite/regressions/8879-worktree-rows.test.ts scenario 1): list_sessions rows,
    // subscribe snapshots and the first open status event carry the linked worktree root and branch; a branch
    // change is re-read on the next snapshot/listing, a detached HEAD reports the root with no branch, and
    // removing the checkout marker drops both fields. The fork's faux runtime pins the session cwd to the host
    // temp dir, so the upstream nested `root/src` open is represented by a root checkout here; nested checkout
    // traversal is covered by the `resolves_shared_checkout_and_nested` unit test.
    #[tokio::test]
    async fn list_and_status_rows_carry_the_linked_worktree_root_and_branch() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let root_str = root.to_string_lossy().to_string();

        // A linked-worktree checkout: `.git` is a file pointing at the admin dir that holds HEAD.
        let admin = root.join("worktrees").join("linked");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(root.join(".git"), "gitdir: worktrees/linked\n").unwrap();
        let head = admin.join("HEAD");
        std::fs::write(&head, "ref: refs/heads/feat/x\n").unwrap();
        let canonical_root =
            maho_core::paths::strip_verbatim_prefix(std::fs::canonicalize(&root).unwrap())
                .to_string_lossy()
                .to_string();

        let (core, _gate, _calls, _disposed) = gated_core(temp.path());
        let mut observer = peer(&core, "observer");
        let mut owner = peer(&core, "owner");

        // The observer subscribes before the owner opens, so the first pushed status is the open delta.
        core.handle(
            Some("observer"),
            &serde_json::json!({"id": "sub1", "type": "subscribe_sessions"}).to_string(),
        )
        .await
        .unwrap();
        let first_sub = reply_to(&mut observer, "sub1").await;
        assert_eq!(first_sub["success"], true, "initial subscribe: {first_sub}");
        let subscription_id = first_sub["data"]["subscriptionId"]
            .as_str()
            .expect("a subscriptionId")
            .to_owned();

        // The owner opens a session at the checkout root.
        core.handle(
            Some("owner"),
            &serde_json::json!({"id": "o", "type": "open_session", "cwd": root_str}).to_string(),
        )
        .await
        .unwrap();
        let opened = reply_to(&mut owner, "o").await;
        assert_eq!(opened["success"], true, "open reply: {opened}");
        let session_id = opened["data"]["sessionId"]
            .as_str()
            .expect("an opened sessionId")
            .to_owned();

        // The first open status event carrying the observed worktree and branch.
        let event = wait_for_open_worktree(
            &mut observer,
            &subscription_id,
            &session_id,
            &canonical_root,
            "feat/x",
        )
        .await;
        assert_eq!(event["worktree"], canonical_root);
        assert_eq!(event["branch"], "feat/x");

        // list_sessions rows carry the same location.
        core.handle(
            Some("observer"),
            &serde_json::json!({"id": "list1", "type": "list_sessions"}).to_string(),
        )
        .await
        .unwrap();
        let list1 = reply_to(&mut observer, "list1").await;
        let row1 = find_session_row(&list1, &session_id);
        assert_eq!(row1["worktree"], canonical_root);
        assert_eq!(row1["branch"], "feat/x");

        // A fresh subscribe snapshot carries it too.
        let snap2 = request_snapshot(&core, "observer", &mut observer, "sub2").await;
        let snap_row2 = snap2
            .as_array()
            .expect("snapshot is an array")
            .iter()
            .find(|r| r["sessionId"] == session_id)
            .expect("a snapshot row for the opened session");
        assert_eq!(snap_row2["worktree"], canonical_root);
        assert_eq!(snap_row2["branch"], "feat/x");

        // A branch change is re-read on the next snapshot and listing.
        std::fs::write(&head, "ref: refs/heads/next\n").unwrap();
        let snap3 = request_snapshot(&core, "observer", &mut observer, "sub3").await;
        let snap_row3 = snap3
            .as_array()
            .expect("snapshot is an array")
            .iter()
            .find(|r| r["sessionId"] == session_id)
            .expect("a snapshot row");
        assert_eq!(snap_row3["branch"], "next");
        core.handle(
            Some("observer"),
            &serde_json::json!({"id": "list2", "type": "list_sessions"}).to_string(),
        )
        .await
        .unwrap();
        let list2 = reply_to(&mut observer, "list2").await;
        let row2 = find_session_row(&list2, &session_id);
        assert_eq!(row2["branch"], "next");

        // A detached HEAD reports the worktree root but no branch.
        std::fs::write(&head, format!("{}\n", "a".repeat(40))).unwrap();
        core.handle(
            Some("observer"),
            &serde_json::json!({"id": "list3", "type": "list_sessions"}).to_string(),
        )
        .await
        .unwrap();
        let list3 = reply_to(&mut observer, "list3").await;
        let row3 = find_session_row(&list3, &session_id);
        assert_eq!(row3["worktree"], canonical_root);
        assert!(row3.get("branch").is_none(), "detached list row: {row3}");
        let snap4 = request_snapshot(&core, "observer", &mut observer, "sub4").await;
        let snap_row4 = snap4
            .as_array()
            .expect("snapshot is an array")
            .iter()
            .find(|r| r["sessionId"] == session_id)
            .expect("a snapshot row");
        assert_eq!(snap_row4["worktree"], canonical_root);
        assert!(
            snap_row4.get("branch").is_none(),
            "detached snapshot row: {snap_row4}"
        );

        // Removing the checkout marker drops the worktree fields from the next listing.
        std::fs::remove_file(root.join(".git")).unwrap();
        core.handle(
            Some("observer"),
            &serde_json::json!({"id": "list4", "type": "list_sessions"}).to_string(),
        )
        .await
        .unwrap();
        let list4 = reply_to(&mut observer, "list4").await;
        let row4 = find_session_row(&list4, &session_id);
        assert!(
            row4.get("worktree").is_none(),
            "removed checkout row: {row4}"
        );
        assert!(row4.get("branch").is_none());
    }

    async fn wait_for_open_worktree(
        reader: &mut tokio::io::BufReader<tokio::io::DuplexStream>,
        subscription_id: &str,
        session_id: &str,
        worktree: &str,
        branch: &str,
    ) -> serde_json::Value {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let record = tokio::time::timeout_at(deadline, next(reader))
                .await
                .unwrap_or_else(|_| {
                    panic!("no session_status for {session_id} with worktree {worktree} and branch {branch}")
                });
            if record["type"] == "session_status"
                && record["subscriptionId"] == subscription_id
                && record["sessionId"] == session_id
                && record["worktree"] == worktree
                && record["branch"] == branch
            {
                return record;
            }
        }
    }

    fn find_session_row<'a>(
        listed: &'a serde_json::Value,
        session_id: &str,
    ) -> &'a serde_json::Value {
        listed["data"]["sessions"]
            .as_array()
            .expect("list_sessions data.sessions is an array")
            .iter()
            .find(|row| row["sessionId"] == session_id)
            .expect("a listed row for the opened session")
    }

    async fn request_snapshot(
        core: &std::sync::Arc<HostCore>,
        connection: &str,
        reader: &mut tokio::io::BufReader<tokio::io::DuplexStream>,
        id: &str,
    ) -> serde_json::Value {
        core.handle(
            Some(connection),
            &serde_json::json!({"id": id, "type": "subscribe_sessions"}).to_string(),
        )
        .await
        .unwrap();
        let answer = reply_to(reader, id).await;
        assert_eq!(answer["success"], true, "subscribe {id} failed: {answer}");
        answer["data"]["snapshot"].clone()
    }

    // Review LOW 6: a claim naming a persona never takes a speculative park; a claim without one does.
    #[tokio::test]
    async fn a_claim_naming_a_persona_misses_a_parked_session() {
        // Parking opens a real (faux) session, which the session-less `test_core` host refuses.
        let directory = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(directory.path());
        let cwd = directory.path().to_string_lossy().into_owned();
        let parked = core
            .park_speculative_session(Some(&cwd), None, None)
            .await
            .expect("a parked session");
        assert_eq!(parked, crate::host_park_ledger::ParkOutcome::Parked);
        // `persona` is a present-value field: an explicit `null` still names a persona, so a claim naming none omits it.
        let claim = |persona: Option<serde_json::Value>| {
            let mut body = serde_json::json!({"id":"claim","type":"claim_session","cwd":cwd});
            if let Some(persona) = persona {
                body["persona"] = persona;
            }
            body
        };
        let with_persona: crate::rpc_types::RpcCommand =
            serde_json::from_value(claim(Some(serde_json::json!({"excludeTools":["write"]}))))
                .unwrap();
        let refused = core
            .claim_speculative_session(None, &with_persona, &serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(refused["claimed"], false);
        let without: crate::rpc_types::RpcCommand = serde_json::from_value(claim(None)).unwrap();
        let claimed = core
            .claim_speculative_session(None, &without, &serde_json::json!({}))
            .await
            .unwrap();
        assert!(claimed["sessionId"].is_string());
    }
    // senpi session-router-routing.ts `unload_session`: the router answers through `unloadSession`; a session with
    // no file yet is refused (nothing to reopen it by) and stays open.
    #[tokio::test]
    async fn unload_session_is_routed_and_a_fileless_session_is_refused_and_kept() {
        let temp = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(temp.path());
        let mut client = peer(&core, "c");
        let cwd = temp.path().to_string_lossy().into_owned();
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"o","type":"open_session","cwd":cwd}).to_string(),
        )
        .await
        .unwrap();
        let session_id = reply_to(&mut client, "o").await["data"]["sessionId"]
            .as_str()
            .unwrap()
            .to_owned();
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"u","type":"unload_session","sessionId":session_id,"children":"maybe"})
                .to_string(),
        )
        .await
        .unwrap();
        let invalid = reply_to(&mut client, "u").await;
        assert_eq!(invalid["success"], false);
        assert_eq!(
            invalid["error"],
            "children must be \"refuse\" or \"detach\"."
        );
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"u2","type":"unload_session","sessionId":session_id})
                .to_string(),
        )
        .await
        .unwrap();
        let refused = reply_to(&mut client, "u2").await;
        assert_eq!(refused["success"], true);
        assert_eq!(refused["data"]["outcome"], "refused");
        assert_eq!(refused["data"]["reason"], "unsupported");
        assert!(core.has_session(&session_id).await);
        assert!(
            core.advertised_capabilities()
                .iter()
                .any(|capability| capability == "unload_session")
        );
    }
    // senpi#7966: a host under memory pressure sheds what its settled in-process sessions hold.
    #[tokio::test]
    async fn releasing_settled_memory_reaches_an_open_in_process_session() {
        let temp = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(temp.path());
        let mut client = peer(&core, "c");
        core.handle(
            Some("c"),
            &serde_json::json!({
                "id": "o",
                "type": "open_session",
                "cwd": temp.path().to_string_lossy(),
                "sessionPath": temp.path().join("shed.jsonl").to_string_lossy()
            })
            .to_string(),
        )
        .await
        .unwrap();
        assert_eq!(reply_to(&mut client, "o").await["success"], true);
        let session = core.registry.lock().await.open_sessions().remove(0);
        session.with_session_manager_mut(|manager| {
            manager.append_message(
                serde_json::json!({"role":"user","content":"x".repeat(40 * 1024),"timestamp":1}),
            );
        });
        let resident =
            || session.with_session_manager(|manager| manager.resident_store_stats().blob_count);
        assert_eq!(resident(), 1);

        assert_eq!(core.release_settled_memory().await, 1);

        assert_eq!(resident(), 0);
    }
    // senpi#7966: a trim of the real host observers collects only after the settled sessions were released.
    #[tokio::test]
    async fn a_host_trim_releases_settled_sessions_before_it_collects() {
        let temp = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(temp.path());
        let mut client = peer(&core, "c");
        let open = |id: &str| {
            serde_json::json!({
                "id": id,
                "type": "open_session",
                "cwd": temp.path().to_string_lossy(),
                "sessionPath": temp.path().join(format!("{id}.jsonl")).to_string_lossy()
            })
            .to_string()
        };
        // The blob count the settled session still holds at each collection.
        let (collections, mut at_collect) = tokio::sync::mpsc::unbounded_channel();
        let settled = std::sync::Arc::new(std::sync::OnceLock::<
            maho_core::agent_session::AgentSession,
        >::new());
        let (_stop, stopped) = tokio::sync::watch::channel(false);
        let held = std::sync::Arc::clone(&settled);
        let observers = core.observe_with_trim(stopped, move |emit, sessions| {
            let mut baseline = Some(1u64 << 40);
            crate::host_zero_session_trim::ZeroSessionTrimmer::new(
                crate::host_zero_session_trim::ZeroSessionTrimmerOptions {
                    emit,
                    sessions,
                    now: Box::new(|| crate::connection_handler::now_ms() as u64),
                    monotonic_now: Box::new(|| 0),
                    // The first reading is the host's start; every later one is a growth step past it.
                    read_footprint: Box::new(move || {
                        crate::host_zero_session_trim::ProcessFootprint {
                            bytes: baseline.take().unwrap_or(
                                (1u64 << 40) + crate::host_zero_session_trim::TRIM_GROWTH_BYTES,
                            ),
                            measure: "test".to_owned(),
                        }
                    }),
                    collect: Box::new(move || {
                        if let Some(session) = held.get() {
                            let _ = collections.send(session.with_session_manager(|manager| {
                                manager.resident_store_stats().blob_count
                            }));
                        }
                        true
                    }),
                },
            )
        });

        core.handle(Some("c"), &open("kept")).await.unwrap();
        assert_eq!(reply_to(&mut client, "kept").await["success"], true);
        assert!(core.registry.lock().await.on_size_change.is_some());
        let session = core.registry.lock().await.open_sessions().remove(0);
        session.with_session_manager_mut(|manager| {
            manager.append_message(
                serde_json::json!({"role":"user","content":"x".repeat(40 * 1024),"timestamp":1}),
            );
        });
        assert_eq!(
            session.with_session_manager(|manager| manager.resident_store_stats().blob_count),
            1
        );
        assert!(settled.set(session).is_ok());

        core.handle(Some("c"), &open("closed")).await.unwrap();
        let opened = reply_to(&mut client, "closed").await;
        let close = serde_json::json!({
            "id": "close",
            "type": "close_session",
            "sessionId": opened["data"]["sessionId"]
        });
        core.handle(Some("c"), &close.to_string()).await.unwrap();
        assert_eq!(reply_to(&mut client, "close").await["success"], true);

        let blobs = tokio::time::timeout(std::time::Duration::from_secs(30), at_collect.recv())
            .await
            .expect("the trim collects")
            .expect("the trimmer is alive");
        assert_eq!(blobs, 0);
        while next(&mut client).await["type"] != "host_trimmed" {}
        observers.abort();
    }
    // senpi session-router-close.ts `tearDownUnloaded`: an idle session with a file unloads, its attached client
    // receives `session_parked { reason: "unloaded" }` naming the file, and the handle is gone.
    #[tokio::test]
    async fn an_idle_session_with_a_file_unloads_and_parks_as_unloaded() {
        let temp = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(temp.path());
        let mut client = peer(&core, "c");
        let cwd = temp.path().to_string_lossy().into_owned();
        let path = temp.path().join("s.jsonl").to_string_lossy().into_owned();
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"o","type":"open_session","cwd":cwd,"sessionPath":path})
                .to_string(),
        )
        .await
        .unwrap();
        let session_id = reply_to(&mut client, "o").await["data"]["sessionId"]
            .as_str()
            .unwrap()
            .to_owned();
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"u","type":"unload_session","sessionId":session_id})
                .to_string(),
        )
        .await
        .unwrap();
        let mut parked = None;
        let answer = loop {
            let record = next(&mut client).await;
            if record["type"] == "session_parked" {
                parked = Some(record);
            } else if record["id"] == "u" {
                break record;
            }
        };
        // senpi session-registry-open.ts keys and records the file by `canonicalSessionPath`: the host's spelling,
        // not the requested one (macOS /var -> /private/var, Windows 8.3 short names).
        let canonical =
            crate::session_path_key::canonical_session_path(std::path::Path::new(&path))
                .to_string_lossy()
                .into_owned();
        assert_eq!(answer["data"]["outcome"], "unloaded", "{answer}");
        assert_eq!(answer["data"]["sessionPath"], canonical.as_str());
        let parked = parked.expect("the park is sealed before the answer");
        assert_eq!(parked["reason"], "unloaded");
        assert_eq!(parked["sessionPath"], canonical.as_str());
        assert!(!core.has_session(&session_id).await);
    }
    // senpi#6484 (e657be5a20): a release and an unload answer the file and id of the session they acted on, read from
    // that session and never from the host's stored record of the handle.
    #[tokio::test]
    async fn release_and_unload_answer_the_session_they_acted_on_not_the_stored_record() {
        let temp = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(temp.path());
        let mut client = peer(&core, "c");
        let cwd = temp.path().to_string_lossy().into_owned();
        let mut opened = Vec::new();
        for name in ["released", "unloaded"] {
            let path = temp
                .path()
                .join(format!("{name}.jsonl"))
                .to_string_lossy()
                .into_owned();
            core.handle(
                Some("c"),
                &serde_json::json!({"id":name,"type":"open_session","cwd":cwd,"sessionPath":path})
                    .to_string(),
            )
            .await
            .unwrap();
            let handle = reply_to(&mut client, name).await["data"]["sessionId"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut registry = core.registry.lock().await;
            let entry = registry.get_mut(&handle).unwrap();
            let runtime = entry.runtime.clone().unwrap();
            // The stored record names another file and id: a reader that trusted it would answer them.
            entry.session_path = Some("/stale/record.jsonl".into());
            entry.durable_session_id = Some("stale-record".into());
            drop(registry);
            opened.push((
                handle,
                runtime.session().session_file().unwrap(),
                runtime.session().session_id(),
            ));
        }
        let (released, released_file, released_id) = &opened[0];
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"r","type":"release_session","sessionId":released,"reason":"takeover"})
                .to_string(),
        )
        .await
        .unwrap();
        let answer = reply_to(&mut client, "r").await;
        assert_eq!(answer["success"], true, "{answer}");
        assert_eq!(answer["data"]["session_path"], released_file.as_str());
        assert_eq!(answer["data"]["session_id"], released_id.as_str());
        let (unloaded, unloaded_file, _) = &opened[1];
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"u","type":"unload_session","sessionId":unloaded}).to_string(),
        )
        .await
        .unwrap();
        let answer = reply_to(&mut client, "u").await;
        assert_eq!(answer["data"]["outcome"], "unloaded", "{answer}");
        assert_eq!(answer["data"]["sessionPath"], unloaded_file.as_str());
    }
    /// Opens `name` at its own file under `dir` and answers its handle.
    async fn open_at(
        core: &std::sync::Arc<HostCore>,
        client: &mut tokio::io::BufReader<tokio::io::DuplexStream>,
        dir: &std::path::Path,
        name: &str,
    ) -> String {
        let path = dir
            .join(format!("{name}.jsonl"))
            .to_string_lossy()
            .into_owned();
        core.handle(
            Some("c"),
            &serde_json::json!({"id":name,"type":"open_session","cwd":dir.to_string_lossy(),"sessionPath":path})
                .to_string(),
        )
        .await
        .unwrap();
        reply_to(client, name).await["data"]["sessionId"]
            .as_str()
            .unwrap()
            .to_owned()
    }
    /// The runtime behind `handle`.
    async fn runtime_of(
        core: &HostCore,
        handle: &str,
    ) -> std::sync::Arc<maho_core::agent_session_runtime::AgentSessionRuntime> {
        core.registry
            .lock()
            .await
            .get(handle)
            .and_then(|entry| entry.runtime.clone())
            .unwrap()
    }
    /// The host's stored record of `handle`: what a release, an unload and a park read.
    async fn stored_record(core: &HostCore, handle: &str) -> (Option<String>, Option<String>) {
        let registry = core.registry.lock().await;
        let entry = registry.get(handle).unwrap();
        (entry.session_path.clone(), entry.durable_session_id.clone())
    }
    // senpi#6484 (9e9bea30ab): the host's record of a handle follows the session running behind it in the step that
    // swaps it. The replacement is driven on the session itself, so no host command syncs the record afterwards.
    #[tokio::test]
    async fn the_record_of_a_handle_follows_an_in_place_replacement_at_the_swap() {
        let temp = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(temp.path());
        let mut client = peer(&core, "c");
        let handle = open_at(&core, &mut client, temp.path(), "s1").await;
        let runtime = runtime_of(&core, &handle).await;
        let before = runtime.session().session_id();

        assert!(runtime.session().new_session(None).await.unwrap());

        let next_id = runtime.session().session_id();
        assert_ne!(next_id, before);
        assert_eq!(
            stored_record(&core, &handle).await,
            (runtime.session().session_file(), Some(next_id))
        );
    }
    // senpi#6484 rpc-release-after-replacement.test.ts: a release after `new_session` seals the new session's file, not
    // the replaced one, and answers that file and id.
    #[tokio::test]
    async fn a_release_after_a_replacement_seals_and_names_the_new_session() {
        let temp = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(temp.path());
        let mut client = peer(&core, "c");
        let handle = open_at(&core, &mut client, temp.path(), "s1").await;
        let runtime = runtime_of(&core, &handle).await;
        let old_file = runtime.session().session_file().unwrap();
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"n","type":"new_session","sessionId":handle}).to_string(),
        )
        .await
        .unwrap();
        assert_eq!(reply_to(&mut client, "n").await["success"], true);
        let (next_file, next_id) = (
            runtime.session().session_file().unwrap(),
            runtime.session().session_id(),
        );
        assert_ne!(next_file, old_file);

        core.handle(
    Some("c"),
    &serde_json::json!({"id":"r","type":"release_session","sessionId":handle,"reason":"takeover"})
.to_string(),
)
.await
.unwrap();

        let answer = reply_to(&mut client, "r").await;
        assert_eq!(answer["success"], true, "{answer}");
        assert_eq!(answer["data"]["session_path"], next_file.as_str());
        assert_eq!(answer["data"]["session_id"], next_id.as_str());
        let sealed = |file: &str| {
            maho_core::session_manager::load_entries_from_file(file)
                .iter()
                .any(|entry| {
                    entry["customType"] == crate::session_release::SESSION_RELEASED_ENTRY_TYPE
                })
        };
        assert!(sealed(&next_file));
        assert!(!sealed(&old_file));
    }
    /// Sends `switch_session` for `handle` onto `path` and answers the reply.
    async fn switch(
        core: &std::sync::Arc<HostCore>,
        client: &mut tokio::io::BufReader<tokio::io::DuplexStream>,
        handle: &str,
        path: &str,
    ) -> serde_json::Value {
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"sw","type":"switch_session","sessionId":handle,"sessionPath":path})
                .to_string(),
        )
        .await
        .unwrap();
        reply_to(client, "sw").await
    }
    // senpi 6495-switch-onto-held-file.test.ts (d7bd601bd2): a switch onto a session file another handle of this host
    // holds is refused session_path_in_use before anything is replaced, and both handles keep their sessions.
    #[tokio::test]
    async fn a_switch_onto_a_file_another_handle_holds_is_refused_before_anything_is_replaced() {
        let temp = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(temp.path());
        let mut client = peer(&core, "c");
        let a = open_at(&core, &mut client, temp.path(), "held-a").await;
        let b = open_at(&core, &mut client, temp.path(), "held-b").await;
        let (record_a, record_b) = (
            stored_record(&core, &a).await,
            stored_record(&core, &b).await,
        );
        let a_file = runtime_of(&core, &a)
            .await
            .session()
            .session_file()
            .unwrap();

        let answer = switch(&core, &mut client, &b, &a_file).await;

        assert_eq!(answer["success"], false, "{answer}");
        assert_eq!(answer["error"], "session_path_in_use");
        assert_eq!(answer["errorCode"], "session_path_in_use");
        assert_eq!(
            answer["errorData"],
            serde_json::json!({"reason": "held_by_another_handle"})
        );
        assert_eq!(stored_record(&core, &a).await, record_a);
        assert_eq!(stored_record(&core, &b).await, record_b);
        assert_eq!(
            Some(runtime_of(&core, &b).await.session().session_id()),
            record_b.1
        );
    }
    // senpi 6495-switch-onto-held-file.test.ts: a switch onto a file no handle holds still switches, and the record of
    // the handle names that file at once.
    #[tokio::test]
    async fn a_switch_onto_a_file_no_handle_holds_moves_the_record_to_it() {
        let temp = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(temp.path());
        let mut client = peer(&core, "c");
        let handle = open_at(&core, &mut client, temp.path(), "s1").await;
        let other = temp.path().join("other.jsonl");
        let header = serde_json::json!({"type":"session","version":3,"id":"other-session","timestamp":"2026-12-08T00:00:00.000Z","cwd":temp.path().to_string_lossy()});
        std::fs::write(&other, format!("{header}\n")).unwrap();

        let answer = switch(&core, &mut client, &handle, &other.to_string_lossy()).await;

        assert_eq!(answer["success"], true, "{answer}");
        let runtime = runtime_of(&core, &handle).await;
        assert_eq!(runtime.session().session_id(), "other-session");
        assert_eq!(
            stored_record(&core, &handle).await,
            (
                runtime.session().session_file(),
                Some("other-session".to_owned())
            )
        );
    }
    // senpi#6495: a switch that fails gives back the file it reserved, so a later open of that file is not refused.
    #[tokio::test]
    async fn a_failed_switch_gives_back_the_file_it_reserved() {
        let temp = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(temp.path());
        let mut client = peer(&core, "c");
        let handle = open_at(&core, &mut client, temp.path(), "s1").await;
        let missing = temp.path().join("missing.jsonl");

        let answer = switch(&core, &mut client, &handle, &missing.to_string_lossy()).await;

        assert_eq!(answer["success"], false, "{answer}");
        assert_ne!(answer["errorCode"], "session_path_in_use");
        let opened = open_at(&core, &mut client, temp.path(), "missing").await;
        assert_ne!(opened, handle);
        assert_eq!(
            stored_record(&core, &handle).await.0,
            runtime_of(&core, &handle).await.session().session_file()
        );
    }
    // senpi 50d042c49a: an unpersisted session switches onto no file at all, so that refusal stands before the held-file
    // check, even for a file another handle holds.
    #[tokio::test]
    async fn an_unpersisted_sessions_switch_onto_a_held_file_is_refused_as_not_persisted() {
        let temp = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(temp.path());
        let mut client = peer(&core, "c");
        let held = open_at(&core, &mut client, temp.path(), "held").await;
        let held_file = runtime_of(&core, &held)
            .await
            .session()
            .session_file()
            .unwrap();
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"m","type":"open_session","cwd":temp.path().to_string_lossy(),"persistence":"none"})
                .to_string(),
        )
        .await
        .unwrap();
        let memory_only = reply_to(&mut client, "m").await["data"]["sessionId"]
            .as_str()
            .unwrap()
            .to_owned();

        let answer = switch(&core, &mut client, &memory_only, &held_file).await;

        assert_eq!(
            answer["errorCode"],
            crate::session_persistence::RPC_ERROR_SESSION_NOT_PERSISTED,
            "{answer}"
        );
    }
    // senpi 655206c938: a memory-only session declines a control endpoint `unsupported_mode` even on a socket host and
    // creates no inbox, while a persistent session on the same host registers one.
    #[tokio::test]
    async fn a_memory_only_session_declines_a_control_endpoint_on_a_socket_host() {
        use maho_core::extensions::session_control_types::{
            ControlEndpointUnsupported, RegisterControlEndpointOptions, SessionControlActions as _,
            SessionControlRegistration,
        };
        let temp = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(temp.path());
        let _ = core
            .public_socket
            .set(temp.path().join("host.sock").to_string_lossy().into_owned());
        let mut client = peer(&core, "c");
        let persisted = open_at(&core, &mut client, temp.path(), "persisted").await;
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"m","type":"open_session","cwd":temp.path().to_string_lossy(),"persistence":"none"})
                .to_string(),
        )
        .await
        .unwrap();
        let memory_only = reply_to(&mut client, "m").await["data"]["sessionId"]
            .as_str()
            .unwrap()
            .to_owned();
        let inboxes = temp.path().join("inboxes");
        let mut registered = Vec::new();
        for handle in [&memory_only, &persisted] {
            let session = runtime_of(&core, handle).await.session().clone();
            // A first extension generation (`pi.session`) comes with an extension runner, as the sdk binds one.
            let ui = std::sync::Arc::new(crate::connection_handler::RpcExtensionUi::new(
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
            session.set_extension_runner(runner).await;
            let registration = session
                .session_control()
                .expect("the session's first extension generation")
                .register_control_endpoint(RegisterControlEndpointOptions {
                    inbox_dir: inboxes.join(handle).to_string_lossy().into_owned(),
                    drain: std::sync::Arc::new(|_: serde_json::Value| {
                        Box::pin(async { Ok(None) })
                            as futures::future::BoxFuture<
                                'static,
                                Result<Option<serde_json::Value>, String>,
                            >
                    }),
                    is_session_referenced: None,
                })
                .await;
            if let SessionControlRegistration::Unsupported { reason } = &registration {
                assert_eq!(*reason, ControlEndpointUnsupported::UnsupportedMode);
            }
            registered.push(matches!(
                registration,
                SessionControlRegistration::Registered { .. }
            ));
        }
        assert_eq!(registered, [false, true]);
        let created: Vec<String> = std::fs::read_dir(&inboxes)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(created, std::slice::from_ref(&persisted));
    }
    // senpi session-router-routing.ts `find_session` (senpi#6429): the router answers a durable-id lookup from its own
    // agent directory, with no session involved, refuses a request without the id, and advertises the capability.
    #[tokio::test]
    async fn find_session_answers_from_the_hosts_agent_directory_and_is_advertised() {
        let temp = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(temp.path());
        let mut client = peer(&core, "c");
        let folder = temp.path().join("sessions").join("--work--");
        std::fs::create_dir_all(&folder).unwrap();
        let id = "0197f6e4-4cf9-7f44-a2d8-f8f7f49ee9e5";
        let file = folder.join(format!("2026-11-11T00-00-00-000Z_{id}.jsonl"));
        let header = serde_json::json!({"type":"session","id":id,"cwd":"/work"});
        std::fs::write(&file, format!("{header}\n")).unwrap();
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"f","type":"find_session","durableSessionId":id}).to_string(),
        )
        .await
        .unwrap();
        let found = reply_to(&mut client, "f").await;
        let file_text = file.to_string_lossy().into_owned();
        assert_eq!(found["success"], true);
        assert_eq!(found["data"]["found"]["sessionPath"], file_text.as_str());
        assert_eq!(found["data"]["found"]["cwd"], "/work");
        assert_eq!(found["data"]["found"]["open"], false);
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"g","type":"find_session"}).to_string(),
        )
        .await
        .unwrap();
        let refused = reply_to(&mut client, "g").await;
        assert_eq!(refused["success"], false);
        assert_eq!(refused["errorCode"], "invalid_argument");
        assert!(
            core.advertised_capabilities()
                .iter()
                .any(|capability| capability == "find_session")
        );
    }

    // senpi `remembered-permissions.ts` (senpi#8870): the router lists and removes a project's remembered rules without
    // opening a session, and answers a broken store with the unavailable code.
    #[tokio::test]
    async fn remembered_permissions_route_through_the_host_and_report_a_broken_store() {
        use maho_core::permission_rules::{Action, Rule};
        let temp = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(temp.path());
        let mut client = peer(&core, "c");
        let project = temp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let cwd = project.to_string_lossy().into_owned();
        let rule = |pattern: &str| Rule {
            preset: false,
            narrow_only: false,
            permission: "bash".into(),
            pattern: pattern.into(),
            action: Action::Allow,
        };
        maho_core::permission_storage::append_approved(
            temp.path(),
            &project,
            &[rule("git *"), rule("ls *")],
        )
        .expect("seed store");
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"l","type":"list_remembered_permissions","cwd":cwd})
                .to_string(),
        )
        .await
        .unwrap();
        let listed = reply_to(&mut client, "l").await;
        assert_eq!(listed["success"], true, "{listed}");
        assert_eq!(listed["data"]["rules"].as_array().unwrap().len(), 2);
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"r","type":"remove_remembered_permission","cwd":cwd,"all":true})
                .to_string(),
        )
        .await
        .unwrap();
        let removed = reply_to(&mut client, "r").await;
        assert_eq!(removed["success"], true, "{removed}");
        assert_eq!(removed["data"]["removed"], 2);
        let store = maho_core::permission_storage::approved_store_path(temp.path(), &project);
        std::fs::remove_file(&store).unwrap();
        std::fs::create_dir(&store).unwrap();
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"b","type":"list_remembered_permissions","cwd":cwd})
                .to_string(),
        )
        .await
        .unwrap();
        let broken = reply_to(&mut client, "b").await;
        assert_eq!(broken["success"], false, "{broken}");
        assert_eq!(
            broken["errorCode"],
            crate::remembered_permissions::RPC_ERROR_REMEMBERED_PERMISSIONS_UNAVAILABLE
        );
    }
    // omo #13031 (`open_session_fork`): `forkFrom` names a session of this host by its durable id; the open copies its file
    // into a new one under the open's durable id and opens that, leaving the source as it was. A source no file of this
    // host carries is refused typed, a fork cannot also name a file to open, and the capability is advertised.
    #[tokio::test]
    async fn open_session_fork_from_opens_a_copy_of_a_session_this_host_holds() {
        let temp = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(temp.path());
        let mut client = peer(&core, "c");
        let cwd = temp.path().to_string_lossy().into_owned();
        let folder = std::path::PathBuf::from(
            maho_core::session_manager::get_default_session_dir_path(&cwd, &cwd),
        );
        std::fs::create_dir_all(&folder).unwrap();
        let source_id = "0197f6e4-4cf9-7f44-a2d8-f8f7f49ee9e5";
        let fork_id = "0197f6e4-4cf9-7f44-a2d8-f8f7f49ee9f1";
        let unknown_id = "0197f6e4-4cf9-7f44-a2d8-f8f7f49ee9d7";
        let source = folder.join(format!("2026-11-11T00-00-00-000Z_{source_id}.jsonl"));
        let header = serde_json::json!({"type":"session","version":3,"id":source_id,"timestamp":"2026-11-11T00:00:00.000Z","cwd":cwd});
        let message = serde_json::json!({"type":"message","id":"u1","parentId":null,"timestamp":"2026-11-11T00:00:01.000Z","message":{"role":"user","content":"remember 42","timestamp":1}});
        let source_text = format!("{header}\n{message}\n");
        std::fs::write(&source, &source_text).unwrap();

        core.handle(
            Some("c"),
            &serde_json::json!({"id":"o","type":"open_session","forkFrom":source_id,"durableSessionId":fork_id})
                .to_string(),
        )
        .await
        .unwrap();
        let opened = reply_to(&mut client, "o").await;
        assert_eq!(opened["success"], true, "{opened}");
        let fork = std::fs::read_dir(&folder)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.to_string_lossy()
                    .ends_with(&format!("_{fork_id}.jsonl"))
            })
            .expect("the fork is a new file in the source's folder");
        let entries: Vec<serde_json::Value> = std::fs::read_to_string(&fork)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(entries[0]["type"], "session");
        assert_eq!(entries[0]["id"], fork_id);
        assert!(
            entries[0]["parentSession"]
                .as_str()
                .is_some_and(|parent| parent.ends_with(&format!("_{source_id}.jsonl"))),
            "{}",
            entries[0]
        );
        assert!(
            entries
                .iter()
                .any(|entry| entry["message"]["content"] == "remember 42")
        );
        assert_eq!(std::fs::read_to_string(&source).unwrap(), source_text);
        let rows = core.list_rows(true).await;
        assert!(
            rows.iter().any(|row| row["durableSessionId"] == fork_id),
            "{rows:?}"
        );

        core.handle(
            Some("c"),
            &serde_json::json!({"id":"n","type":"open_session","forkFrom":unknown_id}).to_string(),
        )
        .await
        .unwrap();
        let refused = reply_to(&mut client, "n").await;
        assert_eq!(refused["success"], false, "{refused}");
        assert_eq!(refused["error"], "fork_source_not_local");
        assert_eq!(refused["errorCode"], "fork_source_not_local");
        assert_eq!(refused["errorData"]["forkFrom"], unknown_id);

        core.handle(
            Some("c"),
            &serde_json::json!({"id":"b","type":"open_session","forkFrom":source_id,"sessionPath":source})
                .to_string(),
        )
        .await
        .unwrap();
        let both = reply_to(&mut client, "b").await;
        assert_eq!(both["success"], false, "{both}");
        assert!(
            both["error"]
                .as_str()
                .is_some_and(|error| error.starts_with("invalid_launch_profile")),
            "{both}"
        );
        assert!(
            core.advertised_capabilities()
                .iter()
                .any(|capability| capability == "open_session_fork")
        );
    }
    #[test]
    fn open_child_sessions_name_rows_naming_the_session_as_parent_or_root() {
        let rows = [
            serde_json::json!({"sessionId":"rpc-1","durableSessionId":"p","context":{}}),
            serde_json::json!({"sessionId":"rpc-2","durableSessionId":"c1","context":{"parent_session_id":"p"}}),
            serde_json::json!({"sessionId":"rpc-3","durableSessionId":"c2","context":{"root_session_id":"p"}}),
            serde_json::json!({"sessionId":"rpc-4","durableSessionId":"x","context":{"parent_session_id":"q"}}),
        ];
        assert_eq!(open_child_session_ids(&rows, "p"), vec!["rpc-2", "rpc-3"]);
        // LOW 7: a matching row with no session id still counts for the refusal.
        let rows = [
            serde_json::json!({"durableSessionId":"c1","context":{"parent_session_id":"p"}}),
            serde_json::json!({"sessionId":"rpc-2","durableSessionId":"c2","context":{"root_session_id":"p"}}),
        ];
        assert_eq!(open_child_session_count(&rows, "p"), 2);
        assert_eq!(open_child_session_ids(&rows, "p"), vec!["rpc-2"]);
    }
    // senpi-rpc-session-13 (`connectionLeft`): a connection that stops attaching ends the relocation request that
    // was asked of it, through the session binding.
    #[tokio::test]
    async fn a_dropped_connection_ends_the_relocation_request_it_was_asked() {
        let temp = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(temp.path());
        let mut client = peer(&core, "c");
        let cwd = temp.path().to_string_lossy().into_owned();
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"o","type":"open_session","cwd":cwd}).to_string(),
        )
        .await
        .unwrap();
        let session_id = reply_to(&mut client, "o").await["data"]["sessionId"]
            .as_str()
            .unwrap()
            .to_owned();
        let binding = core
            .bindings
            .lock()
            .await
            .get(&session_id)
            .cloned()
            .unwrap();
        let relocation = binding.relocation().clone();
        let (asked_tx, mut asked_rx) = tokio::sync::oneshot::channel();
        let mut asking = Box::pin(relocation.targets(Some("c"), move |record| {
            let _ = asked_tx.send(record);
        }));
        assert!(futures::poll!(&mut asking).is_pending());
        let asked = asked_rx
            .try_recv()
            .expect("the request is sent to the connection");
        assert_eq!(asked["method"], "list_relocation_targets");
        core.release_connection("c").await;
        let answer = asking.await;
        assert_eq!(answer["reason"], "app_disconnected");
    }
    #[tokio::test]
    async fn tells_the_opener_its_queue_position_before_the_open_completes() {
        let temp = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(temp.path());
        let mut client = peer(&core, "c1");
        let cwd = temp.path().to_string_lossy().into_owned();
        core.handle(
            Some("c1"),
            &serde_json::json!({"id":"open-1","type":"open_session","cwd":cwd}).to_string(),
        )
        .await
        .unwrap();
        // The queued record precedes the open's reply and never wears the response-id field.
        let queued = loop {
            let record = next(&mut client).await;
            assert_ne!(
                record["id"], "open-1",
                "the queued record precedes the reply"
            );
            if record["type"] == "queued" {
                break record;
            }
        };
        assert_eq!(queued["type"], "queued");
        assert_eq!(queued["for_request"], "open-1");
        assert_eq!(queued["position"], 1.0);
        assert_eq!(queued["in_flight"], 0.0);
        assert!(queued.get("id").is_none());
        assert_eq!(reply_to(&mut client, "open-1").await["success"], true);
        assert!(core.opens_by_connection.lock().unwrap().is_empty());
    }
    // senpi `openWithBarrier`: an open already accepted anywhere on the host counts toward the position, and a
    // connection's release settles only after its opens did.
    #[tokio::test]
    async fn a_concurrent_open_counts_every_open_in_flight_and_release_waits_for_it() {
        let core = idle_core();
        let mut second = peer(&core, "c2");
        let first = core.open_barrier(Some("c1"), Some("open-1")).unwrap();
        let barrier = core.open_barrier(Some("c2"), Some("open-2")).unwrap();
        let queued = loop {
            let record = next(&mut second).await;
            if record["type"] == "queued" {
                break record;
            }
        };
        assert_eq!(
            (queued["position"].as_f64(), queued["in_flight"].as_f64()),
            (Some(2.0), Some(1.0))
        );
        // A stdio open has no connection and no barrier.
        assert!(core.open_barrier(None, Some("open-3")).is_none());
        let mut released = Box::pin(core.release_connection("c2"));
        assert!(
            futures::poll!(&mut released).is_pending(),
            "the release waits for the open in flight"
        );
        drop(barrier);
        released.await;
        assert!(!core.opens_by_connection.lock().unwrap().contains_key("c2"));
        drop(first);
        assert!(core.opens_by_connection.lock().unwrap().is_empty());
    }
    // senpi#6444 / senpi#6449: `release_session` (for `move` or `takeover`) and `close_session` drop the
    // session's entry in the endpoint's handover-parked record so the next host on the same endpoint never
    // reopens a file handed to another runtime or explicitly closed, while a refused release keeps it.
    #[tokio::test]
    async fn a_released_or_closed_session_leaves_no_handover_parked_entry() {
        let temp = tempfile::tempdir().unwrap();
        let daemon_dir = temp.path().join("daemon");
        std::fs::create_dir_all(&daemon_dir).unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(temp.path());
        core.set_handover_parked_dir(daemon_dir.clone());
        let mut client = peer(&core, "c");
        let cwd = temp.path().to_string_lossy().into_owned();

        for (index, command_fn, expected_success, expected_kept) in [
            (
                1,
                (|session_id: String| {
                    serde_json::json!({
                        "id": "rel-move",
                        "type": "release_session",
                        "sessionId": session_id,
                        "reason": "move",
                        "moveId": "move-6444",
                        "target": "laptop"
                    })
                }) as fn(String) -> serde_json::Value,
                true,
                0usize,
            ),
            (
                2,
                |session_id: String| {
                    serde_json::json!({
                        "id": "rel-takeover",
                        "type": "release_session",
                        "sessionId": session_id,
                        "reason": "takeover"
                    })
                },
                true,
                0usize,
            ),
            (
                3,
                |session_id: String| {
                    serde_json::json!({
                        "id": "close-last",
                        "type": "close_session",
                        "sessionId": session_id
                    })
                },
                true,
                0usize,
            ),
            (
                4,
                |session_id: String| {
                    serde_json::json!({
                        "id": "rel-unknown",
                        "type": "release_session",
                        "sessionId": session_id,
                        "reason": "archive"
                    })
                },
                false,
                1usize,
            ),
        ] {
            let path = temp
                .path()
                .join(format!("s-{index}.jsonl"))
                .to_string_lossy()
                .into_owned();
            let open_id = format!("open-{index}");
            core.handle(
                Some("c"),
                &serde_json::json!({
                    "id": open_id,
                    "type": "open_session",
                    "cwd": cwd,
                    "sessionPath": path,
                    "retain_on_disconnect": true
                })
                .to_string(),
            )
            .await
            .unwrap();
            let session_id = reply_to(&mut client, &open_id).await["data"]["sessionId"]
                .as_str()
                .unwrap()
                .to_owned();
            crate::host_handover_parked::record_handover_parked_session(
                &daemon_dir,
                &crate::host_handover_parked::HandoverParkedEntry {
                    session_path: path.clone(),
                    retain_on_disconnect: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            assert_eq!(
                crate::host_handover_parked::read_handover_parked_sessions(&daemon_dir)
                    .await
                    .len(),
                1
            );

            let cmd = command_fn(session_id);
            let cmd_id = cmd["id"].as_str().unwrap().to_owned();
            core.handle(Some("c"), &cmd.to_string()).await.unwrap();
            let answer = reply_to(&mut client, &cmd_id).await;
            assert_eq!(answer["success"], expected_success);
            assert_eq!(
                crate::host_handover_parked::read_handover_parked_sessions(&daemon_dir)
                    .await
                    .len(),
                expected_kept
            );
            crate::host_handover_parked::clear_handover_parked_session(&daemon_dir, &path).await;
        }
    }

    #[tokio::test]
    async fn reclaim_seals_session_closed_to_attached_connections_only() {
        let temp = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(temp.path());
        let mut owner = peer(&core, "a");
        let mut bystander = peer(&core, "b");
        let cwd = temp.path().to_string_lossy().into_owned();
        let path = temp.path().join("s.jsonl").to_string_lossy().into_owned();
        core.handle(
            Some("a"),
            &serde_json::json!({"id":"o","type":"open_session","cwd":cwd,"sessionPath":path})
                .to_string(),
        )
        .await
        .unwrap();
        let session_id = reply_to(&mut owner, "o").await["data"]["sessionId"]
            .as_str()
            .unwrap()
            .to_owned();
        let durable = core
            .live_identity(&session_id)
            .await
            .and_then(|(_, durable, _)| durable)
            .unwrap();
        core.handle(
            Some("a"),
            &serde_json::json!({"id":"k","type":"reclaim_session","sessionPath":path,"durableSessionId":durable,"expectedHostInstance":crate::protocol_identity::host_instance_id()})
                .to_string(),
        )
        .await
        .unwrap();
        let closed = loop {
            let record = next(&mut owner).await;
            if record["type"] == "session_closed" {
                break record;
            }
            assert_ne!(record["id"], "k", "the reclaim answered before its seal");
        };
        assert_eq!(closed["reason"], "client_close");
        assert_eq!(reply_to(&mut owner, "k").await["success"], true);
        // The unattached connection's next record is its own reply, not the reclaimed session's seal.
        core.handle(
            Some("b"),
            &serde_json::json!({"id":"m","type":"set_client_info","width":40}).to_string(),
        )
        .await
        .unwrap();
        loop {
            let record = next(&mut bystander).await;
            assert_ne!(record["type"], "session_closed");
            if record["id"] == "m" {
                break;
            }
        }
    }
    #[tokio::test]
    async fn open_session_merges_the_validated_spawned_by_into_the_launch_profile() {
        let (profile_tx, mut profiles) = tokio::sync::mpsc::unbounded_channel();
        let create_runtime: HostRuntimeFactory = std::sync::Arc::new(
            move |profile: crate::session_registry::RpcSessionLaunchProfile| {
                let _ = profile_tx.send(profile);
                Box::pin(async { Err("the profile is all this test needs".to_owned()) })
                    as std::pin::Pin<
                        Box<
                            dyn std::future::Future<
                                    Output = Result<
                                        maho_core::agent_session_runtime::AgentSessionRuntime,
                                        String,
                                    >,
                                > + Send,
                        >,
                    >
            },
        );
        let core = std::sync::Arc::new(HostCore::new(
            HostCoreOptions {
                agent_dir: std::path::PathBuf::from("/tmp"),
                cwd: "/tmp".to_owned(),
                create_runtime,
                capabilities: Vec::new(),
                close_grace_ms: 0,
                on_telemetry_containment_lost: None,
            },
            std::sync::Arc::new(crate::session_event_writer::SessionWriterActor::new(
                tokio::io::sink(),
            )),
        ));
        let _client = peer(&core, "c");
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"o","type":"open_session","cwd":"/tmp","spawnedBy":{"parentSessionId":"p","rootSessionId":"r","taskId":"t"}})
                .to_string(),
        )
        .await
        .unwrap();
        let profile = profiles
            .try_recv()
            .expect("the open reached the runtime factory");
        assert_eq!(
            profile.spawned_by,
            Some(maho_core::session_lifecycle_types::SpawnedBy {
                parent_session_id: "p".into(),
                root_session_id: "r".into(),
                task_id: "t".into(),
            })
        );
    }
    /// senpi `hostSessionContext(...).host_socket`: the holder endpoint an open names carries the public socket
    /// the session is reachable on, which is where its extensions read their own `host_socket` from.
    #[tokio::test]
    async fn an_open_on_a_socket_host_names_that_socket_on_its_holder_endpoint() {
        let (profile_tx, mut profiles) = tokio::sync::mpsc::unbounded_channel();
        let create_runtime: HostRuntimeFactory = std::sync::Arc::new(
            move |profile: crate::session_registry::RpcSessionLaunchProfile| {
                let _ = profile_tx.send(profile);
                Box::pin(async { Err("the profile is all this test needs".to_owned()) })
                    as std::pin::Pin<
                        Box<
                            dyn std::future::Future<
                                    Output = Result<
                                        maho_core::agent_session_runtime::AgentSessionRuntime,
                                        String,
                                    >,
                                > + Send,
                        >,
                    >
            },
        );
        let core = std::sync::Arc::new(HostCore::new(
            HostCoreOptions {
                agent_dir: std::path::PathBuf::from("/tmp"),
                cwd: "/tmp".to_owned(),
                create_runtime,
                capabilities: Vec::new(),
                close_grace_ms: 0,
                on_telemetry_containment_lost: None,
            },
            std::sync::Arc::new(crate::session_event_writer::SessionWriterActor::new(
                tokio::io::sink(),
            )),
        ));
        let _client = peer(&core, "c");
        let open =
            |id: &str| serde_json::json!({"id":id,"type":"open_session","cwd":"/tmp"}).to_string();
        // A host that serves no socket names none, so its sessions carry no `host_socket`.
        core.handle(Some("c"), &open("o")).await.unwrap();
        let stdio = profiles
            .try_recv()
            .expect("the open reached the runtime factory");
        assert_eq!(
            stdio
                .holder_endpoint
                .as_ref()
                .and_then(|endpoint| endpoint.host_socket.as_deref()),
            None
        );
        // A socket host names the endpoint its sessions are reachable on.
        let _ = core.public_socket.set("/run/host.sock".to_owned());
        core.handle(Some("c"), &open("o2")).await.unwrap();
        let hosted = profiles
            .try_recv()
            .expect("the second open reached the runtime factory");
        assert_eq!(
            hosted
                .holder_endpoint
                .as_ref()
                .and_then(|endpoint| endpoint.host_socket.as_deref()),
            Some("/run/host.sock")
        );
    }
    /// A worker host runs each session in a child that takes that session's holder lease itself, so
    /// the host must not refuse the open from its own holder read.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_worker_host_leaves_the_held_check_to_the_worker() {
        use crate::connection_handler::test_support::{held_session_file, plant_foreign_holder};
        let temp = tempfile::tempdir().unwrap();
        let path = held_session_file(temp.path())
            .to_string_lossy()
            .into_owned();
        // The plant kills itself on drop; the lease it planted is what the guard reads.
        let _holder = plant_foreign_holder(&path, "held").await;
        let script = format!(
            r#"while IFS= read -r line; do
  r=$(printf '%s' "$line" | sed -n 's/.*"request":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"type":"prepare"'*) printf '{{"type":"prepared","request":%s,"sessionPath":"{path}"}}\n' "$r" ;;
    *'"type":"commit"'*) printf '{{"type":"ready","request":%s,"snapshot":{{"state":{{"sessionId":"d"}},"sessionPath":"{path}","liveSessionPaths":["{path}"],"busy":false,"streaming":false}}}}\n' "$r" ;;
    *'"request":'*) printf '{{"type":"result","request":%s}}\n' "$r" ;;
  esac
done"#
        );
        let spawn: crate::session_worker_client::SpawnSessionWorker =
            std::sync::Arc::new(move || {
                tokio::process::Command::new("sh")
                    .arg("-c")
                    .arg(&script)
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .kill_on_drop(true)
                    .spawn()
            });
        let core = std::sync::Arc::try_unwrap(idle_core())
            .ok()
            .expect("the idle core is uniquely owned")
            .with_worker_registry(crate::worker_session_registry::WorkerSessionRegistry::new(
                serde_json::json!({}),
                spawn,
                0,
            ));
        let core = std::sync::Arc::new(core);
        let mut client = peer(&core, "c");
        let open = serde_json::json!({"id":"o","type":"open_session","cwd":temp.path(),"sessionPath":path})
            .to_string();
        core.handle(Some("c"), &open).await.unwrap();
        let opened = reply_to(&mut client, "o").await;
        assert_ne!(
            opened["errorCode"],
            crate::session_held::RPC_ERROR_SESSION_HELD,
            "{opened}"
        );
    }
    /// A worker-runtime host whose worker is a stand-in shell loop for `path`: it answers prepare with the
    /// path and commit with an idle snapshot of durable session "d" (running the shell `on_commit` first),
    /// then stays up.
    #[cfg(unix)]
    fn stand_in_worker_core(path: &str, on_commit: &str) -> std::sync::Arc<HostCore> {
        stand_in_worker_core_in(path, on_commit, std::path::PathBuf::from("/tmp"))
    }

    /// [`stand_in_worker_core`] with the host's agent directory chosen by the caller, so a test can place the
    /// retirement store it wants the close to meet.
    #[cfg(unix)]
    fn stand_in_worker_core_in(
        path: &str,
        on_commit: &str,
        agent_dir: std::path::PathBuf,
    ) -> std::sync::Arc<HostCore> {
        let script = format!(
            r#"while IFS= read -r line; do
  r=$(printf '%s' "$line" | sed -n 's/.*"request":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"type":"prepare"'*) printf '{{"type":"prepared","request":%s,"sessionPath":"{path}"}}\n' "$r" ;;
    *'"type":"commit"'*) {on_commit} printf '{{"type":"ready","request":%s,"snapshot":{{"state":{{"sessionId":"d"}},"sessionPath":"{path}","liveSessionPaths":["{path}"],"busy":false,"streaming":false}}}}\n' "$r" ;;
    *'"request":'*) printf '{{"type":"result","request":%s}}\n' "$r" ;;
  esac
done"#
        );
        let spawn: crate::session_worker_client::SpawnSessionWorker =
            std::sync::Arc::new(move || {
                tokio::process::Command::new("sh")
                    .arg("-c")
                    .arg(&script)
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .kill_on_drop(true)
                    .spawn()
            });
        let core = std::sync::Arc::try_unwrap(idle_core_in(agent_dir))
            .ok()
            .expect("the idle core is uniquely owned")
            .with_worker_registry(crate::worker_session_registry::WorkerSessionRegistry::new(
                serde_json::json!({}),
                spawn,
                0,
            ));
        std::sync::Arc::new(core)
    }

    /// senpi#7626 review (a): the worker close path. A retirement that cannot be recorded still ends the worker
    /// FIRST - its registry entry and its park record leave - and only then answers the typed fault, so a retry
    /// finds nothing to close instead of failing again.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_worker_close_that_cannot_retire_still_ends_the_worker_and_answers_the_fault() {
        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let path = temp.path().join("s.jsonl").to_string_lossy().into_owned();
        // The transcript names durable session "d".
        std::fs::write(&path, "{\"type\":\"session\",\"version\":3,\"id\":\"d\"}\n").unwrap();
        let store = agent_dir.join("retired-sessions");
        std::fs::create_dir_all(&store).unwrap();
        let core = stand_in_worker_core_in(&path, ":;", agent_dir.clone());
        // A park record this close must clear, whichever spelling it was recorded under.
        let daemon_dir = temp.path().join("daemon");
        core.set_handover_parked_dir(daemon_dir.clone());
        let parked = crate::host_handover_parked::HandoverParkedEntry {
            session_path: path.clone(),
            durable_session_id: Some("d".into()),
            ..Default::default()
        };
        crate::host_handover_parked::record_handover_parked_session(&daemon_dir, &parked)
            .await
            .unwrap();
        assert!(
            !crate::host_handover_parked::read_handover_parked_sessions(&daemon_dir)
                .await
                .is_empty()
        );

        let mut client = peer(&core, "c");
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"o","type":"open_session","cwd":temp.path(),"sessionPath":path})
                .to_string(),
        )
        .await
        .unwrap();
        let opened = reply_to(&mut client, "o").await;
        assert_eq!(opened["success"], true, "{opened}");
        let handle = opened["data"]["sessionId"].as_str().unwrap().to_owned();
        // Only now is the marker damaged: the session is open, and its retirement read is what the close meets.
        // (A damaged marker before the open refuses the open itself, which is a different test.)
        std::fs::write(store.join("d.json"), "{").unwrap();

        core.handle(
            Some("c"),
            &serde_json::json!({"id":"c","type":"close_session","sessionId":handle,"retire":true})
                .to_string(),
        )
        .await
        .unwrap();
        let closed = reply_to(&mut client, "c").await;
        assert_eq!(closed["success"], false, "{closed}");
        assert_eq!(closed["errorCode"], "retirement_failed");
        assert_eq!(
            closed["errorData"],
            serde_json::json!({
                "detail": "retirement_marker_unavailable",
                "marker": "retired-sessions/d.json",
                "action": "repair_retirement_marker",
            })
        );
        // No answer names this host's own agent directory; only the host log keeps the path.
        assert!(
            !closed
                .to_string()
                .contains(&agent_dir.to_string_lossy().into_owned())
        );
        // The close itself ended the worker: its registry entry is gone and its park record is cleared.
        let workers = core.workers.clone().unwrap();
        assert_eq!(
            workers.with_entry(&handle, |entry| entry.close.attachments),
            None,
            "the worker's registry entry left with the close"
        );
        assert!(
            crate::host_handover_parked::read_handover_parked_sessions(&daemon_dir)
                .await
                .iter()
                .all(|entry| entry.session_path != path),
            "the closed session's park record was cleared"
        );
        // The operator's marker is untouched: the refusal is what tells them to repair it.
        assert_eq!(std::fs::read_to_string(store.join("d.json")).unwrap(), "{");
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn a_worker_reattach_to_a_sealed_session_is_refused_at_open() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("s.jsonl").to_string_lossy().into_owned();
        let core = stand_in_worker_core(&path, ":;");
        let mut client = peer(&core, "c");
        let open = serde_json::json!({"id":"o","type":"open_session","cwd":temp.path(),"sessionPath":path})
            .to_string();
        core.handle(Some("c"), &open).await.unwrap();
        let opened = reply_to(&mut client, "o").await;
        let session_id = opened["data"]["sessionId"].as_str().unwrap().to_owned();
        let reserved = core
            .default_writer
            .reserve_close_response(&session_id, &serde_json::json!({}), true)
            .unwrap()
            .unwrap();
        core.default_writer
            .complete_close_response(reserved, &session_id, serde_json::json!({}), true, None)
            .unwrap();
        let reopen = serde_json::json!({"id":"o2","type":"open_session","cwd":temp.path(),"sessionPath":path})
            .to_string();
        core.handle(Some("c"), &reopen).await.unwrap();
        let refused = reply_to(&mut client, "o2").await;
        assert_eq!(refused["errorCode"], "session_output_overflow");
        assert_eq!(refused["errorData"]["action"], "unload_and_reopen");
        let workers = core.workers.clone().unwrap();
        assert_eq!(
            workers.with_entry(&session_id, |entry| entry.close.attachments),
            Some(1)
        );
    }
    /// senpi#7974: a worker-runtime open's reply names the durable id its registry entry carries.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_worker_open_reply_names_the_durable_id_its_registry_entry_carries() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("s.jsonl").to_string_lossy().into_owned();
        let core = stand_in_worker_core(&path, ":;");
        let mut client = peer(&core, "c");
        let open = serde_json::json!({"id":"o","type":"open_session","cwd":temp.path(),"sessionPath":path})
            .to_string();
        core.handle(Some("c"), &open).await.unwrap();
        let opened = reply_to(&mut client, "o").await;
        assert_eq!(opened["success"], true, "{opened}");
        let handle = opened["data"]["sessionId"].as_str().unwrap().to_owned();
        let recorded = core
            .workers
            .as_ref()
            .unwrap()
            .with_entry(&handle, |entry| entry.durable_session_id.clone())
            .flatten();
        assert_eq!(recorded.as_deref(), Some("d"));
        assert_eq!(
            opened["data"]["durableSessionId"].as_str(),
            recorded.as_deref()
        );
    }
    /// senpi#7380: an idle sweep leaves a retained worker session resident while its park record lacks a launch
    /// choice and its worker has no snapshot to supply one; it closes nothing and writes no record.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_idle_sweep_keeps_a_retained_worker_session_with_an_incomplete_park_resident() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("s.jsonl").to_string_lossy().into_owned();
        let core = stand_in_worker_core(&path, ":;");
        let mut client = peer(&core, "c");
        let open = serde_json::json!({"id":"o","type":"open_session","cwd":temp.path(),"sessionPath":path})
            .to_string();
        core.handle(Some("c"), &open).await.unwrap();
        let opened = reply_to(&mut client, "o").await;
        let handle = opened["data"]["sessionId"].as_str().unwrap().to_owned();
        let daemon_dir = temp.path().join("daemon");
        std::fs::create_dir_all(&daemon_dir).unwrap();
        core.set_handover_parked_dir(daemon_dir.clone());
        let workers = core.workers.clone().unwrap();
        let (snapshotless, _outbox) =
            crate::session_worker_client::SessionWorkerClient::detached_for_test();
        workers
            .with_entry(&handle, |entry| {
                entry.close.retain_on_disconnect = true;
                entry.worker = std::sync::Arc::new(snapshotless);
            })
            .expect("the opened entry");
        let decided = workers
            .with_entry(&handle, |entry| entry.last_command_at)
            .expect("the opened entry");
        core.evict_idle_session(&handle, decided).await;
        // The record's other inputs are all present, so only its missing model and thinking level keep it.
        assert_eq!(
            workers.with_entry(&handle, |entry| (
                entry.close.state,
                entry.session_path.is_some()
            )),
            Some((crate::session_registry::RpcSessionState::Open, true))
        );
        assert!(
            crate::host_handover_parked::read_handover_parked_sessions(&daemon_dir)
                .await
                .is_empty()
        );
    }
    /// The in-process post-open recheck reads the runtime's own durable id: a lease on it that the pre-check
    /// (keyed by the id the open named) missed refuses the open and disposes the fresh runtime, even when
    /// the open asked to be retained.
    #[tokio::test]
    async fn an_in_process_open_refused_at_its_recheck_disposes_the_runtime() {
        use crate::session_held::test_support::plant_foreign_holder;
        let temp = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, mut disposed) = gated_core(temp.path());
        let path = temp.path().join("p.jsonl").to_string_lossy().into_owned();
        std::fs::write(&path, "{\"type\":\"session\",\"id\":\"A\"}\n").unwrap();
        let holder = plant_foreign_holder(&path, "A").await;
        let mut owner = peer(&core, "a");
        core.handle(
            Some("a"),
            &serde_json::json!({"id":"o","type":"open_session","cwd":temp.path().to_string_lossy(),"sessionPath":path,"durableSessionId":"pre","retain_on_disconnect":true})
                .to_string(),
        )
        .await
        .unwrap();
        let refused = reply_to(&mut owner, "o").await;
        assert_eq!(
            refused["errorCode"],
            crate::session_held::RPC_ERROR_SESSION_HELD,
            "{refused}"
        );
        assert_eq!(refused["errorData"]["holders"][0]["pid"], holder.pid());
        assert_eq!(core.registry.lock().await.size(), 0);
        tokio::time::timeout(std::time::Duration::from_secs(10), disposed.recv())
            .await
            .expect("the refused runtime is disposed in time")
            .expect("the dispose hook ran");
    }
    /// A foreign lease that appears while a worker-runtime open is in flight is caught once the worker owns
    /// the session: the open is refused and the fresh worker torn down, even when the open asked to be retained.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_holder_that_appears_during_a_worker_open_rolls_the_open_back() {
        use crate::session_held::test_support::plant_foreign_holder;
        let temp = tempfile::tempdir().unwrap();
        let staging = temp.path().join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        let holder = plant_foreign_holder(&staging.join("s.jsonl").to_string_lossy(), "d").await;
        let path = temp.path().join("s.jsonl").to_string_lossy().into_owned();
        // The lease lands only at commit, after the open's first held check passed.
        let on_commit = format!(
            "cp -R '{}' '{}';",
            staging.join("session-holders").display(),
            temp.path().display()
        );
        let core = stand_in_worker_core(&path, &on_commit);
        let mut client = peer(&core, "c");
        let open = serde_json::json!({"id":"o","type":"open_session","cwd":temp.path(),"sessionPath":path,"retain_on_disconnect":true})
            .to_string();
        core.handle(Some("c"), &open).await.unwrap();
        let refused = reply_to(&mut client, "o").await;
        assert_eq!(
            refused["errorCode"],
            crate::session_held::RPC_ERROR_SESSION_HELD,
            "{refused}"
        );
        assert_eq!(refused["errorData"]["holders"][0]["pid"], holder.pid());
        assert_eq!(core.workers.as_ref().unwrap().size(), 0);
    }
    /// An in-process host counts the processes registered to its daemon (a generation's host child) as its
    /// own family (senpi `holderPids`): their lease does not refuse an open, while the same lease held by an
    /// unregistered process does.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_lease_held_by_this_daemons_own_process_does_not_refuse_an_open() {
        use crate::session_held::test_support::plant_foreign_holder;
        let temp = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(temp.path());
        let path = temp.path().join("s.jsonl").to_string_lossy().into_owned();
        std::fs::write(&path, "{\"type\":\"session\",\"id\":\"held\"}\n").unwrap();
        let holder = plant_foreign_holder(&path, "held").await;
        let mut owner = peer(&core, "a");
        let open = |id: &str| {
            serde_json::json!({"id":id,"type":"open_session","cwd":temp.path().to_string_lossy(),"sessionPath":path})
                .to_string()
        };
        core.handle(Some("a"), &open("foreign")).await.unwrap();
        let refused = reply_to(&mut owner, "foreign").await;
        assert_eq!(
            refused["errorCode"],
            crate::session_held::RPC_ERROR_SESSION_HELD,
            "{refused}"
        );
        let daemon = temp.path().join("daemon");
        let generation = daemon.join("generations/g1");
        std::fs::create_dir_all(&generation).unwrap();
        std::fs::write(
            generation.join("host-child.pid"),
            serde_json::json!({
                "pid": holder.pid(),
                "processStartTime": crate::host_reservations::read_process_start_time(holder.pid()),
            })
            .to_string(),
        )
        .unwrap();
        core.registry.lock().await.set_path_reservations(Some(
            crate::host_reservations::create_session_path_reservations(
                &daemon,
                "this-host".into(),
                None,
                |_| {},
            ),
        ));
        core.handle(Some("a"), &open("family")).await.unwrap();
        let admitted = reply_to(&mut owner, "family").await;
        assert_eq!(admitted["success"], true, "{admitted}");
    }
    /// A stdio host has no per-connection identity and owns every session: a command routed to a session
    /// it just opened reaches that session instead of answering unknown_session.
    #[tokio::test]
    async fn a_stdio_open_session_answers_routed_commands() {
        use tokio::io::AsyncBufReadExt;
        let temp = tempfile::tempdir().unwrap();
        let (client_read, host_write) = tokio::io::duplex(1 << 20);
        let (core, _gate, _calls, _disposed) = gated_core_writing(temp.path(), host_write);
        let mut lines = tokio::io::BufReader::new(client_read).lines();
        async fn answer(
            lines: &mut tokio::io::Lines<tokio::io::BufReader<tokio::io::DuplexStream>>,
            id: &str,
        ) -> serde_json::Value {
            loop {
                let line =
                    tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line())
                        .await
                        .expect("an answer in time")
                        .unwrap()
                        .expect("the stdio stream stays open");
                let record: serde_json::Value = serde_json::from_str(&line).unwrap();
                if record["id"] == id {
                    return record;
                }
            }
        }
        core.handle(
            None,
            &serde_json::json!({"id":"o","type":"open_session","cwd":temp.path().to_string_lossy()})
                .to_string(),
        )
        .await
        .unwrap();
        let opened = answer(&mut lines, "o").await;
        assert_eq!(opened["success"], true, "{opened}");
        let handle = opened["data"]["sessionId"].as_str().unwrap().to_owned();
        core.handle(
            None,
            &serde_json::json!({"id":"s","type":"get_state","sessionId":handle}).to_string(),
        )
        .await
        .unwrap();
        let state = answer(&mut lines, "s").await;
        assert_eq!(state["success"], true, "{state}");
    }
    /// dialog-observer.test.ts (senpi#4266): a `dialogs: true` observer that is not attached receives the session's
    /// dialog feed and its own snapshot marker, never another connection's marker; the owner keeps its content.
    #[tokio::test]
    async fn a_dialog_observer_receives_the_dialog_feed_without_attaching() {
        let core = idle_core();
        let mut owner = peer(&core, "owner");
        let mut observer = peer(&core, "observer");
        core.fanout
            .lock()
            .unwrap()
            .attach("owner", "s", 0.)
            .unwrap();
        {
            let fanout = core.fanout.lock().unwrap();
            fanout.status.lock().unwrap().source.upsert(
                "s",
                crate::session_status_source::entry_view(
                    crate::session_status_source::RegistryEntryFields {
                        state: crate::session_registry::RpcSessionState::Open,
                        kind: maho_ext_api::SessionKind::Interactive,
                        cwd: "/w",
                        attachments: 1,
                        last_activity_at: None,
                        durable_session_id: Some("d1".into()),
                        session_path: None,
                        context: &std::collections::BTreeMap::new(),
                        overlay: None,
                    },
                ),
                crate::session_status_source::StatusRuntime::None,
            );
        }
        core.handle(
            Some("observer"),
            r#"{"id":"sub","type":"subscribe_sessions","mirror":"all","dialogs":true,"observe":true}"#,
        )
        .await
        .unwrap();
        let answer = next(&mut observer).await;
        assert_eq!(answer["command"], "subscribe_sessions");
        assert_eq!(answer["data"]["snapshot"][0]["sessionId"], "s");
        assert_eq!(answer["data"]["snapshot"][0]["seq"], 0);
        route_session_record(
            &core.fanout,
            &core.default_writer,
            "s",
            Some("owner"),
            serde_json::json!({"type":"snapshot_marker","markerId":"owner-marker"}),
        );
        route_session_record(
            &core.fanout,
            &core.default_writer,
            "s",
            Some("observer"),
            serde_json::json!({"type":"snapshot_marker","markerId":"m1"}),
        );
        route_session_record(
            &core.fanout,
            &core.default_writer,
            "s",
            None,
            serde_json::json!({"type":"ui_request_pending","uiRequestId":"q1","method":"confirm","request":{"method":"confirm"}}),
        );
        route_session_record(
            &core.fanout,
            &core.default_writer,
            "s",
            None,
            serde_json::json!({"type":"agent_end","messages":[]}),
        );
        let marker = next(&mut observer).await;
        assert_eq!(
            (marker["type"].as_str(), marker["markerId"].as_str()),
            (Some("snapshot_marker"), Some("m1"))
        );
        let raised = next(&mut observer).await;
        assert_eq!(raised["type"], "ui_request_pending");
        assert_eq!(raised["sessionId"], "s");
        // Mirrored content, then the status delta it caused, both after the dialog record.
        assert_eq!(next(&mut observer).await["type"], "agent_end");
        let status = next(&mut observer).await;
        assert_eq!(
            (status["type"].as_str(), status["seq"].as_u64()),
            (Some("session_status"), Some(1))
        );
        // The owner never sees observation records, only the content it is attached to.
        assert_eq!(next(&mut owner).await["type"], "agent_end");
        assert!(!core.attachments.lock().unwrap().owns(Some("observer"), "s"));
    }
    /// senpi#7782 review 2: `list_background` answers three ways and each is its own reply - a loaded session's
    /// set, a retained row's empty set, and a missing session id or an unknown session's refusal.
    #[tokio::test]
    async fn list_background_answers_a_loaded_retained_or_unknown_session() {
        let core = idle_core();
        let mut client = peer(&core, "c");
        // No session id: a refusal naming what is missing, never an empty set for some other session.
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"n","type":"list_background"}).to_string(),
        )
        .await
        .unwrap();
        let missing = next(&mut client).await;
        assert_eq!(missing["success"], false, "{missing}");
        assert_eq!(missing["errorCode"], "invalid_request");
        assert_eq!(
            missing["errorData"]["detail"],
            "list_background names a session"
        );
        // A session id no entry holds: the typed unknown-session refusal.
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"u","type":"list_background","sessionId":"rpc-404"})
                .to_string(),
        )
        .await
        .unwrap();
        let unknown = next(&mut client).await;
        assert_eq!(unknown["success"], false, "{unknown}");
        assert_eq!(unknown["errorCode"], "unknown_session");
        // A retained row (an entry with no runtime yet) has no live work: the empty set is the truth.
        let mut profile = crate::session_registry::RpcSessionLaunchProfile::default();
        profile.runtime.cwd = std::env::temp_dir().to_string_lossy().into_owned();
        let handle = {
            let admission = core
                .registry
                .lock()
                .await
                .admit_open(profile, false, 0.0)
                .unwrap();
            let crate::session_registry::OpenAdmission::Create(handle) = admission else {
                panic!("a new session should be admitted");
            };
            handle
        };
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"r","type":"list_background","sessionId":handle}).to_string(),
        )
        .await
        .unwrap();
        let retained = next(&mut client).await;
        assert_eq!(retained["success"], true, "{retained}");
        assert_eq!(
            retained["data"],
            serde_json::json!({"items": []}),
            "a retained row answers the empty set, not a refusal: {retained}"
        );
    }

    #[tokio::test]
    async fn a_dropped_connection_gives_up_every_attachment_it_held() {
        let core = idle_core();
        core.attachments.lock().unwrap().attach("gone", "s");
        core.release_connection("gone").await;
        assert!(!core.attachments.lock().unwrap().owns(Some("gone"), "s"));
    }
    #[tokio::test]
    async fn attachment_commands_refuse_without_a_live_identity_or_an_attachment() {
        let core = idle_core();
        let mut client = peer(&core, "c");
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"a","type":"attach_session","sessionId":"rpc-9","durableSessionId":"d"})
                .to_string(),
        )
        .await
        .unwrap();
        let reply = next(&mut client).await;
        assert_eq!(reply["error"], "unknown_session");
        assert_eq!(reply["errorCode"], "unknown_session");
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"r","type":"release_attachment","sessionId":"rpc-9"})
                .to_string(),
        )
        .await
        .unwrap();
        let reply = next(&mut client).await;
        assert_eq!(reply["error"], "session_not_attached");
        assert_eq!(reply["errorData"]["reason"], "not_attached");
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"k","type":"reclaim_session","sessionPath":"","durableSessionId":"d","expectedHostInstance":"h"})
                .to_string(),
        )
        .await
        .unwrap();
        assert_eq!(next(&mut client).await["error"], "unknown_session");
        core.begin_drain().await;
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"a2","type":"attach_session","sessionId":"rpc-9","durableSessionId":"d"})
                .to_string(),
        )
        .await
        .unwrap();
        let reply = next(&mut client).await;
        assert_eq!(reply["error"], "session_busy_lifecycle");
        assert_eq!(reply["errorData"]["reason"], "host_draining");
    }
    // senpi#7020 / #7776: only a park written while the host drains records that its session was loaded, which is what
    // lets a successor's watch reopen it; an idle sweep's or an unload's park carries no flag.
    #[tokio::test]
    async fn a_park_records_its_session_as_live_only_while_the_host_drains() {
        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let core = idle_core_in(agent_dir);
        core.set_handover_parked_dir(temp.path().join("daemon"));
        let profile = crate::session_registry::RpcSessionLaunchProfile::default();
        let idle_park = core
            .park_record(true, Some("/w/s.jsonl"), Some("d"), &profile, None, None)
            .expect("a retained session parks");
        assert_eq!(idle_park.live, None);
        core.begin_drain().await;
        let drain_park = core
            .park_record(true, Some("/w/s.jsonl"), Some("d"), &profile, None, None)
            .expect("a retained session parks");
        assert_eq!(drain_park.live, Some(true));
    }
    #[tokio::test]
    async fn an_empty_stdio_host_stays_until_its_peer_leaves() {
        let env = HashMap::from([(RPC_HOST_EMPTY_EXIT_MS_ENV.to_owned(), "100".to_owned())]);
        let (peer, input) = tokio::io::duplex(64);
        let mut host = tokio::spawn(async move { run_stdio_host(idle_core(), input, &env).await });
        // A host that may exit when empty, with twice the window, tells when the first one's is over.
        let (_stop, stopped) = tokio::sync::watch::channel(false);
        let policy = HostIdlePolicy {
            idle_eviction_ms: f64::INFINITY,
            empty_exit_ms: 200.,
        };
        assert!(idle_core().run_idle_policy(policy, || true, stopped).await);
        assert!(!host.is_finished(), "the host left its connected peer");
        drop(peer);
        tokio::time::timeout(std::time::Duration::from_secs(30), &mut host)
            .await
            .expect("EOF ends the host")
            .expect("joined")
            .expect("clean end");
    }
    #[tokio::test]
    async fn the_idle_policy_reports_an_empty_host_once_its_window_elapses() {
        let core = idle_core();
        let (_stop, stopped) = tokio::sync::watch::channel(false);
        assert!(
            core.run_idle_policy(
                HostIdlePolicy {
                    idle_eviction_ms: f64::INFINITY,
                    empty_exit_ms: 100.
                },
                || true,
                stopped
            )
            .await
        );
    }
    #[tokio::test]
    async fn every_attached_connection_receives_session_records_and_responses_stay_with_their_requester()
     {
        let core = idle_core();
        let mut first = peer(&core, "one");
        let mut second = peer(&core, "two");
        {
            let mut fanout = core.fanout.lock().unwrap();
            fanout.attach("one", "s", 0.).unwrap();
            fanout.attach("two", "s", 0.).unwrap();
        }
        route_session_record(
            &core.fanout,
            &core.default_writer,
            "s",
            Some("one"),
            serde_json::json!({"type":"agent_end"}),
        );
        route_session_record(
            &core.fanout,
            &core.default_writer,
            "s",
            Some("two"),
            serde_json::json!({"type":"response","command":"prompt"}),
        );
        assert_eq!(next(&mut first).await["type"], "agent_end");
        assert_eq!(next(&mut second).await["type"], "agent_end");
        let response = next(&mut second).await;
        assert_eq!(response["command"], "prompt");
        assert_eq!(response["sessionId"], "s");
    }
    #[tokio::test]
    async fn socket_lifecycle_records_and_host_replies_carry_observed_at() {
        let core = idle_core();
        let mut client = peer(&core, "c");
        core.fanout.lock().unwrap().attach("c", "s", 0.).unwrap();
        route_session_record(
            &core.fanout,
            &core.default_writer,
            "s",
            None,
            serde_json::json!({"type":"session_lifecycle","lifecycle":{"seq":1}}),
        );
        assert!(next(&mut client).await["lifecycle"]["observedAt"].is_string());
        core.respond_record(
            Some("c"),
            "s",
            serde_json::json!({"type":"response","command":"open_session","success":true,"data":{"sessionId":"s","state":{"lifecycle":{"seq":1}}}}),
        );
        assert!(next(&mut client).await["data"]["state"]["lifecycle"]["observedAt"].is_string());
    }
    #[tokio::test]
    async fn a_snapshot_marker_is_never_broadcast_to_attachments() {
        let core = idle_core();
        let mut client = peer(&core, "c");
        core.fanout.lock().unwrap().attach("c", "s", 0.).unwrap();
        route_session_record(
            &core.fanout,
            &core.default_writer,
            "s",
            Some("c"),
            serde_json::json!({"type":"snapshot_marker","markerId":"m"}),
        );
        route_session_record(
            &core.fanout,
            &core.default_writer,
            "s",
            None,
            serde_json::json!({"type":"agent_end"}),
        );
        assert_eq!(next(&mut client).await["type"], "agent_end");
    }
    #[tokio::test]
    async fn late_joiner_replays_the_in_flight_message() {
        let core = idle_core();
        let _first = peer(&core, "one");
        let mut late = peer(&core, "late");
        core.fanout.lock().unwrap().attach("one", "s", 0.).unwrap();
        route_session_record(
            &core.fanout,
            &core.default_writer,
            "s",
            None,
            serde_json::json!({"type":"message_start"}),
        );
        core.fanout.lock().unwrap().attach("late", "s", 0.).unwrap();
        assert_eq!(next(&mut late).await["type"], "message_start");
    }
    async fn remote_peer(
        core: &std::sync::Arc<HostCore>,
    ) -> tokio::io::BufReader<tokio::io::DuplexStream> {
        let mut remote = peer(core, "remote");
        declare(
            core,
            "remote",
            serde_json::json!({"remoteOrigin":{"deviceId":"device-4324"}}),
        )
        .await;
        assert_eq!(next(&mut remote).await["success"], true);
        remote
    }

    #[tokio::test]
    async fn remote_origin_refuses_invalid_and_unknown_records_only_on_that_connection() {
        let core = idle_core();
        let mut remote = remote_peer(&core).await;
        let mut local = peer(&core, "local");
        let prompt = r#"{"id":"p","type":"prompt","sessionId":"s"}"#;
        core.handle(Some("remote"), prompt).await.unwrap();
        let refusal = next(&mut remote).await;
        assert_eq!(refusal["type"], "response");
        assert_eq!(refusal["command"], "prompt");
        assert_eq!(refusal["id"], "p");
        assert_eq!(refusal["success"], false);
        assert_eq!(refusal["errorCode"], "remote_record_invalid");
        assert!(
            refusal["error"]
                .as_str()
                .unwrap()
                .starts_with("remote_record_invalid: prompt: does not match its schema")
        );

        core.handle(Some("remote"), r#"{"type":"x4324_not_a_method"}"#)
            .await
            .unwrap();
        let unknown = next(&mut remote).await;
        assert_eq!(unknown["command"], "x4324_not_a_method");
        assert_eq!(unknown["success"], false);
        assert_eq!(unknown["errorCode"], "remote_record_invalid");
        assert!(unknown.get("id").is_none());

        core.handle(Some("local"), prompt).await.unwrap();
        let answer = next(&mut local).await;
        assert_eq!(answer["command"], "prompt");
        assert_ne!(answer["errorCode"], "remote_record_invalid");
    }

    #[tokio::test]
    async fn remote_origin_survives_client_updates_but_not_reconnection() {
        let core = idle_core();
        let mut remote = remote_peer(&core).await;
        declare(&core, "remote", serde_json::json!({})).await;
        assert_eq!(next(&mut remote).await["success"], true);
        let invalid = r#"{"type":"get_protocol_info","id":42}"#;
        core.handle(Some("remote"), invalid).await.unwrap();
        let refusal = next(&mut remote).await;
        assert_eq!(refusal["errorCode"], "remote_record_invalid");
        assert!(refusal.get("id").is_none());

        core.unregister_connection("remote");
        let mut local = peer(&core, "remote");
        core.handle(Some("remote"), invalid).await.unwrap();
        let answer = next(&mut local).await;
        assert_eq!(answer["command"], "get_protocol_info");
        assert_ne!(answer["errorCode"], "remote_record_invalid");
    }

    #[tokio::test]
    async fn remote_origin_dispatches_valid_get_state() {
        let temp = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(temp.path());
        let mut local = peer(&core, "c");
        let handle = open_at(&core, &mut local, temp.path(), "local").await;
        let mut remote = remote_peer(&core).await;
        core.handle(
            Some("remote"),
            &serde_json::json!({"type":"get_state","id":"s","sessionId":handle}).to_string(),
        )
        .await
        .unwrap();
        let state = reply_to(&mut remote, "s").await;
        assert_eq!(state["success"], true, "{state}");
    }

    #[tokio::test]
    async fn remote_origin_rejects_invalid_drain_before_admission_closes() {
        let core = idle_core();
        let mut remote = remote_peer(&core).await;
        let mut drain = serde_json::json!({"type":"drain_if_idle","instanceId":crate::protocol_identity::host_instance_id(),"admissionId":123});
        core.handle(Some("remote"), &drain.to_string())
            .await
            .unwrap();
        let answer = next(&mut remote).await;
        assert_eq!(answer["command"], "drain_if_idle");
        assert_eq!(answer["success"], false);
        assert_eq!(answer["errorCode"], "remote_record_invalid");
        assert!(!core.is_draining());

        drain["admissionId"] = "valid".into();
        core.handle(Some("remote"), &drain.to_string())
            .await
            .unwrap();
        assert_eq!(next(&mut remote).await["data"]["action"], "drained");
        assert!(core.is_draining());
    }

    #[tokio::test]
    async fn remote_origin_leaves_begin_handover_to_the_gate() {
        let core = idle_core();
        let mut remote = remote_peer(&core).await;
        core.handle(Some("remote"), r#"{"type":"begin_handover"}"#)
            .await
            .unwrap();
        let answer = next(&mut remote).await;
        assert_eq!(answer["command"], "begin_handover");
        assert_eq!(answer["data"]["refused"], "handover_unsupported");
    }

    #[tokio::test]
    async fn set_client_info_registers_connection_capabilities() {
        let core = idle_core();
        let mut client = peer(&core, "c");
        core.handle(Some("c"),&serde_json::json!({"type":"set_client_info","width":40,"capabilities":["media_placeholders"]}).to_string()).await.unwrap();
        assert_eq!(next(&mut client).await["command"], "set_client_info");
        assert_eq!(
            core.fanout.lock().unwrap().targets.capabilities("c"),
            Some(&["media_placeholders".to_owned()][..])
        );
    }
}
/// The supervisor-lifetime and empty-exit triggers one shared host reacts to (senpi
/// `runSocketHost`'s watchdog binding and its `canExitWhenEmpty` window).
#[derive(Debug, Default)]
pub struct HostShutdownSignals {
    pub watchdog: Option<crate::host_watchdog::HostWatchdogConfig>,
    pub empty_exit_ms: Option<f64>,
}
/// The shutdown triggers a supervised host reads from its own environment: the canonical (or
/// branded) watchdog binding the supervisor set, and the empty-exit window from the idle policy.
pub fn host_shutdown_signals_from_env() -> HostShutdownSignals {
    let env: HashMap<String, String> = maho_support::env_vars().collect();
    let policy = resolve_host_idle_policy(&env, None, None);
    HostShutdownSignals {
        watchdog: crate::host_internal_transport::host_watchdog_binding(),
        empty_exit_ms: Some(policy.empty_exit_ms),
    }
}
/// Process cleanup the embedding binary runs on SIGTERM/SIGHUP before the host exits (senpi
/// `registerShutdownSignals` calls `killTrackedDetachedChildren`, which lives in the CLI crate).
static SIGNAL_CLEANUP: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();
pub fn set_host_signal_cleanup(cleanup: fn()) {
    let _ = SIGNAL_CLEANUP.set(cleanup);
}
/// Serve the shared host: stdio when no socket was named, otherwise the public Unix socket
/// (senpi `runMultiSessionHost`).
pub async fn run_multi_session_host(
    core: std::sync::Arc<HostCore>,
    listen: Option<String>,
) -> std::io::Result<()> {
    run_multi_session_host_with_signals(core, listen, host_shutdown_signals_from_env()).await
}
/// Serve the shared host with explicit shutdown triggers: the seam the CLI entry and its tests use.
pub async fn run_multi_session_host_with_signals(
    core: std::sync::Arc<HostCore>,
    listen: Option<String>,
    signals: HostShutdownSignals,
) -> std::io::Result<()> {
    run_multi_session_host_inner(core, listen, signals, None).await
}

/// Serve a host and notify the caller once its endpoint is bound and published.
pub async fn run_multi_session_host_with_signals_and_ready(
    core: std::sync::Arc<HostCore>,
    listen: Option<String>,
    signals: HostShutdownSignals,
    ready: tokio::sync::oneshot::Sender<()>,
) -> std::io::Result<()> {
    run_multi_session_host_inner(core, listen, signals, Some(ready)).await
}

async fn run_multi_session_host_inner(
    core: std::sync::Arc<HostCore>,
    listen: Option<String>,
    signals: HostShutdownSignals,
    ready: Option<tokio::sync::oneshot::Sender<()>>,
) -> std::io::Result<()> {
    // senpi#8515: a supervised host child prefixes its shared stderr.log lines.
    crate::host_supervisor_log::install_supervised_host_log_prefix();
    #[cfg(not(any(unix, windows)))]
    {
        let _ = signals;
        match listen.as_deref() {
            None | Some("stdio://") => {
                if let Some(ready) = ready
                    && ready.send(()).is_err()
                {
                    eprintln!("senpi rpc host: readiness observer dropped");
                }
                run_stdio_host(
                    core,
                    tokio::io::stdin(),
                    &maho_support::env_vars().collect(),
                )
                .await
            }
            Some(_) => Err(std::io::Error::other(
                "rpc host sockets are not supported on this platform yet",
            )),
        }
    }
    #[cfg(any(unix, windows))]
    {
        match listen.as_deref() {
            None | Some("stdio://") => {
                // A stdio host serves no socket: it publishes claims only into a told daemon directory.
                core.install_endpoint_reservations(None).await;
                if let Some(ready) = ready
                    && ready.send(()).is_err()
                {
                    eprintln!("senpi rpc host: readiness observer dropped");
                }
                run_stdio_host(
                    core,
                    tokio::io::stdin(),
                    &maho_support::env_vars().collect(),
                )
                .await
            }
            Some(path) => run_socket_host(core, path.to_owned(), signals, ready).await,
        }
    }
}
/// The stdio host on every platform: each inbound line becomes its own in-flight command, polled
/// alongside stdin, so one session's streaming turn never holds back another session's commands,
/// an abort, or `get_protocol_info`. Only the socket listener is platform-gated.
async fn run_stdio_host(
    core: std::sync::Arc<HostCore>,
    mut input: impl tokio::io::AsyncRead + Unpin,
    env: &HashMap<String, String>,
) -> std::io::Result<()> {
    use tokio::io::AsyncReadExt;
    let mut reader = crate::jsonl::JsonlLineReader::new(crate::jsonl::MAX_RPC_LINE_CHARACTERS)
        .map_err(std::io::Error::other)?;
    let mut chunk = [0u8; 8192];
    let mut commands = Vec::new();
    // The idle policy only evicts idle sessions here. senpi `runStdioHost` also ends an empty host
    // (`onEmptyExit`), but its one peer is still connected and may open the next session; the peer
    // leaving is EOF, which ends the host at once (docs/divergences.md UX-12).
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let observers = core.start_host_observers(stopped.clone());
    let idle_core = core.clone();
    let policy = resolve_host_idle_policy(env, None, None);
    let eviction =
        tokio::spawn(async move { idle_core.run_idle_policy(policy, || false, stopped).await });
    let _ = crate::host_boot_extensions::warm_at_boot_for_private_fds(
        core.warm.as_ref(),
        crate::host_warm::HostWarmProfile {
            cwd: core.options.cwd.clone(),
            session_kind: None,
            session_context: None,
        },
        std::sync::Arc::new(|message| eprintln!("senpi rpc host: {message}")),
    );
    let result = loop {
        let count = tokio::select! {
            result=poll_host_commands(&mut commands),if !commands.is_empty()=>{if let Err(error)=result{break Err(std::io::Error::other(error));}continue;},
            count=input.read(&mut chunk)=>count,
        };
        // A failed read loses the peer exactly as EOF does: its sessions end before the error returns.
        let count = match count {
            Ok(count) => count,
            Err(error) => {
                shut_down_stdio(&core, commands).await;
                break Err(error);
            }
        };
        let records = if count == 0 {
            reader.finish()
        } else {
            reader.push(&chunk[..count])
        };
        for record in records {
            let crate::jsonl::LineRecord::Line(line) = record else {
                continue;
            };
            let core = core.clone();
            commands.push(Box::pin(async move { core.handle(None, &line).await }) as HostCommand);
        }
        if count == 0 {
            shut_down_stdio(&core, commands).await;
            break core
                .default_writer
                .flush()
                .await
                .map_err(std::io::Error::other);
        }
    };
    let _ = stop.send(true);
    observers.abort();
    eviction.abort();
    result
}
/// Stdin reached EOF (or failed), so the peer is gone: every OPEN session is ended (each worker's
/// actual exit awaited) while the commands still in flight keep being polled, so an answer the peer
/// already asked for is still written. Whatever is still in flight once those sessions are gone is
/// dropped - including an `open_session` that had not finished: that session is not ended here, and
/// a worker it already spawned ends with the host's runtime (its child handle is kill-on-drop).
async fn shut_down_stdio(core: &HostCore, mut commands: Vec<HostCommand>) {
    let mut ending = std::pin::pin!(core.end_all_sessions("host_shutdown"));
    loop {
        tokio::select! {
            biased;
            result=poll_host_commands(&mut commands),if !commands.is_empty()=>{if let Err(error)=result{eprintln!("senpi rpc stdio command failed during shutdown: {error}");}},
            ()=&mut ending=>break,
        }
    }
    core.drain_host_mcp().await;
}
type HostCommand = std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>;
async fn poll_host_commands(commands: &mut Vec<HostCommand>) -> Result<(), String> {
    let (index, result) = std::future::poll_fn(|cx| {
        for (index, command) in commands.iter_mut().enumerate() {
            if let std::task::Poll::Ready(result) = command.as_mut().poll(cx) {
                return std::task::Poll::Ready((index, result));
            }
        }
        std::task::Poll::Pending
    })
    .await;
    drop(commands.remove(index));
    result
}
/// The bound host endpoint: a Unix socket, or the first instance of a Windows named pipe.
#[cfg(unix)]
struct HostListener(tokio::net::UnixListener);
#[cfg(unix)]
type HostStream = tokio::net::UnixStream;
#[cfg(unix)]
impl HostListener {
    fn bind(path: &str, _secret: Option<&[u8]>) -> std::io::Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        let listener = tokio::net::UnixListener::bind(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        Ok(Self(listener))
    }
    async fn accept(&mut self) -> std::io::Result<HostStream> {
        Ok(self.0.accept().await?.0)
    }
}
#[cfg(windows)]
struct HostListener {
    address: String,
    server: tokio::net::windows::named_pipe::NamedPipeServer,
}
#[cfg(windows)]
type HostStream = tokio::net::windows::named_pipe::NamedPipeServer;
#[cfg(windows)]
impl HostListener {
    /// Listens on the pipe the logical path resolves to (senpi `listen` + `resolveSocketTransportAddress`).
    fn bind(path: &str, secret: Option<&[u8]>) -> std::io::Result<Self> {
        let address =
            crate::socket_transport::resolve_socket_transport_address(path, "win32", secret)
                .map_err(std::io::Error::other)?;
        let server = crate::host_lifecycle::win32_pipe::listen_first(path, &address)?;
        Ok(Self { address, server })
    }
    async fn accept(&mut self) -> std::io::Result<HostStream> {
        crate::host_lifecycle::win32_pipe::accept_instance(&mut self.server, &self.address).await
    }
}
/// The next connection on the host's own endpoint or on any listener the hop guard re-bound (senpi#7452).
async fn accept_any(
    primary: &mut HostListener,
    rebound: &mut [HostListener],
) -> std::io::Result<HostStream> {
    let accepts = std::iter::once(primary)
        .chain(rebound.iter_mut())
        .map(|listener| Box::pin(listener.accept()));
    futures::future::select_all(accepts).await.0
}
/// The process signals that end a socket host: SIGTERM/SIGHUP on unix (exit codes 143/129), the console
/// break/close/shutdown events on Windows, where senpi registers SIGTERM only (exit code 143).
#[cfg(unix)]
struct HostShutdownSignal {
    terminate: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
}
#[cfg(unix)]
impl HostShutdownSignal {
    fn new() -> std::io::Result<Self> {
        Ok(Self {
            terminate: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?,
            hangup: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?,
        })
    }
    async fn recv(&mut self) -> i32 {
        tokio::select! {
            _=self.terminate.recv()=>143,
            _=self.hangup.recv()=>129,
        }
    }
}
#[cfg(windows)]
struct HostShutdownSignal {
    brk: tokio::signal::windows::CtrlBreak,
    close: tokio::signal::windows::CtrlClose,
    shutdown: tokio::signal::windows::CtrlShutdown,
}
#[cfg(windows)]
impl HostShutdownSignal {
    fn new() -> std::io::Result<Self> {
        Ok(Self {
            brk: tokio::signal::windows::ctrl_break()?,
            close: tokio::signal::windows::ctrl_close()?,
            shutdown: tokio::signal::windows::ctrl_shutdown()?,
        })
    }
    async fn recv(&mut self) -> i32 {
        tokio::select! {
            _=self.brk.recv()=>143,
            _=self.close.recv()=>143,
            _=self.shutdown.recv()=>143,
        }
    }
}
/// Whether a `--listen` path is a Windows named-pipe address (no directory to create, no secret file of its own).
#[cfg(windows)]
fn is_pipe_address(path: &str) -> bool {
    path.to_lowercase().starts_with("\\\\.\\pipe\\")
}
/// senpi `resolveSocketPath` for the empty `unix://` form: the default `<agentDir>/rpc/rpc.sock`.
#[cfg(windows)]
fn resolve_listen_path(value: &str, agent_dir: &std::path::Path) -> String {
    let path = crate::host_ensure::normalize_socket_path(value);
    if path.is_empty() {
        agent_dir
            .join("rpc")
            .join("rpc.sock")
            .to_string_lossy()
            .into_owned()
    } else {
        path.to_owned()
    }
}
#[cfg(any(unix, windows))]
async fn run_socket_host(
    core: std::sync::Arc<HostCore>,
    listen: String,
    signals: HostShutdownSignals,
    ready: Option<tokio::sync::oneshot::Sender<()>>,
) -> std::io::Result<()> {
    crate::protocol_identity::publish_host_instance_id(crate::protocol_identity::host_instance_id());
    #[cfg(unix)]
    let path = crate::host_ensure::normalize_socket_path(&listen).to_owned();
    #[cfg(windows)]
    let path = resolve_listen_path(&listen, &core.options.agent_dir);
    #[cfg(unix)]
    let secret: Option<std::sync::Arc<Vec<u8>>> = None;
    // On Windows the secret handshake is the only boundary: the supervisor hands the child its internal secret
    // file; a bare host derives one beside its logical path (senpi `ensureSocketSecret`).
    #[cfg(windows)]
    let secret: Option<std::sync::Arc<Vec<u8>>> = {
        let secret_file = match std::env::var(crate::socket_transport::SOCKET_SECRET_FILE_ENV) {
            Ok(file) if !file.is_empty() => file,
            _ => {
                crate::socket_transport::socket_secret_path(&path).map_err(std::io::Error::other)?
            }
        };
        Some(std::sync::Arc::new(
            crate::socket_transport::ensure_socket_secret(std::path::Path::new(&secret_file))
                .await?
                .to_vec(),
        ))
    };
    #[cfg(windows)]
    let pipe_address = is_pipe_address(&path);
    #[cfg(unix)]
    let pipe_address = false;
    if !pipe_address && let Some(parent) = std::path::Path::new(&path).parent() {
        crate::host_daemon_paths::create_private_directory(parent)?;
    }
    let HostShutdownSignals {
        watchdog,
        empty_exit_ms,
    } = signals;
    // senpi `internalHostTransport`: the sealed hop (stdin key), the Windows secret, or the public key filter.
    let transport = std::sync::Arc::new(crate::host_internal_transport::internal_host_transport(
        watchdog,
        secret.clone(),
        (!pipe_address).then_some((core.options.agent_dir.as_path(), path.as_str())),
    )?);
    let watchdog = transport.watchdog_config.clone();
    let handoff =
        std::sync::Arc::new(crate::host_handoff_announcement::HandoffAnnouncement::default());
    let public_socket = watchdog
        .as_ref()
        .and_then(|config| config.public_socket.clone());
    // The public entry's ownership token lives in the supervisor's private directory, which the
    // watchdog cleanup removes - so it is read BEFORE that cleanup (senpi `beforeCleanup`).
    let public_owner: std::sync::Arc<
        std::sync::Mutex<Option<crate::socket_ownership::SocketFileIdentity>>,
    > = std::sync::Arc::new(std::sync::Mutex::new(None));
    let owner_file = watchdog
        .as_ref()
        .and_then(|config| config.scratch_dir.as_ref())
        .map(|dir| dir.join(crate::socket_ownership::PUBLIC_SOCKET_IDENTITY_FILE));
    let capture_slot = public_owner.clone();
    let capture = async move {
        if let Some(path) = owner_file
            && let Ok(Some(identity)) = crate::socket_ownership::read_socket_identity_file(&path)
        {
            *capture_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(identity);
        }
        Ok(())
    };
    let callback_owner = public_owner.clone();
    let (reason_tx, reason_rx) = tokio::sync::watch::channel::<Option<String>>(None);
    // An absent watchdog is inert, not a shutdown signal when its task returns.
    let _reason_sender = reason_tx.clone();
    // A socket host installs the drain channels below, so it advertises `handoff_admission` and can be handed off to
    // a newer generation instead of being killed (senpi multi-session-host.ts:473): it judges each handoff itself
    // (`admit_handoff`), and does not advertise the `generation_handoff` a client from before that admission acts on
    // without asking (senpi#7044).
    let handoff_public_socket = public_socket.clone();
    let (drain_tx, drain_rx) = tokio::sync::watch::channel(false);
    let _drain_sender = drain_tx.clone();
    let drain_state = drain_rx.clone();
    // The supervisor's signal-free relay is the drain channel every platform shares (senpi#3653); SIGUSR1 only wakes
    // it, and a handoff drains this host only through the grant it issued (senpi#7044).
    let drain_channels = crate::host_drain_channels::arm_host_drain_channels(
        crate::host_drain_channels::HostDrainChannelHooks {
            drain: std::sync::Arc::new({
                let drain_tx = drain_tx.clone();
                move || {
                    let _ = drain_tx.send(true);
                }
            }),
            draining: std::sync::Arc::new(move || *drain_state.borrow()),
            log: std::sync::Arc::new(|line: String| eprintln!("senpi rpc host: {line}")),
            endpoint: {
                let watchdog_socket = handoff_public_socket.clone();
                let own_path = path.clone();
                std::sync::Arc::new(move || {
                    let socket = crate::host_internal_transport::host_watchdog_binding()
                        .and_then(|binding| binding.public_socket)
                        .or_else(|| watchdog_socket.clone())
                        .unwrap_or_else(|| own_path.clone());
                    (
                        socket,
                        crate::protocol_identity::host_instance_id().to_owned(),
                    )
                })
            },
        },
    );
    #[cfg(unix)]
    {
        core.enable_handoff();
        let admitted_drain = drain_channels.admitted_drain();
        core.enable_handoff_admission(crate::host_handoff_admission::HandoffAdmissionHooks {
            engine: maho_core::engine_build_identity::engine_build_identity().clone(),
            drain: Box::new(
                move |admitted: crate::host_handoff_admission::AdmittedDrain| {
                    (admitted_drain)(admitted);
                },
            ),
            log: Box::new(|line: String| eprintln!("senpi rpc host: {line}")),
            consent: Box::new(|nonce: Option<&serde_json::Value>| {
                let generation = crate::host_stop_intent::host_child_generation(
                    &maho_support::env_vars().collect(),
                );
                crate::host_downgrade_consent::take_downgrade_consent(
                    generation
                        .as_ref()
                        .map(|generation| generation.dir.as_path()),
                    nonce,
                    chrono::Utc::now().timestamp_millis(),
                )
            }),
            public_owner: {
                let own_path = path.clone();
                let fallback_socket = handoff_public_socket.clone();
                Box::new(
                    move || -> crate::host_handoff_admission::PublicOwnerFuture {
                        let socket = crate::host_internal_transport::host_watchdog_binding()
                            .and_then(|binding| binding.public_socket)
                            .or_else(|| fallback_socket.clone())
                            .unwrap_or_else(|| own_path.clone());
                        Box::pin(async move {
                            let owner =
                                crate::host_public_owner::read_public_socket_owner(&socket).await?;
                            let self_owner = owner.instance_id.as_deref()
                                == Some(crate::protocol_identity::host_instance_id());
                            Some((owner, self_owner))
                        })
                    },
                )
            },
            session_count: {
                let core = std::sync::Arc::downgrade(&core);
                Box::new(
                    move || -> crate::host_handoff_admission::SessionCountFuture {
                        let core = core.clone();
                        Box::pin(async move {
                            match core.upgrade() {
                                Some(core) => core.session_count().await,
                                None => 0,
                            }
                        })
                    },
                )
            },
            now: None,
        });
    }
    // Armed BEFORE the listen: a supervisor death during the listen transition must still end this
    // host and clean its private endpoint (senpi multi-session-host.ts:470-490).
    let watchdog_task = tokio::spawn(crate::host_watchdog::arm_host_watchdog(
        watchdog,
        capture,
        move |reason| {
            eprintln!("senpi rpc host: {reason}; shutting down");
            if let Some(path) = public_socket.as_deref() {
                let identity = *callback_owner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                crate::socket_ownership::unlink_owned_socket(
                    path,
                    identity,
                    if cfg!(windows) {
                        "win32"
                    } else {
                        std::env::consts::OS
                    },
                    |_| {},
                );
            }
            let _ = reason_tx.send(Some(reason));
        },
    ));
    // senpi `runSocketHost`: the successor reopens what its predecessor parked, from the daemon directory of the
    // endpoint clients dial (the supervisor's public socket when supervised).
    let endpoint_socket = handoff_public_socket
        .clone()
        .unwrap_or_else(|| path.clone());
    let daemon_dir = crate::host_daemon_paths::create_host_daemon_paths(
        &endpoint_socket,
        &core.options.agent_dir,
    )
    .dir;
    core.set_handover_parked_dir(daemon_dir.clone());
    core.install_endpoint_reservations(Some(&endpoint_socket))
        .await;
    // senpi `runSocketHost`: the runtime this host loaded, computed once at startup. A successor an idle handover
    // started for another runtime exits before it listens, leaving its predecessor serving. Digesting the
    // executable is blocking file I/O, so it runs on the blocking pool, never on the runtime serving this host.
    let runtime_build_id = {
        let cwd = core.options.cwd.clone();
        tokio::task::spawn_blocking(move || startup_runtime_build_id(&cwd))
            .await
            .map_err(std::io::Error::other)?
    };
    if let Ok(expected) = std::env::var(crate::host_idle_handover::EXPECTED_RUNTIME_BUILD_ID_ENV)
        && Some(expected.as_str()) != runtime_build_id.as_deref()
    {
        eprintln!(
            "senpi rpc host: runtime {} is not the handover target {expected}; exiting",
            runtime_build_id.as_deref().unwrap_or("unreadable")
        );
        std::process::exit(1);
    }
    if let Some(runtime_build_id) = &runtime_build_id {
        core.set_runtime_build_id(runtime_build_id.clone());
    }
    #[cfg(unix)]
    if let Some(runtime_build_id) = runtime_build_id {
        core.enable_idle_handover(
            crate::host_handover_wire::HostEndpoint {
                agent_dir: core.options.agent_dir.clone(),
                socket: endpoint_socket.clone(),
            },
            runtime_build_id,
        );
    }
    {
        let core = core.clone();
        let host_socket = endpoint_socket.clone();
        tokio::spawn(async move {
            let store = crate::host_handover_parked::FileHandoverParkedStore::new(daemon_dir);
            let opener_core = core.clone();
            let opener = move |entry: crate::host_handover_parked::HandoverParkedEntry| {
                let core = opener_core.clone();
                Box::pin(async move { core.reopen_parked(entry).await })
                    as crate::host_handover_reopen::BoxFuture<
                        'static,
                        Result<(), crate::host_handover_reopen::ReopenError>,
                    >
            };
            let still_serving = || !core.is_draining();
            let progress_core = core.clone();
            let on_progress =
                move |state: Option<crate::host_handover_reopen::InheritedHandover>| {
                    progress_core.set_inherited_handover(state);
                };
            let paths = crate::host_daemon_paths::create_host_daemon_paths(
                &host_socket,
                &core.options.agent_dir,
            );
            let holder = crate::host_handover_reopen::ReopenHolder {
                host_instance: crate::protocol_identity::host_instance_id().to_owned(),
                host_socket: Some(host_socket),
                should_reopen: Some(&still_serving),
                paths: Some(paths),
                on_progress: Some(&on_progress),
                agent_dir: Some(core.options.agent_dir.clone()),
            };
            crate::host_handover_reopen::reopen_handover_parked_sessions(
                &store,
                &opener,
                Some(&holder),
            )
            .await;
        });
    }
    let mut listener = if handoff_public_socket.is_none() {
        crate::host_bare_endpoint_registration::bind_registered_endpoint(
            crate::host_bare_endpoint_registration::BareEndpointRegistration {
                agent_dir: &core.options.agent_dir,
                socket: &path,
                log: &|message| eprintln!("senpi rpc host: {message}"),
            },
            || HostListener::bind(&path, secret.as_deref().map(Vec::as_slice)),
        )
        .await?
    } else {
        HostListener::bind(&path, secret.as_deref().map(Vec::as_slice))?
    };
    let bound = crate::socket_ownership::stat_socket_identity(std::path::Path::new(&path))?;
    let bound_identity = std::sync::Arc::new(std::sync::Mutex::new(bound));
    // Listeners the hop guard bound after the hop entry vanished (senpi#7452); each still holds its own inode, and
    // each is closed with the others at shutdown.
    let rebound_listeners: std::sync::Arc<
        std::sync::Mutex<std::collections::VecDeque<HostListener>>,
    > = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
    #[cfg(unix)]
    let drain_tx_captured = drain_tx.clone();
    #[cfg(unix)]
    let hop_guard = transport
        .watchdog_config
        .as_ref()
        .filter(|config| config.scratch_dir.as_deref() == std::path::Path::new(&path).parent())
        .map(|config| {
            let guard = crate::host_internal_hop_guard::InternalHopGuard::new(
                path.clone(),
                *bound_identity
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                crate::host_internal_hop_guard::InternalHopGuard::owner_from_watchdog(config),
            );
            let socket = path.clone();
            let listeners = rebound_listeners.clone();
            let bind = std::sync::Arc::new(move || {
                let socket = socket.clone();
                let listeners = listeners.clone();
                let secret = secret.clone();
                Box::pin(async move {
                    let listener =
                        HostListener::bind(&socket, secret.as_deref().map(Vec::as_slice))?;
                    let identity = crate::socket_ownership::stat_socket_identity(
                        std::path::Path::new(&socket),
                    )?;
                    listeners
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push_back(listener);
                    Ok(identity)
                })
                    as futures::future::BoxFuture<
                        'static,
                        std::io::Result<Option<crate::socket_ownership::SocketFileIdentity>>,
                    >
            });
            let log = |message: String| eprintln!("senpi rpc host: {message}");
            let rebound_path = path.clone();
            let bound_rebound = bound_identity.clone();
            guard.start(
                bind,
                std::sync::Arc::new(move |identity| {
                    *bound_rebound
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = identity;
                    log(format!("internal hop {rebound_path} was gone; re-bound it"));
                }),
                std::sync::Arc::new(move |reason| {
                    log(format!(
                        "{reason}; draining so the supervisor can be replaced"
                    ));
                    let _ = drain_tx_captured.send(true);
                }),
            )
        });
    // A key record that cannot be published safely ends this host: held connections are refused, never served
    // keyless (senpi `transport.publish(() => shutdown(1))`).
    if transport.publish().is_err() {
        // The guard must not re-create the directory cleanup is about to remove (senpi#7452).
        #[cfg(unix)]
        if let Some((stop, _task)) = &hop_guard {
            stop();
        }
        watchdog_task.abort();
        crate::socket_ownership::unlink_owned_socket(
            &path,
            *bound_identity
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            if cfg!(windows) {
                "win32"
            } else {
                std::env::consts::OS
            },
            |_| {},
        );
        transport.dispose();
        std::process::exit(1);
    }
    let draining_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    #[cfg(unix)]
    let presenter_dir = core.start_presenter_control().await;
    let connections = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut next = 0u64;
    let mut draining = false;
    let mut empty_since: Option<tokio::time::Instant> = None;
    let mut reason_rx = reason_rx;
    let mut shutdown_signal = HostShutdownSignal::new()?;
    let mut signal_code = None;
    let mut accept_retry = crate::host_lifecycle_proxy::AcceptRetry::default();
    let mut listener_failure = None;
    let mut drain_rx = drain_rx;
    let mut tick = std::time::Duration::from_millis(250);
    // Self-observation, idle eviction and the child reaper run for the host's life (senpi
    // `startHostObservers`, the router's idle sweep, `startHostChildReaper`). This loop keeps
    // the connection-gated empty exit, so the sweep here only evicts.
    let env: HashMap<String, String> = maho_support::env_vars().collect();
    let (observers_stop, observers_stopped) = tokio::sync::watch::channel(false);
    let observers = core.start_host_observers(observers_stopped.clone());
    let idle_policy = resolve_host_idle_policy(&env, None, Some(f64::INFINITY));
    let idle_core = core.clone();
    let idle = tokio::spawn(async move {
        idle_core
            .run_idle_policy(idle_policy, || false, observers_stopped)
            .await;
    });
    let reaper =
        crate::child_reaper::start_host_child_reaper(&env, std::env::consts::OS, |message| {
            eprintln!("senpi rpc host: {message}")
        });
    let _ = crate::host_boot_extensions::warm_at_boot_for_private_fds(
        core.warm.as_ref(),
        crate::host_warm::HostWarmProfile {
            cwd: core.options.cwd.clone(),
            session_kind: None,
            session_context: None,
        },
        std::sync::Arc::new(|message| eprintln!("senpi rpc host: {message}")),
    );
    if let Some(ready) = ready
        && ready.send(()).is_err()
    {
        eprintln!("senpi rpc host: readiness observer dropped");
    }
    // The guard must not re-create the hop directory the shutdown below removes (senpi#7452); it stays armed
    // through the loop so a loss while serving drains the host, and stops at the same places the watchdog does.
    #[cfg(unix)]
    let stop_hop_guard = hop_guard.as_ref().map(|(stop, _)| stop.clone());
    // Listeners the hop guard re-bound (senpi#7452) are adopted at the top of every pass, which the tick brings round
    // often enough that one bound meanwhile is served within a tick; they close with the others when the loop ends.
    let mut rebound: Vec<HostListener> = Vec::new();
    loop {
        rebound.extend(
            rebound_listeners
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .drain(..),
        );
        tokio::select! {
            biased;
            changed=reason_rx.changed()=>{if changed.is_err()||reason_rx.borrow().is_some(){break;}},
            changed=drain_rx.changed()=>{
                if changed.is_ok()&&*drain_rx.borrow()&&!draining{
                    draining=true;
                    tick=std::time::Duration::from_millis(crate::session_command_router::DRAIN_SWEEP_MS);
                    eprintln!("senpi rpc host: draining for a generation handoff");
                    // Hold every open session, then tell whoever asked for the drain: from here on
                    // a cut is a planned cut (senpi#9528/#9537).
                    core.hold_for_drain().await;
                    drain_channels.report_held();
                    // No successor starts from a drain this host did not admit (senpi#7044).
                    drain_channels.retire_endpoint();
                    let superseded=endpoint_superseded(&path,&bound_identity.lock().unwrap_or_else(std::sync::PoisonError::into_inner),handoff_public_socket.as_deref(),&public_owner);
                    let announced_socket=handoff_public_socket.clone().unwrap_or_else(||path.clone());
                    let generation=crate::protocol_identity::host_generation(&maho_support::env_vars().collect::<std::collections::HashMap<String,String>>());
                    // The announcement is registered before the drain is visible to admitting connections.
                    let announcing=handoff.begin(async{Ok(superseded)},crate::protocol_identity::host_instance_id(),generation,&announced_socket,|message|eprintln!("senpi rpc host: {message}"));
                    draining_flag.store(true,std::sync::atomic::Ordering::SeqCst);
                    // A failed announcement still drains: parking is what lets this generation exit (senpi#2285).
                    if let Some(value)=announcing.await{core.broadcast_record(&value);}
                    core.begin_drain().await;
                }
            },
            code=shutdown_signal.recv()=>{if let Some(cleanup)=SIGNAL_CLEANUP.get(){cleanup();}signal_code=Some(code);break;},
            accepted=async{accept_retry.ready().await;accept_any(&mut listener, &mut rebound).await}=>{
                let socket=match accept_retry.settle(accepted){
                    Ok(Some(socket))=>socket,
                    Ok(None)=>continue,
                    // The listener ends with this loop: one given up is a listener lost outside shutdown (senpi#7354).
                    // The host still cleans up below: its clients get what is buffered, and its socket entry goes.
                    Err(error)=>{crate::host_listener_log::log_listener_loss(&path,Some(&error),false);listener_failure=Some(error);break;}
                };
                if draining{drop(socket);continue;}
                // The sealed hop authenticates before the host registers a connection: one that reached the listener
                // before the drain began still gets the announcement, then a clean close (senpi `deliverLate`).
                let arrived_before_drain=true;
                next+=1;let connection=format!("socket-{next}");
                connections.fetch_add(1,std::sync::atomic::Ordering::SeqCst);
                empty_since=None;
                let core=core.clone();let counter=connections.clone();let transport=transport.clone();let handoff=handoff.clone();let draining_flag=draining_flag.clone();
                tokio::spawn(async move{
                    if let Some(stream)=transport.admit(socket).await{
                        if draining_flag.load(std::sync::atomic::Ordering::SeqCst){
                            let _=handoff.deliver_late(stream,arrived_before_drain);
                        }else{
                            serve_socket_connection(core,connection,stream).await;
                        }
                    }
                    counter.fetch_sub(1,std::sync::atomic::Ordering::SeqCst);
                });
            }
            ()=tokio::time::sleep(tick)=>{
                if draining&&core.drain_sweep().await{break;}
                let empty=(draining||connections.load(std::sync::atomic::Ordering::SeqCst)==0)&&core.session_count().await==0;
                match empty_exit_ms.filter(|window|window.is_finite()){
                    Some(window) if empty=>{let since=*empty_since.get_or_insert(tokio::time::Instant::now());if since.elapsed().as_secs_f64()*1000.>=window{break;}},
                    _=>empty_since=None,
                }
            }
        }
    }
    // The guard must not re-create the directory cleanup is about to remove (senpi#7452).
    #[cfg(unix)]
    if let Some(stop) = &stop_hop_guard {
        stop();
    }
    watchdog_task.abort();
    let _ = observers_stop.send(true);
    observers.abort();
    idle.abort();
    if let Some(reaper) = reaper {
        reaper.stop();
    }
    core.dispose_presenter_control();
    // senpi `await handoverAnswered()`: a handover that completed at once drains this host; its caller still gets the
    // answer.
    core.handover_answered().await;
    // senpi#8634: a park still closing is joined, and the records every connection still has buffered (a park's
    // `session_closed` among them) are flushed while the connections are registered, before the sockets die.
    core.join_handoff_parks().await;
    core.flush_connections().await;
    core.drain_host_mcp().await;
    #[cfg(unix)]
    drop(presenter_dir);
    // Ownership-checked: only the entry THIS process bound is removed (senpi `unlinkOwnedSocket`).
    crate::socket_ownership::unlink_owned_socket(
        &path,
        *bound_identity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        if cfg!(windows) {
            "win32"
        } else {
            std::env::consts::OS
        },
        |_| {},
    );
    transport.dispose();
    if let Some(code) = signal_code {
        std::process::exit(code);
    }
    listener_failure.map_or(Ok(()), Err)
}
/// senpi `startupRuntimeBuildId`: this process's runtime id over its launch profile, or `None` (logged) when unreadable.
#[cfg(any(unix, windows))]
fn startup_runtime_build_id(cwd: &str) -> Option<String> {
    let argv = maho_support::args_lossy().skip(1).collect::<Vec<_>>();
    let computed = crate::protocol_identity::host_launch_profile(&argv, cwd)
        .map_err(std::io::Error::other)
        .and_then(|profile| {
            crate::runtime_build_id::compute_runtime_build_id(
                &crate::runtime_build_id::RuntimeBuildIdInput::from_profile(&profile.core),
            )
        });
    match computed {
        Ok(id) => Some(id),
        Err(cause) => {
            eprintln!("senpi rpc host: runtime identity unreadable: {cause}");
            None
        }
    }
}
/// Whether the endpoint this host serves is held by another socket entry now (senpi
/// `runSocketHost`'s `endpointSuperseded`): a supervised host answers for the PUBLIC path its
/// supervisor bound, a bare host for the path it bound itself.
#[cfg(any(unix, windows))]
fn endpoint_superseded(
    own_path: &str,
    own: &Option<crate::socket_ownership::SocketFileIdentity>,
    public_socket: Option<&str>,
    public_owner: &std::sync::Mutex<Option<crate::socket_ownership::SocketFileIdentity>>,
) -> bool {
    let platform = if cfg!(windows) {
        "win32"
    } else {
        std::env::consts::OS
    };
    match public_socket {
        Some(path) => {
            let identity = *public_owner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            crate::socket_ownership::socket_entry_replaced(path, identity, platform)
        }
        None => crate::socket_ownership::socket_entry_replaced(own_path, *own, platform),
    }
}
/// How long a connection may still take, after its peer's FIN, to answer and flush what the peer asked before it
/// (senpi `PEER_END_REPLY_GRACE_MS`, senpi#7354).
pub const PEER_END_REPLY_GRACE_MS: u64 = 30_000;
/// One accepted connection's lifetime: register its writer, pump its commands, release it.
#[cfg(any(unix, windows))]
async fn serve_socket_connection(
    core: std::sync::Arc<HostCore>,
    connection: String,
    socket: crate::host_lifecycle_proxy::BoxedHop,
) {
    // Admission (sealed hop, secret or public key filter) already ran in `InternalHostTransport::admit`.
    let (read, write) = tokio::io::split(socket);
    let failed = connection.clone();
    let actor = crate::socket_event_fanout::SocketEventSinkActor::new(
        write,
        crate::socket_event_fanout::DEFAULT_QUEUE_BYTES,
        crate::socket_event_fanout::DEFAULT_STALL_MS,
        std::sync::Arc::clone(&core.blocked),
        move |error| eprintln!("senpi rpc connection {failed} cut: {error}"),
    );
    core.register_connection(&connection, actor);
    let mut lines = tokio::io::BufReader::new(read);
    use tokio::io::AsyncBufReadExt;
    let mut buffer = String::new();
    let mut commands = Vec::new();
    let mut peer_fin = false;
    loop {
        buffer.clear();
        let read = tokio::select! {
            result=poll_host_commands(&mut commands),if !commands.is_empty()=>{if result.is_err(){break;}continue;},
            read=lines.read_line(&mut buffer)=>read,
        };
        match read {
            Ok(0) => {
                peer_fin = true;
                break;
            }
            Err(_) => break,
            Ok(_) => {}
        }
        let line = buffer
            .trim_end_matches('\n')
            .trim_end_matches('\r')
            .to_owned();
        if crate::host_observe_request::is_host_occupancy_watch(&line) {
            core.occupancy_change(OccupancyChange::Watch(&connection, &line));
            continue;
        }
        let begin = core.occupancy_begin(&connection, &line);
        let core = core.clone();
        let tag = connection.clone();
        commands.push(Box::pin(async move {
            let result = core.handle(Some(&tag), &line).await;
            if begin {
                core.occupancy_end(&tag);
            }
            result
        }) as HostCommand);
    }
    // senpi `endAfterPeerFin` (senpi#7354): after the peer's FIN the connection still answers what the peer asked
    // before it - every command it sent settles and its replies are flushed - and only then ends, within
    // `PEER_END_REPLY_GRACE_MS`; a writer that fails (the peer went away entirely) ends the wait early.
    if peer_fin {
        let drain = core
            .fanout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .connection_drain(&connection);
        if let Some(crate::session_event_fanout::ConnectionDrain { drained, failed }) = drain {
            let answered = async {
                while !commands.is_empty() {
                    let _settled = poll_host_commands(&mut commands).await;
                }
                drained.await
            };
            tokio::select! {
                _ = answered => {}
                () = failed => {}
                () = tokio::time::sleep(std::time::Duration::from_millis(PEER_END_REPLY_GRACE_MS)) => {}
            }
        }
    }
    // senpi `runSocketHost` `detach`: the socket and its writer go at once, but every command the
    // connection sent was started as `void handle(line)` and still settles (a `prompt` runs its whole
    // turn inside its command), and the connection's attachments are released only after that.
    drop(lines);
    core.unregister_connection_sink(&connection);
    // A queued line may first be polled after the socket closes. It still speaks for the same origin.
    while !commands.is_empty() {
        let _ = poll_host_commands(&mut commands).await;
    }
    core.remote_origins.release(&connection);
    core.release_retained_attachments(&connection).await;
    // A socket that dies without close_session still owns its sessions' attachments and path
    // reservations (senpi `detach` -> `router.releaseConnection`).
    core.release_connection(&connection).await;
}
#[cfg(test)]
mod tests {
    use super::handoff_tests::{gated_core, peer, reply_to};
    use super::*;
    fn test_core() -> (
        std::sync::Arc<HostCore>,
        tokio::io::DuplexStream,
        tempfile::TempDir,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (client_read, host_write) = tokio::io::duplex(8192);
        let writer = std::sync::Arc::new(crate::session_event_writer::SessionWriterActor::new(
            host_write,
        ));
        let create_runtime: HostRuntimeFactory = std::sync::Arc::new(
            |_profile: crate::session_registry::RpcSessionLaunchProfile| {
                Box::pin(async { Err("this host opens no session in this test".to_owned()) })
            },
        );
        let core = std::sync::Arc::new(HostCore::new(
            HostCoreOptions {
                agent_dir: directory.path().to_owned(),
                cwd: directory.path().to_string_lossy().into_owned(),
                create_runtime,
                capabilities: vec![],
                close_grace_ms: 10_000,
                on_telemetry_containment_lost: None,
            },
            writer,
        ));
        (core, client_read, directory)
    }

    #[tokio::test]
    async fn handoff_join_waits_for_the_last_park_to_settle() {
        use std::future::Future;
        use std::sync::atomic::Ordering;
        use std::task::Poll;

        let (core, _, _directory) = test_core();
        core.handoff_parks.store(1, Ordering::SeqCst);
        let waiting = core.join_handoff_parks();
        tokio::pin!(waiting);
        std::future::poll_fn(|cx| match waiting.as_mut().poll(cx) {
            Poll::Pending => Poll::Ready(()),
            Poll::Ready(()) => panic!("join returned before the park settled"),
        })
        .await;
        core.handoff_parks.store(0, Ordering::SeqCst);
        core.handoff_parks_settled.notify_waiters();
        tokio::time::timeout(std::time::Duration::from_secs(2), waiting)
            .await
            .expect("join did not observe the settled park");
    }

    #[tokio::test]
    async fn socket_occupancy_watch_reports_classification_activity_and_disconnect() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let (core, _, _directory) = test_core();
        let (observer, server) = tokio::io::duplex(8192);
        let observer_task = tokio::spawn(serve_socket_connection(
            core.clone(),
            "observer".into(),
            Box::new(server),
        ));
        let (read, mut write) = tokio::io::split(observer);
        let mut lines = tokio::io::BufReader::new(read);
        async fn record(
            lines: &mut tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
        ) -> serde_json::Value {
            let mut line = String::new();
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                lines.read_line(&mut line),
            )
            .await
            .expect("occupancy record timeout")
            .expect("read");
            serde_json::from_str(&line).expect("complete JSONL record")
        }
        write
            .write_all(b"{\"type\":\"watch_host_occupancy\",\"observe\":true}\n")
            .await
            .unwrap();
        assert_eq!(
            record(&mut lines).await,
            serde_json::json!({"type":"host_occupancy","holders":0})
        );
        assert!(core.occupancy.lock().unwrap().watching());

        // Exercise classification, begin/end, and departure through a second real socket.
        let (mut client, server) = tokio::io::duplex(8192);
        let client_task = tokio::spawn(serve_socket_connection(
            core.clone(),
            "client".into(),
            Box::new(server),
        ));
        client
            .write_all(b"{\"id\":\"p\",\"type\":\"get_protocol_info\"}\n")
            .await
            .unwrap();
        assert_eq!(
            record(&mut lines).await,
            serde_json::json!({"type":"host_occupancy","holders":1})
        );
        let mut client_lines = tokio::io::BufReader::new(client);
        let mut response = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client_lines.read_line(&mut response),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&response).unwrap()["id"],
            "p"
        );
        client_lines.get_mut().shutdown().await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), client_task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            record(&mut lines).await,
            serde_json::json!({"type":"host_occupancy","holders":0})
        );

        let _worker = peer(&core, "worker");
        // Merely connecting or sending an observing read does not create an attached holder.
        assert!(!core.occupancy_begin("worker", r#"{"type":"get_protocol_info","observe":true}"#));
        assert!(core.occupancy_begin("worker", r#"{"type":"open_session"}"#));
        assert_eq!(
            record(&mut lines).await,
            serde_json::json!({"type":"host_occupancy","holders":1})
        );
        core.attachments.lock().unwrap().attach("worker", "s");
        core.occupancy_end("worker");
        core.attachments.lock().unwrap().release("worker", "s");
        core.occupancy_change(OccupancyChange::Refresh);
        assert_eq!(
            record(&mut lines).await,
            serde_json::json!({"type":"host_occupancy","holders":0})
        );
        assert!(core.occupancy_begin("worker", r#"{"type":"prompt"}"#));
        assert_eq!(
            record(&mut lines).await,
            serde_json::json!({"type":"host_occupancy","holders":1})
        );
        core.occupancy_end("worker");
        assert_eq!(
            record(&mut lines).await,
            serde_json::json!({"type":"host_occupancy","holders":0})
        );
        assert!(core.occupancy_begin("worker", r#"{"type":"prompt"}"#));
        assert_eq!(
            record(&mut lines).await,
            serde_json::json!({"type":"host_occupancy","holders":1})
        );
        core.unregister_connection("worker");
        assert_eq!(
            record(&mut lines).await,
            serde_json::json!({"type":"host_occupancy","holders":0})
        );
        // A command settling after its socket left must not resurrect occupancy.
        core.occupancy_end("worker");
        write.shutdown().await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), observer_task)
            .await
            .unwrap()
            .unwrap();
        assert!(!core.occupancy.lock().unwrap().watching());
    }

    // Review MEDIUM 3 (senpi#7380): an idle park whose record cannot be completed keeps the session resident (not
    // force-closed, not Closing); once its profile can supply the choices, the sweep evicts it and writes the record.
    #[tokio::test]
    async fn an_incomplete_park_record_keeps_the_session_resident_until_it_can_be_completed() {
        let (core, _client, directory) = test_core();
        let daemon_dir = directory.path().join("daemon");
        std::fs::create_dir_all(&daemon_dir).unwrap();
        core.set_handover_parked_dir(daemon_dir.clone());
        let mut profile = crate::session_registry::RpcSessionLaunchProfile::default();
        profile.runtime.cwd = directory.path().to_string_lossy().into_owned();
        profile.runtime.creation_model = Some(("faux".into(), "faux-1".into()));
        profile.session_path = Some(
            directory
                .path()
                .join("s.jsonl")
                .to_string_lossy()
                .into_owned(),
        );
        let handle = {
            let admission = core
                .registry
                .lock()
                .await
                .admit_open(profile, false, 0.0)
                .unwrap();
            let crate::session_registry::OpenAdmission::Create(handle) = admission else {
                panic!("a new session should be admitted");
            };
            handle
        };
        {
            let mut registry = core.registry.lock().await;
            let entry = registry.get_mut(&handle).expect("admitted");
            entry.close.retain_on_disconnect = true;
            entry.close.state = crate::session_registry::RpcSessionState::Open;
        }
        // Retained and Open, with a file and a model but no thinking level and no runtime to supply one: the only
        // thing that can keep it is the incomplete record, so it stays resident (not Closing) and nothing is written.
        let decided = {
            let registry = core.registry.lock().await;
            registry.get(&handle).expect("admitted").last_command_at
        };
        core.evict_idle_session(&handle, decided).await;
        assert!(core.has_session(&handle).await);
        {
            let registry = core.registry.lock().await;
            let entry = registry.get(&handle).expect("still resident");
            assert!(entry.session_path.is_some());
            assert_eq!(
                entry.close.state,
                crate::session_registry::RpcSessionState::Open
            );
        }
        assert!(
            crate::host_handover_parked::read_handover_parked_sessions(&daemon_dir)
                .await
                .is_empty()
        );
        // Only the thinking level changes: the record is now complete, so the sweep evicts and writes it.
        {
            let mut registry = core.registry.lock().await;
            let entry = registry.get_mut(&handle).expect("still resident");
            entry.profile.runtime.initial_thinking_level = Some("low".into());
        }
        let decided = {
            let registry = core.registry.lock().await;
            registry
                .get(&handle)
                .expect("still resident")
                .last_command_at
        };
        core.evict_idle_session(&handle, decided).await;
        assert!(!core.has_session(&handle).await);
        let parks = crate::host_handover_parked::read_handover_parked_sessions(&daemon_dir).await;
        assert_eq!(parks.len(), 1);
        assert_eq!(parks[0].thinking_level.as_deref(), Some("low"));
    }

    // Review MEDIUM 3 (senpi#7380): a client open of a parked path carries the recorded preset and thinking level
    // through the RpcCommandBody serde round trip (`with_parked_choices`), and its own named choices win.
    #[tokio::test]
    async fn a_client_open_of_a_parked_path_carries_the_recorded_preset() {
        let (_core, _client, directory) = test_core();
        let daemon_dir = directory.path().join("daemon");
        std::fs::create_dir_all(&daemon_dir).unwrap();
        let path = directory.path().join("parked.jsonl");
        std::fs::write(
            &path,
            "{\"type\":\"session\",\"version\":3,\"id\":\"durable-1\"}\n",
        )
        .unwrap();
        crate::host_handover_parked::record_handover_parked_session(
            &daemon_dir,
            &crate::host_handover_parked::HandoverParkedEntry {
                session_path: path.to_string_lossy().into_owned(),
                retain_on_disconnect: true,
                permission_preset: Some("ask".into()),
                thinking_level: Some("low".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let mut command: crate::rpc_types::RpcCommand = serde_json::from_value(serde_json::json!({
            "id":"o","type":"open_session","sessionPath":path,"cwd":directory.path()
        }))
        .unwrap();
        let parked = crate::host_handover_parked::read_handover_parked_sessions(&daemon_dir).await;
        let mut wire = serde_json::to_value(&command.body).unwrap();
        crate::host_handover_parked_open::with_parked_choices(&mut wire, &parked);
        command.body = serde_json::from_value(wire).unwrap();
        match &command.body {
            crate::rpc_types::RpcCommandBody::OpenSession {
                permission_preset,
                thinking_level,
                ..
            } => {
                assert_eq!(permission_preset.as_deref(), Some("ask"));
                assert_eq!(thinking_level.as_deref(), Some("low"));
            }
            _ => panic!("an open_session command"),
        }
    }

    // Review MEDIUM 2: a worker-runtime open that names no persona adopts the persona its session file records onto
    // the host entry, so the host-side `tools_disabled` bash refusal sees it.
    #[tokio::test]
    async fn a_worker_open_adopts_the_persona_its_file_records() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tools-none.jsonl");
        std::fs::write(
            &path,
            format!(
                "{}\n{}\n",
                serde_json::json!({"type":"session","version":3,"id":"0199f0d4-nope-7000-8000-000000000099","cwd":directory.path()}),
                serde_json::json!({"type":"custom","id":"e1","customType":crate::session_persona::SESSION_PERSONA_ENTRY_TYPE,"data":{"persona":{"tools":[]},"cwd":directory.path()}}),
            ),
        )
        .unwrap();
        let spawn: crate::session_worker_client::SpawnSessionWorker =
            std::sync::Arc::new(|| Err(std::io::Error::other("no worker")));
        let registry = crate::worker_session_registry::WorkerSessionRegistry::new(
            serde_json::json!({}),
            spawn,
            1_000,
        );
        let mut profile = crate::session_registry::RpcSessionLaunchProfile::default();
        profile.runtime.cwd = directory.path().to_string_lossy().into_owned();
        profile.session_path = Some(path.to_string_lossy().into_owned());
        registry.adopt_recorded_persona("rpc-worker-1", &profile);
        registry.insert_worker_entry_for_test("rpc-worker-1", &profile, false);
        let before = registry
            .with_entry("rpc-worker-1", |entry| {
                crate::session_persona::session_tools_disabled(entry.profile.persona.as_ref())
            })
            .unwrap_or(false);
        assert!(!before);
        registry.adopt_recorded_persona("rpc-worker-1", &profile);
        assert!(
            registry
                .with_entry("rpc-worker-1", |entry| {
                    crate::session_persona::session_tools_disabled(entry.profile.persona.as_ref())
                })
                .unwrap_or(false),
            "the host entry now refuses this session's bash"
        );
    }

    // Re-review MEDIUM 2(a): the file and folder the open settled on (the entry's), not the requested profile's,
    // decide which persona record is adopted.
    fn no_tools_session_file(
        directory: &std::path::Path,
        recorded_cwd: &std::path::Path,
    ) -> String {
        let path = directory.join("adopt-tools-none.jsonl");
        std::fs::write(
            &path,
            format!(
                "{}\n{}\n",
                serde_json::json!({"type":"session","version":3,"id":"0199f0d4-nope-7000-8000-000000000098","cwd":recorded_cwd}),
                serde_json::json!({"type":"custom","id":"e1","customType":crate::session_persona::SESSION_PERSONA_ENTRY_TYPE,"data":{"persona":{"tools":[]},"cwd":recorded_cwd}}),
            ),
        )
        .unwrap();
        path.to_string_lossy().into_owned()
    }

    fn detached_worker_registry() -> crate::worker_session_registry::WorkerSessionRegistry {
        let spawn: crate::session_worker_client::SpawnSessionWorker =
            std::sync::Arc::new(|| Err(std::io::Error::other("no worker")));
        crate::worker_session_registry::WorkerSessionRegistry::new(
            serde_json::json!({}),
            spawn,
            1_000,
        )
    }

    fn entry_refuses_bash(
        registry: &crate::worker_session_registry::WorkerSessionRegistry,
        handle: &str,
    ) -> bool {
        registry
            .with_entry(handle, |entry| {
                crate::session_persona::session_tools_disabled(entry.profile.persona.as_ref())
            })
            .unwrap_or(false)
    }

    // A durable-id reopen names no session path: the entry's path (settled by the open) locates the file.
    #[tokio::test]
    async fn a_durable_id_worker_open_adopts_the_persona_from_the_entry_path() {
        let directory = tempfile::tempdir().unwrap();
        let path = no_tools_session_file(directory.path(), directory.path());
        let registry = detached_worker_registry();
        let mut profile = crate::session_registry::RpcSessionLaunchProfile::default();
        profile.runtime.cwd = directory.path().to_string_lossy().into_owned();
        profile.durable_session_id = Some("0199f0d4-nope-7000-8000-000000000098".to_owned());
        registry.insert_worker_entry_for_test("rpc-worker-1", &profile, false);
        registry.adopt_recorded_persona("rpc-worker-1", &profile);
        assert!(
            !entry_refuses_bash(&registry, "rpc-worker-1"),
            "no path is known before the open settles one"
        );
        registry.with_entry("rpc-worker-1", |entry| entry.session_path = Some(path));
        registry.adopt_recorded_persona("rpc-worker-1", &profile);
        assert!(entry_refuses_bash(&registry, "rpc-worker-1"));
    }

    // A reopen from another folder than the one requested follows the entry's folder, never the profile's.
    #[tokio::test]
    async fn a_worker_open_adopts_the_persona_for_the_folder_the_entry_settled_on() {
        let directory = tempfile::tempdir().unwrap();
        let recorded = directory.path().join("recorded");
        let requested = directory.path().join("requested");
        let elsewhere = directory.path().join("elsewhere");
        for folder in [&recorded, &requested, &elsewhere] {
            std::fs::create_dir_all(folder).unwrap();
        }
        let path = no_tools_session_file(directory.path(), &recorded);
        let registry = detached_worker_registry();
        let mut profile = crate::session_registry::RpcSessionLaunchProfile::default();
        profile.runtime.cwd = requested.to_string_lossy().into_owned();
        profile.session_path = Some(path.clone());
        registry.insert_worker_entry_for_test("rpc-worker-1", &profile, false);
        registry.with_entry("rpc-worker-1", |entry| {
            entry.session_path = Some(path.clone());
            entry.cwd = elsewhere.to_string_lossy().into_owned();
        });
        registry.adopt_recorded_persona("rpc-worker-1", &profile);
        assert!(
            !entry_refuses_bash(&registry, "rpc-worker-1"),
            "the entry's folder is not the recorded one"
        );
        registry.with_entry("rpc-worker-1", |entry| {
            entry.cwd = recorded.to_string_lossy().into_owned();
        });
        registry.adopt_recorded_persona("rpc-worker-1", &profile);
        assert!(entry_refuses_bash(&registry, "rpc-worker-1"));
    }

    // senpi#7580: a session opened with no tools (`persona.tools: []`) has its RPC `bash` refused with `tools_disabled`;`persona.tools: []`) has its RPC `bash` refused with `tools_disabled`;
    // a session with tools is not (control).
    #[tokio::test]
    async fn a_no_tools_session_bash_is_refused_with_tools_disabled() {
        use tokio::io::AsyncBufReadExt;
        let (core, client_read, directory) = test_core();
        let admit = |persona: Option<crate::session_persona::SessionPersona>| {
            let mut profile = crate::session_registry::RpcSessionLaunchProfile {
                persona,
                ..Default::default()
            };
            profile.runtime.cwd = directory.path().to_string_lossy().into_owned();
            profile
        };
        let none = admit(Some(crate::session_persona::SessionPersona {
            tools: Some(Vec::new()),
            ..Default::default()
        }));
        let some = admit(Some(crate::session_persona::SessionPersona {
            tools: Some(vec!["read".into()]),
            ..Default::default()
        }));
        let mut handles = Vec::new();
        for profile in [none, some] {
            let admission = core
                .registry
                .lock()
                .await
                .admit_open(profile, false, 0.0)
                .unwrap();
            let crate::session_registry::OpenAdmission::Create(handle) = admission else {
                panic!("a new session should be admitted");
            };
            handles.push(handle);
        }
        let mut lines = tokio::io::BufReader::new(client_read);
        let answer = |line: String| {
            let core = std::sync::Arc::clone(&core);
            async move {
                core.handle(None, &line).await.unwrap();
            }
        };
        for (index, handle) in handles.iter().enumerate() {
            answer(
                serde_json::json!({"id":format!("b{index}"),"type":"bash","sessionId":handle,"command":"true"})
                    .to_string(),
            )
            .await;
        }
        let mut codes = Vec::new();
        while codes.len() < 2 {
            let mut line = String::new();
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                lines.read_line(&mut line),
            )
            .await
            .unwrap()
            .unwrap();
            let record: serde_json::Value = serde_json::from_str(&line).unwrap();
            if record["type"] == "response" {
                codes.push((record["id"].clone(), record["errorCode"].clone()));
            }
        }
        assert_eq!(
            codes[0],
            (
                serde_json::json!("b0"),
                serde_json::json!(crate::session_persona::RPC_ERROR_TOOLS_DISABLED)
            )
        );
        assert_eq!(codes[1].0, "b1");
        assert_ne!(
            codes[1].1,
            serde_json::json!(crate::session_persona::RPC_ERROR_TOOLS_DISABLED)
        );
    }
    // Review MEDIUM 1/2/4/5: a memory-only session opens end to end (in-memory manager, no file, `persistence`
    // row), a handoff ends it with no park record, and its switch and import are refused `session_not_persisted`.
    #[tokio::test]
    async fn a_memory_only_open_session_never_persists_and_leaves_no_park() {
        let temp = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(temp.path());
        let daemon_dir = temp.path().join("daemon");
        std::fs::create_dir_all(&daemon_dir).unwrap();
        core.set_handover_parked_dir(daemon_dir.clone());
        let mut client = peer(&core, "c");
        let cwd = temp.path().to_string_lossy().into_owned();
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"o","type":"open_session","cwd":cwd,"persistence":"none"})
                .to_string(),
        )
        .await
        .unwrap();
        let opened = reply_to(&mut client, "o").await;
        assert_eq!(opened["success"], true);
        let handle = opened["data"]["sessionId"].as_str().unwrap().to_owned();
        assert!(
            core.session_memory_only(&handle).await,
            "the open built a memory-only profile"
        );
        assert!(
            core.registry
                .lock()
                .await
                .get(&handle)
                .and_then(|entry| entry
                    .runtime
                    .as_ref()
                    .and_then(|runtime| runtime.session().session_file()))
                .is_none(),
            "no file exists for it"
        );
        let rows = core.list_rows(true).await;
        assert_eq!(
            rows.iter()
                .find(|row| row["sessionId"] == handle)
                .and_then(|row| row.get("persistence")),
            Some(&serde_json::json!("none"))
        );
        for (id, command) in [
            (
                "sw",
                serde_json::json!({"id":"sw","type":"switch_session","sessionId":handle,"sessionPath":temp.path().join("other.jsonl")}),
            ),
            (
                "im",
                serde_json::json!({"id":"im","type":"import_jsonl","sessionId":handle,"inputPath":temp.path().join("other.jsonl")}),
            ),
        ] {
            core.handle(Some("c"), &command.to_string()).await.unwrap();
            let refused = reply_to(&mut client, id).await;
            assert_eq!(
                refused["errorCode"],
                crate::session_persistence::RPC_ERROR_SESSION_NOT_PERSISTED,
                "{command}"
            );
        }
        core.park_session(&handle).await;
        assert!(
            crate::host_handover_parked::read_handover_parked_sessions(&daemon_dir)
                .await
                .is_empty(),
            "a memory-only session leaves no park record"
        );
        assert!(!core.has_session(&handle).await);
    }

    // Review MEDIUM 2: an explicit `"file"` claim takes the parked session; a bogus persistence is refused.
    #[tokio::test]
    async fn a_file_persistence_claim_takes_the_park_and_a_bogus_one_is_refused() {
        // Parking opens a real (faux) session, which the session-less `test_core` host refuses.
        let directory = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(directory.path());
        let cwd = directory.path().to_string_lossy().into_owned();
        core.park_speculative_session(Some(&cwd), None, None)
            .await
            .expect("a parked session");
        let bogus: crate::rpc_types::RpcCommand = serde_json::from_value(
            serde_json::json!({"id":"c","type":"claim_session","cwd":cwd,"persistence":"bogus"}),
        )
        .unwrap();
        let refused = core
            .claim_speculative_session(None, &bogus, &serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(
            refused
                .message
                .starts_with(crate::rpc_types::RPC_ERROR_INVALID_LAUNCH_PROFILE)
                && refused.message.contains("persistence")
        );
        let explicit: crate::rpc_types::RpcCommand = serde_json::from_value(
            serde_json::json!({"id":"c","type":"claim_session","cwd":cwd,"persistence":"file"}),
        )
        .unwrap();
        let claimed = core
            .claim_speculative_session(None, &explicit, &serde_json::json!({}))
            .await
            .unwrap();
        assert!(claimed["sessionId"].is_string(), "{claimed}");
    }

    // Review MEDIUM 1: a `"none"` claim never takes the park (the open that follows the miss builds the memory-only
    // session fresh), with or without a `sessionPath`, and the untouched park is still taken by a `"file"` claim.
    #[tokio::test]
    async fn a_none_persistence_claim_misses_and_leaves_the_park_for_a_file_claim() {
        let directory = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(directory.path());
        let cwd = directory.path().to_string_lossy().into_owned();
        let mut client = peer(&core, "c");
        core.park_speculative_session(Some(&cwd), None, None)
            .await
            .expect("a parked session");
        let session_path = directory.path().join("other.jsonl");
        for claim in [
            serde_json::json!({"id":"c","type":"claim_session","cwd":cwd,"persistence":"none"}),
            serde_json::json!({"id":"c","type":"claim_session","cwd":cwd,"persistence":"none","sessionPath":session_path}),
        ] {
            let command: crate::rpc_types::RpcCommand =
                serde_json::from_value(claim.clone()).unwrap();
            let missed = core
                .claim_speculative_session(None, &command, &claim)
                .await
                .unwrap();
            assert_eq!(missed["claimed"], false, "{claim}: {missed}");
        }
        // The open that follows the miss builds a memory-only session with no file; a `sessionPath` beside
        // `"none"` is an invalid launch profile.
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"o","type":"open_session","cwd":cwd,"persistence":"none"})
                .to_string(),
        )
        .await
        .unwrap();
        let opened = reply_to(&mut client, "o").await;
        assert_eq!(opened["success"], true, "{opened}");
        let handle = opened["data"]["sessionId"].as_str().unwrap().to_owned();
        assert!(core.session_memory_only(&handle).await);
        assert!(
            core.registry
                .lock()
                .await
                .get(&handle)
                .and_then(|entry| entry
                    .runtime
                    .as_ref()
                    .and_then(|runtime| runtime.session().session_file()))
                .is_none(),
            "the fallback open has no file"
        );
        let with_path: crate::rpc_types::RpcCommand = serde_json::from_value(
            serde_json::json!({"type":"open_session","persistence":"none","sessionPath":session_path}),
        )
        .unwrap();
        let refusal = core
            .open_session_inner(None, &with_path.body, None, None, false)
            .await
            .unwrap_err();
        assert!(
            refusal
                .message
                .starts_with(crate::rpc_types::RPC_ERROR_INVALID_LAUNCH_PROFILE)
                && refusal.message.contains("sessionPath"),
            "{}",
            refusal.message
        );
        let file =
            serde_json::json!({"id":"c","type":"claim_session","cwd":cwd,"persistence":"file"});
        let command: crate::rpc_types::RpcCommand = serde_json::from_value(file.clone()).unwrap();
        let claimed = core
            .claim_speculative_session(None, &command, &file)
            .await
            .unwrap();
        assert!(
            claimed["sessionId"].is_string(),
            "the park survived the none claims: {claimed}"
        );
    }

    // senpi#7580: an unknown persistence, or none with a sessionPath or retain_on_disconnect, is an invalid launch
    // profile; the host advertises session_persistence_none and session_tools_none_enforced.
    #[tokio::test]
    async fn persistence_none_is_validated_and_advertised() {
        let (core, _client, _directory) = test_core();
        for (open, needle) in [
            (
                serde_json::json!({"type":"open_session","persistence":"bogus"}),
                "persistence",
            ),
            (
                serde_json::json!({"type":"open_session","persistence":7}),
                "persistence",
            ),
            (
                serde_json::json!({"type":"open_session","persistence":"none","sessionPath":"/tmp/x.jsonl"}),
                "sessionPath",
            ),
            (
                serde_json::json!({"type":"open_session","persistence":"none","retain_on_disconnect":true}),
                "retain_on_disconnect",
            ),
        ] {
            let command: crate::rpc_types::RpcCommand = serde_json::from_value(open).unwrap();
            let refusal = core
                .open_session_inner(None, &command.body, None, None, false)
                .await
                .unwrap_err();
            assert!(
                refusal
                    .message
                    .starts_with(crate::rpc_types::RPC_ERROR_INVALID_LAUNCH_PROFILE)
                    && refusal.message.contains(needle),
                "{}",
                refusal.message
            );
        }
        assert!(core.list_rows(true).await.is_empty());
        let capabilities = crate::host_capabilities::multi_session_host_capabilities(
            false,
            crate::host_capabilities::ToolRuntimeKind::InProcess,
            &[],
            false,
        );
        for capability in [
            crate::session_persistence::SESSION_PERSISTENCE_NONE_CAPABILITY,
            crate::session_persona::SESSION_TOOLS_NONE_ENFORCED_CAPABILITY,
            crate::session_persona::SESSION_PERSONA_CAPABILITY,
            crate::session_persona::SESSION_GRANTS_CAPABILITY,
            crate::session_persona::SESSION_PERSONA_DURABLE_CAPABILITY,
        ] {
            assert!(capabilities.iter().any(|named| named == capability));
        }
    }
    // senpi#7580: a memory-only session's row says `persistence: "none"` (a persisted one's has no such key) and a
    // switch_session on it is refused `session_not_persisted`.
    #[tokio::test]
    async fn a_memory_only_session_is_listed_as_such_and_never_switched_to_a_file() {
        use tokio::io::AsyncBufReadExt;
        let (core, client_read, directory) = test_core();
        let mut handles = Vec::new();
        for memory_only in [true, false] {
            let mut profile = crate::session_registry::RpcSessionLaunchProfile {
                memory_only,
                ..Default::default()
            };
            profile.runtime.cwd = directory.path().to_string_lossy().into_owned();
            let admission = core
                .registry
                .lock()
                .await
                .admit_open(profile, false, 0.0)
                .unwrap();
            let crate::session_registry::OpenAdmission::Create(handle) = admission else {
                panic!("a new session should be admitted");
            };
            handles.push(handle);
        }
        let rows = core.list_rows(true).await;
        let row = |handle: &str| {
            rows.iter()
                .find(|row| row["sessionId"] == handle)
                .cloned()
                .unwrap()
        };
        assert_eq!(row(&handles[0])["persistence"], "none");
        assert!(row(&handles[1]).get("persistence").is_none());
        core.handle(
            None,
            &serde_json::json!({"id":"sw","type":"switch_session","sessionId":handles[0],"sessionPath":"/tmp/other.jsonl"})
                .to_string(),
        )
        .await
        .unwrap();
        let mut lines = tokio::io::BufReader::new(client_read);
        loop {
            let mut line = String::new();
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                lines.read_line(&mut line),
            )
            .await
            .unwrap()
            .unwrap();
            let record: serde_json::Value = serde_json::from_str(&line).unwrap();
            if record["id"] == "sw" {
                assert_eq!(
                    record["errorCode"],
                    crate::session_persistence::RPC_ERROR_SESSION_NOT_PERSISTED
                );
                break;
            }
        }
    }
    // senpi#7570: a malformed `open_session.persona` is refused as an invalid launch profile, never ignored.
    #[tokio::test]
    async fn a_malformed_persona_is_refused_as_an_invalid_launch_profile() {
        let (core, _client, _directory) = test_core();
        let command: crate::rpc_types::RpcCommand = serde_json::from_value(
            serde_json::json!({"type":"open_session","persona":{"tools":"read"}}),
        )
        .unwrap();
        let refusal = core
            .open_session_inner(None, &command.body, None, None, false)
            .await
            .unwrap_err();
        assert!(
            refusal
                .message
                .starts_with(crate::rpc_types::RPC_ERROR_INVALID_LAUNCH_PROFILE)
        );
    }

    /// senpi#7307 (rpc-retain-on-disconnect.test.ts): `get_protocol_info` names only the requesting connection's
    /// own id, and a caller without a connection gets none.
    /// senpi#6545 `AnsweredRequests`: a watch is told which values were taken for its connection, and a finished
    /// line leaves nothing behind, so an id a later line reuses starts unanswered.
    #[test]
    fn answered_requests_stay_until_the_line_is_done() {
        let ledger = AnsweredRequests::default();
        let watch = ledger.watch(Some("c"), Some("r1")).expect("watch");
        assert!(!ledger.answered(&watch));
        ledger.taken(Some("other"), Some("r1"));
        assert!(!ledger.answered(&watch));
        ledger.taken(Some("c"), Some("other"));
        assert!(!ledger.answered(&watch));
        ledger.taken(Some("c"), Some("r1"));
        assert!(ledger.answered(&watch));
        // Check-and-claim is atomic: a slot the handler already took cannot be claimed for a failure answer, and
        // a slot claimed once cannot be claimed again.
        assert!(!ledger.claim_answer(Some("c"), "r1"));
        let claimed = ledger.watch(Some("c"), Some("r2")).expect("watch");
        assert!(ledger.claim_answer(Some("c"), "r2"));
        assert!(!ledger.claim_answer(Some("c"), "r2"));
        assert!(ledger.answered(&claimed));
        drop(claimed);
        drop(watch);
        assert!(lock(&ledger.watching).is_empty());
        assert!(ledger.watch(Some("c"), None).is_none());
        let reused = ledger.watch(Some("c"), Some("r1")).expect("watch");
        assert!(!ledger.answered(&reused));
    }
    /// senpi#6545 `answerLine`: a host-level command whose handler fails unexpectedly is answered
    /// `internal_error` with the cause in `errorData.detail`, and an answer already taken under the id is not
    /// repeated.
    #[tokio::test]
    async fn a_handler_failure_is_answered_internal_error_once() {
        let (core, client_read, _directory) = test_core();
        let (write, read) = tokio::io::duplex(1 << 16);
        core.register_connection(
            "caller",
            crate::socket_event_fanout::SocketEventSinkActor::new(
                write,
                crate::socket_event_fanout::DEFAULT_QUEUE_BYTES,
                crate::socket_event_fanout::DEFAULT_STALL_MS,
                std::sync::Arc::clone(&core.blocked),
                |_| {},
            ),
        );
        let _watch = core
            .answered
            .watch(Some("caller"), Some("answered-1"))
            .expect("watch");
        core.answered.taken(Some("caller"), Some("answered-1"));
        core.answer_line_failure(
            Some("caller"),
            r#"{"id":"answered-1","type":"list_sessions"}"#,
            "boom",
        );
        core.answer_line_failure(
            Some("caller"),
            r#"{"id":"fresh","type":"list_sessions"}"#,
            "the handler failed",
        );
        core.answer_line_failure(Some("caller"), r#"{"type":"list_sessions"}"#, "boom");
        core.answer_line_failure(None, r#"{"id":"stdio","type":"list_sessions"}"#, "boom");
        use tokio::io::AsyncBufReadExt;
        let mut lines = tokio::io::BufReader::new(read).lines();
        let first: serde_json::Value = serde_json::from_str(
            &lines
                .next_line()
                .await
                .expect("one answer")
                .expect("one answer"),
        )
        .expect("answer json");
        assert_eq!(first["id"], "fresh");
        assert_eq!(first["command"], "list_sessions");
        assert_eq!(first["success"], false);
        assert_eq!(first["errorCode"], "internal_error");
        assert_eq!(first["errorData"]["detail"], "the handler failed");
        drop(lines);
        drop(client_read);
    }
    /// senpi#6545 `answerLine` through the real `handle` wrapper: the watch the wrapper takes for the line covers
    /// the routed handler, so the handler's own answer is the one answer for its id, and the watch is released when
    /// each line is done. A sentinel request sent after it is answered with no second answer for that id before it:
    /// one connection's answers are queued in order, so a duplicate written while the first line ran would arrive
    /// ahead of the sentinel's.
    #[tokio::test]
    async fn handle_takes_the_handlers_answer_once_through_its_own_watch() {
        use tokio::io::AsyncBufReadExt;
        let temp = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(temp.path());
        let mut client = peer(&core, "c");
        // Every record up to and including the answer to `id`, in arrival order.
        async fn through(
            client: &mut tokio::io::BufReader<tokio::io::DuplexStream>,
            id: &str,
        ) -> Vec<serde_json::Value> {
            let mut records = Vec::new();
            loop {
                let mut line = String::new();
                let read = tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    client.read_line(&mut line),
                )
                .await
                .expect("a record in time")
                .expect("the connection stays readable");
                assert!(read > 0, "the connection stays open");
                let record: serde_json::Value = serde_json::from_str(&line).expect("a JSON record");
                let done = record["id"] == id;
                records.push(record);
                if done {
                    return records;
                }
            }
        }
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"o","type":"open_session","cwd":temp.path().to_string_lossy()})
                .to_string(),
        )
        .await
        .unwrap();
        let opened = through(&mut client, "o")
            .await
            .pop()
            .expect("the open answer");
        assert_eq!(opened["success"], true, "{opened}");
        assert!(
            lock(&core.answered.watching).is_empty(),
            "the watch is released with the line"
        );
        let handle = opened["data"]["sessionId"].as_str().unwrap().to_owned();
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"s","type":"get_state","sessionId":handle}).to_string(),
        )
        .await
        .unwrap();
        let state = through(&mut client, "s")
            .await
            .pop()
            .expect("the state answer");
        assert_eq!(state["success"], true, "{state}");
        assert_ne!(state["errorCode"], "internal_error", "{state}");
        assert!(
            lock(&core.answered.watching).is_empty(),
            "the watch is released with the line"
        );
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"z","type":"get_state","sessionId":handle}).to_string(),
        )
        .await
        .unwrap();
        let after = through(&mut client, "z").await;
        assert!(
            after.iter().all(|record| record["id"] != "s"),
            "no second answer for s: {after:?}"
        );
        assert_eq!(after.last().expect("the sentinel answer")["success"], true);
    }

    /// senpi ef5aed6b07: `get_protocol_info` carries `restoring: true` only while a successor takes over
    /// inherited sessions; a settled reply leaves the field absent, never `false`.
    #[tokio::test]
    async fn protocol_info_carries_restoring_only_during_a_takeover() {
        let (core, client_read, _directory) = test_core();
        let mut client_read = tokio::io::BufReader::new(client_read);
        core.handle(Some("c"), r#"{"id":"settled","type":"get_protocol_info"}"#)
            .await
            .unwrap();
        let settled = reply_to(&mut client_read, "settled").await;
        assert_eq!(settled["data"]["mode"], "multi");
        assert!(settled["data"].get("restoring").is_none(), "{settled}");
        core.set_inherited_handover(Some(crate::host_handover_reopen::InheritedHandover {
            pending: 1,
            predecessor_draining: false,
        }));
        core.handle(
            Some("c"),
            r#"{"id":"restoring","type":"get_protocol_info"}"#,
        )
        .await
        .unwrap();
        let restoring = reply_to(&mut client_read, "restoring").await;
        assert_eq!(restoring["data"]["restoring"], true);
        core.set_inherited_handover(None);
        core.handle(Some("c"), r#"{"id":"done","type":"get_protocol_info"}"#)
            .await
            .unwrap();
        let done = reply_to(&mut client_read, "done").await;
        assert!(done["data"].get("restoring").is_none(), "{done}");
    }

    #[tokio::test]
    async fn protocol_info_names_only_the_requesting_connection() {
        use tokio::io::AsyncBufReadExt;
        let (core, client_read, _directory) = test_core();
        for id in ["caller-a", "caller-b"] {
            let (write, read) = tokio::io::duplex(1 << 16);
            core.register_connection(
                id,
                crate::socket_event_fanout::SocketEventSinkActor::new(
                    write,
                    crate::socket_event_fanout::DEFAULT_QUEUE_BYTES,
                    crate::socket_event_fanout::DEFAULT_STALL_MS,
                    std::sync::Arc::clone(&core.blocked),
                    |_| {},
                ),
            );
            core.handle(Some(id), r#"{"id":"p","type":"get_protocol_info"}"#)
                .await
                .unwrap();
            let mut lines = tokio::io::BufReader::new(read).lines();
            let reply: serde_json::Value = serde_json::from_str(
                &tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(reply["success"], true);
            assert_eq!(reply["data"]["connectionId"], id);
        }
        core.handle(None, r#"{"id":"direct","type":"get_protocol_info"}"#)
            .await
            .unwrap();
        let mut lines = tokio::io::BufReader::new(client_read).lines();
        let direct: serde_json::Value = serde_json::from_str(
            &tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(direct["success"], true);
        assert!(direct["data"].get("connectionId").is_none());
    }

    #[tokio::test]
    async fn session_listing_identifies_the_serving_host_generation() {
        use tokio::io::AsyncBufReadExt;
        let (core, client_read, directory) = test_core();
        let mut profile = crate::session_registry::RpcSessionLaunchProfile::default();
        profile.runtime.cwd = directory.path().to_string_lossy().into_owned();
        let admission = core
            .registry
            .lock()
            .await
            .admit_open(profile, false, 0.0)
            .unwrap();
        let crate::session_registry::OpenAdmission::Create(handle) = admission else {
            panic!("a new session should be admitted");
        };
        core.handle(None, r#"{"id":"list","type":"list_sessions"}"#)
            .await
            .unwrap();
        let mut lines = tokio::io::BufReader::new(client_read);
        let mut line = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            lines.read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        let response: serde_json::Value = serde_json::from_str(&line).unwrap();
        let rows = response["data"]["sessions"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["sessionId"], handle);
        assert_eq!(
            rows[0]["hostInstanceId"],
            crate::protocol_identity::host_instance_id()
        );
        assert_eq!(
            rows[0]["generation"],
            crate::protocol_identity::host_generation(&maho_support::env_vars().collect())
        );
    }

    /// senpi `runSocketHost` runs every line as `void handle(line)`: a command still in flight when its
    /// peer leaves settles anyway. A host `prompt` runs its whole turn inside its command, so a
    /// client that disconnects after `started` (`host session open --prompt`) must not cancel the turn.
    /// Since senpi#7354 the peer's FIN no longer drops the reply either: the host answers the command
    /// it was sent before the FIN, then ends the connection (rpc-host-peer-fin.test.ts "answers a slow
    /// request (a session open) sent right before the FIN, then ends").
    #[tokio::test]
    async fn a_command_in_flight_settles_after_its_socket_closes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        type Signal = std::sync::Arc<std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>>;
        let directory = tempfile::tempdir().unwrap();
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (settled_tx, settled) = tokio::sync::oneshot::channel();
        let entered_tx: Signal = std::sync::Arc::new(std::sync::Mutex::new(Some(entered_tx)));
        let settled_tx: Signal = std::sync::Arc::new(std::sync::Mutex::new(Some(settled_tx)));
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let held = release.clone();
        let create_runtime: HostRuntimeFactory = std::sync::Arc::new(
            move |_profile: crate::session_registry::RpcSessionLaunchProfile| {
                let (entered_tx, settled_tx, held) =
                    (entered_tx.clone(), settled_tx.clone(), held.clone());
                Box::pin(async move {
                    if let Some(entered) = entered_tx.lock().unwrap().take() {
                        let _ = entered.send(());
                    }
                    held.notified().await;
                    if let Some(settled) = settled_tx.lock().unwrap().take() {
                        let _ = settled.send(());
                    }
                    Err("held open settled".to_owned())
                })
            },
        );
        let core = std::sync::Arc::new(HostCore::new(
            HostCoreOptions {
                agent_dir: directory.path().to_owned(),
                cwd: directory.path().to_string_lossy().into_owned(),
                create_runtime,
                capabilities: vec![],
                close_grace_ms: 10_000,
                on_telemetry_containment_lost: None,
            },
            std::sync::Arc::new(crate::session_event_writer::SessionWriterActor::new(
                tokio::io::sink(),
            )),
        ));
        let (mut client, server) = tokio::io::duplex(1 << 16);
        let served = tokio::spawn(serve_socket_connection(
            core,
            "socket-1".into(),
            Box::new(server),
        ));
        let open = serde_json::json!({"id":"o","type":"open_session","cwd":directory.path()});
        client
            .write_all(format!("{open}\n").as_bytes())
            .await
            .unwrap();
        let bound = std::time::Duration::from_secs(10);
        tokio::time::timeout(bound, entered)
            .await
            .expect("the open reaches the runtime factory")
            .expect("entered");
        // The peer's FIN: the host keeps the connection for the reply it owes.
        client.shutdown().await.unwrap();
        release.notify_one();
        tokio::time::timeout(bound, settled)
            .await
            .expect("bounded")
            .expect("the in-flight open settled instead of being dropped with its socket");
        let mut rest = Vec::new();
        tokio::time::timeout(bound, client.read_to_end(&mut rest))
            .await
            .expect("the host ends the connection once it answered")
            .unwrap();
        let replies = String::from_utf8(rest).unwrap();
        assert!(
            replies.lines().any(|line| {
                serde_json::from_str::<serde_json::Value>(line)
                    .is_ok_and(|record| record["type"] == "response" && record["id"] == "o")
            }),
            "the open's reply reaches the peer after its FIN: {replies}"
        );
        tokio::time::timeout(bound, served)
            .await
            .expect("the connection finishes once its commands settled")
            .unwrap();
    }
    /// rpc-host-peer-fin.test.ts "answers a request sent right before the FIN, then ends" and "ends a connection
    /// whose peer sends its FIN without any request" (senpi#7354): the peer stays half-open, so only the host can
    /// end the connection.
    #[tokio::test]
    async fn a_peer_fin_is_answered_and_then_the_connection_ends() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for request in [
            r#"{"id":"p","type":"get_protocol_info","observe":true}"#,
            "",
        ] {
            let (core, _, _directory) = test_core();
            let (mut client, server) = tokio::io::duplex(1 << 16);
            let served = tokio::spawn(serve_socket_connection(
                core,
                "socket-1".into(),
                Box::new(server),
            ));
            if !request.is_empty() {
                client
                    .write_all(format!("{request}\n").as_bytes())
                    .await
                    .unwrap();
            }
            client.shutdown().await.unwrap();
            let bound = std::time::Duration::from_secs(10);
            let mut rest = Vec::new();
            tokio::time::timeout(bound, client.read_to_end(&mut rest))
                .await
                .expect("the host ends the connection")
                .unwrap();
            let records: Vec<serde_json::Value> = String::from_utf8(rest)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            if request.is_empty() {
                assert_eq!(records, Vec::<serde_json::Value>::new());
            } else {
                assert!(records.iter().any(|record| record["type"] == "response"
                    && record["id"] == "p"
                    && record["success"] == true));
            }
            tokio::time::timeout(bound, served)
                .await
                .expect("served ends")
                .unwrap();
        }
    }

    /// rpc-host-peer-end.test.ts "closes at the grace when a reply owed since before the FIN never settles".
    #[tokio::test(start_paused = true)]
    async fn a_reply_that_never_settles_ends_the_connection_at_the_grace() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let directory = tempfile::tempdir().unwrap();
        let (entered_tx, entered) = tokio::sync::oneshot::channel::<()>();
        let entered_tx = std::sync::Arc::new(std::sync::Mutex::new(Some(entered_tx)));
        let create_runtime: HostRuntimeFactory = std::sync::Arc::new(
            move |_profile: crate::session_registry::RpcSessionLaunchProfile| {
                let entered_tx = entered_tx.clone();
                Box::pin(async move {
                    if let Some(entered) = entered_tx.lock().unwrap().take() {
                        let _ = entered.send(());
                    }
                    std::future::pending::<()>().await;
                    Err("never".to_owned())
                })
            },
        );
        let core = std::sync::Arc::new(HostCore::new(
            HostCoreOptions {
                agent_dir: directory.path().to_owned(),
                cwd: directory.path().to_string_lossy().into_owned(),
                create_runtime,
                capabilities: vec![],
                close_grace_ms: 10_000,
                on_telemetry_containment_lost: None,
            },
            std::sync::Arc::new(crate::session_event_writer::SessionWriterActor::new(
                tokio::io::sink(),
            )),
        ));
        let (mut client, server) = tokio::io::duplex(1 << 16);
        drop(tokio::spawn(serve_socket_connection(
            core,
            "socket-1".into(),
            Box::new(server),
        )));
        let open = serde_json::json!({"id":"o","type":"open_session","cwd":directory.path()});
        client
            .write_all(format!("{open}\n").as_bytes())
            .await
            .unwrap();
        entered.await.expect("the open reaches the runtime factory");
        client.shutdown().await.unwrap();
        let fin_at = tokio::time::Instant::now();
        let mut rest = Vec::new();
        client.read_to_end(&mut rest).await.unwrap();
        assert!(
            fin_at.elapsed() >= std::time::Duration::from_millis(PEER_END_REPLY_GRACE_MS),
            "the host waited out its grace for the owed reply"
        );
    }
    #[tokio::test]
    async fn open_session_rejects_lone_provider_or_model_id() {
        let (core, _, _directory) = test_core();
        let cmd1: crate::rpc_types::RpcCommand =
            serde_json::from_value(serde_json::json!({"type":"open_session","provider":"openai"}))
                .unwrap();
        let res1 = core
            .open_session_inner(None, &cmd1.body, None, None, false)
            .await;
        assert_eq!(
            res1.err().unwrap().message,
            "invalid_launch_profile: provider and modelId must be given together"
        );

        let cmd2: crate::rpc_types::RpcCommand =
            serde_json::from_value(serde_json::json!({"type":"open_session","modelId":"gpt-4"}))
                .unwrap();
        let res2 = core
            .open_session_inner(None, &cmd2.body, None, None, false)
            .await;
        assert_eq!(
            res2.err().unwrap().message,
            "invalid_launch_profile: provider and modelId must be given together"
        );
    }
    #[tokio::test]
    async fn open_session_rejects_a_cwd_that_is_a_file_before_creating_anything() {
        let (core, _, directory) = test_core();
        let file_cwd = directory.path().join("hostname");
        std::fs::write(&file_cwd, "a file, not a folder\n").expect("file cwd");
        let command: crate::rpc_types::RpcCommand = serde_json::from_value(serde_json::json!({
            "type":"open_session",
            "cwd":file_cwd.to_string_lossy(),
            "sessionPath":directory.path().join("file-cwd.jsonl").to_string_lossy()
        }))
        .unwrap();
        let refusal = core
            .open_session_inner(None, &command.body, None, None, false)
            .await
            .err()
            .unwrap();
        assert_eq!(
            refusal.code.as_deref(),
            Some(crate::rpc_types::RPC_ERROR_SESSION_CWD_NOT_DIRECTORY)
        );
        assert_eq!(
            refusal.data.unwrap()["cwd"],
            serde_json::json!(file_cwd.to_string_lossy())
        );
        assert!(core.registry.lock().await.list_sessions(true).is_empty());
        assert!(!directory.path().join("file-cwd.jsonl").exists());
    }

    /// A host without workers serves sessions in-process, so a reopen of a path another process
    /// holds must be refused before admission rather than raced at the runtime lease.
    #[cfg(unix)]
    #[tokio::test]
    async fn open_session_refuses_a_path_another_process_holds() {
        use crate::connection_handler::test_support::{held_session_file, plant_foreign_holder};
        let (core, _, directory) = test_core();
        let path = held_session_file(directory.path());
        let holder = plant_foreign_holder(&path.to_string_lossy(), "held").await;
        let command: crate::rpc_types::RpcCommand = serde_json::from_value(serde_json::json!({
            "type":"open_session",
            "cwd":directory.path().to_string_lossy(),
            "sessionPath":path.to_string_lossy()
        }))
        .unwrap();
        let refusal = core
            .open_session_inner(None, &command.body, None, None, false)
            .await
            .err();
        let refusal = refusal.expect("a held path is refused");
        assert_eq!(
            refusal.code.as_deref(),
            Some(crate::session_held::RPC_ERROR_SESSION_HELD)
        );
        assert_eq!(refusal.data.unwrap()["holders"][0]["pid"], holder.pid());
        assert!(core.registry.lock().await.list_sessions(true).is_empty());
    }

    #[tokio::test]
    async fn open_session_rejects_explicit_null_host_instance() {
        let (core, _, _directory) = test_core();
        let command: crate::rpc_types::RpcCommand = serde_json::from_value(
            serde_json::json!({"type":"open_session","expectedHostInstance":null}),
        )
        .unwrap();
        let refusal = core
            .open_session_inner(None, &command.body, None, None, false)
            .await
            .err()
            .unwrap();
        assert_eq!(
            refusal.data.unwrap()["reason"],
            "invalid_expected_host_instance"
        );
        assert!(core.registry.lock().await.list_sessions(true).is_empty());
    }
    #[tokio::test]
    async fn open_session_wire_refusals_and_attach_only_semantics() {
        let (core, client_read, directory) = test_core();
        use tokio::io::AsyncBufReadExt;
        let mut lines = tokio::io::BufReader::new(client_read);

        core.handle(
            None,
            r#"{"id":"r1","type":"open_session","expectedHostInstance":""}"#,
        )
        .await
        .unwrap();
        let mut line = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            lines.read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(resp["id"], "r1");
        assert_eq!(resp["success"], false);
        assert_eq!(
            resp["error"],
            "invalid_launch_profile: expectedHostInstance must be a non-empty string"
        );
        assert_eq!(
            resp["errorCode"],
            "invalid_launch_profile: expectedHostInstance must be a non-empty string"
        );
        assert_eq!(
            resp["errorData"]["reason"],
            "invalid_expected_host_instance"
        );
        assert_eq!(resp["errorData"]["action"], "supply_host_instance");

        core.handle(
            None,
            r#"{"id":"r2","type":"open_session","expectedHostInstance":"wrong-inst"}"#,
        )
        .await
        .unwrap();
        line.clear();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            lines.read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(resp["id"], "r2");
        assert_eq!(resp["success"], false);
        assert_eq!(resp["error"], "owner_changed");
        assert_eq!(resp["errorCode"], "owner_changed");
        assert_eq!(resp["errorData"]["reason"], "host_instance_mismatch");
        assert_eq!(resp["errorData"]["action"], "rediscover_holder");
        assert_eq!(resp["errorData"]["expectedHostInstance"], "wrong-inst");
        assert_eq!(
            resp["errorData"]["hostInstance"],
            crate::protocol_identity::host_instance_id()
        );

        let live_id = crate::protocol_identity::host_instance_id();
        let session_path = directory.path().join("unheld.jsonl");
        core.handle(
            None,
            &serde_json::json!({"id":"r3","type":"open_session","expectedHostInstance":live_id,"sessionPath":session_path}).to_string(),
        )
        .await
        .unwrap();
        line.clear();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            lines.read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(resp["id"], "r3");
        assert_eq!(resp["success"], false);
        assert_eq!(resp["error"], "session_not_held");
        assert_eq!(resp["errorCode"], "session_not_held");
        assert_eq!(resp["errorData"]["reason"], "session_not_held");
        assert_eq!(resp["errorData"]["action"], "rediscover_holder");
        assert!(core.registry.lock().await.list_sessions(true).is_empty());

        core.handle(
            None,
            r#"{"id":"r4","type":"open_session","kind":"unsupported_kind"}"#,
        )
        .await
        .unwrap();
        line.clear();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            lines.read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(resp["id"], "r4");
        assert_eq!(resp["success"], false);
        assert_eq!(
            resp["error"],
            "invalid_session_kind: kind must be \"interactive\" or \"worker\"."
        );

        core.handle(None, r#"{"id":"r5","type":"open_session","kind":999}"#)
            .await
            .unwrap();
        line.clear();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            lines.read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(resp["id"], "r5");
        assert_eq!(resp["success"], false);
        assert_eq!(
            resp["error"],
            "invalid_session_kind: kind must be \"interactive\" or \"worker\"."
        );

        core.handle(
            None,
            r#"{"id":"r6","type":"open_session","context":"raw-string"}"#,
        )
        .await
        .unwrap();
        line.clear();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            lines.read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(resp["id"], "r6");
        assert_eq!(resp["success"], false);
        assert_eq!(resp["errorCode"], "invalid_session_context");
        assert_eq!(
            resp["error"],
            "invalid_session_context: context must be an object of string values."
        );

        core.handle(
            None,
            r#"{"id":"r7","type":"open_session","context":{"Bad_Key":"val"}}"#,
        )
        .await
        .unwrap();
        line.clear();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            lines.read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(resp["id"], "r7");
        assert_eq!(resp["success"], false);
        assert_eq!(
            resp["error"],
            "invalid_session_context: context key \"Bad_Key\" must match ^[a-z][a-z0-9_]*$."
        );

        core.handle(
            None,
            r#"{"id":"r8","type":"open_session","context":{"valid":123}}"#,
        )
        .await
        .unwrap();
        line.clear();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            lines.read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(resp["id"], "r8");
        assert_eq!(resp["success"], false);
        assert_eq!(
            resp["error"],
            "invalid_session_context: context value for key \"valid\" must be a string."
        );

        core.handle(
            None,
            r#"{"id":"policy","type":"open_session","context":{"memory_write":"allow"}}"#,
        )
        .await
        .unwrap();
        line.clear();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            lines.read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(resp["id"], "policy");
        assert_eq!(resp["success"], false);
        assert_eq!(resp["errorCode"], "invalid_session_context");
        assert!(core.registry.lock().await.list_sessions(true).is_empty());

        core.handle(
            None,
            r#"{"id":"r9","type":"open_session","auto_title":"not-bool"}"#,
        )
        .await
        .unwrap();
        line.clear();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            lines.read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(resp["id"], "r9");
        assert_eq!(resp["success"], false);
        assert_eq!(
            resp["error"],
            "invalid_launch_profile: auto_title must be a boolean."
        );

        core.handle(
            None,
            r#"{"id":"r10","type":"open_session","attended":true}"#,
        )
        .await
        .unwrap();
        line.clear();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            lines.read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(resp["id"], "r10");
        assert_eq!(resp["success"], false);
        assert_eq!(
            resp["error"],
            "invalid_launch_profile: attended must be false or omitted"
        );
    }
    /// senpi `sessionMemory`: only the session's own kernels count, and a session without one reports zeros.
    #[test]
    fn a_rows_memory_sums_only_its_own_kernels() {
        let kernel = |session: &str, bytes| {
            maho_core::memory_report::kernel_registry_read::HostKernelMemoryRow {
                session_id: session.into(),
                language: "js".into(),
                live_bytes: bytes,
                measure: "heap".into(),
            }
        };
        let kernels = [kernel("a", 10), kernel("b", 5), kernel("a", 7)];
        let memory = ListingMemory::from_kernels(0, &kernels);
        assert_eq!(
            memory.row("a"),
            serde_json::json!({"main_heap_bytes":0,"kernel_heap_bytes":17,"kernel_count":2})
        );
        assert_eq!(
            memory.row("c"),
            serde_json::json!({"main_heap_bytes":0,"kernel_heap_bytes":0,"kernel_count":0})
        );
    }
    /// senpi#8657: one listing is one host snapshot, so two rows of one reply never disagree about the same heap, and
    /// a session holding no kernel still reports the snapshot's main heap instead of a second reading.
    #[test]
    fn one_listing_snapshot_feeds_every_row_and_never_rereads_the_host() {
        let kernel = |session: &str, bytes| {
            maho_core::memory_report::kernel_registry_read::HostKernelMemoryRow {
                session_id: session.into(),
                language: "js".into(),
                live_bytes: bytes,
                measure: "heap".into(),
            }
        };
        let memory = ListingMemory::from_kernels(
            4_096,
            &[
                kernel("first", 10),
                kernel("first", 12),
                kernel("second", 7),
            ],
        );
        assert_eq!(
            memory.row("first"),
            serde_json::json!({"main_heap_bytes":4096,"kernel_heap_bytes":22,"kernel_count":2})
        );
        assert_eq!(
            memory.row("second"),
            serde_json::json!({"main_heap_bytes":4096,"kernel_heap_bytes":7,"kernel_count":1})
        );
        assert_eq!(
            memory.row("third"),
            serde_json::json!({"main_heap_bytes":4096,"kernel_heap_bytes":0,"kernel_count":0})
        );
        // A second request takes a fresh snapshot: nothing carries over from the first reply.
        let next = ListingMemory::from_kernels(8_192, &[kernel("first", 3)]);
        assert_eq!(
            next.row("first"),
            serde_json::json!({"main_heap_bytes":8192,"kernel_heap_bytes":3,"kernel_count":1})
        );
        assert_eq!(
            next.row("second"),
            serde_json::json!({"main_heap_bytes":8192,"kernel_heap_bytes":0,"kernel_count":0})
        );
    }
    /// Review MEDIUM (senpi#8657): through the real `HostCore` `list_sessions` path, one request reads the host
    /// exactly once for every row (kernels or none), and the next request reads it again for a fresh snapshot.
    #[tokio::test]
    async fn list_sessions_reads_the_host_once_per_request_and_refreshes() {
        use tokio::io::AsyncBufReadExt;
        let (core, client_read, directory) = test_core();
        let kernel = |session: &str, bytes| {
            maho_core::memory_report::kernel_registry_read::HostKernelMemoryRow {
                session_id: session.into(),
                language: "js".into(),
                live_bytes: bytes,
                measure: "heap".into(),
            }
        };
        // Two admitted sessions: the first will hold kernels, the second holds none.
        let mut handles = Vec::new();
        for _ in 0..2 {
            let mut profile = crate::session_registry::RpcSessionLaunchProfile::default();
            profile.runtime.cwd = directory.path().to_string_lossy().into_owned();
            let admission = core
                .registry
                .lock()
                .await
                .admit_open(profile, false, 0.0)
                .unwrap();
            let crate::session_registry::OpenAdmission::Create(handle) = admission else {
                panic!("a new session should be admitted");
            };
            handles.push(handle);
        }
        let (first, second) = (handles[0].clone(), handles[1].clone());
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let queue = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from([
            ListingMemory::from_kernels(4_096, &[kernel(&first, 10), kernel(&first, 12)]),
            ListingMemory::from_kernels(8_192, &[kernel(&first, 3), kernel(&second, 5)]),
        ])));
        {
            let calls = std::sync::Arc::clone(&calls);
            let queue = std::sync::Arc::clone(&queue);
            *core
                .listing_memory_reader
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                std::sync::Arc::new(move || {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    queue
                        .lock()
                        .unwrap()
                        .pop_front()
                        .expect("one snapshot per request")
                });
        }
        let mut lines = tokio::io::BufReader::new(client_read);
        macro_rules! read_reply {
            () => {{
                let mut line = String::new();
                tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    lines.read_line(&mut line),
                )
                .await
                .unwrap()
                .unwrap();
                serde_json::from_str::<serde_json::Value>(&line).unwrap()
            }};
        }
        let by_id = |rows: &[serde_json::Value]| {
            rows.iter()
                .map(|row| (row["sessionId"].as_str().unwrap().to_owned(), row.clone()))
                .collect::<std::collections::HashMap<_, _>>()
        };
        core.handle(None, r#"{"id":"list1","type":"list_sessions"}"#)
            .await
            .unwrap();
        let first_reply: serde_json::Value = read_reply!();
        assert_eq!(first_reply["success"], true, "{first_reply}");
        let rows = by_id(first_reply["data"]["sessions"].as_array().unwrap());
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[&first]["memory"],
            serde_json::json!({"main_heap_bytes":4096,"kernel_heap_bytes":22,"kernel_count":2})
        );
        assert_eq!(
            rows[&second]["memory"],
            serde_json::json!({"main_heap_bytes":4096,"kernel_heap_bytes":0,"kernel_count":0})
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        core.handle(None, r#"{"id":"list2","type":"list_sessions"}"#)
            .await
            .unwrap();
        let second_reply: serde_json::Value = read_reply!();
        assert_eq!(second_reply["success"], true, "{second_reply}");
        let rows = by_id(second_reply["data"]["sessions"].as_array().unwrap());
        assert_eq!(
            rows[&first]["memory"],
            serde_json::json!({"main_heap_bytes":8192,"kernel_heap_bytes":3,"kernel_count":1})
        );
        assert_eq!(
            rows[&second]["memory"],
            serde_json::json!({"main_heap_bytes":8192,"kernel_heap_bytes":5,"kernel_count":1})
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }
    /// senpi `createZeroSessionTrim`: a drop to zero is answered by one `host_trimmed` record on the next tick;
    /// with no collector the record says `collected: false`.
    #[test]
    fn a_drop_to_zero_reports_one_uncollected_trim() {
        let records = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(1));
        let (seen, sessions) = (
            std::sync::Arc::clone(&records),
            std::sync::Arc::clone(&count),
        );
        let mut trimmer = create_zero_session_trim(
            move |record| seen.lock().unwrap().push(record),
            move || sessions.load(std::sync::atomic::Ordering::SeqCst),
        );
        trimmer.start();
        trimmer.observe(1);
        count.store(0, std::sync::atomic::Ordering::SeqCst);
        trimmer.observe(0);
        trimmer.check();
        trimmer.check();
        let records = records.lock().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["type"], "host_trimmed");
        assert_eq!(records[0]["collected"], false);
        assert_eq!(records[0]["sessions"], 0);
    }
    #[test]
    fn explicit_policy_overrides_environment_and_bad_env_uses_defaults() {
        let env = HashMap::from([
            (RPC_SESSION_IDLE_EVICTION_MS_ENV.into(), "100".into()),
            (RPC_HOST_EMPTY_EXIT_MS_ENV.into(), "invalid".into()),
        ]);
        assert_eq!(
            resolve_host_idle_policy(&env, None, None),
            HostIdlePolicy {
                idle_eviction_ms: 100.,
                empty_exit_ms: DEFAULT_HOST_EMPTY_EXIT_MS
            }
        );
        assert_eq!(
            resolve_host_idle_policy(&env, Some(f64::INFINITY), Some(0.)),
            HostIdlePolicy {
                idle_eviction_ms: f64::INFINITY,
                empty_exit_ms: 0.
            }
        );
    }
    /// senpi#7572 (rpc-prompt-answerer.test.ts) through `handle`: on a run opened with `designatedAnswerer`, a pending
    /// prompt's answer from another attached client is refused - with or without a `secret` flag on its frame -
    /// under that frame's own id, the prompt stays pending, and the opener's answer resolves it.
    #[tokio::test]
    async fn only_the_designated_answerer_resolves_a_pending_prompt_through_handle() {
        use maho_ext_api::ExtensionUi;
        let temp = tempfile::tempdir().unwrap();
        let (core, _gate, _calls, _disposed) = gated_core(temp.path());
        let mut opener = peer(&core, "c");
        let mut other = peer(&core, "x");
        core.handle(
            Some("c"),
            &serde_json::json!({"id":"o","type":"open_session","cwd":temp.path().to_string_lossy(),"designatedAnswerer":true})
                .to_string(),
        )
        .await
        .unwrap();
        let opened = reply_to(&mut opener, "o").await;
        assert_eq!(opened["success"], true, "{opened}");
        assert!(opened["data"]["answerKey"].is_string(), "{opened}");
        let handle = opened["data"]["sessionId"].as_str().unwrap().to_owned();
        // The attach names the run's durable id, the identity `attach_session` checks.
        let durable = core
            .live_identity(&handle)
            .await
            .and_then(|(_, durable, _)| durable)
            .expect("the run's durable id");
        core.handle(
            Some("x"),
            &serde_json::json!({"id":"a","type":"attach_session","sessionId":handle,"durableSessionId":durable})
                .to_string(),
        )
        .await
        .unwrap();
        let attached = reply_to(&mut other, "a").await;
        assert_eq!(attached["success"], true, "{attached}");
        assert!(attached["data"].get("answerKey").is_none(), "{attached}");
        let binding = core
            .bindings
            .lock()
            .await
            .get(&handle)
            .cloned()
            .expect("the session's binding");
        let ui = binding.ui().clone();
        let confirmation = ui.confirm("approval", "continue", Default::default());
        tokio::pin!(confirmation);
        assert!(futures::poll!(confirmation.as_mut()).is_pending());
        let request = binding
            .pending_requests()
            .lock()
            .unwrap()
            .snapshot()
            .into_iter()
            .find(|frame| frame["method"] == "confirm")
            .expect("the pending confirm");
        let request_id = request["id"].as_str().expect("request id").to_owned();
        for (frame_id, secret) in [("x-plain", false), ("x-secret", true)] {
            let mut frame = serde_json::json!({"id":frame_id,"type":"extension_ui_response","uiRequestId":request_id,"sessionId":handle,"confirmed":true});
            if secret {
                frame["secret"] = true.into();
            }
            // An answer reaches its session's binding under the answering connection's scope, as the host routes it.
            CURRENT_CONNECTION
                .scope(Some("x".to_owned()), binding.handle(&frame))
                .await
                .unwrap();
            let refused = reply_to(&mut other, frame_id).await;
            assert_eq!(refused["success"], false, "{refused}");
            assert_eq!(
                refused["errorCode"],
                crate::prompt_answerer::RPC_ERROR_PROMPT_ANSWERER_REQUIRED,
                "{refused}"
            );
            assert_eq!(refused["errorData"]["reason"], "not_answerer", "{refused}");
            assert!(
                futures::poll!(confirmation.as_mut()).is_pending(),
                "the prompt stays pending"
            );
        }
        CURRENT_CONNECTION
            .scope(
                Some("c".to_owned()),
                binding.handle(
                    &serde_json::json!({"id":"c-answer","type":"extension_ui_response","uiRequestId":request_id,"sessionId":handle,"confirmed":true}),
                ),
            )
            .await
            .unwrap();
        assert!(
            confirmation.await,
            "the designated answerer's answer resolves the prompt"
        );
    }
    /// Every record `client` reads up to and including the answer to a sentinel `get_state` (id "z") sent through
    /// `handle` after the line under test: one connection's answers are queued in order, so whatever that line wrote
    /// arrives before the sentinel's answer.
    async fn records_through_sentinel(
        core: &std::sync::Arc<HostCore>,
        client: &mut tokio::io::BufReader<tokio::io::DuplexStream>,
    ) -> Vec<serde_json::Value> {
        use tokio::io::AsyncBufReadExt;
        core.handle(Some("c"), r#"{"id":"z","type":"get_state"}"#)
            .await
            .unwrap();
        let mut records = Vec::new();
        loop {
            let mut line = String::new();
            let read = client
                .read_line(&mut line)
                .await
                .expect("the connection stays readable");
            assert!(read > 0, "the connection stays open");
            let record: serde_json::Value = serde_json::from_str(&line).expect("a JSON record");
            let sentinel = record["id"] == "z";
            records.push(record);
            if sentinel {
                return records;
            }
        }
    }
    /// senpi#6545 `answerLine` through `handle`: a handler that answers its request and then fails leaves exactly
    /// that one answer for the id - no `internal_error` is sent after it.
    #[tokio::test]
    async fn handle_sends_no_failure_answer_after_a_handler_answered_and_then_failed() {
        let (core, _stdio, _directory) = test_core();
        let mut client = peer(&core, "c");
        core.handle(Some("c"), r#"{"id":"a","type":"test_answer_then_fail"}"#)
            .await
            .unwrap();
        let records = records_through_sentinel(&core, &mut client).await;
        let answers: Vec<&serde_json::Value> = records
            .iter()
            .filter(|record| record["id"] == "a")
            .collect();
        assert_eq!(answers.len(), 1, "{records:?}");
        assert_eq!(answers[0]["success"], true, "{records:?}");
        assert_ne!(answers[0]["errorCode"], "internal_error", "{records:?}");
        assert!(lock(&core.answered.watching).is_empty());
    }
    /// senpi#6545 `answerLine` through `handle`: a handler that fails without answering gets exactly one failure
    /// answer, `internal_error` with the cause in `errorData.detail`.
    #[tokio::test]
    async fn handle_sends_one_failure_answer_when_a_handler_failed_without_answering() {
        let (core, _stdio, _directory) = test_core();
        let mut client = peer(&core, "c");
        core.handle(Some("c"), r#"{"id":"b","type":"test_fail_without_answer"}"#)
            .await
            .unwrap();
        let records = records_through_sentinel(&core, &mut client).await;
        let answers: Vec<&serde_json::Value> = records
            .iter()
            .filter(|record| record["id"] == "b")
            .collect();
        assert_eq!(answers.len(), 1, "{records:?}");
        assert_eq!(answers[0]["success"], false, "{records:?}");
        assert_eq!(answers[0]["errorCode"], "internal_error", "{records:?}");
        assert_eq!(
            answers[0]["errorData"]["detail"], "the handler failed before answering",
            "{records:?}"
        );
        assert!(lock(&core.answered.watching).is_empty());
    }
}

/// senpi#6443: holds are counted per client, not per connection.
#[cfg(test)]
mod client_identity_tests {
    use super::is_own_client_connection;
    use std::collections::BTreeMap;

    fn declared(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(connection, client)| ((*connection).to_owned(), (*client).to_owned()))
            .collect()
    }

    #[test]
    fn a_connection_that_named_no_client_is_only_its_own() {
        let ids = declared(&[]);
        assert!(is_own_client_connection(&ids, Some("c1"), "c1"));
        assert!(!is_own_client_connection(&ids, Some("c1"), "c2"));
    }

    #[test]
    fn every_connection_of_the_callers_client_is_its_own() {
        let ids = declared(&[("c1", "app"), ("c2", "app"), ("c3", "other")]);
        assert!(is_own_client_connection(&ids, Some("c1"), "c2"));
        assert!(!is_own_client_connection(&ids, Some("c1"), "c3"));
    }

    #[test]
    fn a_named_caller_is_not_the_client_of_an_unnamed_connection() {
        let ids = declared(&[("c1", "app")]);
        assert!(!is_own_client_connection(&ids, Some("c1"), "c2"));
        assert!(!is_own_client_connection(&ids, Some("c2"), "c1"));
    }

    #[test]
    fn no_asking_connection_owns_nothing() {
        let ids = declared(&[("c1", "app")]);
        assert!(!is_own_client_connection(&ids, None, "c1"));
    }
}

/// The dormant/retirement host scenes (senpi#8094, senpi#7615): a host with its parked record and its agent
/// directory, and the wire answers it gives.
#[cfg(test)]
mod dormant_tests {
    use super::*;
    use std::path::{Path, PathBuf};

    const ID: &str = "0197f6e4-4cf9-7f44-a2d8-f8f7f49e8094";

    struct Scene {
        core: std::sync::Arc<HostCore>,
        client: tokio::io::BufReader<tokio::io::DuplexStream>,
        _root: tempfile::TempDir,
        agent: PathBuf,
        daemon: PathBuf,
        session: String,
        cwd: String,
    }

    fn write_session_file(dir: &Path, id: &str, stamp: &str) -> String {
        std::fs::create_dir_all(dir).expect("session dir");
        let file = dir.join(format!("{stamp}_{id}.jsonl"));
        std::fs::write(
            &file,
            format!(
                "{}\n",
                serde_json::json!({"type":"session","version":3,"id":id,"timestamp":"2026-12-05T00:00:00.000Z","cwd":dir})
            ),
        )
        .expect("session file");
        file.to_string_lossy().into_owned()
    }

    fn scene() -> Scene {
        let root = tempfile::tempdir().expect("tempdir");
        let base = root.path().to_path_buf();
        let agent = base.join("agent");
        let cwd = base.join("repo");
        std::fs::create_dir_all(&cwd).expect("repo");
        let cwd_text = cwd.to_string_lossy().into_owned();
        let sessions_dir = maho_core::session_manager::get_default_session_dir_path(
            &cwd_text,
            &agent.to_string_lossy(),
        );
        let session = write_session_file(Path::new(&sessions_dir), ID, "2026-12-05T00-00-00-000Z");
        let daemon = base.join("daemon");
        std::fs::create_dir_all(&daemon).expect("daemon");
        let (core, _gate, _calls, _disposed) = super::handoff_tests::gated_core(&agent);
        core.set_handover_parked_dir(daemon.clone());
        let client = super::handoff_tests::peer(&core, "c");
        Scene {
            core,
            client,
            _root: root,
            agent,
            daemon,
            session,
            cwd: cwd_text,
        }
    }

    async fn record_park(scene: &Scene, session_path: &str) {
        crate::host_handover_parked::record_handover_parked_session(
            &scene.daemon,
            &crate::host_handover_parked::HandoverParkedEntry {
                session_path: session_path.to_owned(),
                durable_session_id: Some(ID.into()),
                retain_on_disconnect: true,
                cwd: Some(scene.cwd.clone()),
                ..Default::default()
            },
        )
        .await
        .expect("park recorded");
    }

    async fn parks(scene: &Scene) -> Vec<crate::host_handover_parked::HandoverParkedEntry> {
        crate::host_handover_parked::read_handover_parked_sessions(&scene.daemon).await
    }

    /// Retires the scene's session as `close_session { retire: true }` does: from its transcript's header.
    async fn retire(scene: &Scene) {
        maho_core::session_retirement::retire_session(
            &scene.agent,
            Some(&scene.session),
            maho_core::session_retirement::RetirementReason::Requested,
        )
        .await
        .expect("retired");
    }

    async fn send(scene: &mut Scene, command: &serde_json::Value) -> serde_json::Value {
        scene
            .core
            .handle(Some("c"), &command.to_string())
            .await
            .expect("handled");
        let id = command["id"].as_str().expect("command id").to_owned();
        super::handoff_tests::reply_to(&mut scene.client, &id).await
    }

    fn listed(rows: &[serde_json::Value], durable_id: &str) -> Vec<serde_json::Value> {
        rows.iter()
            .filter(|row| {
                row.get("durableSessionId")
                    .and_then(serde_json::Value::as_str)
                    == Some(durable_id)
            })
            .cloned()
            .collect()
    }

    /// The `data.sessions` a `list_sessions` answered.
    async fn list(scene: &mut Scene) -> Vec<serde_json::Value> {
        let answer = send(
            scene,
            &serde_json::json!({"id":"list","type":"list_sessions"}),
        )
        .await;
        assert_eq!(answer["success"], true, "{answer}");
        answer["data"]["sessions"]
            .as_array()
            .expect("sessions")
            .clone()
    }

    /// The listed dormant handle of the session `ID`, read before the test changes what the listing reads.
    async fn dormant_handle(scene: &mut Scene) -> String {
        let rows = list(scene).await;
        let row = listed(&rows, ID).into_iter().next().expect("listed");
        row["sessionId"].as_str().expect("handle").to_owned()
    }

    // senpi rpc-retire-session.test.ts (oh-my-openagent#15268): `retire_session { durableSessionId }` retires a
    // session this host holds only as a file, without opening it. Nothing runs it and it is not parked, so the file
    // is the only thing that names it; the verb must find it there, record the marker and leave the bytes alone.
    #[tokio::test]
    async fn a_file_only_session_is_retired_without_being_opened_or_parked() {
        let mut scene = scene();
        let before = std::fs::read_to_string(&scene.session).expect("session file");
        assert!(
            scene
                .core
                .registry
                .lock()
                .await
                .list_sessions(true)
                .is_empty(),
            "nothing hosts it yet"
        );
        assert!(parks(&scene).await.is_empty(), "nothing parks it either");

        let retired = send(
            &mut scene,
            &serde_json::json!({"id":"ret","type":"retire_session","durableSessionId":ID}),
        )
        .await;

        assert_eq!(retired["success"], true, "{retired}");
        assert_eq!(retired["command"], "retire_session");
        assert_eq!(retired["data"]["alreadyRetired"], false);
        assert_eq!(retired["data"]["retirement"]["reason"], "requested");
        // The marker is the whole retire: the file is not opened into a session and its bytes stay as they were.
        assert_eq!(
            std::fs::read_to_string(&scene.session).expect("session file"),
            before
        );
        assert!(
            scene
                .core
                .registry
                .lock()
                .await
                .list_sessions(true)
                .is_empty(),
            "the retire opened nothing"
        );
        let recorded = maho_core::session_retirement::read_session_retirement(&scene.agent, ID)
            .expect("read marker")
            .expect("retired");
        assert_eq!(recorded.reason.as_str(), "requested");

        // A repeat answers the first record instead of writing a second one.
        let again = send(
            &mut scene,
            &serde_json::json!({"id":"ret2","type":"retire_session","durableSessionId":ID}),
        )
        .await;
        assert_eq!(again["success"], true, "{again}");
        assert_eq!(again["data"]["alreadyRetired"], true);
        assert_eq!(again["data"]["retirement"], retired["data"]["retirement"]);

        // The retirement is what refuses the ordinary open and what `find_session` reports.
        let found = send(
            &mut scene,
            &serde_json::json!({"id":"find","type":"find_session","durableSessionId":ID}),
        )
        .await;
        assert_eq!(found["data"]["found"]["open"], false, "{found}");
        assert_eq!(
            found["data"]["found"]["retirement"]["reason"], "requested",
            "{found}"
        );
        let refused = {
            let command = serde_json::json!({"id":"open","type":"open_session","sessionPath":scene.session,"cwd":scene.cwd});
            send(&mut scene, &command).await
        };
        assert_eq!(refused["success"], false, "{refused}");
        assert_eq!(refused["errorCode"], "session_retired", "{refused}");
    }

    // senpi rpc-retire-session.test.ts: an unknown id and a blank one are refused and record nothing, so a caller
    // cannot retire a session by naming one this host does not have.
    #[tokio::test]
    async fn an_unknown_or_blank_id_retires_nothing() {
        let mut scene = scene();
        let other = "0197f6e4-4cf9-7f44-a2d8-f8f7f49ee9d7";
        for (id, code) in [(other, "session_not_found"), ("", "invalid_argument")] {
            let answer = send(
                &mut scene,
                &serde_json::json!({"id":"ret","type":"retire_session","durableSessionId":id}),
            )
            .await;
            assert_eq!(answer["success"], false, "{answer}");
            assert_eq!(answer["errorCode"], code, "{answer}");
        }
        assert_eq!(
            maho_core::session_retirement::read_session_retirement(&scene.agent, other)
                .expect("read marker"),
            None
        );
        assert!(
            std::path::Path::new(&scene.session).exists(),
            "the file is left in place"
        );
    }

    // senpi rpc-retire-session.test.ts: a session this host has open is refused `session_live` and records nothing;
    // the caller closes it with `close_session { retire: true }` instead.
    #[tokio::test]
    async fn a_hosted_session_is_refused_session_live() {
        let mut scene = scene();
        let opened = {
            let command = serde_json::json!({"id":"o","type":"open_session","sessionPath":scene.session,"cwd":scene.cwd});
            send(&mut scene, &command).await
        };
        assert_eq!(opened["success"], true, "{opened}");

        let refused = send(
            &mut scene,
            &serde_json::json!({"id":"ret","type":"retire_session","durableSessionId":ID}),
        )
        .await;
        assert_eq!(refused["success"], false, "{refused}");
        assert_eq!(refused["errorCode"], "session_live", "{refused}");
        assert_eq!(
            maho_core::session_retirement::read_session_retirement(&scene.agent, ID)
                .expect("read marker"),
            None
        );
    }

    // senpi#8094: a retained session parked, then retired by id, leaves the listing and its park at once.
    #[tokio::test]
    async fn a_retired_session_leaves_the_dormant_listing() {
        let mut scene = scene();
        record_park(&scene, &scene.session.clone()).await;
        let rows = list(&mut scene).await;
        let found = listed(&rows, ID);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0]["dormant"], true);

        let retired = send(
            &mut scene,
            &serde_json::json!({"id":"ret","type":"retire_session","durableSessionId":ID}),
        )
        .await;
        assert_eq!(retired["success"], true, "{retired}");
        assert_eq!(retired["data"]["alreadyRetired"], false);
        assert!(parks(&scene).await.is_empty(), "its park is gone");
        assert!(listed(&list(&mut scene).await, ID).is_empty());
    }

    // senpi#8094: a park whose session an earlier close retired is dropped by the listing, unlisted.
    #[tokio::test]
    async fn a_listed_stale_park_of_a_retired_session_is_cleared() {
        let mut scene = scene();
        record_park(&scene, &scene.session.clone()).await;
        retire(&scene).await;
        assert!(listed(&list(&mut scene).await, ID).is_empty());
        assert!(
            parks(&scene).await.is_empty(),
            "the stale park is cleared by the listing"
        );
    }

    // senpi#8102: one park whose session file cannot be read beside a healthy park never fails the listing.
    #[tokio::test]
    async fn one_unreadable_park_does_not_fail_the_listing() {
        let mut scene = scene();
        record_park(&scene, &scene.session.clone()).await;
        // A path under a regular file: reading its header fails ENOTDIR, which the id reader does not swallow.
        crate::host_handover_parked::record_handover_parked_session(
            &scene.daemon,
            &crate::host_handover_parked::HandoverParkedEntry {
                session_path: format!("{}/nested.jsonl", scene.session),
                cwd: Some(scene.cwd.clone()),
                retain_on_disconnect: true,
                ..Default::default()
            },
        )
        .await
        .expect("park recorded");

        let answer = send(
            &mut scene,
            &serde_json::json!({"id":"l","type":"list_sessions"}),
        )
        .await;
        assert_eq!(answer["success"], true, "{answer}");
        let rows = answer["data"]["sessions"]
            .as_array()
            .expect("sessions")
            .clone();
        let found = listed(&rows, ID);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0]["dormant"], true);
    }

    // senpi#8094: a damaged retirement marker refuses `list_sessions` typed, and a command on the handle does not
    // wake the session (senpi#8102's wake assertion).
    #[tokio::test]
    async fn a_damaged_retirement_marker_refuses_the_listing_and_no_wake() {
        let mut scene = scene();
        record_park(&scene, &scene.session.clone()).await;
        let handle = dormant_handle(&mut scene).await;
        let store = scene
            .agent
            .join(maho_core::session_retirement::RETIRED_SESSIONS_DIR);
        std::fs::create_dir_all(&store).expect("store");
        std::fs::write(store.join(format!("{ID}.json")), "{").expect("marker");

        let answer = send(
            &mut scene,
            &serde_json::json!({"id":"l","type":"list_sessions"}),
        )
        .await;
        assert_eq!(answer["success"], false, "{answer}");
        assert_eq!(answer["errorCode"], "retirement_marker_unavailable");

        let unload = send(
            &mut scene,
            &serde_json::json!({"id":"u","type":"unload_session","sessionId":handle}),
        )
        .await;
        assert_eq!(unload["data"]["outcome"], "refused", "{unload}");
        assert_eq!(unload["data"]["detail"], "unknown_session", "{unload}");
        assert!(
            scene
                .core
                .registry
                .lock()
                .await
                .list_sessions(true)
                .is_empty()
        );
        assert_eq!(parks(&scene).await.len(), 1, "the park is not cleared");
    }

    // senpi#8094: the dormant handle of a session retired after it was listed wakes nothing, and the listing's next
    // read cleared its park.
    #[tokio::test]
    async fn a_retired_after_listing_handle_wakes_nothing() {
        let mut scene = scene();
        record_park(&scene, &scene.session.clone()).await;
        let handle = dormant_handle(&mut scene).await;
        retire(&scene).await;

        let unload = send(
            &mut scene,
            &serde_json::json!({"id":"u","type":"unload_session","sessionId":handle}),
        )
        .await;
        assert_eq!(unload["data"]["outcome"], "refused", "{unload}");
        assert_eq!(unload["data"]["detail"], "unknown_session", "{unload}");
        assert!(
            scene
                .core
                .registry
                .lock()
                .await
                .list_sessions(true)
                .is_empty()
        );
        assert!(parks(&scene).await.is_empty(), "the wake path cleared it");
    }

    // senpi#8094: a park recorded under another spelling of the path is cleared by the retire, matched by id.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_park_recorded_under_another_spelling_is_cleared_by_the_retire() {
        let mut scene = scene();
        let alias = scene.agent.with_file_name("alias");
        std::os::unix::fs::symlink(&scene.agent, &alias).expect("alias");
        let spelled = scene.session.replace(
            scene.agent.to_string_lossy().as_ref(),
            alias.to_string_lossy().as_ref(),
        );
        record_park(&scene, &spelled).await;
        assert_eq!(parks(&scene).await.len(), 1);

        let retired = send(
            &mut scene,
            &serde_json::json!({"id":"ret","type":"retire_session","durableSessionId":ID}),
        )
        .await;
        assert_eq!(retired["success"], true, "{retired}");
        assert!(parks(&scene).await.is_empty());
        assert!(scene.agent.join("sessions").is_dir());
    }

    // senpi#7615: a listing while the restore opens the parked session names it exactly once. This pins the property
    // (once, by either its loaded row or its park), which holds on both sides of the race; the order of the open's
    // registration against the listing's reads is not forced here.
    #[tokio::test]
    async fn a_listing_during_a_restore_open_names_the_session_once() {
        let mut scene = scene();
        record_park(&scene, &scene.session.clone()).await;
        let entry = parks(&scene).await.into_iter().next().expect("park");
        let core = scene.core.clone();
        let reopening =
            tokio::spawn(async move { core.reopen_parked_under_handle(entry, None, false).await });
        // Drive the in-flight open to registration, then list while it is still opening: the park reads of the
        // listing race the stored entry, whichever side wins the session is named once.
        let answer = send(
            &mut scene,
            &serde_json::json!({"id":"list","type":"list_sessions"}),
        )
        .await;
        assert_eq!(answer["success"], true, "{answer}");
        let rows = answer["data"]["sessions"]
            .as_array()
            .expect("sessions")
            .clone();
        let named = rows
            .iter()
            .filter(|row| {
                row.get("durableSessionId")
                    .and_then(serde_json::Value::as_str)
                    == Some(ID)
            })
            .count();
        assert_eq!(
            named, 1,
            "listed exactly once: as its loaded row, or its parked row"
        );
        assert_eq!(
            rows.iter()
                .find(|row| row
                    .get("durableSessionId")
                    .and_then(serde_json::Value::as_str)
                    == Some(ID))
                .and_then(|row| row.get("retain_on_disconnect"))
                .cloned(),
            Some(serde_json::Value::Bool(true))
        );
        let reopened = reopening.await.expect("the restore task");
        assert!(reopened.is_ok(), "the restore open answered: {reopened:?}");
    }

    // senpi#7609: an attach naming a durable id wakes the parked session and answers with its loaded handle.
    #[tokio::test]
    async fn an_attach_by_durable_id_wakes_the_parked_session_under_its_listed_handle() {
        let mut scene = scene();
        record_park(&scene, &scene.session.clone()).await;
        let handle = dormant_handle(&mut scene).await;

        let answer = send(
            &mut scene,
            &serde_json::json!({"id":"a","type":"attach_session","sessionId":handle,"durableSessionId":ID}),
        )
        .await;
        assert_eq!(answer["success"], true, "attach answers attached: {answer}");
        assert_eq!(answer["data"]["attached"], true, "{answer}");
        assert_eq!(answer["data"]["sessionId"], handle, "{answer}");
        assert!(
            !scene
                .core
                .registry
                .lock()
                .await
                .list_sessions(true)
                .is_empty(),
            "the parked session is loaded by the attach"
        );
    }

    fn attach_with_a_stale_handle(handle: &str, host_instance: Option<&str>) -> String {
        serde_json::json!({
            "id": "late",
            "type": "attach_session",
            "sessionId": handle,
            "durableSessionId": ID,
            "expectedHostInstance": host_instance,
        })
        .to_string()
    }

    // senpi#9599: a client that reconnects after another one opened the session gets it, unless it asks for the host
    // it knew before.
    #[tokio::test]
    async fn an_attach_by_durable_id_joins_a_session_loaded_under_another_handle() {
        let mut scene = scene();
        let open = serde_json::json!({"id":"open","type":"open_session","cwd":scene.cwd,"sessionPath":scene.session});
        let opened = send(&mut scene, &open).await;
        assert_eq!(opened["success"], true, "{opened}");
        let mut late = super::handoff_tests::peer(&scene.core, "late");

        for host_instance in [
            Some("another-host"),
            None,
            Some(crate::protocol_identity::host_instance_id()),
        ] {
            scene
                .core
                .handle(
                    Some("late"),
                    &attach_with_a_stale_handle("rpc-999", host_instance),
                )
                .await
                .expect("handled");
            let answer = super::handoff_tests::reply_to(&mut late, "late").await;
            if host_instance == Some("another-host") {
                assert_eq!(answer["error"], "unknown_session", "{answer}");
            } else {
                assert_eq!(answer["data"]["attached"], true, "{answer}");
                assert_eq!(answer["data"]["sessionId"], opened["data"]["sessionId"]);
            }
        }
    }

    // senpi#7609: handles start over in a new generation, so an old one can name another session here.
    #[tokio::test]
    async fn an_attach_by_durable_id_ignores_the_other_session_its_old_handle_names() {
        const OTHER: &str = "0197f6e4-4cf9-7f44-a2d8-f8f7f49e8095";
        let mut scene = scene();
        let sessions = Path::new(&scene.session)
            .parent()
            .expect("sessions")
            .to_path_buf();
        let other = write_session_file(&sessions, OTHER, "2026-12-05T00-00-01-000Z");
        let mut handles = Vec::new();
        for (id, path) in [("other", other), ("wanted", scene.session.clone())] {
            let open = serde_json::json!({"id":id,"type":"open_session","cwd":scene.cwd,"sessionPath":path});
            let opened = send(&mut scene, &open).await;
            let handle = opened["data"]["sessionId"].as_str().expect("handle");
            handles.push(handle.to_owned());
        }
        let mut late = super::handoff_tests::peer(&scene.core, "late");
        scene
            .core
            .handle(Some("late"), &attach_with_a_stale_handle(&handles[0], None))
            .await
            .expect("handled");
        let answer = super::handoff_tests::reply_to(&mut late, "late").await;
        assert_eq!(answer["data"]["sessionId"], handles[1], "{answer}");
        let attached = |handle: &str| scene.core.connection_attached_to(Some("late"), handle);
        assert!(attached(&handles[1]));
        assert!(!attached(&handles[0]));
    }

    // senpi#9599: the attach used to be refused while the open it could have waited for was still running.
    #[tokio::test]
    async fn an_attach_by_durable_id_joins_the_open_that_is_loading_the_session() {
        let scene = scene();
        let load = std::sync::Arc::clone(&scene.core.options.create_runtime);
        let (loading_tx, mut loading) = tokio::sync::mpsc::unbounded_channel();
        let (go, held) = tokio::sync::watch::channel(false);
        let create_runtime: HostRuntimeFactory = std::sync::Arc::new(move |profile| {
            let load = load(profile);
            let loading = loading_tx.clone();
            let mut held = held.clone();
            Box::pin(async move {
                let _ = loading.send(());
                while !*held.borrow_and_update() {
                    held.changed().await.map_err(|error| error.to_string())?;
                }
                load.await
            })
        });
        let core = std::sync::Arc::new(HostCore::new(
            HostCoreOptions {
                agent_dir: scene.agent.clone(),
                cwd: scene.cwd.clone(),
                create_runtime,
                capabilities: Vec::new(),
                close_grace_ms: 10_000,
                on_telemetry_containment_lost: None,
            },
            std::sync::Arc::new(crate::session_event_writer::SessionWriterActor::new(
                tokio::io::sink(),
            )),
        ));
        let mut opener = super::handoff_tests::peer(&core, "opener");
        let mut late = super::handoff_tests::peer(&core, "late");
        let open = serde_json::json!({"id":"open","type":"open_session","cwd":scene.cwd,"sessionPath":scene.session});
        let opening = tokio::spawn({
            let core = std::sync::Arc::clone(&core);
            async move { core.handle(Some("opener"), &open.to_string()).await }
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), loading.recv())
            .await
            .expect("bounded load")
            .expect("the open is loading the session");

        // With the clock paused, the timer fires only once nothing else can run: the attach is waiting by then.
        tokio::time::pause();
        let attach = attach_with_a_stale_handle("rpc-999", None);
        let (attached, _) = tokio::join!(Box::pin(core.handle(Some("late"), &attach)), async {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            tokio::time::resume();
            go.send_replace(true)
        });
        attached.expect("handled");
        opening.await.expect("the open task").expect("handled");

        let opened = super::handoff_tests::reply_to(&mut opener, "open").await;
        let answer = super::handoff_tests::reply_to(&mut late, "late").await;
        assert_eq!(answer["data"]["attached"], true, "{answer}");
        assert_eq!(answer["data"]["sessionId"], opened["data"]["sessionId"]);
    }

    // senpi#7609: a command naming a listed dormant handle wakes the parked session under that same handle.
    #[tokio::test]
    async fn a_command_on_a_listed_dormant_handle_wakes_the_session_under_that_handle() {
        let mut scene = scene();
        record_park(&scene, &scene.session.clone()).await;
        let handle = dormant_handle(&mut scene).await;
        let unload = send(
            &mut scene,
            &serde_json::json!({"id":"u","type":"unload_session","sessionId":handle}),
        )
        .await;
        assert_ne!(
            unload["data"]["detail"], "unknown_session",
            "the wake loaded the session, so the handle is known: {unload}"
        );
    }

    // oh-my-openagent#16767: a rehost is neither the session's creation nor its last write.
    #[tokio::test]
    async fn lists_a_dormant_session_with_its_header_time_and_its_transcripts_modification_time() {
        let mut scene = scene();
        let created_at = "2026-12-05T10:00:00.000Z";
        let updated_at = "2026-12-06T11:22:33.000Z";
        let cwd = scene.cwd.clone();
        let header = serde_json::json!({
            "type": "session",
            "version": 3,
            "id": ID,
            "timestamp": created_at,
            "cwd": cwd,
        });
        std::fs::write(scene.session.as_str(), format!("{header}\n")).expect("session header");
        std::fs::File::options()
            .write(true)
            .open(scene.session.as_str())
            .expect("open session")
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_796_556_153))
            .expect("transcript modification time");
        record_park(&scene, &scene.session.clone()).await;

        let rows = list(&mut scene).await;
        let found = listed(&rows, ID);
        assert_eq!(found.len(), 1, "{rows:?}");
        assert_eq!(found[0]["dormant"], true);
        assert_eq!(found[0]["createdAt"], created_at);
        assert_eq!(found[0]["updatedAt"], updated_at);
    }

    /// Writes a transcript beside `path` with the header `timestamp` and a fixed modification time, then renames it
    /// over `path`: a replacement whose size and mtime match the file it replaces (#8730).
    fn replace_transcript(
        path: &str,
        id: &str,
        timestamp: &str,
        cwd: &str,
        modified_unix_secs: u64,
    ) {
        let next = format!("{path}.next");
        let header = serde_json::json!({
            "type": "session",
            "version": 3,
            "id": id,
            "timestamp": timestamp,
            "cwd": cwd,
        });
        std::fs::write(next.as_str(), format!("{header}\n")).expect("replacement transcript");
        std::fs::File::options()
            .write(true)
            .open(next.as_str())
            .expect("open replacement")
            .set_modified(
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(modified_unix_secs),
            )
            .expect("replacement modification time");
        std::fs::rename(next.as_str(), path).expect("replace transcript");
    }

    fn header_reads(core: &HostCore) -> usize {
        core.listed_headers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .header_reads()
    }

    // #8730: an unchanged listing should not reopen each transcript to recover its creation time.
    #[tokio::test]
    async fn reuses_a_dormant_header_but_notices_a_replacement_with_identical_size_and_modification_time()
     {
        let mut scene = scene();
        let id = "87300000-0000-4000-8000-000000000001";
        let before = "2026-11-02T00:00:00.000Z";
        let after = "2026-11-03T00:00:00.000Z";
        let updated_at = "2026-11-04T00:00:00.000Z";
        // `new Date("2026-11-04T00:00:00.000Z")` as whole seconds since the epoch, the mtime both writes keep.
        let modified_unix_secs = 1_793_750_400;
        let cwd = scene.cwd.clone();
        let session = scene.session.clone();
        replace_transcript(&session, id, before, cwd.as_str(), modified_unix_secs);
        crate::host_handover_parked::record_handover_parked_session(
            &scene.daemon,
            &crate::host_handover_parked::HandoverParkedEntry {
                session_path: session.clone(),
                durable_session_id: Some(id.to_owned()),
                retain_on_disconnect: true,
                ..Default::default()
            },
        )
        .await
        .expect("park recorded");

        // The host lists the session from its park record; the counters count the headers its listing read.
        let rows = list(&mut scene).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["dormant"], true, "{rows:?}");
        assert_eq!(rows[0]["createdAt"], before, "{rows:?}");
        assert_eq!(rows[0]["updatedAt"], updated_at, "{rows:?}");
        let rows = list(&mut scene).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["dormant"], true, "{rows:?}");
        assert_eq!(rows[0]["createdAt"], before, "{rows:?}");
        assert_eq!(rows[0]["updatedAt"], updated_at, "{rows:?}");
        assert_eq!(
            header_reads(&scene.core),
            1,
            "the unchanged transcript is not reopened"
        );

        replace_transcript(&session, id, after, cwd.as_str(), modified_unix_secs);
        let rows = list(&mut scene).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["dormant"], true, "{rows:?}");
        assert_eq!(rows[0]["createdAt"], after, "{rows:?}");
        assert_eq!(rows[0]["updatedAt"], updated_at, "{rows:?}");
        assert_eq!(
            header_reads(&scene.core),
            2,
            "the replacement is read again"
        );

        std::fs::remove_file(session.as_str()).expect("remove transcript");
        assert!(
            list(&mut scene).await.is_empty(),
            "a park without a transcript"
        );
        replace_transcript(&session, id, before, cwd.as_str(), modified_unix_secs);
        let rows = list(&mut scene).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["dormant"], true, "{rows:?}");
        assert_eq!(rows[0]["createdAt"], before, "{rows:?}");
        assert_eq!(rows[0]["updatedAt"], updated_at, "{rows:?}");

        retire(&scene).await;
        assert!(
            list(&mut scene).await.is_empty(),
            "a retired park is not listed"
        );
        assert!(
            scene
                .core
                .registry
                .lock()
                .await
                .list_sessions(true)
                .is_empty()
        );
    }

    /// What the dispatch reads before it ends a dormant session: its park and the registry rows beside it.
    async fn dormant_end(
        scene: &Scene,
        rows: Vec<serde_json::Value>,
    ) -> crate::session_dormant::DormantEnd {
        crate::session_dormant::DormantEnd {
            path: crate::session_path_key::canonical_session_path(Path::new(&scene.session)),
            park: parks(scene).await.into_iter().next().expect("park"),
            rows,
        }
    }

    async fn end(
        scene: &mut Scene,
        command: serde_json::Value,
        end: crate::session_dormant::DormantEnd,
    ) -> serde_json::Value {
        let typed: crate::rpc_types::RpcCommand =
            serde_json::from_value(command.clone()).expect("typed command");
        // Boxed as the dispatch boxes it: the future is large for a test thread's stack in debug builds.
        Box::pin(scene.core.end_dormant(Some("c"), &typed, &command, end)).await;
        let id = command["id"].as_str().expect("command id");
        super::handoff_tests::reply_to(&mut scene.client, id).await
    }

    async fn nothing_loaded(scene: &Scene) -> bool {
        scene
            .core
            .registry
            .lock()
            .await
            .list_sessions(true)
            .is_empty()
    }

    fn retirement(scene: &Scene) -> Option<maho_core::session_retirement::SessionRetirement> {
        maho_core::session_retirement::read_session_retirement(&scene.agent, ID)
            .expect("read marker")
    }

    // senpi#8554: closing a dormant session removes its park without starting its runtime, so it works after the
    // session's folder is gone; the transcript stays, and nothing is retired unless the close asks for it.
    #[tokio::test]
    async fn closing_a_dormant_session_clears_its_park_without_loading_it() {
        for retire in [false, true] {
            let mut scene = scene();
            record_park(&scene, &scene.session.clone()).await;
            let handle = dormant_handle(&mut scene).await;
            std::fs::remove_dir_all(&scene.cwd).expect("the worktree goes away");

            let closed = send(
                &mut scene,
                &serde_json::json!({"id":"x","type":"close_session","sessionId":handle,"retire":retire}),
            )
            .await;
            assert_eq!(closed["success"], true, "{closed}");
            assert_eq!(closed["sessionId"], handle);
            assert!(parks(&scene).await.is_empty(), "the park is gone");
            assert!(nothing_loaded(&scene).await);
            assert!(Path::new(&scene.session).exists(), "the transcript stays");
            assert_eq!(retirement(&scene).is_some(), retire);
            assert_eq!(
                scene.core.dormant_handles.lock().unwrap().path_of(&handle),
                None,
                "a completed close consumes the handle"
            );
        }
    }

    // senpi#8554: an open child refuses the unload and leaves the park listed under the same handle; detaching the
    // children lets the same handle unload.
    #[tokio::test]
    async fn a_dormant_unload_keeps_its_park_while_a_child_is_open() {
        let mut scene = scene();
        record_park(&scene, &scene.session.clone()).await;
        let handle = dormant_handle(&mut scene).await;
        let child = serde_json::json!({"sessionId":"rpc-7","durableSessionId":"child","context":{"parent_session_id":ID}});

        let reading = dormant_end(&scene, vec![child.clone()]).await;
        let refused = end(
            &mut scene,
            serde_json::json!({"id":"u1","type":"unload_session","sessionId":handle}),
            reading,
        )
        .await;
        assert_eq!(refused["data"]["outcome"], "refused", "{refused}");
        assert_eq!(refused["data"]["reason"], "children_live");
        assert_eq!(parks(&scene).await.len(), 1);
        assert_eq!(dormant_handle(&mut scene).await, handle);

        let reading = dormant_end(&scene, vec![child]).await;
        let unloaded = end(
            &mut scene,
            serde_json::json!({"id":"u2","type":"unload_session","sessionId":handle,"children":"detach"}),
            reading,
        )
        .await;
        assert_eq!(unloaded["data"]["outcome"], "unloaded", "{unloaded}");
        assert_eq!(unloaded["data"]["detached"], serde_json::json!(["rpc-7"]));
        assert!(parks(&scene).await.is_empty());
        assert!(nothing_loaded(&scene).await);
    }

    // senpi#8554: a close that loses to an open, to another close or to a host drain is refused and removes nothing.
    #[tokio::test]
    async fn a_dormant_close_is_refused_while_its_listing_is_held_or_the_host_drains() {
        for code in [
            crate::rpc_types::RPC_ERROR_SESSION_BUSY,
            crate::rpc_types::RPC_ERROR_SESSION_CLOSING,
            crate::rpc_types::RPC_ERROR_HOST_DRAINING,
        ] {
            let mut scene = scene();
            record_park(&scene, &scene.session.clone()).await;
            let handle = dormant_handle(&mut scene).await;
            let reading = dormant_end(&scene, Vec::new()).await;
            if code == crate::rpc_types::RPC_ERROR_HOST_DRAINING {
                scene.core.begin_drain().await;
            } else {
                let mut handles = scene.core.dormant_handles.lock().unwrap();
                if code == crate::rpc_types::RPC_ERROR_SESSION_BUSY {
                    assert!(handles.begin_open(&scene.session));
                } else {
                    assert_eq!(
                        handles.claim_close(&scene.session, &handle),
                        crate::session_dormant::DormantCloseClaim::Claimed
                    );
                }
            }
            let refused = end(
                &mut scene,
                serde_json::json!({"id":"x","type":"close_session","sessionId":handle}),
                reading,
            )
            .await;
            assert_eq!(refused["success"], false, "{refused}");
            assert_eq!(refused["error"], code);
            assert_eq!(parks(&scene).await.len(), 1, "{code}: the park stays");
        }
    }

    // senpi#8554: a park rewritten after it was read belongs to whoever rewrote it, so the close leaves it.
    #[tokio::test]
    async fn a_dormant_close_leaves_a_park_rewritten_after_it_was_read() {
        let mut scene = scene();
        record_park(&scene, &scene.session.clone()).await;
        let handle = dormant_handle(&mut scene).await;
        let reading = dormant_end(&scene, Vec::new()).await;
        let mut rewritten = reading.park.clone();
        rewritten.thinking_level = Some("high".into());
        crate::host_handover_parked::record_handover_parked_session(&scene.daemon, &rewritten)
            .await
            .expect("park rewritten");

        let refused = end(
            &mut scene,
            serde_json::json!({"id":"x","type":"close_session","sessionId":handle}),
            reading,
        )
        .await;
        assert_eq!(refused["error"], crate::rpc_types::RPC_ERROR_SESSION_BUSY);
        let left = parks(&scene).await;
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].thinking_level.as_deref(), Some("high"));
        assert!(
            scene
                .core
                .dormant_handles
                .lock()
                .unwrap()
                .begin_open(&scene.session),
            "the refused close gave its claim back"
        );
    }

    // A close dropped while it waits (its connection went away) gives its claim back instead of leaving the listing
    // closing forever. The retirement lock held here is what the close waits on.
    #[tokio::test]
    async fn a_dormant_close_dropped_mid_way_lists_the_session_again() {
        let mut scene = scene();
        record_park(&scene, &scene.session.clone()).await;
        let handle = dormant_handle(&mut scene).await;
        let reading = dormant_end(&scene, Vec::new()).await;
        let lock = maho_core::session_retirement::RetirementLock::acquire(
            scene.agent.clone(),
            ID.to_owned(),
        )
        .await
        .expect("retirement lock");
        let command =
            serde_json::json!({"id":"x","type":"close_session","sessionId":handle,"retire":true});
        let typed: crate::rpc_types::RpcCommand =
            serde_json::from_value(command.clone()).expect("typed command");
        let closing = |scene: &Scene| {
            scene
                .core
                .dormant_handles
                .lock()
                .unwrap()
                .closing(&scene.session)
        };

        let mut close = Box::pin(scene.core.end_dormant(Some("c"), &typed, &command, reading));
        assert!(futures::poll!(close.as_mut()).is_pending());
        assert!(closing(&scene), "the waiting close holds the listing");
        drop(close);
        assert!(!closing(&scene));
        assert_eq!(parks(&scene).await.len(), 1);
        let _released = lock.release();
    }

    // senpi#8554: a park whose transcript names no id is retired under the id the park recorded; one that names none
    // either cannot be retired, and a close that does not retire records nothing.
    #[tokio::test]
    async fn a_dormant_retirement_falls_back_to_the_id_its_park_recorded() {
        let scene = scene();
        let mut park = crate::host_handover_parked::HandoverParkedEntry {
            session_path: scene
                .agent
                .join("gone.jsonl")
                .to_string_lossy()
                .into_owned(),
            durable_session_id: Some(ID.into()),
            ..Default::default()
        };
        assert!(scene.core.retire_dormant(false, &park).await.is_ok());
        assert!(retirement(&scene).is_none());
        assert!(scene.core.retire_dormant(true, &park).await.is_ok());
        assert!(retirement(&scene).is_some());
        park.durable_session_id = None;
        assert!(matches!(
            scene.core.retire_dormant(true, &park).await,
            Err(None)
        ));
    }
}
