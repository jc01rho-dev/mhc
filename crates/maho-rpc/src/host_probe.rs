use crate::host_protocol_info::{HostProtocolInfo, parse_host_protocol_info};
use serde_json::Value;
use std::collections::HashMap;
pub const DEFAULT_PROBE_TIMEOUT_MS: u64 = 10000;
pub const DETACH_CONNECTION_CAPABILITY: &str = "detach_connection";
pub struct ProbeHostOptions<'a> {
    pub socket: &'a str,
    pub timeout_ms: Option<u64>,
    /// Credential lookup only (senpi `RpcKeyOptions.keyRoot`); never selects a configuration profile.
    pub key_root: Option<&'a std::path::Path>,
}
/// The running host's identity, or `None` when nothing is serving the endpoint.
pub async fn probe_host(options: ProbeHostOptions<'_>) -> Option<HostProtocolInfo> {
    let probe = probe_protocol_info(
        options.socket,
        options.timeout_ms.unwrap_or(DEFAULT_PROBE_TIMEOUT_MS),
    );
    match options.key_root {
        Some(root) => with_rpc_key_root(root.to_path_buf(), probe).await,
        None => probe.await,
    }
}

tokio::task_local! {
    static RPC_KEY_ROOT: std::path::PathBuf;
}
/// Runs `operation` with `root` as the key root every endpoint proof inside it reads (senpi rpc-auth-client
/// `withRpcKeyRoot`); concurrent operations keep separate roots.
pub async fn with_rpc_key_root<F: std::future::Future>(
    root: std::path::PathBuf,
    operation: F,
) -> F::Output {
    RPC_KEY_ROOT.scope(root, operation).await
}
/// senpi rpc-auth-client `rpcKeyRoot`: the explicit option, then an enclosing [`with_rpc_key_root`], then
/// `<PREFIX>_RPC_KEY_ROOT`, then the caller's default (a target's agent dir), then this profile's agent dir.
pub fn rpc_key_root(
    explicit: Option<&std::path::Path>,
    default_root: Option<&std::path::Path>,
) -> std::path::PathBuf {
    rpc_key_root_with(explicit, &maho_core::config::current_env(), default_root)
}
/// [`rpc_key_root`] with the environment passed in.
pub fn rpc_key_root_with(
    explicit: Option<&std::path::Path>,
    env: &HashMap<String, String>,
    default_root: Option<&std::path::Path>,
) -> std::path::PathBuf {
    if let Some(explicit) = explicit {
        return explicit.to_path_buf();
    }
    if let Ok(scoped) = RPC_KEY_ROOT.try_with(Clone::clone) {
        return scoped;
    }
    maho_core::brand::env_value("RPC_KEY_ROOT", env)
        .filter(|root| !root.trim().is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| default_root.map(ToOwned::to_owned))
        .unwrap_or_else(|| default_key_root(env))
}
/// This profile's agent dir, where a host of this profile publishes its key records. The home and
/// the agent dir both come from `env`, so a caller's environment and the root it gets agree.
fn default_key_root(env: &HashMap<String, String>) -> std::path::PathBuf {
    let cwd = std::env::current_dir()
        .map_or_else(|_| ".".to_owned(), |cwd| cwd.to_string_lossy().into_owned());
    let home = maho_core::config::home_dir_in(env)
        .map_or_else(maho_core::config::home_dir, |home| {
            home.to_string_lossy().into_owned()
        });
    let agent_dir = maho_core::config::get_agent_dir_with(&cwd, &home, env);
    std::path::absolute(&agent_dir).unwrap_or_else(|_| agent_dir.into())
}
const PROBE_REQUEST_ID: &str = "ensure-host-probe";
#[derive(Default)]
pub struct ProbeOutcome {
    pub connected: bool,
    pub answer: Option<Value>,
    /// The host answered but could not be proven from the key root (senpi `HostIdentityRefusal`, senpi#7568).
    pub refusal: Option<IdentityRefusal>,
}
/// A host that answered but could not be proven: the refusal an API that answers typed refusals returns
/// (senpi `HostIdentityRefusal`). `code` is one of the endpoint auth codes, such as `host_identity_unproven`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityRefusal {
    pub code: &'static str,
    pub detail: String,
    /// Set on `host_overloaded` (senpi#7055): when a new connection may succeed.
    pub retry_after_ms: Option<u64>,
}
impl From<crate::socket_auth::RpcIdentityError> for IdentityRefusal {
    fn from(error: crate::socket_auth::RpcIdentityError) -> Self {
        Self {
            code: error.code,
            detail: error.to_string(),
            retry_after_ms: error.retry_after_ms,
        }
    }
}
pub fn read_answer(text: &str) -> Option<Value> {
    let parsed: Value = serde_json::from_str(text).ok()?;
    if parsed["id"] != PROBE_REQUEST_ID || parsed["success"] != true {
        return None;
    }
    Some(
        parsed
            .get("data")
            .filter(|value| !value.is_null())
            .cloned()
            .unwrap_or_else(|| serde_json::json!({})),
    )
}
/// The probe's answer among the lines of `stream`; `None` when the stream ends without one.
#[cfg(any(windows, test))]
async fn read_probe_answer(stream: &mut (impl tokio::io::AsyncRead + Unpin)) -> Option<Value> {
    use crate::jsonl::{JsonlLineReader, LineRecord};
    use tokio::io::AsyncReadExt;
    let mut lines = JsonlLineReader::default();
    let mut chunk = [0u8; 8192];
    loop {
        let size = stream.read(&mut chunk).await.ok()?;
        if size == 0 {
            return None;
        }
        let answer = lines
            .push(&chunk[..size])
            .into_iter()
            .find_map(|record| match record {
                LineRecord::Line(line) => read_answer(&line),
                LineRecord::Oversized => None,
            });
        if answer.is_some() {
            return answer;
        }
    }
}
pub async fn connect_and_ask(socket_path: &str, request: &Value, timeout_ms: u64) -> ProbeOutcome {
    connect_and_ask_with_secret(socket_path, None, request, timeout_ms).await
}
/// `connect_and_ask` with an explicit transport secret: a supervisor's internal named pipe has no `.secret` sibling to
/// read, so its secret is passed in. `None` reads the secret file of a logical path (win32); unix ignores it.
pub async fn connect_and_ask_with_secret(
    socket_path: &str,
    secret: Option<&[u8]>,
    request: &Value,
    timeout_ms: u64,
) -> ProbeOutcome {
    #[cfg(unix)]
    {
        let _ = secret;
        match ask_host_authenticated(socket_path, request, timeout_ms, None).await {
            Ok(Some(answer)) => ProbeOutcome {
                connected: true,
                answer: if answer["success"] == true {
                    Some(
                        answer
                            .get("data")
                            .cloned()
                            .unwrap_or_else(|| serde_json::json!({})),
                    )
                } else {
                    None
                },
                refusal: None,
            },
            Ok(None) => ProbeOutcome::default(),
            // An identity refusal is an answer of its own, never a missing endpoint (senpi#7568).
            Err(error) => ProbeOutcome {
                connected: true,
                answer: None,
                refusal: Some(error.into()),
            },
        }
    }
    #[cfg(windows)]
    {
        use tokio::io::AsyncWriteExt;
        let secret: Vec<u8> = match secret {
            Some(secret) => secret.to_vec(),
            None => {
                let secret_path = match crate::socket_transport::socket_secret_path(socket_path) {
                    Ok(path) => path,
                    Err(_) => return ProbeOutcome::default(),
                };
                match crate::socket_transport::read_socket_secret(std::path::Path::new(
                    &secret_path,
                )) {
                    Ok(secret) => secret.to_vec(),
                    Err(_) => return ProbeOutcome::default(),
                }
            }
        };
        let address = match crate::socket_transport::resolve_socket_transport_address(
            socket_path,
            "win32",
            Some(&secret),
        ) {
            Ok(address) => address,
            Err(_) => return ProbeOutcome::default(),
        };
        let mut outcome = ProbeOutcome::default();
        let _ = tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), async {
            let mut stream = crate::host_lifecycle::win32_pipe::connect(
                &address,
                std::time::Duration::from_millis(timeout_ms),
            )
            .await
            .ok()?;
            outcome.connected = true;
            crate::socket_transport::send_socket_handshake(&mut stream, &secret)
                .await
                .ok()?;
            stream
                .write_all(crate::jsonl::serialize_json_line(request).ok()?.as_bytes())
                .await
                .ok()?;
            outcome.answer = Some(read_probe_answer(&mut stream).await?);
            Some(())
        })
        .await;
        outcome
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (socket_path, secret, request, timeout_ms);
        ProbeOutcome::default()
    }
}
pub async fn request_on_socket(
    socket_path: &str,
    command: &Value,
    timeout_ms: u64,
) -> Option<Value> {
    let mut request = serde_json::json!({"id":PROBE_REQUEST_ID});
    if let Some(fields) = command.as_object() {
        request.as_object_mut()?.extend(fields.clone());
    }
    connect_and_ask(socket_path, &request, timeout_ms)
        .await
        .answer
}
pub async fn probe_protocol_info(socket_path: &str, timeout_ms: u64) -> Option<HostProtocolInfo> {
    probe_protocol_info_with_secret(socket_path, None, timeout_ms).await
}
/// senpi `probeOrIdentityRefusal(() => probeProtocolInfo(..))`: the host's identity, nothing when nobody answers, or
/// the identity refusal of a host that answered but could not be proven - as a value, so handoff, stop and drain
/// answer it with a typed refusal (senpi#7568).
pub async fn probe_protocol_info_or_refusal(
    socket_path: &str,
    timeout_ms: u64,
) -> Result<Option<HostProtocolInfo>, IdentityRefusal> {
    let request = serde_json::json!({"id":PROBE_REQUEST_ID,"type":"get_protocol_info"});
    let outcome = connect_and_ask(socket_path, &request, timeout_ms).await;
    match outcome.refusal {
        Some(refusal) => Err(refusal),
        None => Ok(outcome.answer.as_ref().and_then(parse_host_protocol_info)),
    }
}
/// [`request_on_socket`] with the identity refusal kept apart from a missing answer (senpi#7568).
pub async fn request_on_socket_outcome(
    socket_path: &str,
    command: &Value,
    timeout_ms: u64,
) -> ProbeOutcome {
    let mut request = serde_json::json!({"id":PROBE_REQUEST_ID});
    if let (Some(request), Some(fields)) = (request.as_object_mut(), command.as_object()) {
        request.extend(fields.clone());
    }
    connect_and_ask(socket_path, &request, timeout_ms).await
}
pub async fn probe_protocol_info_with_secret(
    socket_path: &str,
    secret: Option<&[u8]>,
    timeout_ms: u64,
) -> Option<HostProtocolInfo> {
    let request = serde_json::json!({"id":PROBE_REQUEST_ID,"type":"get_protocol_info"});
    parse_host_protocol_info(
        &connect_and_ask_with_secret(socket_path, secret, &request, timeout_ms)
            .await
            .answer?,
    )
}
/// What a connect to a host socket found (omo `busy-host.ts` `SocketProbe`): a listener, nobody listening, or a
/// failure that says neither.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SocketProbe {
    Accepts,
    Refused,
    Unknown { reason: String },
}

