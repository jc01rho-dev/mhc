//! Production selection of a worker session on the parent's task-host shard.
pub type OpenedHostResult = Result<
    (
        Arc<dyn handle_port::HostSessionPort>,
        open_session::OpenedHostSession,
        Arc<dyn Fn() -> senpi_task::runners::RunnerOutcome + Send + Sync>,
    ),
    HostSessionOpenError,
>;
#[path = "task_host_connection.rs"]
mod connection;
use senpi_task::{
    host::HostError,
    manager::{child_handle::ManagedChildHandle, types::*},
    runners::rpc_host::*,
};
#[cfg(unix)]
use serde_json::json;
use std::{path::PathBuf, sync::Arc};
fn error(error: impl std::fmt::Display) -> HostError {
    HostError {
        message: error.to_string(),
    }
}

/// Why a task host endpoint could not be ensured: a plain host error, or a host refusal that says whether the child
/// may run as its own isolated process instead (senpi `HostUnavailableError`, omo#8975).
#[derive(Debug)]
pub enum HostEnsureError {
    Host(HostError),
    Unavailable(HostUnavailableError),
}
impl std::fmt::Display for HostEnsureError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Host(error) => write!(formatter, "{}", error.message),
            Self::Unavailable(error) => write!(formatter, "{error}"),
        }
    }
}
impl From<HostError> for HostEnsureError {
    fn from(error: HostError) -> Self {
        Self::Host(error)
    }
}
impl From<HostEnsureError> for HostSessionOpenError {
    fn from(error: HostEnsureError) -> Self {
        match error {
            HostEnsureError::Host(error) => Self::Host {
                message: error.message,
            },
            HostEnsureError::Unavailable(error) => Self::HostUnavailable(error),
        }
    }
}
/// omo#8975: a nested child never attaches to a host that discovers extensions; it is refused `profile_isolation_unmet`
/// (senpi `ensureChildEndpoint`) and may run as its own isolated process unless the endpoint is a recorded host
/// session, which is never replaced.
#[cfg(unix)]
fn own_host_isolation_refusal(
    socket: &str,
    protocol_info: &serde_json::Value,
    recorded: bool,
) -> Option<HostUnavailableError> {
    if own_endpoint::runs_isolated(protocol_info) {
        return None;
    }
    Some(HostUnavailableError::new(
        HostUnavailableReason::ProfileIsolationUnmet,
        !recorded,
        format!("{socket} discovers extensions"),
    ))
}

