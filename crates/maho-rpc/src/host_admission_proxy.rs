//! The supervisor's per-client byte proxy with admission (senpi `host-admission-proxy.ts`). Requests are
//! size-bounded; each direction awaits downstream backpressure. Opens remain concurrent with control commands. Stop
//! refuses every pending open, while other commands keep their wire order and child-owned semantics.
//!
//! senpi passes the public filter as `auth` (every reply through `auth.response()`, reads from `auth.input`, no
//! batched fast path). Here a public client arrives already wrapped by `rpc_public_auth::public_rpc_stream`, whose
//! reads are the released frames and whose writes pass `response()`, so the same contract holds for any `client`.
use crate::host_admission::{
    HopFailure, HostAdmission, host_busy_response, host_stopping_response,
    host_unavailable_response,
};
use crate::jsonl::{JsonlLineReader, LineRecord, MAX_RPC_LINE_CHARACTERS, serialize_json_line};
use serde_json::{Map, Value, json};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

#[derive(Default)]
struct Admitted {
    pending: Vec<Value>,
    refused: Vec<Value>,
    protocols: usize,
}
impl Admitted {
    fn quiet(&self) -> bool {
        self.pending.is_empty() && self.protocols == 0 && self.refused.is_empty()
    }
}

fn record(line: &[u8]) -> Option<Map<String, Value>> {
    serde_json::from_slice::<Value>(line)
        .ok()
        .and_then(|value| match value {
            Value::Object(map) => Some(map),
            _ => None,
        })
}

/// The command a reply names: the request's `type`, or `parse` when it has none.
fn command_of(kind: Option<&Value>) -> String {
    kind.map(|kind| {
        kind.as_str()
            .map_or_else(|| kind.to_string(), str::to_owned)
    })
    .unwrap_or_else(|| "parse".into())
}

fn line_of(value: &Value) -> Vec<u8> {
    serialize_json_line(value)
        .unwrap_or_else(|_| format!("{value}\n"))
        .into_bytes()
}

type Writer<C> = Arc<tokio::sync::Mutex<tokio::io::WriteHalf<C>>>;

async fn reply<C: AsyncWrite>(client: &Writer<C>, bytes: &[u8]) -> std::io::Result<()> {
    let mut client = client.lock().await;
    client.write_all(bytes).await?;
    client.flush().await
}

/// Only lifecycle responses are decoded; histories and deltas stay byte slices.
fn filter_replies(batch: &[u8], state: &Mutex<Admitted>, admission: &HostAdmission) -> Vec<u8> {
    let mut admitted = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if admitted.quiet() {
        return batch.to_vec();
    }
    let mut output = Vec::with_capacity(batch.len());
    for line in batch.split_inclusive(|byte| *byte == b'\n') {
        let text = String::from_utf8_lossy(line);
        let response =
            if text.contains("\"open_session\"") || text.contains("\"get_protocol_info\"") {
                record(line)
            } else {
                None
            };
        let is_response = |command: &str| {
            response.as_ref().is_some_and(|response| {
                response.get("type") == Some(&json!("response"))
                    && response.get("command") == Some(&json!(command))
            })
        };
        if is_response("open_session") {
            let id = response
                .as_ref()
                .and_then(|response| response.get("id"))
                .cloned()
                .unwrap_or(Value::Null);
            if admitted.refused.contains(&id) {
                continue;
            }
            if let Some(index) = admitted.pending.iter().position(|pending| *pending == id) {
                admitted.pending.remove(index);
            }
        }
        if is_response("get_protocol_info") {
            admitted.protocols = admitted.protocols.saturating_sub(1);
            if let Some(mut response) = response
                .clone()
                .filter(|response| response.get("success") == Some(&Value::Bool(true)))
            {
                if let Some(Value::Object(data)) = response.get("data") {
                    admission.observe(data.clone());
                }
                response.insert("data".into(), Value::Object(admission.protocol()));
                output.extend(line_of(&Value::Object(response)));
                continue;
            }
        }
        output.extend_from_slice(line);
    }
    output
}