/// omo `probeSocket` (omo#14437): connects and closes without sending anything. The kernel completes a Unix socket
/// connect from the listen backlog without the host's event loop, so a live host with a blocked loop still accepts,
/// while a dead one is refused (refused, or no socket entry). A permission error or no answer in time is unknown,
/// with the reason. `mhc sync status` reads its engine through this same probe.
#[cfg(unix)]
pub async fn probe_socket(socket_path: &str, timeout_ms: u64) -> SocketProbe {
    let connect = tokio::net::UnixStream::connect(socket_path);
    match tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), connect).await {
        Ok(Ok(_connection)) => SocketProbe::Accepts,
        Ok(Err(error))
            if matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
            ) =>
        {
            SocketProbe::Refused
        }
        Ok(Err(error)) => SocketProbe::Unknown {
            reason: error.to_string(),
        },
        Err(_elapsed) => {
            let seconds = timeout_ms as f64 / 1000.0;
            SocketProbe::Unknown {
                reason: format!("no answer within {seconds}s"),
            }
        }
    }
}
/// omo `socketAcceptsConnection`: whether something still accepts a connection on the host socket.
pub async fn probe_socket_reachable(socket_path: &str, timeout_ms: u64) -> bool {
    #[cfg(unix)]
    {
        return probe_socket(socket_path, timeout_ms).await == SocketProbe::Accepts;
    }
    #[cfg(not(unix))]
    connect_and_ask(
        socket_path,
        &serde_json::json!({"id":PROBE_REQUEST_ID,"type":"get_protocol_info"}),
        timeout_ms,
    )
    .await
    .connected
}
pub async fn probe_session_count(socket_path: &str, timeout_ms: u64) -> Option<usize> {
    request_on_socket(
        socket_path,
        &serde_json::json!({"type":"list_sessions","include_workers":true}),
        timeout_ms,
    )
    .await?
    .get("sessions")?
    .as_array()
    .map(Vec::len)
}

