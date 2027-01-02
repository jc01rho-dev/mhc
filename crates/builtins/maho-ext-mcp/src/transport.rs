pub struct ProjectMcpMaterialization {
    pub config: crate::config_schema::McpServerConfig,
    pub env: std::collections::BTreeMap<String, String>,
}
pub fn register_project_policy(config_hash: String, resolver: ProjectPolicyResolver) {
    PROJECT_POLICIES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(config_hash, resolver);
}
pub fn project_policy(config_hash: &str) -> Option<ProjectPolicyResolver> {
    PROJECT_POLICIES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(config_hash)
        .cloned()
}
static PROJECT_POLICIES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::BTreeMap<String, ProjectPolicyResolver>>,
> = std::sync::LazyLock::new(Default::default);
pub type ProjectPolicyResolver = std::sync::Arc<
    dyn Fn() -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<ProjectMcpMaterialization, crate::errors::McpError>,
                    > + Send,
            >,
        > + Send
        + Sync,
>;
use crate::{
    config_schema::{Auth, AuthMode, McpServerConfig, Transport},
    errors::{McpError, McpErrorKind},
    transport_sdk::McpTransportSpec,
};
use crate::{log::McpLogger, transport_sdk::McpClient};
use maho_ai::utils::abort::{AbortController, race_with_abort_signal};
use std::collections::BTreeMap;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
pub fn create_mcp_transport_spec(
    server: &str,
    config: &McpServerConfig,
    env: Option<&BTreeMap<String, String>>,
) -> Result<McpTransportSpec, McpError> {
    let failure = |kind, message| {
        let mut error = McpError::new(kind, message);
        error.phase = Some("create".into());
        error.server_name = Some(server.into());
        error
    };
    if config.transport == Some(Transport::Stdio) {
        let command = config
            .command
            .as_ref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                failure(
                    McpErrorKind::Connect,
                    format!("MCP server {server} stdio command is required"),
                )
            })?;
        return Ok(McpTransportSpec::Stdio {
            command: command.clone(),
            args: config.args.clone().unwrap_or_default(),
            cwd: config.cwd.clone(),
            env: crate::stdio_env::server_env(env, config.env.as_ref(), cfg!(windows)),
        });
    }
    let url = config
        .url
        .as_ref()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            failure(
                McpErrorKind::Connect,
                format!("MCP server {server} HTTP URL is required"),
            )
        })?;
    let url = url::Url::parse(url).map_err(|error| {
        failure(
            McpErrorKind::Connect,
            format!("MCP server {server} HTTP URL is invalid: {error}"),
        )
    })?;
    let mut headers = config.headers.clone().unwrap_or_default();
    if config.auth == Some(Auth::Mode(AuthMode::Bearer))
        || (config.auth.is_none() && config.bearer_token_env.is_some())
    {
        let name = config
            .bearer_token_env
            .as_ref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                failure(
                    McpErrorKind::Auth,
                    format!("MCP server {server} bearer auth requires bearerTokenEnv"),
                )
            })?;
        let token = env
            .and_then(|env| env.get(name))
            .cloned()
            .or_else(|| std::env::var(name).ok())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                failure(
                    McpErrorKind::Auth,
                    format!("MCP server {server} bearer token env {name} is not set"),
                )
            })?;
        headers.insert("authorization".into(), format!("Bearer {token}"));
    }
    Ok(McpTransportSpec::Http { url, headers })
}
pub struct McpTransportConnection {
    pub project_policy: bool,
    pub resolve_project_policy: Option<ProjectPolicyResolver>,
    pub server_name: String,
    pub spec: McpTransportSpec,
    skill_sse: bool,
    pub connect_timeout: Duration,
    logger: Arc<Mutex<McpLogger>>,
    client: tokio::sync::OnceCell<Arc<McpClient>>,
    pub auth: Option<Arc<crate::auth::oauth_refresh::McpRefreshManager>>,
    pub auth_challenge_handler: Option<Arc<dyn crate::auth::challenge::McpAuthChallengeHandler>>,
    pub elicitation_ui: Option<Arc<dyn maho_ext_api::ExtensionUi>>,
    /// Upstream `elicitationUiProvider` readiness (`enforced`/`eligible`), when the connection installs one.
    pub form_readiness: Option<crate::elicitation::McpFormReadiness>,
    /// Upstream `elicitationEnabled`: false withholds the elicitation capability entirely.
    pub elicitation_enabled: bool,
    /// The server's `protocol` setting.
    pub protocol: crate::config_schema::ProtocolSetting,
    /// The owner's remembered era (D-36); a transport without an owner starts from nothing.
    pub era: Option<Arc<crate::modern::era_memory::McpEraMemory>>,
    /// The configured `logLevel`, requested per request on a modern connection whose server declares `logging`
    /// (senpi#7883); `None` (a server configured without one) requests nothing.
    pub log_level: Option<String>,
    server_requests: Mutex<Option<tokio::task::JoinHandle<()>>>,
    shutdown: tokio::sync::Mutex<bool>,
    connect_abort: Mutex<AbortController>,
    /// The client a connect attempt is still probing, before it is published into `client`.
    /// A shutdown that aborts the probe reaps this client's process tree instead of dropping it.
    starting_client: Mutex<Option<Arc<McpClient>>>,
}
pub fn create_mcp_transport(
    server: &str,
    config: &McpServerConfig,
    env: Option<&BTreeMap<String, String>>,
    logger: Arc<Mutex<McpLogger>>,
) -> Result<McpTransportConnection, McpError> {
    let spec = create_mcp_transport_spec(server, config, env)?;
    let timeout = config.connect_timeout_ms.unwrap_or(15000.0);
    Ok(McpTransportConnection {
        project_policy: false,
        resolve_project_policy: None,
        server_name: server.into(),
        spec,
        skill_sse: config.skill_sse,
        connect_timeout: Duration::from_secs_f64(timeout.max(0.0) / 1000.0),
        logger,
        client: tokio::sync::OnceCell::new(),
        auth: None,
        auth_challenge_handler: None,
        elicitation_ui: None,
        form_readiness: None,
        elicitation_enabled: true,
        protocol: config.protocol.unwrap_or_default(),
        era: None,
        log_level: config.log_level.map(|level| {
            match level {
                crate::config_schema::LogLevel::Debug => "debug",
                crate::config_schema::LogLevel::Info => "info",
                crate::config_schema::LogLevel::Notice => "notice",
                crate::config_schema::LogLevel::Warning => "warning",
                crate::config_schema::LogLevel::Error => "error",
                crate::config_schema::LogLevel::Critical => "critical",
                crate::config_schema::LogLevel::Alert => "alert",
                crate::config_schema::LogLevel::Emergency => "emergency",
            }
            .to_owned()
        }),
        server_requests: Mutex::new(None),
        shutdown: tokio::sync::Mutex::new(false),
        connect_abort: Mutex::new(AbortController::default()),
        starting_client: Mutex::new(None),
    })
}
impl McpTransportConnection {
    fn connect_abort_signal(&self) -> maho_ai::utils::abort::AbortSignal {
        self.connect_abort
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .signal()
    }
    pub(crate) fn abort_connect(&self) {
        self.connect_abort
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .abort(None);
    }
    pub async fn resolve_before_start(&self) -> Result<McpTransportSpec, McpError> {
        if let Some(resolve) = &self.resolve_project_policy {
            let current = resolve().await?;
            create_mcp_transport_spec(&self.server_name, &current.config, Some(&current.env))
        } else {
            Ok(self.spec.clone())
        }
    }
    pub async fn materialize(&self) -> Result<Arc<McpClient>, McpError> {
        let result = self
            .client
            .get_or_try_init(|| async {
                let mut spec = self.resolve_before_start().await?;
                if *self.shutdown.lock().await {
                    return Err(McpError::new(
                        McpErrorKind::Connect,
                        "MCP transport was shut down before spawn",
                    ));
                }
                if let (McpTransportSpec::Stdio { env, .. }, Some(auth)) = (&mut spec, &self.auth)
                    && let Some(tokens) = auth
                        .ensure_fresh()
                        .await
                        .map_err(|error| McpError::new(McpErrorKind::Auth, error.to_string()))?
                {
                    env.insert("OAUTH_ACCESS_TOKEN".into(), tokens.access_token);
                }
                let spawn = || async {
                    let client = if self.skill_sse {
                        McpClient::materialize_sse(&self.server_name, &spec, self.logger.clone())
                            .await?
                    } else {
                        McpClient::materialize_with_policy(
                            &self.server_name,
                            &spec,
                            self.logger.clone(),
                            self.project_policy,
                        )
                        .await?
                    };
                    *self
                        .starting_client
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some(Arc::clone(&client));
                    if let Some(auth) = &self.auth {
                        client.set_auth(auth.clone()).await;
                    }
                    if let Some(handler) = &self.auth_challenge_handler {
                        client.set_auth_challenge_handler(handler.clone()).await;
                    }
                    Ok::<_, McpError>(client)
                };
                // senpi dispatch.ts: discovery selects the era before the legacy handshake.
                let client = crate::modern::dispatch::materialize_negotiated_transport(
                    crate::modern::dispatch::NegotiationInputs {
                        spec: &spec,
                        skill_sse: self.skill_sse,
                        logger: self.logger.clone(),
                        auth: self.auth.clone(),
                        ui: self.elicitation_ui.clone(),
                        readiness: self.form_readiness.clone(),
                        elicitation_enabled: self.elicitation_enabled,
                        era: Some(self.era_selection()),
                        log_level: self.log_level.clone(),
                    },
                    &self.server_name,
                    self.connect_timeout,
                    spawn,
                )
                .await?;
                // A shutdown that arrived while discovery or the stdio probe ran still owns the
                // transport: close what it started instead of publishing a client that outlives it.
                if *self.shutdown.lock().await {
                    // If shutdown has not taken the starting client yet, this connect owns the
                    // close and process-tree reap; otherwise shutdown already owns it.
                    let owned = self
                        .starting_client
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take();
                    if owned.is_some() {
                        let _ = close_client_transport(&client).await;
                    }
                    return Err(McpError::new(
                        McpErrorKind::Connect,
                        "MCP transport was shut down while starting",
                    ));
                }
                *self
                    .server_requests
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(client.install_elicitation(self.elicitation_ui.clone()));
                Ok::<_, McpError>(client)
            })
            .await
            .cloned();
        if result.is_ok() {
            *self
                .starting_client
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
        result
    }
    pub fn client(&self) -> Result<Arc<McpClient>, McpError> {
        self.client.get().cloned().ok_or_else(|| {
            let mut error = McpError::new(
                McpErrorKind::Connect,
                format!("MCP server {} transport is not started", self.server_name),
            );
            error.phase = Some("create".into());
            error.server_name = Some(self.server_name.clone());
            error
        })
    }
    pub fn get_root_pid(&self) -> Option<u32> {
        self.client.get().and_then(|client| client.root_pid)
    }
    fn era_selection(&self) -> crate::modern::era_memory::McpEraSelection {
        crate::modern::era_memory::McpEraSelection {
            protocol: self.protocol,
            memory: self.era.clone().unwrap_or_default(),
        }
    }
}
pub async fn connect_mcp_transport(
    connection: &McpTransportConnection,
) -> Result<Arc<McpClient>, McpError> {
    let abort = connection.connect_abort_signal();
    let cancelled = |reason: maho_ai::utils::abort::AbortReason| {
        let mut error = McpError::new(
            McpErrorKind::Connect,
            format!(
                "MCP server {} connect was cancelled: {reason}",
                connection.server_name
            ),
        );
        error.phase = Some("cancelled".into());
        error.server_name = Some(connection.server_name.clone());
        error
    };
    let connect = async {
        let client = match race_with_abort_signal(connection.materialize(), &abort).await {
            Ok(result) => result?,
            Err(reason) => return Err(cancelled(reason)),
        };
        let initialized =
            race_with_abort_signal(client.initialize(connection.connect_timeout), &abort)
                .await
                .map_err(&cancelled)?;
        // A legacy era is remembered once `initialize` succeeds and dropped when a modern-only server refuses it.
        if let Some(memory) = connection
            .era
            .as_deref()
            .filter(|_| connection.protocol == crate::config_schema::ProtocolSetting::Auto)
            .filter(|_| client.modern_route().is_none())
        {
            crate::modern::era_memory::track_legacy_initialize(
                memory,
                initialized
                    .as_ref()
                    .err()
                    .and_then(|error| error.cause.as_deref()),
                initialized.is_ok(),
            );
        }
        initialized?;
        crate::modern::dispatch::log_negotiated_version(
            &client,
            &connection.logger,
            &connection.server_name,
        );
        Ok::<_, McpError>(client)
    };
    match tokio::time::timeout(connection.connect_timeout, connect).await {
        Ok(Ok(client)) => Ok(client),
        result => {
            let _ = shutdown_mcp_transport(connection).await;
            let mut error = match result {
                // transport.ts: modern discovery failures keep their own phase and message.
                Ok(Err(error)) if error.phase.as_deref() == Some("modern-stdio") => {
                    return Err(error);
                }
                // A shutdown or dispose cancel is not a server failure to diagnose.
                Ok(Err(error)) if error.phase.as_deref() == Some("cancelled") => {
                    return Err(error);
                }
                Ok(Err(error)) if error.kind == McpErrorKind::Auth => error,
                Ok(Err(error)) if error.kind != McpErrorKind::Timeout => McpError::new(
                    McpErrorKind::Connect,
                    format!(
                        "MCP server {} failed during connect: {error}",
                        connection.server_name
                    ),
                ),
                _ => McpError::new(
                    McpErrorKind::Timeout,
                    format!(
                        "MCP server {} timed out during connect after {}ms",
                        connection.server_name,
                        connection.connect_timeout.as_millis()
                    ),
                ),
            };
            error.phase = Some("connect".into());
            error.server_name = Some(connection.server_name.clone());
            error.retriable = error.kind != McpErrorKind::Auth;
            Err(error)
        }
    }
}
async fn close_client_transport(client: &McpClient) -> Result<(), McpError> {
    // senpi mcp transport.ts `shutdownMcpTransport`: upstream waits the fixed grace on every shutdown, including
    // remote (HTTP) transports and ones never connected, which have no process to reap. Without a root process the port
    // waits only for the close itself, bounded by the same 500 ms (grace plus close wait)
    // (lat-regress/mcp-close-grace).
    match &client.root_process {
        None => {
            tokio::time::timeout(Duration::from_millis(500), client.close())
                .await
                .unwrap_or(Ok(()))?;
        }
        Some(root) => {
            let cleanup = async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                crate::process_tree::reap_process_tree(
                    root,
                    Duration::from_millis(400),
                    Duration::from_millis(500),
                )
                .await;
            };
            // Mirrors upstream: close runs concurrently, then is bounded to 400 ms after the reap
            // (Promise.race).
            let mut close = Box::pin(client.close());
            tokio::pin!(cleanup);
            let mut closed = None;
            loop {
                tokio::select! {result=&mut close,if closed.is_none()=>{closed=Some(result);},()=&mut cleanup=>break}
            }
            let result = match closed {
                Some(result) => result,
                None => tokio::time::timeout(Duration::from_millis(400), close)
                    .await
                    .unwrap_or(Ok(())),
            };
            result?;
        }
    }
    Ok(())
}
pub async fn shutdown_mcp_transport(connection: &McpTransportConnection) -> Result<(), McpError> {
    // Wake any in-flight discovery or initialize before taking the close path: a quit must not
    // wait for a connect the user never asked to finish.
    connection.abort_connect();
    {
        let mut shutdown = connection.shutdown.lock().await;
        if *shutdown {
            return Ok(());
        }
        *shutdown = true;
    }
    if let Some(task) = connection
        .server_requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    {
        task.abort();
    }
    let starting = connection
        .starting_client
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(client) = connection.client.get().cloned().or(starting) {
        close_client_transport(&client).await?;
    }
    Ok(())
}
impl Drop for McpTransportConnection {
    fn drop(&mut self) {
        if let Some(task) = self
            .server_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            task.abort();
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    const CHILD: &str = "sleep";
    const CHILD_ARG: &str = "600";

    fn config() -> McpServerConfig {
        McpServerConfig {
            transport: Some(Transport::Stdio),
            command: Some(CHILD.into()),
            args: Some(vec![CHILD_ARG.into()]),
            ..Default::default()
        }
    }

    fn connection_for(server: &str, root: &std::path::Path) -> McpTransportConnection {
        create_mcp_transport(
            server,
            &config(),
            None,
            Arc::new(Mutex::new(
                McpLogger::new(server, root, None).expect("a temporary log directory"),
            )),
        )
        .expect("a valid stdio transport config")
    }

    async fn materialize_client(server: &str, root: &std::path::Path) -> Arc<McpClient> {
        let spec = McpTransportSpec::Stdio {
            command: CHILD.into(),
            args: vec![CHILD_ARG.into()],
            cwd: None,
            env: BTreeMap::new(),
        };
        McpClient::materialize(
            server,
            &spec,
            Arc::new(Mutex::new(
                McpLogger::new(server, root, None).expect("a temporary log directory"),
            )),
        )
        .await
        .expect("a sleeping stdio child")
    }

    // A stdio client whose root process was cleared: shutdown takes the no-process branch, where close()
    // (still waiting on the child) is capped at the 500 ms grace plus close wait.
    #[tokio::test(start_paused = true)]
    async fn shutdown_without_a_root_process_caps_an_unresponsive_close_at_500_ms() {
        let root = tempfile::tempdir().expect("a temporary directory");
        // The client keeps Weak handles to itself (`this`, the stderr reader), so `Arc::get_mut` never
        // succeeds; it still has a single strong owner, so take the value out to clear its root process
        // (close() does not go through `this`).
        let mut client = Arc::into_inner(materialize_client("cap", root.path()).await)
            .expect("the just-materialized client has a single strong owner");
        let server = client
            .root_process
            .take()
            .expect("a stdio client has a root process");
        let connection = connection_for("cap", root.path());
        assert!(connection.client.set(Arc::new(client)).is_ok());
        let started = tokio::time::Instant::now();
        shutdown_mcp_transport(&connection)
            .await
            .expect("the capped close reports no error");
        assert_eq!(started.elapsed(), Duration::from_millis(500));
        tokio::time::resume();
        crate::process_tree::reap_process_tree(
            &server,
            Duration::from_millis(100),
            Duration::from_millis(100),
        )
        .await;
        // The capped close was dropped while it waited on the child, so the connection still owns the
        // unwaited `Child`: the killed process stays a zombie, which answers a signal-0 probe. Closing
        // again waits on that same child (stdin is already gone) and reaps it.
        connection
            .client
            .get()
            .expect("the connection keeps its client")
            .close()
            .await
            .expect("the second close reaps the killed child");
        assert!(!server.is_running());
    }

    // A stdio client keeps the 100 ms grace before the process tree is reaped.
    #[tokio::test(start_paused = true)]
    async fn shutdown_with_a_root_process_keeps_the_100_ms_grace() {
        let root = tempfile::tempdir().expect("a temporary directory");
        let client = materialize_client("grace", root.path()).await;
        let server = client
            .root_process
            .clone()
            .expect("a stdio client has a root process");
        let connection = connection_for("grace", root.path());
        assert!(connection.client.set(client).is_ok());
        let started = tokio::time::Instant::now();
        shutdown_mcp_transport(&connection)
            .await
            .expect("shutdown succeeds after the grace");
        assert!(started.elapsed() >= Duration::from_millis(100));
        tokio::time::resume();
        crate::process_tree::reap_process_tree(
            &server,
            Duration::from_millis(100),
            Duration::from_millis(100),
        )
        .await;
        assert!(!server.is_running());
    }
}