/// How long the proxy keeps a client whose FIN it forwarded, waiting for the host side to end (senpi
/// `PROXY_CLIENT_END_GRACE_MS`, senpi#7354). Longer than the host's own bound on its last replies
/// (`multi_session_host::PEER_END_REPLY_GRACE_MS`, 30 s), so a working host always ends first.
pub const PROXY_CLIENT_END_GRACE_MS: u64 = 35_000;

/// senpi `proxyWithAdmission`. Returns when the internal side ends (or, without one, when the client does), or as
/// soon as either side fails outside a stop.
pub async fn proxy_with_admission<C, I>(
    client: C,
    internal: Option<I>,
    admission: Arc<HostAdmission>,
) where
    C: AsyncRead + AsyncWrite + Send + 'static,
    I: AsyncRead + AsyncWrite + Send + 'static,
{
    proxy_frames(client, internal, admission, true, None).await;
}

/// senpi `proxyWithAdmission(..., hopFailure)` (senpi#7388, senpi#7168): a client whose hop to the host could not be set
/// up. Every request is answered `host_unavailable` naming `detail`, or `host_busy` with the host's `retry_after_ms`
/// when the host answered it is busy (a stopping host still answers as stopping), instead of a bare reset; returns when
/// the client ends.
pub async fn proxy_with_hop_failure<C>(
    client: C,
    admission: Arc<HostAdmission>,
    hop_failure: HopFailure,
) where
    C: AsyncRead + AsyncWrite + Send + 'static,
{
    proxy_frames::<C, tokio::io::DuplexStream>(client, None, admission, true, Some(hop_failure))
        .await;
}

#[cfg(windows)]
pub(crate) async fn proxy_named_pipe(
    client: tokio::net::windows::named_pipe::NamedPipeServer,
    internal: Option<tokio::net::windows::named_pipe::NamedPipeClient>,
    admission: Arc<HostAdmission>,
) {
    proxy_frames(client, internal, admission, false, None).await;
}