/// `probe_protocol_info` for a read that must not count as host activity, such as `host status`.
pub async fn observe_protocol_info(socket_path: &str, timeout_ms: u64) -> Option<HostProtocolInfo> {
    let request = serde_json::json!({
        "id": PROBE_REQUEST_ID,
        "type": "get_protocol_info",
        crate::host_observe_request::OBSERVE_REQUEST_FIELD: true,
    });
    parse_host_protocol_info(
        &connect_and_ask(socket_path, &request, timeout_ms)
            .await
            .answer?,
    )
}

/// The session count together with the connection that answered it, kept open so the SAME host can be asked
/// again after its public path was handed to somebody else: the recount reaches the process that was counted,
/// never whoever serves the path by then (senpi `HeldSessionCount`).
#[cfg(unix)]
pub struct HeldSessionCount {
    pub sessions: usize,
    reader: tokio::io::BufReader<tokio::net::UnixStream>,
    asked: usize,
}
#[cfg(unix)]
impl HeldSessionCount {
    /// Asks the counted host again over the held connection; `None` when it no longer answers.
    pub async fn recount(&mut self, timeout_ms: u64) -> Option<usize> {
        self.asked += 1;
        let id = format!("{PROBE_REQUEST_ID}-recount-{}", self.asked);
        let request =
            serde_json::json!({"id": id, "type": "list_sessions", "include_workers": true});
        let answer = ask_on(&mut self.reader, &request, timeout_ms).await?;
        session_count_of(&answer)
    }
}
#[cfg(unix)]
async fn ask_on(
    reader: &mut tokio::io::BufReader<tokio::net::UnixStream>,
    request: &Value,
    timeout_ms: u64,
) -> Option<Value> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let id = request["id"].clone();
    tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), async {
        reader
            .get_mut()
            .write_all(format!("{request}\n").as_bytes())
            .await
            .ok()?;
        loop {
            let mut line = Vec::new();
            if reader.read_until(b'\n', &mut line).await.ok()? == 0 {
                return None;
            }
            let Ok(frame) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            if frame["id"] == id && frame["success"] == true {
                return Some(frame.get("data").cloned().unwrap_or(Value::Null));
            }
        }
    })
    .await
    .ok()
    .flatten()
}
#[cfg(unix)]
fn session_count_of(reply: &Value) -> Option<usize> {
    reply.get("sessions")?.as_array().map(Vec::len)
}
/// senpi `holdSessionCount`: `None` when the host does not answer with a session list.
#[cfg(unix)]
pub async fn hold_session_count(socket_path: &str, timeout_ms: u64) -> Option<HeldSessionCount> {
    let request = serde_json::json!({"id": PROBE_REQUEST_ID, "type": "list_sessions", "include_workers": true});
    let (socket, _) = authenticated_host_socket(socket_path, &request, timeout_ms, None)
        .await
        .ok()?;
    let mut reader = tokio::io::BufReader::new(socket.into_stream().ok()?);
    let answer = ask_on(&mut reader, &request, timeout_ms).await?;
    Some(HeldSessionCount {
        sessions: session_count_of(&answer)?,
        reader,
        asked: 0,
    })
}