pub fn open_error_from_rpc_cause(
    cause: maho_rpc::rpc_client::RpcClientError,
    session_path: &str,
) -> HostSessionOpenError {
    match cause {
        maho_rpc::rpc_client::RpcClientError::Command(cmd_err) => {
            let code = cmd_err.error_code.as_deref().unwrap_or("");
            let retry_after_ms = cmd_err.error_data.as_ref().and_then(|d| {
                d.get("retry_after_ms")
                    .or_else(|| d.get("retryAfterMs"))
                    .and_then(|v| v.as_u64())
            });
            let owner = cmd_err
                .error_data
                .as_ref()
                .and_then(|d| d.get("owner").and_then(|v| v.as_str()).map(str::to_owned));
            if code == "session_path_in_use" {
                HostSessionOpenError::SessionPathInUse {
                    session_path: session_path.to_string(),
                    owner,
                    retry_after_ms,
                    message: cmd_err.message,
                }
            } else if !code.is_empty() {
                HostSessionOpenError::Refused {
                    code: code.to_string(),
                    session_path: session_path.to_string(),
                    retry_after_ms,
                    message: cmd_err.message,
                }
            } else {
                HostSessionOpenError::Host {
                    message: cmd_err.message,
                }
            }
        }
        maho_rpc::rpc_client::RpcClientError::Transport(io_err) => HostSessionOpenError::Host {
            message: io_err.to_string(),
        },
    }
}
#[derive(Clone)]
pub struct HostAssembly {
    pub session_context: std::collections::BTreeMap<String, String>,
    pub turns: Arc<std::sync::Mutex<std::collections::BTreeMap<String, connection::TurnState>>>,
    pub runtime: tokio::runtime::Handle,
    pub agent_dir: PathBuf,
    pub parent: Arc<dyn Fn() -> Option<maho_core::agent_session::AgentSession> + Send + Sync>,
    /// The parent's `-e`/`--extension` entries (`RpcHostRunner` `inheritedExtensions`): the host a child
    /// opens on is launched with them, so a provider only an extension registers is served there too.
    pub inherited_extensions: Vec<String>,
    /// omo.json `task.allowedProviders` (live): when set, a host-session child gets its model scope.
    pub allowed_providers: Option<senpi_task::child_model_scope::AllowedProvidersGetter>,
}
impl HostAssembly {
    /// `rpc-host.ts` `start`: a child without its own extension list launches its host with the parent's.
    fn launch_extensions(&self, spec: &senpi_task::runners::types::RpcRunnerSpec) -> Vec<String> {
        spec.extensions
            .clone()
            .unwrap_or_else(|| self.inherited_extensions.clone())
    }
    fn recorded_host_socket(
        &self,
        spec: &senpi_task::runners::types::RpcRunnerSpec,
    ) -> Result<Option<String>, HostError> {
        let store = senpi_task::store::TaskRecordStore::new(&senpi_task::store::StateDirConfig {
            project_dir: spec.cwd.clone().into(),
            task_state_dir: Some(spec.state_dir.clone().into()),
        });
        Ok(store
            .load(&spec.task_id)
            .map_err(error)?
            .and_then(|record| record.host_session)
            .map(|identity| identity.socket))
    }
    fn recorded_socket(
        &self,
        spec: &senpi_task::runners::types::RpcRunnerSpec,
    ) -> Result<String, HostError> {
        match self.recorded_host_socket(spec)? {
            Some(socket) => Ok(socket),
            None => self.socket(),
        }
    }
    fn schedule_recovery(
        &self,
        handle: &Arc<handle::HostSessionHandle>,
        spec: senpi_task::runners::types::RpcRunnerSpec,
    ) {
        let weak = Arc::downgrade(handle);
        let assembly = self.clone();
        std::thread::spawn(move || {
            while let Some(handle) = weak.upgrade() {
                if handle.stopped() {
                    break;
                }
                if handle.heartbeat().is_err() {
                    let attempts = Arc::new(session_client_connection::InFlightOpens::default());
                    let input = assembly.reattach_input(spec.clone(), attempts.clone());
                    let socket = match assembly.recorded_socket(&spec) {
                        Ok(socket) => socket,
                        Err(error) => {
                            handle.transport_lost(format!("host recovery routing failed: {error}"));
                            break;
                        }
                    };
                    match handle.recover(
                        Arc::new(input),
                        socket,
                        std::time::Duration::from_secs(30),
                    ) {
                        Ok(true) => {}
                        result => {
                            // A bound that ran out can leave an attempt dialing. Ending that open before the child is
                            // declared lost keeps it from reopening a session a respawn now owns.
                            if let Err(error) = attempts.detach_all() {
                                eprintln!("task host recovery open detach failed: {error}");
                            }
                            handle.transport_lost(format!("host recovery exhausted: {result:?}"));
                            break;
                        }
                    }
                }
                drop(handle);
                std::thread::park_timeout(std::time::Duration::from_secs(5));
            }
        });
    }
    fn reattach_input(
        &self,
        spec: senpi_task::runners::types::RpcRunnerSpec,
        attempts: Arc<session_client_connection::InFlightOpens>,
    ) -> reattach_port::ReattachPortInput {
        let admission = self.clone();
        let ensure = self.clone();
        let open = self.clone();
        let store = spec.state_dir.clone();
        let extensions = self.launch_extensions(&spec);
        reattach_port::ReattachPortInput {
            delays: [500, 1000, 2000, 4000, 8000]
                .into_iter()
                .map(std::time::Duration::from_millis)
                .collect(),
            sleep: Arc::new(std::thread::sleep),
            admit: Arc::new(move || admission.admit(store.clone()).map_err(|e| e.to_string())),
            ensure: Arc::new(move |socket| {
                ensure
                    .ensure(socket.into(), extensions.clone())
                    .map_err(|e| e.to_string())
            }),
            open: Arc::new(move |socket, path| {
                // A recovered child takes the allowlist read now, not the scope it started under.
                let mut spec = senpi_task::runners::types::RpcRunnerSpec {
                    scoped_models: None,
                    ..spec.clone()
                };
                open.scope_spec(&mut spec)
                    .map_err(|failure| failure.message)?;
                open.open(
                    &spec,
                    session_context::build_child_context(&spec),
                    socket.into(),
                    path.into(),
                    &attempts,
                )
                .and_then(|(port, opened, _)| {
                    open_session::hold_task_host_model_scope(&*port, &spec)
                        .map(|()| (port, opened.session))
                        .map_err(HostSessionOpenError::from)
                })
                .map_err(|e| e.to_string())
            }),
            notice: Arc::new(|notice| eprintln!("task host recovery: {notice}")),
            attach_only: self.session_context.contains_key("shard_key"),
        }
    }
    /// omo.json `task.allowedProviders`, read now, over a host child's spec (omo#16403 / #16715).
    fn scope_spec(
        &self,
        spec: &mut senpi_task::runners::types::RpcRunnerSpec,
    ) -> Result<(), senpi_task::runners::RunnerFailure> {
        let allowed = self.allowed_providers.as_ref().and_then(|getter| getter());
        if allowed.is_some() {
            // A host child held to task.allowedProviders must have its spawn ancestry recorded
            // (omo#10378): opening refuses a host that cannot record or enforce it.
            spec.require_ancestry = true;
        }
        senpi_task::refuse_launch_outside_allowed_providers(
            spec.model.as_deref(),
            allowed.as_deref(),
        )
        .map_err(|error| error.failure)?;
        senpi_task::child_model_scope::scope_rpc_spec(spec, allowed.as_deref(), || {
            (self.parent)()
                .map(|session| {
                    super::task_runners::available_model_values(session.model_registry())
                })
                .unwrap_or_default()
        })
        .map_err(|error| error.failure)
    }
    pub fn block<T: Send + 'static, E: From<HostError> + Send + 'static>(
        &self,
        future: impl std::future::Future<Output = Result<T, E>> + Send + 'static,
    ) -> Result<T, E> {
        // Callers include synchronous extension hooks on a current-thread runtime. Borrowing
        // that runtime's handle while joining this thread stalls its I/O driver forever.
        static HOST_RUNTIME: std::sync::OnceLock<Result<tokio::runtime::Runtime, std::io::Error>> =
            std::sync::OnceLock::new();
        let runtime = HOST_RUNTIME
            .get_or_init(|| {
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
            })
            .as_ref()
            .map_err(|e| E::from(error(e)))?;
        std::thread::spawn(move || runtime.block_on(future))
            .join()
            .map_err(|_| E::from(error("task host assembly thread panicked")))?
    }
    pub fn socket(&self) -> Result<String, HostError> {
        let parent =
            (self.parent)().ok_or_else(|| error("task host routing requires a parent session"))?;
        let key = self
            .session_context
            .get("shard_key")
            .filter(|key| key.len() == 16 && key.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .cloned()
            .unwrap_or_else(|| {
                maho_rpc::host_endpoints::shard_key(
                    maho_rpc::host_endpoints::ShardKind::P,
                    &parent.session_id(),
                )
            });
        Ok(maho_rpc::host_endpoints::shard_socket_path_for_key(
            &self.agent_dir.join("rpc"),
            maho_rpc::host_endpoints::ShardKind::P,
            &key,
        )
        .to_string_lossy()
        .into_owned())
    }
    pub fn ensure(
        &self,
        socket: String,
        extensions: Vec<String>,
    ) -> Result<String, HostEnsureError> {
        self.ensure_endpoint(socket, extensions, false)
    }
    /// `ensure` for one endpoint: `recorded` says the socket is a host session a task record already names, which a
    /// nested child never replaces with a new process (omo#8975).
    fn ensure_endpoint(
        &self,
        socket: String,
        extensions: Vec<String>,
        recorded: bool,
    ) -> Result<String, HostEnsureError> {
        #[cfg(not(unix))]
        let _ = recorded;
        let agent_dir = self.agent_dir.clone();
        let attach_only = self.session_context.contains_key("shard_key");
        self.block(async move {
            if attach_only {
                #[cfg(unix)]
                {
                    let reply = maho_rpc::host_probe::ask_host_authenticated(
                        &socket,
                        &json!({"type":"get_protocol_info","observe":true}),
                        10_000,
                        Some(&agent_dir),
                    )
                    .await
                    .map_err(|cause| HostEnsureError::Host(error(cause)))?;
                    let Some(reply) = reply else {
                        return Err(HostEnsureError::Host(error("own_host_unreachable")));
                    };
                    // A response that carried no protocol info (not `success` with a data object) is an unreachable
                    // host, never a discovering one.
                    if reply["success"] != true || !reply["data"].is_object() {
                        return Err(HostEnsureError::Host(error("own_host_unreachable")));
                    }
                    // omo#8975: a nested child is never attached to a host that discovers extensions: it would load
                    // the extensions the task host excludes. It runs as its own isolated process instead, the same
                    // verdict the ensure path reaches through `profile_isolation_unmet`.
                    if let Some(refusal) =
                        own_host_isolation_refusal(&socket, &reply["data"], recorded)
                    {
                        return Err(HostEnsureError::Unavailable(refusal));
                    }
                    return Ok(socket);
                }
            }
            // Every shard host this assembly starts is bound to the session process's lifetime: without the
            // owner record and pipe the supervisor has no signal that its parent is gone, so a crashed or
            // exited session leaves the host to the 15 minute idle timer alone. A generation that predates
            // owner records cannot be claimed (its record is `Unknown`); that is reported, not fatal.
            let ensure_with = |owner: bool| {
                let socket = socket.clone();
                let agent_dir = agent_dir.clone();
                let extensions = extensions.clone();
                async move {
                    maho_rpc::host_ensure::ensure_host(maho_rpc::host_ensure::EnsureHostOptions {
                        socket,
                        agent_dir: Some(agent_dir),
                        extensions,
                        // senpi#8586: a task host serves task children only, so it runs without extension discovery.
                        no_extensions: true,
                        owner,
                        ..Default::default()
                    })
                    .await
                }
            };
            match ensure_with(true).await {
                Ok(host) => Ok(host.socket),
                Err(owner_error) => {
                    eprintln!(
                        "rpc host owner binding unavailable ({owner_error}); starting without a lifetime owner"
                    );
                    ensure_with(false)
                        .await
                        .map(|host| host.socket)
                        .map_err(|cause| HostEnsureError::Host(error(cause)))
                }
            }
        })
    }
    pub fn admit(&self, store: String) -> Result<(), HostError> {
        let index = store_index::task_store_index_path(&self.agent_dir);
        self.block(async move {
            store_index::register_store_index(
                index,
                store.into(),
                chrono::Utc::now().timestamp_millis(),
            )
            .await
            .map_err(|e| error(format!("store_index_unavailable: {e}")))
        })
    }
    /// Reattach keeps today's fallback behaviour and registers its open with the recovery that started
    /// it, so an abandoned recovery can end it; a fresh start decides by the policy gate
    /// (`open_with_policy`).
    pub fn open(
        &self,
        spec: &senpi_task::runners::types::RpcRunnerSpec,
        context: session_context::ChildSessionContext,
        socket: String,
        path: String,
        attempts: &Arc<session_client_connection::InFlightOpens>,
    ) -> OpenedHostResult {
        self.open_with_policy(spec, context, socket, path, false, Some(attempts))
    }
    pub fn open_with_policy(
        &self,
        spec: &senpi_task::runners::types::RpcRunnerSpec,
        context: session_context::ChildSessionContext,
        socket: String,
        path: String,
        designated_chain_only: bool,
        attempts: Option<&Arc<session_client_connection::InFlightOpens>>,
    ) -> OpenedHostResult {
        let owner = Arc::new(session_client_connection::HostSessionClient::default());
        let bind_client = owner.begin_open();
        let _in_flight = attempts.map(|attempts| attempts.register(&owner));
        let mut context = context;
        if let Some((_, key)) = maho_rpc::host_endpoints::parse_shard_socket(&socket) {
            context.context.insert("shard_key".into(), key);
        }
        self.admit(spec.state_dir.clone())
            .map_err(HostSessionOpenError::from)?;
        let turn = self
            .turns
            .lock()
            .expect("host turn registry lock poisoned")
            .entry(path.clone())
            .or_insert_with(|| {
                Arc::new((
                    std::sync::Mutex::new(connection::TurnData::default()),
                    std::sync::Condvar::new(),
                ))
            })
            .clone();
        let spec = spec.clone();
        let agent_dir = self.agent_dir.clone();
        let runtime = self.runtime.clone();
        self.block(async move {
            #[cfg(unix)]
            {
                let (socket_client,info)=maho_rpc::host_probe::authenticated_host_socket(&socket,&json!({"type":"get_protocol_info","observe":true}),30_000,Some(&agent_dir)).await.map_err(error)?;
                // `task.parent_model_fallback: false`: a host that cannot hold the child's designated chain is refused (omo #12759).
                if designated_chain_only && let Some(model)=spec.model.as_deref() && let Some(message)=session_client_opening::designated_chain_host_refusal(&info["data"]["capabilities"], model, spec.fallback_models.as_deref().unwrap_or_default()) {
                    return Err(HostSessionOpenError::Refused { code: "capability".into(), session_path: path, retry_after_ms: None, message });
                }
                let client=Arc::new(maho_rpc::rpc_client::RpcClient::from_stream(socket_client.into_stream().map_err(error)?,Default::default()));
                let live=connection::LiveClient::new(client.clone(),runtime.clone(),turn);
                // The owner was released while this open dialed (a recovery gave up on it): stop the connection and open nothing.
                let bound: Arc<dyn host_command_dispatch::HostRpcClient>=live.clone();
                if !bind_client(Some(bound)) {
                    client.stop().await;
                    return Err(HostSessionOpenError::from(session_client_opening::released_while_dialing()));
                }
                let mut spec=spec.clone();
                if let Some(reference)=spec.model.as_deref() {
                    let decorators=maho_omo_task::planner_explicit_pin::split_model_decorators(reference);
                    spec.model=Some(decorators.base);spec.reasoning=spec.reasoning.or(spec.variant.clone()).or(decorators.thinking_level);
                }
                let mut request=json!({"sessionPath":path,"cwd":spec.cwd,"kind":context.kind,"context":context.context,"retainOnDisconnect":true,"autoTitle":false});
                let native_provider_refusal = info["data"]["capabilities"].as_array().is_some_and(|caps| {
                    caps.iter().any(|cap| {
                        cap.as_str()
                            == Some(maho_rpc::custom_capability::TASK_PROVIDER_REFUSAL_CAPABILITY)
                    })
                });
                if spec.require_ancestry {
                    request["requireSpawnedBy"]=true.into();
                }
                if let Err(refusal) = session_client_opening::require_spawned_by(&mut request, &spec, info["data"]["engineVersion"].as_str(), native_provider_refusal, &socket) {
                    bind_client(None);
                    client.stop().await;
                    return Err(HostSessionOpenError::Refused {
                        code: "capability".into(),
                        session_path: path,
                        retry_after_ms: None,
                        message: refusal.failure.message,
                    });
                }
                if let Some(reference)=spec.model.as_deref() {
                    let (provider,id)=reference.split_once('/').ok_or_else(||error("model_unavailable: noncanonical host model pin"))?;
                    request["provider"]=provider.into();request["modelId"]=id.into();
                }
                if designated_chain_only {
                    if let Some(model)=spec.model.as_deref() {request["retryFallback"]=senpi_task::runners::designated_fallback_profile::designated_fallback_profile(model, spec.fallback_models.as_deref().unwrap_or_default());}
                } else if let (Some(model),Some(chain))=(&spec.model,&spec.fallback_models)
                    && !chain.is_empty(){request["retryFallback"]=json!({"modelFallback":true,"fallbackChains":{(model):chain}});}
                if let Some(reasoning)=spec.reasoning.as_ref().or(spec.variant.as_ref()){request["thinkingLevel"]=reasoning.clone().into();}
                let opened=match client.open_session(request).await {Ok(opened)=>opened,Err(cause)=>{bind_client(None);client.stop().await;return Err(open_error_from_rpc_cause(cause, &path));}};
                let routing_id=client.session_id().ok_or_else(||error("host open returned no routing ID"))?;
                let watch=live.clone();
                let port=Arc::new(session_client_connection::SessionClientConnection::new(routing_id.clone(),live.clone(),live.clone()).with_turn_watcher(Arc::new(move ||watch.watch())));
                let outcome=live.clone();
                Ok((port as Arc<dyn handle_port::HostSessionPort>,open_session::OpenedHostSession {
                    session:handle_port::HostSessionIdentity {routing_id,session_path:path,instance_id:info["data"]["instanceId"].as_str().unwrap_or_default().into()},
                    attached:opened["attached"]==true,durable_session_id:None,reported_model:None,
                },Arc::new(move ||outcome.outcome()) as Arc<dyn Fn()->senpi_task::runners::RunnerOutcome+Send+Sync>))
            }
            #[cfg(not(unix))] {let _=(spec,agent_dir,runtime,socket,path,context,turn,designated_chain_only,bind_client);Err(HostSessionOpenError::Host { message: "host runner unavailable on Windows".into() })}
        })
    }
}
pub struct PrewarmHost(pub HostAssembly);

impl maho_omo_task::host_prewarm::HostPrewarmHost for PrewarmHost {
    fn agent_dir(&self) -> Option<String> {
        Some(self.0.agent_dir.to_string_lossy().into_owned())
    }
    fn shard_socket(&self) -> String {
        self.0.socket().unwrap_or_default()
    }
    fn is_own_endpoint(&self, socket: &str) -> bool {
        self.0.session_context.contains_key("shard_key")
            && self.0.socket().is_ok_and(|own| own == socket)
    }
    fn routes_children_to_host(&self) -> bool {
        true
    }
    fn ensure_endpoint(&self, socket: &str) -> Result<(), String> {
        self.0
            .ensure(socket.into(), self.0.inherited_extensions.clone())
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    fn warm_host(&self, socket: &str, cwd: &str, agent_dir: Option<&str>) -> Result<(), String> {
        let socket = self
            .0
            .ensure(socket.into(), self.0.inherited_extensions.clone())
            .map_err(|e| e.to_string())?;
        let cwd = cwd.to_owned();
        let root = agent_dir.map(PathBuf::from);
        let state = tempfile::Builder::new()
            .prefix("omo-host-warmup-")
            .tempdir()
            .map_err(|error| error.to_string())?;
        let assembly = self.0.clone();
        let ask_assembly = assembly.clone();
        let fallback_assembly = assembly.clone();
        host_warmup::warm_task_host(&socket,&cwd,root.as_deref(),state.path(),
            move |socket,command,timeout,root| {
                let socket=socket.to_owned();let root=root.map(ToOwned::to_owned);
                ask_assembly.block(async move {
                    #[cfg(unix)] { maho_rpc::host_probe::ask_host_authenticated(&socket,&command,timeout,root.as_deref()).await.map_err(error) }
                    #[cfg(not(unix))] {let _=(socket,command,timeout,root);Err(error("host warm unavailable"))}
                }).map_err(|error|error.to_string())
            },
            |context| {
                let socket=socket.clone();let root=root.clone();let cwd=cwd.clone();let path=state.path().join("warm.jsonl");
                fallback_assembly.block(async move {
                    #[cfg(unix)] {
                        let (socket,_) = maho_rpc::host_probe::authenticated_host_socket(&socket,&json!({"type":"get_protocol_info","observe":true}),60_000,root.as_deref()).await.map_err(error)?;
                        let client=maho_rpc::rpc_client::RpcClient::from_stream(socket.into_stream().map_err(error)?,Default::default());
                        let result=async {client.open_session(json!({"sessionPath":path,"cwd":cwd,"kind":"worker","context":context,"retainOnDisconnect":false,"autoTitle":false})).await.map_err(error)?;client.close_session(None).await.map_err(error)}.await;
                        client.stop().await;result
                    }
                    #[cfg(not(unix))] {let _=(socket,root,cwd,path,context);Err(error("host warm unavailable"))}
                }).map_err(|error|error.to_string())
            }).map(|_|())
    }
}

pub struct ProductionHostRunner {
    assembly: HostAssembly,
    configured: ConfiguredRpcHostRunner,
    /// The isolated process runner a child falls back to when the host it would attach to is refused with
    /// `fallback_allowed` (senpi `RpcHostRunner.delegate`, omo#8975).
    fallback: Option<Arc<dyn ManagedRunner>>,
}
impl ProductionHostRunner {
    fn start_rpc(&self, rpc: senpi_task::runners::types::RpcRunnerSpec) -> ManagedRunnerResult {
        let mut rpc = rpc;
        self.assembly
            .scope_spec(&mut rpc)
            .map_err(ManagedRunnerError::Runner)?;
        if let Some(reference) = rpc.model.as_deref() {
            let decorators = maho_omo_task::planner_explicit_pin::split_model_decorators(reference);
            rpc.model = Some(decorators.base);
            rpc.reasoning = rpc
                .reasoning
                .or(rpc.variant.clone())
                .or(decorators.thinking_level);
        }
        (self.configured.admit)(&rpc).map_err(|e| ManagedRunnerError::Other(e.to_string()))?;
        let handle = self
            .configured
            .runner
            .start(&rpc, |spec, context| (self.configured.open)(spec, context))
            .map_err(ManagedRunnerError::from)?;
        let store = senpi_task::store::TaskRecordStore::new(&senpi_task::store::StateDirConfig {
            project_dir: rpc.cwd.clone().into(),
            task_state_dir: Some(rpc.state_dir.clone().into()),
        });
        let identity = handle.identity.current();
        let socket = self
            .assembly
            .recorded_socket(&rpc)
            .map_err(|error| ManagedRunnerError::Other(error.to_string()))?;
        let recorded = store.mutate(&rpc.task_id, |current| {
            let mut record = current.clone();
            record.runner_kind = Some(senpi_task::state::RunnerKind::HostSession);
            record.host_session = Some(senpi_task::state::HostSessionIdentity {
                socket,
                routing_id: identity.routing_id,
                session_path: identity.session_path,
                instance_id: identity.instance_id,
                daemon_pid: None,
                effect_seq: None,
                adopted_entry_id: None,
            });
            record
        });
        if let Err(error) = recorded {
            if let Err(cleanup) = handle.dispose() {
                eprintln!("host record failure cleanup: {cleanup}");
            }
            return Err(ManagedRunnerError::Other(error.to_string()));
        }
        self.assembly.schedule_recovery(&handle, rpc);
        Ok(handle)
    }
}
impl ManagedRunner for ProductionHostRunner {
    fn resume(&self, spec: &ManagedStartSpec, path: &str) -> Option<ManagedRunnerResult> {
        let mut rpc = senpi_task::manager::runner::to_rpc_spec(spec);
        rpc.resume_session_path = Some(path.into());
        let result = self.start_rpc(rpc);
        Some(match self.fallback.as_ref() {
            Some(fallback) => match result {
                Err(error) if allows_isolation_fallback(&error) => {
                    warn_isolation_fallback(&error);
                    fallback.resume(spec, path).unwrap_or(Err(error))
                }
                result => result,
            },
            None => result,
        })
    }
    fn start(&self, spec: &ManagedStartSpec) -> ManagedRunnerResult {
        let result = self.start_rpc(senpi_task::manager::runner::to_rpc_spec(spec));
        match self.fallback.as_ref() {
            Some(fallback) => match result {
                Err(error) if allows_isolation_fallback(&error) => {
                    warn_isolation_fallback(&error);
                    fallback.start(spec)
                }
                result => result,
            },
            None => result,
        }
    }
    fn settle_teardowns(&self) -> Result<(), ManagedRunnerError> {
        use senpi_task::manager::runner::RpcRunnerLike;
        self.configured
            .wait_for_teardown_settlement()
            .map_err(ManagedRunnerError::Runner)
    }
}
pub struct HostRespawn {
    pub assembly: HostAssembly,
    pub settings: serde_json::Value,
    pub runner: std::sync::OnceLock<ProductionHostRunner>,
    pub fallback: Arc<dyn RpcRespawnRunner>,
}
impl RpcRespawnRunner for HostRespawn {
    fn start(&self, spec: &senpi_task::runners::types::RpcRunnerSpec) -> ManagedRunnerResult {
        if cfg!(windows)
            || self.settings["task"]["process_runner"]
                .as_str()
                .unwrap_or("host")
                != "host"
        {
            return self.fallback.start(spec);
        }
        let result = self
            .runner
            .get_or_init(|| {
                build_host_runner(
                    self.assembly.clone(),
                    Arc::new(|| Ok(())),
                    designated_chain_only(&self.settings),
                    None,
                )
            })
            .start_rpc(spec.clone());
        match result {
            Err(error) if allows_isolation_fallback(&error) => {
                warn_isolation_fallback(&error);
                self.fallback.start(spec)
            }
            result => result,
        }
    }
}
/// omo.json `task.parent_model_fallback: false` (fork policy gate for omo #12010/#12761).
fn designated_chain_only(settings: &serde_json::Value) -> bool {
    settings["task"]["parent_model_fallback"].as_bool() == Some(false)
}
fn build_host_runner(
    assembly: HostAssembly,
    settle: Arc<dyn Fn() -> Result<(), HostError> + Send + Sync>,
    designated_chain_only: bool,
    fallback: Option<Arc<dyn ManagedRunner>>,
) -> ProductionHostRunner {
    let open_assembly = assembly.clone();
    let admission = assembly.clone();
    let configured = ConfiguredRpcHostRunner {
        runner: RpcHostRunner {
            opener: session_open::create_host_session_opener(),
            settle_fallback: settle,
        },
        admit: Arc::new(move |spec| admission.admit(spec.state_dir.clone())),
        open: Arc::new(move |spec, context| {
            let recorded = open_assembly
                .recorded_host_socket(spec)
                .map_err(HostSessionOpenError::from)?;
            let target = match &recorded {
                Some(socket) => socket.clone(),
                None => open_assembly.socket().map_err(HostSessionOpenError::from)?,
            };
            let socket = open_assembly
                .ensure_endpoint(
                    target,
                    open_assembly.launch_extensions(spec),
                    recorded.is_some(),
                )
                .map_err(HostSessionOpenError::from)?;
            let path = spec.resume_session_path.clone().unwrap_or_else(|| {
                session_context::resolve_child_session_path(
                    std::path::Path::new(&spec.state_dir),
                    &spec.task_id,
                    chrono::Utc::now(),
                    &uuid::Uuid::new_v4().to_string(),
                )
                .to_string_lossy()
                .into_owned()
            });
            open_assembly.open_with_policy(spec, context, socket, path, designated_chain_only, None)
        }),
    };
    ProductionHostRunner {
        assembly,
        configured,
        fallback,
    }
}
pub fn select_runner(
    assembly: HostAssembly,
    settings: &serde_json::Value,
    fallback: Arc<dyn ManagedRunner>,
) -> Arc<dyn ManagedRunner> {
    if cfg!(windows)
        || settings["task"]["process_runner"]
            .as_str()
            .unwrap_or("host")
            != "host"
    {
        return fallback;
    }
    let cleanup = fallback.clone();
    Arc::new(build_host_runner(
        assembly,
        Arc::new(move || cleanup.settle_teardowns().map_err(error)),
        designated_chain_only(settings),
        Some(fallback),
    ))
}

#[cfg(test)]
mod blocking_tests {
    #[tokio::test(flavor = "current_thread")]
    async fn synchronous_host_call_drives_its_own_io() {
        let assembly = super::HostAssembly {
            session_context: Default::default(),
            turns: Default::default(),
            runtime: tokio::runtime::Handle::current(),
            agent_dir: Default::default(),
            parent: std::sync::Arc::new(|| None),
            inherited_extensions: Vec::new(),
            allowed_providers: None,
        };
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let result: Result<(), senpi_task::host::HostError> = assembly.block(async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .map_err(super::error)?;
                let address = listener.local_addr().map_err(super::error)?;
                let (accepted, connected) =
                    tokio::join!(listener.accept(), tokio::net::TcpStream::connect(address));
                accepted.map_err(super::error)?;
                connected.map_err(super::error)?;
                Ok(())
            });
            send.send(result).expect("report host I/O result");
        });
        // Deliberately block this runtime like a synchronous extension hook.
        receive
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("host I/O must not need the blocked caller's driver")
            .expect("host I/O succeeds");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_child_without_its_own_extensions_launches_its_host_with_the_parents() {
        let assembly = super::HostAssembly {
            session_context: Default::default(),
            turns: Default::default(),
            runtime: tokio::runtime::Handle::current(),
            agent_dir: Default::default(),
            parent: std::sync::Arc::new(|| None),
            inherited_extensions: vec!["/parent/provider.ts".into()],
            allowed_providers: None,
        };
        let inherited = senpi_task::runners::types::RpcRunnerSpec::default();
        assert_eq!(
            assembly.launch_extensions(&inherited),
            vec!["/parent/provider.ts".to_string()]
        );
        let own = senpi_task::runners::types::RpcRunnerSpec {
            extensions: Some(vec!["/member/entry.ts".into()]),
            ..Default::default()
        };
        assert_eq!(
            assembly.launch_extensions(&own),
            vec!["/member/entry.ts".to_string()]
        );
    }

    #[test]
    fn rpc_cause_with_session_path_in_use_retains_hold_and_retry_after() {
        use maho_rpc::rpc_client::{RpcClientError, RpcCommandError};
        let cause = RpcClientError::Command(RpcCommandError {
            message: "session_path_in_use: generation 1 holds path".into(),
            error_code: Some("session_path_in_use".into()),
            error_data: Some(serde_json::json!({
                "owner": "gen-1",
                "retry_after_ms": 3500u64,
            })),
        });
        let open_error = super::open_error_from_rpc_cause(cause, "/tmp/task.jsonl");
        match open_error {
            super::HostSessionOpenError::SessionPathInUse {
                session_path,
                owner,
                retry_after_ms,
                message,
            } => {
                assert_eq!(session_path, "/tmp/task.jsonl");
                assert_eq!(owner.as_deref(), Some("gen-1"));
                assert_eq!(retry_after_ms, Some(3500));
                assert!(message.contains("session_path_in_use"));
            }
            other => panic!("expected SessionPathInUse, got {other:?}"),
        }
    }

    #[test]
    fn rpc_cause_non_drain_error_is_never_mapped_to_session_path_in_use() {
        use maho_rpc::rpc_client::{RpcClientError, RpcCommandError};
        let cause = RpcClientError::Command(RpcCommandError {
            message: "session_path_in_use: mentioned in an invalid launch profile".into(),
            error_code: Some("invalid_profile".into()),
            error_data: None,
        });
        let open_error = super::open_error_from_rpc_cause(cause, "/tmp/task.jsonl");
        assert!(!open_error.is_session_path_in_use());
        assert_eq!(open_error.retry_after_ms(), None);
    }

    #[test]
    fn transport_message_cannot_become_a_drain_refusal() {
        let cause = maho_rpc::rpc_client::RpcClientError::Transport(std::io::Error::other(
            "session_path_in_use: transport diagnostic",
        ));
        let open_error = super::open_error_from_rpc_cause(cause, "/tmp/task.jsonl");
        assert!(matches!(
            open_error,
            super::HostSessionOpenError::Host { .. }
        ));
    }

    // senpi#8586 / omo#8975: a nested child never attaches to a host that discovers extensions; it is refused
    // `profile_isolation_unmet` and may start as its own isolated process, unless the endpoint is recorded.
    #[cfg(unix)]
    #[test]
    fn a_discovering_own_host_refuses_attachment_and_allows_its_own_process() {
        let discovering = serde_json::json!({
            "launch_profile": {
                "profile_id": "p",
                "core": {"extensions": [], "multi_session": true, "session_runtime": "in-process"}
            }
        });
        let refusal =
            super::own_host_isolation_refusal("/rpc/shards/p-1.sock", &discovering, false)
                .expect("a discovering host is refused");
        assert_eq!(refusal.reason.as_str(), "profile_isolation_unmet");
        assert!(refusal.fallback_allowed);
        assert_eq!(refusal.detail, "/rpc/shards/p-1.sock discovers extensions");
        let recorded =
            super::own_host_isolation_refusal("/rpc/shards/p-1.sock", &discovering, true)
                .expect("a recorded discovering host is refused");
        assert!(!recorded.fallback_allowed);
        let isolated = serde_json::json!({
            "launch_profile": {
                "profile_id": "p",
                "core": {"extensions": [], "multi_session": true, "session_runtime": "in-process", "no_extensions": true}
            }
        });
        assert!(
            super::own_host_isolation_refusal("/rpc/shards/p-1.sock", &isolated, false).is_none()
        );
        assert!(
            super::own_host_isolation_refusal(
                "/rpc/shards/p-1.sock",
                &serde_json::json!({}),
                false
            )
            .is_some()
        );
        let open: super::HostSessionOpenError = super::HostEnsureError::Unavailable(refusal).into();
        assert!(matches!(
            open,
            super::HostSessionOpenError::HostUnavailable(_)
        ));
    }

    // omo#8975 / `RpcHostRunner.delegate`: a host refusal that allows fallback runs the child as its own isolated
    // process, while a refusal that does not (a recorded host session) leaves the start failed.
    #[tokio::test(flavor = "current_thread")]
    async fn a_host_refusal_that_allows_fallback_runs_the_child_as_its_own_process() {
        use super::*;
        use senpi_task::manager::types::{
            ManagedRunner, ManagedRunnerError, ManagedRunnerResult, ManagedStartSpec,
        };
        use senpi_task::runners::rpc_host::{
            ConfiguredRpcHostRunner, HostSessionOpenError, HostUnavailableError,
            HostUnavailableReason, OpenHostSession, RpcHostRunner, session_open,
        };
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingFallback(AtomicUsize);
        impl ManagedRunner for CountingFallback {
            fn start(&self, _: &ManagedStartSpec) -> ManagedRunnerResult {
                self.0.fetch_add(1, Ordering::SeqCst);
                Err(ManagedRunnerError::Other("isolated process child".into()))
            }
        }

        fn host_runner(
            agent_dir: &std::path::Path,
            open: OpenHostSession,
            fallback: Option<Arc<dyn ManagedRunner>>,
        ) -> ProductionHostRunner {
            let assembly = HostAssembly {
                session_context: Default::default(),
                turns: Default::default(),
                runtime: tokio::runtime::Handle::current(),
                agent_dir: agent_dir.to_path_buf(),
                parent: Arc::new(|| None),
                inherited_extensions: Vec::new(),
                allowed_providers: None,
            };
            let admission = assembly.clone();
            ProductionHostRunner {
                assembly,
                configured: ConfiguredRpcHostRunner {
                    runner: RpcHostRunner {
                        opener: session_open::create_host_session_opener(),
                        settle_fallback: Arc::new(|| Ok(())),
                    },
                    admit: Arc::new(move |spec| admission.admit(spec.state_dir.clone())),
                    open,
                },
                fallback,
            }
        }

        fn refusal(fallback_allowed: bool) -> HostSessionOpenError {
            HostSessionOpenError::HostUnavailable(HostUnavailableError::new(
                HostUnavailableReason::ProfileIsolationUnmet,
                fallback_allowed,
                "/rpc/shards/p-1.sock discovers extensions",
            ))
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let spec = ManagedStartSpec {
            task_id: "st_00000001".into(),
            cwd: temp.path().to_string_lossy().into_owned(),
            state_dir: temp.path().join("state").to_string_lossy().into_owned(),
            prompt: "run the task".into(),
            ..Default::default()
        };

        let fallback = Arc::new(CountingFallback(AtomicUsize::new(0)));
        let allowed: OpenHostSession = Arc::new({
            let refusal = refusal(true);
            move |_, _| Err(refusal.clone())
        });
        let isolated: Arc<dyn ManagedRunner> = fallback.clone();
        let runner = host_runner(temp.path(), allowed, Some(isolated));
        let error = runner
            .start(&spec)
            .err()
            .expect("the isolated process fallback reports its own failure");
        assert_eq!(error.to_string(), "isolated process child");
        assert_eq!(fallback.0.load(Ordering::SeqCst), 1);

        let fallback = Arc::new(CountingFallback(AtomicUsize::new(0)));
        let recorded: OpenHostSession = Arc::new({
            let refusal = refusal(false);
            move |_, _| Err(refusal.clone())
        });
        let isolated: Arc<dyn ManagedRunner> = fallback.clone();
        let runner = host_runner(temp.path(), recorded, Some(isolated));
        let error = runner
            .start(&spec)
            .err()
            .expect("a recorded host session is never replaced by a process");
        assert!(matches!(
            error,
            ManagedRunnerError::HostSessionOpen(HostSessionOpenError::HostUnavailable(_))
        ));
        assert_eq!(fallback.0.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn host_runner_refuses_unlisted_model_before_opening_session() {
        use super::*;
        use senpi_task::manager::types::{ManagedRunner, ManagedRunnerError, ManagedStartSpec};
        use senpi_task::runners::RunnerFailureKind;
        use senpi_task::runners::rpc_host::{
            ConfiguredRpcHostRunner, OpenHostSession, RpcHostRunner, session_open,
        };
        use std::sync::Arc;

        let temp = tempfile::tempdir().expect("tempdir");
        let assembly = HostAssembly {
            session_context: Default::default(),
            turns: Default::default(),
            runtime: tokio::runtime::Handle::current(),
            agent_dir: temp.path().to_path_buf(),
            parent: Arc::new(|| None),
            inherited_extensions: Vec::new(),
            allowed_providers: Some(Arc::new(|| Some(vec!["opencodex".to_string()]))),
        };
        let admission = assembly.clone();
        let open: OpenHostSession =
            Arc::new(|_, _| panic!("unlisted model must be refused before opening a host session"));
        let runner = ProductionHostRunner {
            assembly: assembly.clone(),
            configured: ConfiguredRpcHostRunner {
                runner: RpcHostRunner {
                    opener: session_open::create_host_session_opener(),
                    settle_fallback: Arc::new(|| Ok(())),
                },
                admit: Arc::new(move |spec| admission.admit(spec.state_dir.clone())),
                open,
            },
            fallback: None,
        };
        let spec = ManagedStartSpec {
            task_id: "st_00000002".into(),
            cwd: temp.path().to_string_lossy().into_owned(),
            state_dir: temp.path().join("state").to_string_lossy().into_owned(),
            prompt: "run the task".into(),
            model: Some("opengateway/deepseek/v4".into()),
            ..Default::default()
        };
        let error = runner
            .start(&spec)
            .err()
            .expect("unlisted model must be refused");
        match error {
            ManagedRunnerError::Runner(failure) => {
                assert_eq!(failure.kind, RunnerFailureKind::ModelUnavailable);
                assert!(
                    failure.message.contains("opengateway"),
                    "unexpected message: {}",
                    failure.message
                );
            }
            other => panic!("expected RunnerFailure, got {other:?}"),
        }
        let mut rpc = senpi_task::manager::runner::to_rpc_spec(&spec);
        assert!(assembly.scope_spec(&mut rpc).is_err());
        assert!(rpc.require_ancestry);
    }
}