async fn proxy_frames<C, I>(
    client: C,
    internal: Option<I>,
    admission: Arc<HostAdmission>,
    half_close: bool,
    hop_failure: Option<HopFailure>,
) where
    C: AsyncRead + AsyncWrite + Send + 'static,
    I: AsyncRead + AsyncWrite + Send + 'static,
{
    let (mut client_read, client_write) = tokio::io::split(client);
    let client_write: Writer<C> = Arc::new(tokio::sync::Mutex::new(client_write));
    let state = Arc::new(Mutex::new(Admitted::default()));
    let (mut internal_read, internal_write) = match internal {
        Some(internal) => {
            let (read, write) = tokio::io::split(internal);
            (Some(read), Some(write))
        }
        None => (None, None),
    };
    let has_internal = internal_write.is_some();
    let mut internal_write = internal_write;

    let requests = {
        let client = client_write.clone();
        let state = state.clone();
        let admission = admission.clone();
        async move {
            let mut lines =
                JsonlLineReader::new(MAX_RPC_LINE_CHARACTERS).map_err(std::io::Error::other)?;
            let mut chunk = vec![0u8; 16 * 1024];
            loop {
                let count = client_read.read(&mut chunk).await?;
                let records = if count == 0 {
                    lines.finish()
                } else {
                    lines.push(&chunk[..count])
                };
                let had_records = !records.is_empty();
                for entry in records {
                    let line = match entry {
                        LineRecord::Oversized => {
                            reply(&client, &line_of(&json!({"type":"response","command":"parse","success":false,"error":format!("RPC input line exceeds {MAX_RPC_LINE_CHARACTERS} characters.")}))).await?;
                            continue;
                        }
                        LineRecord::Line(line) => line,
                    };
                    let request = record(line.as_bytes());
                    let kind = request.as_ref().and_then(|request| request.get("type"));
                    let id = request.as_ref().and_then(|request| request.get("id"));
                    if admission.stopping() && kind == Some(&json!("get_protocol_info")) {
                        let mut response = Map::new();
                        response.insert("id".into(), id.cloned().unwrap_or(Value::Null));
                        response.insert("type".into(), "response".into());
                        response.insert("command".into(), "get_protocol_info".into());
                        response.insert("success".into(), true.into());
                        response.insert("data".into(), Value::Object(admission.protocol()));
                        reply(&client, &line_of(&Value::Object(response))).await?;
                    } else if admission.stopping()
                        && (kind == Some(&json!("open_session")) || internal_write.is_none())
                    {
                        // Stopping is judged first, hop failure second (senpi#7388 review): a client that connects
                        // as admission stops gets `host_stopping`, never `host_unavailable` for a host that is
                        // deliberately ending.
                        let command = kind
                            .map(|kind| {
                                kind.as_str()
                                    .map_or_else(|| kind.to_string(), str::to_owned)
                            })
                            .unwrap_or_else(|| "parse".into());
                        reply(
                            &client,
                            &line_of(&host_stopping_response(id, &command, &admission)),
                        )
                        .await?;
                    } else if let Some(failure) =
                        hop_failure.as_ref().filter(|_| internal_write.is_none())
                    {
                        let command = command_of(kind);
                        let refusal = match failure.retry_after_ms {
                            Some(retry_after_ms) => {
                                host_busy_response(id, &command, &failure.detail, retry_after_ms)
                            }
                            None => host_unavailable_response(id, &command, &failure.detail),
                        };
                        reply(&client, &line_of(&refusal)).await?;
                    } else if let Some(internal) = internal_write.as_mut() {
                        // Record admission before writing: a child response can arrive immediately.
                        {
                            let mut admitted = state
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if kind == Some(&json!("open_session")) {
                                admitted.pending.push(id.cloned().unwrap_or(Value::Null));
                            }
                            if kind == Some(&json!("get_protocol_info")) {
                                admitted.protocols += 1;
                            }
                        }
                        internal.write_all(format!("{line}\n").as_bytes()).await?;
                        internal.flush().await?;
                    }
                }
                // A client whose hop failed can never reach the host: everything it sent was answered above, so its
                // connection ends here and leaves the supervisor's occupancy count with it (senpi#7425).
                if had_records && hop_failure.is_some() && internal_write.is_none() {
                    return Ok::<(), std::io::Error>(());
                }
                if count == 0 {
                    if let Some(internal) = internal_write.as_mut() {
                        let _ = internal.shutdown().await;
                    }
                    return Ok::<(), std::io::Error>(());
                }
            }
        }
    };

    let (refusals_done, mut refusals_wait) = tokio::sync::watch::channel(true);
    let stop_listener = {
        let client = client_write.clone();
        let state = state.clone();
        let admission = admission.clone();
        let mut stopped = admission.on_stop();
        async move {
            if stopped.wait_for(|stopped| *stopped).await.is_err() {
                return std::future::pending::<std::io::Result<()>>().await;
            }
            refusals_done.send_replace(false);
            let done = admission.track_reply();
            let ids: Vec<Value> = {
                let mut admitted = state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let ids = std::mem::take(&mut admitted.pending);
                admitted.refused.extend(ids.iter().cloned());
                ids
            };
            let mut result = Ok(());
            for id in ids {
                result = reply(
                    &client,
                    &line_of(&host_stopping_response(
                        Some(&id),
                        "open_session",
                        &admission,
                    )),
                )
                .await;
                if result.is_err() {
                    break;
                }
            }
            // Child exit can precede the last hop read (senpi#8634): with a hop, `done` is held until this proxy
            // ends, so `admission.flush` (under its existing deadline) also joins the forwarding of the child's
            // final records before shutdown destroys the public clients.
            if !has_internal {
                let _ = done.send(());
            }
            refusals_done.send_replace(true);
            result?;
            std::future::pending::<std::io::Result<()>>().await
        }
    };

    let responses = {
        let client = client_write.clone();
        let state = state.clone();
        let admission = admission.clone();
        async move {
            let Some(source) = internal_read.as_mut() else {
                return std::future::pending::<std::io::Result<()>>().await;
            };
            // Keep complete records together so local refusals cannot split a streaming delta.
            let mut fragments: Vec<u8> = Vec::new();
            let mut chunk = vec![0u8; 64 * 1024];
            loop {
                let count = source.read(&mut chunk).await?;
                if count == 0 {
                    break;
                }
                let chunk = &chunk[..count];
                let Some(newline) = chunk.iter().rposition(|byte| *byte == b'\n') else {
                    fragments.extend_from_slice(chunk);
                    continue;
                };
                fragments.extend_from_slice(&chunk[..=newline]);
                let batch = std::mem::take(&mut fragments);
                reply(&client, &filter_replies(&batch, &state, &admission)).await?;
                fragments.extend_from_slice(&chunk[newline + 1..]);
            }
            if !fragments.is_empty() {
                reply(&client, &filter_replies(&fragments, &state, &admission)).await?;
            }
            let _ = refusals_wait.wait_for(|done| *done).await;
            let _ = client.lock().await.shutdown().await;
            Ok(())
        }
    };

    tokio::pin!(requests);
    tokio::pin!(responses);
    tokio::pin!(stop_listener);
    let mut requests_done = false;
    // Armed at the client's FIN: a host side that never ends after it is cut here (senpi#7354).
    let cut = tokio::time::sleep(std::time::Duration::MAX);
    tokio::pin!(cut);
    loop {
        tokio::select! {
            result = &mut requests, if !requests_done => {
                requests_done = true;
                // The client is gone: its hop goes with it (senpi `client.once("close")`).
                if result.is_err() || !has_internal || !half_close { return; }
                cut.as_mut().reset(tokio::time::Instant::now() + std::time::Duration::from_millis(PROXY_CLIENT_END_GRACE_MS));
            }
            () = &mut cut, if requests_done => return,
            result = &mut responses => {
                let _ = result;
                return;
            }
            result = &mut stop_listener => {
                if result.is_err() { return; }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn admission() -> Arc<HostAdmission> {
        Arc::new(HostAdmission::new(
            json!({"protocolVersion":1,"serverVersion":"test","capabilities":[],"instanceId":"i"})
                .as_object()
                .cloned()
                .unwrap_or_default(),
        ))
    }

    async fn read_line(stream: &mut tokio::io::DuplexStream) -> Value {
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        while stream.read_exact(&mut byte).await.is_ok() && byte[0] != b'\n' {
            line.push(byte[0]);
        }
        serde_json::from_slice(&line).expect("json line")
    }

    #[tokio::test]
    async fn stop_refuses_pending_opens_and_drops_their_late_child_replies() {
        let (mut client, proxied) = tokio::io::duplex(4096);
        let (internal, mut child) = tokio::io::duplex(4096);
        let admission = admission();
        let proxy = tokio::spawn(proxy_with_admission(
            proxied,
            Some(internal),
            admission.clone(),
        ));
        client
            .write_all(b"{\"id\":\"o\",\"type\":\"open_session\"}\n")
            .await
            .expect("w");
        let forwarded = read_line(&mut child).await;
        assert_eq!(forwarded["type"], "open_session");
        admission.stop();
        let refused = read_line(&mut client).await;
        assert_eq!(refused["errorCode"], "host_stopping");
        assert_eq!(refused["id"], "o");
        child
            .write_all(b"{\"id\":\"o\",\"type\":\"response\",\"command\":\"open_session\",\"success\":true}\n{\"type\":\"event\"}\n")
            .await
            .expect("w");
        assert_eq!(read_line(&mut client).await, json!({"type":"event"}));
        drop(child);
        proxy.await.expect("proxy");
    }

    #[tokio::test]
    async fn protocol_replies_carry_the_admission_lifecycle() {
        let (mut client, proxied) = tokio::io::duplex(4096);
        let (internal, mut child) = tokio::io::duplex(4096);
        let proxy = tokio::spawn(proxy_with_admission(proxied, Some(internal), admission()));
        client
            .write_all(b"{\"id\":\"p\",\"type\":\"get_protocol_info\"}\n")
            .await
            .expect("w");
        read_line(&mut child).await;
        child
            .write_all(b"{\"id\":\"p\",\"type\":\"response\",\"command\":\"get_protocol_info\",\"success\":true,\"data\":{\"instanceId\":\"child\"}}\n")
            .await
            .expect("w");
        let reply = read_line(&mut client).await;
        assert_eq!(
            reply["data"],
            json!({"instanceId":"child","lifecycle":"ready"})
        );
        drop(child);
        proxy.await.expect("proxy");
    }

    #[tokio::test]
    async fn a_full_close_proxy_ends_when_only_the_client_leaves() {
        let (client, proxied) = tokio::io::duplex(4096);
        let (internal, mut child) = tokio::io::duplex(4096);
        let proxy = tokio::spawn(proxy_frames(
            proxied,
            Some(internal),
            admission(),
            false,
            None,
        ));
        drop(client);
        tokio::time::timeout(std::time::Duration::from_secs(10), proxy)
            .await
            .expect("proxy ends without the hop closing")
            .expect("proxy");
        let mut rest = Vec::new();
        child.read_to_end(&mut rest).await.expect("hop closed");
        assert!(rest.is_empty());
    }

    #[tokio::test]
    async fn a_half_close_proxy_outlives_its_client_until_the_hop_ends() {
        let (client, proxied) = tokio::io::duplex(4096);
        let (internal, mut child) = tokio::io::duplex(4096);
        let proxy = tokio::spawn(proxy_frames(
            proxied,
            Some(internal),
            admission(),
            true,
            None,
        ));
        drop(client);
        let mut rest = Vec::new();
        child.read_to_end(&mut rest).await.expect("half closed");
        assert!(rest.is_empty());
        assert!(!proxy.is_finished());
        drop(child);
        proxy.await.expect("proxy");
    }

    #[tokio::test]
    async fn a_stopping_proxy_without_a_hop_answers_locally() {
        let (mut client, proxied) = tokio::io::duplex(4096);
        let admission = admission();
        admission.stop();
        let proxy = tokio::spawn(proxy_with_admission::<_, tokio::io::DuplexStream>(
            proxied, None, admission,
        ));
        client
            .write_all(b"{\"id\":\"p\",\"type\":\"get_protocol_info\"}\n{\"id\":\"l\",\"type\":\"list_sessions\"}\n")
            .await
            .expect("w");
        assert_eq!(
            read_line(&mut client).await["data"]["lifecycle"],
            "stopping"
        );
        let refused = read_line(&mut client).await;
        assert_eq!(
            (refused["command"].clone(), refused["errorCode"].clone()),
            (json!("list_sessions"), json!("host_stopping"))
        );
        drop(client);
        proxy.await.expect("proxy");
    }

    /// rpc-public-proxy-hop.test.ts (senpi#7354): the client's FIN is forwarded to the host, a reply the host sends
    /// after it still reaches the client, and a host side that never ends is cut at `PROXY_CLIENT_END_GRACE_MS`.
    #[tokio::test(start_paused = true)]
    async fn a_client_fin_waits_for_the_host_side_and_is_cut_at_the_grace() {
        let (mut client, proxied) = tokio::io::duplex(4096);
        let (mut host, hop) = tokio::io::duplex(4096);
        let proxy = tokio::spawn(proxy_with_admission(proxied, Some(hop), admission()));
        client
            .write_all(b"{\"id\":\"r\",\"type\":\"list_sessions\"}\n")
            .await
            .expect("w");
        client.shutdown().await.expect("fin");
        // The host sees the request, then the forwarded FIN, and answers only after it.
        let mut forwarded = Vec::new();
        host.read_to_end(&mut forwarded)
            .await
            .expect("forwarded fin");
        assert!(String::from_utf8_lossy(&forwarded).contains("\"id\":\"r\""));
        host.write_all(b"{\"type\":\"response\",\"id\":\"r\",\"command\":\"list_sessions\",\"success\":true}\n")
            .await
            .expect("reply");
        assert_eq!(read_line(&mut client).await["id"], "r");
        // The host side never ends: the proxy cuts the client at its grace.
        let fin_at = tokio::time::Instant::now();
        let mut rest = Vec::new();
        client.read_to_end(&mut rest).await.expect("cut");
        assert!(fin_at.elapsed() >= std::time::Duration::from_millis(PROXY_CLIENT_END_GRACE_MS));
        proxy.await.expect("proxy");
        drop(host);
    }

    // senpi#7388 review: a stopping host answers as stopping even when the hop also failed - `host_stopping`, never
    // `host_unavailable`, for a client that connects as admission stops.
    #[tokio::test]
    async fn a_stopping_host_answers_stopping_even_when_the_hop_failed() {
        let (mut client, proxied) = tokio::io::duplex(4096);
        let admission = admission();
        admission.stop();
        let proxy = tokio::spawn(proxy_with_hop_failure(
            proxied,
            admission,
            HopFailure {
                detail: "connection refused".into(),
                retry_after_ms: None,
            },
        ));
        client
            .write_all(b"{\"id\":\"o\",\"type\":\"open_session\"}\n{\"id\":\"l\",\"type\":\"list_sessions\"}\n")
            .await
            .expect("w");
        let open = read_line(&mut client).await;
        assert_eq!(
            (open["command"].clone(), open["errorCode"].clone()),
            (json!("open_session"), json!("host_stopping"))
        );
        let list = read_line(&mut client).await;
        assert_eq!(
            (list["command"].clone(), list["errorCode"].clone()),
            (json!("list_sessions"), json!("host_stopping"))
        );
        drop(client);
        proxy.await.expect("proxy");
    }

    // senpi#7388: without a stop, a failed hop answers every request `host_unavailable` naming the cause.
    #[tokio::test]
    async fn a_failed_hop_without_a_stop_answers_host_unavailable() {
        let (mut client, proxied) = tokio::io::duplex(4096);
        let proxy = tokio::spawn(proxy_with_hop_failure(
            proxied,
            admission(),
            HopFailure {
                detail: "connection refused".into(),
                retry_after_ms: None,
            },
        ));
        client
            .write_all(b"{\"id\":\"o\",\"type\":\"open_session\"}\n")
            .await
            .expect("w");
        let refused = read_line(&mut client).await;
        assert_eq!(refused["errorCode"], "host_unavailable");
        assert_eq!(refused["error"], "host_unavailable: connection refused");
        assert_eq!(
            refused["errorData"],
            json!({"reason": "internal_connection_failed", "detail": "connection refused"})
        );
        drop(client);
        proxy.await.expect("proxy");
    }

    // senpi#7168: a hop the host answered busy is retryable, so every request the client sent is answered with the
    // host's delay, and the connection then ends without waiting for the client (senpi#7425).
    #[tokio::test]
    async fn a_busy_hop_answers_every_request_with_the_retry_delay_then_ends() {
        let (mut client, proxied) = tokio::io::duplex(4096);
        let proxy = tokio::spawn(proxy_with_hop_failure(
            proxied,
            admission(),
            HopFailure {
                detail: "busy before auth".into(),
                retry_after_ms: Some(2_000),
            },
        ));
        client
            .write_all(b"{\"id\":\"o\",\"type\":\"open_session\"}\n{\"id\":\"l\",\"type\":\"list_sessions\"}\n")
            .await
            .expect("w");
        for (id, command) in [("o", "open_session"), ("l", "list_sessions")] {
            let refused = read_line(&mut client).await;
            assert_eq!(refused["id"], id);
            assert_eq!(refused["command"], command);
            assert_eq!(refused["success"], false);
            assert_eq!(refused["errorCode"], "host_busy");
            assert_eq!(
                refused["errorData"],
                json!({"reason": "internal_connection_busy", "detail": "busy before auth", "retry_after_ms": 2_000})
            );
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), proxy)
            .await
            .expect("the proxy ends while its client stays connected")
            .expect("proxy");
        let mut rest = Vec::new();
        client.read_to_end(&mut rest).await.expect("eof");
        assert!(rest.is_empty());
    }
}