/// Authenticated raw request. Identity failures are typed, never mistaken for a missing endpoint.
#[cfg(unix)]
pub async fn ask_host_authenticated(
    endpoint: &str,
    request: &Value,
    timeout_ms: u64,
    agent_dir: Option<&std::path::Path>,
) -> Result<Option<Value>, crate::socket_auth::RpcIdentityError> {
    use crate::socket_auth;
    let (mut socket, info) =
        match authenticated_host_socket(endpoint, request, timeout_ms, agent_dir).await {
            Ok(connection) => connection,
            Err(error) => {
                return match error.downcast::<crate::socket_auth::RpcIdentityError>() {
                    Ok(error) => Err(*error),
                    Err(_) => Ok(None),
                };
            }
        };
    if request["type"] == "get_protocol_info" {
        return Ok(Some(info));
    }
    let answer = match socket.request(request.clone()).await {
        Ok(answer) => answer,
        Err(_) => return Ok(None),
    };
    if answer["success"] == false
        && (answer["errorCode"] == "auth_required" || answer["error"] == "auth_required")
    {
        return Err(socket_auth::auth_required_error(endpoint));
    }
    Ok(Some(answer))
}

#[cfg(unix)]
pub async fn authenticated_host_socket(
    endpoint: &str,
    request: &Value,
    timeout_ms: u64,
    agent_dir: Option<&std::path::Path>,
) -> Result<(crate::socket_client::RpcSocket, Value), Box<dyn std::error::Error + Send + Sync>> {
    use crate::{socket_auth, socket_client::RpcSocket};
    let mut socket =
        match RpcSocket::connect(endpoint, std::time::Duration::from_millis(timeout_ms)).await {
            Ok(socket) => socket,
            Err(error) => return Err(error.into()),
        };
    let mut random = [0u8; 32];
    getrandom::fill(&mut random).map_err(|error| std::io::Error::other(error.to_string()))?;
    let nonce = hex::encode(random);
    let mut command = if request["type"] == "get_protocol_info" {
        request.clone()
    } else {
        // senpi rpc-auth-client.ts `connectAuthenticatedRpcSocket` default first frame.
        let mut first = serde_json::json!({"type":"get_protocol_info","observe":true});
        if let Some(origin) = crate::host_observe_request::process_origin_host_instance() {
            first[crate::host_observe_request::ORIGIN_HOST_INSTANCE_FIELD] = origin.into();
        }
        first
    };
    command["auth"] = serde_json::json!({"client_nonce":nonce});
    let info = match socket.request(command).await {
        Ok(info) => info,
        Err(error) => return Err(error.into()),
    };
    // senpi#7055/#16235: a host that refuses the challenge before admission says so typed (senpi-task
    // `preAdmissionRefusal`): an overloaded supervisor, a busy internal hop (`host_busy`) or an unavailable host
    // keeps the `errorData.retry_after_ms` it named instead of letting this client's handshake deadline expire in
    // silence, and an auth filter's `auth_required` names the key record.
    if let Some(code) = socket_auth::pre_admission_refusal(&info) {
        return Err(Box::new(match code {
            "auth_required" => socket_auth::auth_required_error(endpoint),
            socket_auth::RPC_HOST_OVERLOADED => socket_auth::host_overloaded_error(
                endpoint,
                socket_auth::retry_after_ms(&info["errorData"]),
            ),
            socket_auth::RPC_HOST_UNAVAILABLE => socket_auth::host_unavailable_error(
                endpoint,
                info["error"].as_str().unwrap_or(code),
            ),
            _ => socket_auth::host_refusal_error(
                code,
                endpoint,
                socket_auth::retry_after_ms(&info["errorData"]),
            ),
        }));
    }
    if let Some(auth) = info.get("data").and_then(|data| data.get("auth")) {
        let launch = auth["launch_id"]
            .as_str()
            .filter(|launch| {
                uuid::Uuid::parse_str(launch)
                    .is_ok_and(|id| id.get_version_num() == 4 && id.to_string() == *launch)
            })
            .ok_or_else(|| socket_auth::RpcIdentityError {
                code: "host_identity_unproven",
                location: endpoint.into(),
                detail: "invalid launch".into(),
                retry_after_ms: None,
            })?;
        for field in ["server_nonce", "server_proof"] {
            if !auth[field].as_str().is_some_and(|value| {
                value.len() == 64
                    && value
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            }) {
                return Err(Box::new(socket_auth::RpcIdentityError {
                    code: "host_identity_unproven",
                    location: endpoint.into(),
                    detail: format!("invalid {field}"),
                    retry_after_ms: None,
                }));
            }
        }
        let root = rpc_key_root(None, agent_dir);
        if let Some(key) = socket_auth::read_key(&root, launch)? {
            socket_auth::verify_server(&key, auth, &nonce, endpoint)?;
            let proof = socket_auth::proof(
                &key,
                "senpi-rpc-client",
                launch,
                auth["server_nonce"].as_str().unwrap_or_default(),
                &nonce,
            );
            let answer = match socket
                .request(
                    serde_json::json!({"type":"authenticate","client_proof":hex::encode(proof)}),
                )
                .await
            {
                Ok(answer) => answer,
                Err(error) => return Err(error.into()),
            };
            if answer["success"] != true {
                return Err(Box::new(socket_auth::RpcIdentityError {
                    code: "auth_failed",
                    location: endpoint.into(),
                    detail: "client proof refused".into(),
                    retry_after_ms: None,
                }));
            }
        } else {
            // A host that challenges proves itself only through its launch's key record; without one it stays
            // unproven and is refused, never used unauthenticated (senpi#7568).
            return Err(Box::new(no_key_record_refusal(endpoint, &root, launch)));
        }
    }
    Ok((socket, info))
}
/// The refusal of a host that challenged under a launch with no key record under `root` (senpi#7568): it names the
/// record and `SENPI_RPC_KEY_ROOT`.
#[cfg(unix)]
fn no_key_record_refusal(
    endpoint: &str,
    root: &std::path::Path,
    launch: &str,
) -> crate::socket_auth::RpcIdentityError {
    crate::socket_auth::RpcIdentityError {
        code: "host_identity_unproven",
        location: endpoint.into(),
        detail: format!(
            "no key record {}; set SENPI_RPC_KEY_ROOT to the host's agent dir",
            root.join("rpc").join("keys").join(launch).display()
        ),
        retry_after_ms: None,
    }
}
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    #[test]
    fn reply_matches_id_and_success() {
        assert!(read_answer(r#"{"id":"other","success":true}"#).is_none());
        assert!(read_answer(r#"{"id":"ensure-host-probe","success":false}"#).is_none());
        assert_eq!(
            read_answer(r#"{"id":"ensure-host-probe","success":true,"data":null}"#),
            Some(serde_json::json!({}))
        );
    }
    #[tokio::test]
    async fn an_answer_split_inside_a_character_is_read_whole() {
        use tokio::io::AsyncReadExt;
        let reply = "{\"type\":\"agent_start\"}\n{\"id\":\"ensure-host-probe\",\"success\":true,\"data\":{\"name\":\"한글\"}}\n";
        let inside = reply.find('글').expect("character") + 1;
        let (first, second) = reply.as_bytes().split_at(inside);
        // A chained reader ends its first read at the end of the first part.
        let mut stream = first.chain(second);
        assert_eq!(
            read_probe_answer(&mut stream).await,
            Some(serde_json::json!({"name": "한글"}))
        );
        let mut cut_off = first;
        assert_eq!(read_probe_answer(&mut cut_off).await, None);
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn actual_socket_ignores_broadcast_and_unrelated_reply() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("probe.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let serve = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio::io::BufReader::new(socket);
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            let response = serde_json::json!({"id":request["id"],"success":true,"data":{}});
            socket
                .get_mut()
                .write_all(format!("{response}\n").as_bytes())
                .await
                .unwrap();
            line.clear();
            socket.read_line(&mut line).await.unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["id"], PROBE_REQUEST_ID);
            socket.get_mut().write_all(b"{\"type\":\"agent_start\"}\n{\"id\":\"other\",\"success\":true}\n{\"id\":\"ensure-host-probe\",\"success\":true,\"data\":{\"sessions\":[{},{}]}}\n").await.unwrap();
        });
        assert_eq!(
            probe_session_count(path.to_str().unwrap(), 1000).await,
            Some(2)
        );
        serve.await.unwrap();
    }
    /// A host that challenges every connection under one launch and counts what it is sent after the challenge.
    #[cfg(unix)]
    pub(crate) fn challenging_host(
        listener: tokio::net::UnixListener,
        launch: &'static str,
    ) -> (
        tokio::task::JoinHandle<()>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let after = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = after.clone();
        let serve = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let counted = counted.clone();
                tokio::spawn(async move {
                    let mut socket = tokio::io::BufReader::new(socket);
                    let mut line = String::new();
                    if socket.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let request: Value = serde_json::from_str(&line).unwrap_or_default();
                    let hex = "ab".repeat(32);
                    let answer = serde_json::json!({"id":request["id"],"type":"response","command":"get_protocol_info","success":true,"data":{"protocolVersion":1,"serverVersion":"test","capabilities":[],"auth":{"launch_id":launch,"server_nonce":hex,"server_proof":hex}}});
                    if socket
                        .get_mut()
                        .write_all(format!("{answer}\n").as_bytes())
                        .await
                        .is_err()
                    {
                        return;
                    }
                    line.clear();
                    while socket.read_line(&mut line).await.unwrap_or(0) != 0 {
                        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        line.clear();
                    }
                });
            }
        });
        (serve, after)
    }
    #[cfg(unix)]
    pub(crate) const CHALLENGE_LAUNCH: &str = "0b0d3f4e-5a6b-4c7d-8e9f-0a1b2c3d4e5f";

    /// omo 956dd7cd51 (`socket-auth-refusal.test.ts`): a challenge answered `host_busy` (a busy internal hop) is a
    /// pre-admission refusal, not an identity failure, and keeps the `errorData.retry_after_ms` it named.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_busy_internal_hop_refuses_the_challenge_with_its_retry_delay() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("busy.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let serve = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio::io::BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            let answer = serde_json::json!({"id":request["id"],"type":"response","command":"get_protocol_info","success":false,"error":"host_busy: internal connection busy","errorCode":"host_busy","errorData":{"reason":"internal_connection_busy","retry_after_ms":250}});
            socket
                .get_mut()
                .write_all(format!("{answer}\n").as_bytes())
                .await
                .unwrap();
        });
        let refused = match authenticated_host_socket(
            path.to_str().unwrap(),
            &serde_json::json!({"type":"list_sessions"}),
            2_000,
            None,
        )
        .await
        {
            Ok(_) => panic!("expected a refusal"),
            Err(error) => error,
        };
        let refusal = refused
            .downcast::<crate::socket_auth::RpcIdentityError>()
            .expect("typed refusal");
        assert_eq!(refusal.code, "host_busy");
        assert_eq!(refusal.retry_after_ms, Some(250));
        serve.await.unwrap();
    }

    /// senpi#7568: a host that challenges under a launch with no key record under the key root is refused
    /// `host_identity_unproven`, naming the record and `SENPI_RPC_KEY_ROOT`; nothing is sent after the challenge.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_challenge_without_a_key_record_is_refused_as_unproven() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("h.sock");
        let (serve, after) = challenging_host(
            tokio::net::UnixListener::bind(&path).unwrap(),
            CHALLENGE_LAUNCH,
        );
        let root = temp.path().join("keys-root");
        let refused = with_rpc_key_root(
            root.clone(),
            ask_host_authenticated(
                path.to_str().unwrap(),
                &serde_json::json!({"type":"list_sessions"}),
                2_000,
                None,
            ),
        )
        .await
        .expect_err("refused");
        assert_eq!(refused.code, "host_identity_unproven");
        let record = root.join("rpc").join("keys").join(CHALLENGE_LAUNCH);
        assert!(refused.detail.contains(&record.display().to_string()));
        assert!(refused.detail.contains("SENPI_RPC_KEY_ROOT"));
        let probed = with_rpc_key_root(
            root,
            probe_protocol_info_or_refusal(path.to_str().unwrap(), 2_000),
        )
        .await;
        assert_eq!(
            probed.map_err(|refusal| refusal.code),
            Err("host_identity_unproven")
        );
        serve.abort();
        assert_eq!(after.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    fn env_of(entries: &[(&str, &str)]) -> HashMap<String, String> {
        entries
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }
    #[test]
    fn key_root_follows_the_agent_dir_and_root_of_this_product() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = |name: &str| temp.path().join(name).to_string_lossy().into_owned();
        let (own, legacy, root) = (path("own"), path("legacy"), path("root"));
        let mut env = env_of(&[
            ("SENPI_CODING_AGENT_DIR", legacy.as_str()),
            ("MAHO_CODING_AGENT_DIR", own.as_str()),
        ]);
        assert_eq!(
            rpc_key_root_with(None, &env, None),
            std::path::Path::new(&own)
        );
        env.insert("MAHO_RPC_KEY_ROOT".to_owned(), root.clone());
        assert_eq!(
            rpc_key_root_with(None, &env, None),
            std::path::Path::new(&root)
        );
    }
    /// The agent dir variables of the earlier names still name their own folder, and without any of
    /// them the key root is the agent dir this product uses.
    #[test]
    fn key_root_keeps_the_legacy_agent_dirs_and_the_default_folder() {
        let temp = tempfile::tempdir().expect("tempdir");
        let own = temp.path().join("own").to_string_lossy().into_owned();
        for name in ["OMO_CODING_AGENT_DIR", "PI_CODING_AGENT_DIR"] {
            let env = env_of(&[(name, own.as_str())]);
            assert_eq!(
                rpc_key_root_with(None, &env, None),
                std::path::Path::new(&own),
                "{name}"
            );
        }
        let home = temp.path().join("home").to_string_lossy().into_owned();
        let env = env_of(&[("HOME", home.as_str()), ("USERPROFILE", home.as_str())]);
        assert_eq!(
            rpc_key_root_with(None, &env, None),
            std::path::Path::new(&home)
                .join(maho_core::config::config_dir_name())
                .join("agent")
        );
    }
    #[tokio::test]
    async fn key_root_prefers_explicit_then_scope_then_env_then_default() {
        use std::path::Path;
        let root_env = |value: &str| env_of(&[("SENPI_RPC_KEY_ROOT", value)]);
        assert_eq!(
            rpc_key_root_with(
                Some(Path::new("/flag")),
                &root_env("/env"),
                Some(Path::new("/d"))
            ),
            Path::new("/flag")
        );
        assert_eq!(
            rpc_key_root_with(None, &root_env("/env"), Some(Path::new("/d"))),
            Path::new("/env")
        );
        assert_eq!(
            rpc_key_root_with(None, &root_env(" "), Some(Path::new("/d"))),
            Path::new("/d")
        );
        let scoped = with_rpc_key_root("/scope".into(), async {
            tokio::task::yield_now().await;
            (
                rpc_key_root_with(None, &root_env("/env"), None),
                rpc_key_root_with(Some(Path::new("/client")), &root_env("/env"), None),
            )
        })
        .await;
        assert_eq!(scoped.0, Path::new("/scope"));
        assert_eq!(scoped.1, Path::new("/client"));
        // Separate roots across concurrent operations.
        let (a, b) = tokio::join!(
            with_rpc_key_root("/root-a".into(), async {
                tokio::task::yield_now().await;
                rpc_key_root_with(None, &HashMap::new(), None)
            }),
            with_rpc_key_root("/root-b".into(), async {
                tokio::task::yield_now().await;
                rpc_key_root_with(None, &HashMap::new(), None)
            })
        );
        assert_eq!(
            (a.as_path(), b.as_path()),
            (Path::new("/root-a"), Path::new("/root-b"))
        );
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn a_held_session_count_recounts_over_the_same_connection() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("count.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let serve = tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio::io::BufReader::new(socket);
            let mut sessions = 2;
            loop {
                let mut line = String::new();
                if socket.read_line(&mut line).await.unwrap() == 0 {
                    return;
                }
                let request: Value = serde_json::from_str(&line).unwrap();
                let data = if request["type"] == "get_protocol_info" {
                    serde_json::json!({})
                } else {
                    let listed =
                        serde_json::json!({"sessions": vec![serde_json::json!({}); sessions]});
                    sessions = 0;
                    listed
                };
                let response = serde_json::json!({"id":request["id"],"success":true,"data":data});
                socket
                    .get_mut()
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        let mut held = hold_session_count(path.to_str().unwrap(), 1000)
            .await
            .expect("held");
        assert_eq!(held.sessions, 2);
        // The path is gone; the held connection still reaches the counted host.
        std::fs::remove_file(&path).unwrap();
        assert_eq!(held.recount(1000).await, Some(0));
        drop(held);
        serve.await.unwrap();
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn absent_endpoint_is_not_reachable() {
        let temp = tempfile::tempdir().unwrap();
        assert!(!probe_socket_reachable(temp.path().join("missing").to_str().unwrap(), 1000).await);
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn a_live_listener_accepts() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("h.sock");
        let _listener = tokio::net::UnixListener::bind(&path).unwrap();
        assert_eq!(
            probe_socket(path.to_str().unwrap(), 2_000).await,
            SocketProbe::Accepts
        );
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn a_socket_whose_host_died_and_a_missing_path_are_refused() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("h.sock");
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        assert!(path.exists(), "the dead host left its socket entry behind");
        assert_eq!(
            probe_socket(path.to_str().unwrap(), 2_000).await,
            SocketProbe::Refused
        );
        let missing = temp.path().join("h.sock.missing");
        assert_eq!(
            probe_socket(missing.to_str().unwrap(), 2_000).await,
            SocketProbe::Refused
        );
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn a_socket_this_user_may_not_open_is_unknown_with_the_reason() {
        use std::os::unix::fs::PermissionsExt;
        if rustix::process::getuid().is_root() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("h.sock");
        let _listener = tokio::net::UnixListener::bind(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        match probe_socket(path.to_str().unwrap(), 2_000).await {
            SocketProbe::Unknown { reason } => assert!(!reason.is_empty()),
            other => panic!("a denied socket is neither accepts nor refused, got {other:?}"),
        }
    }

    /// omo#16510: a host whose admission refuses `get_protocol_info` with `host_unavailable` answers a typed
    /// `RpcIdentityError` with code `host_unavailable` so the thread surface translates it to `device_unavailable`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_host_unavailable_handshake_refusal_is_returned_typed() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("h.sock");
        let listener = tokio::net::UnixListener::bind(&path).expect("bind");
        let serve = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.expect("accept");
            let mut socket = tokio::io::BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).await.expect("read");
            let request: Value = serde_json::from_str(&line).expect("json");
            let reply = serde_json::json!({
                "id": request["id"],
                "type": "response",
                "command": request["type"],
                "success": false,
                "error": "host_unavailable: draining",
                "errorCode": "host_unavailable",
            });
            socket
                .get_mut()
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .expect("write");
        });
        let refused = ask_host_authenticated(
            path.to_str().expect("utf8 path"),
            &serde_json::json!({ "type": "list_sessions" }),
            2_000,
            None,
        )
        .await
        .expect_err("host_unavailable refusal");
        assert_eq!(refused.code, crate::socket_auth::RPC_HOST_UNAVAILABLE);
        assert_eq!(refused.detail, "draining");
        serve.await.expect("serve");
    }
}
