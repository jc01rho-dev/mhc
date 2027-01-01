#[derive(Debug, thiserror::Error)]
pub enum RpcModeOutputError {
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Event(#[from] crate::json_event::JsonEventError),
}
pub fn linearize_output(chunk: &str) -> Result<String, RpcModeOutputError> {
    let mut output = String::new();
    for line in chunk.split('\n').filter(|line| !line.is_empty()) {
        let value: serde_json::Value = serde_json::from_str(line)?;
        let value = crate::json_event::to_json_event(&value)?;
        output.push_str(&crate::jsonl::serialize_json_line(&value)?);
    }
    Ok(output)
}
/// The exit code the stdio host ends with once a stream event cannot be projected (senpi#7658).
const INVALID_STREAM_EVENT_EXIT_CODE: i32 = 1;
/// Writes one stream event. An event its JSON projection rejects is answered in its place with an
/// `invalid_stream_event` prompt failure instead of escaping the event flush, and the host must then end:
/// `Some(exit code)` (senpi `createRpcStdoutSink`).
async fn write_event(
    output: &mut (impl tokio::io::AsyncWrite + Unpin),
    event: Result<serde_json::Value, serde_json::Error>,
) -> std::io::Result<Option<i32>> {
    use tokio::io::AsyncWriteExt;
    let record = event.map_err(std::io::Error::other)?;
    let (line, exit) = match crate::json_event::to_json_event(&record) {
        Ok(wire) => (crate::jsonl::serialize_json_line(&wire)?, None),
        Err(error) => {
            let mut failure = serde_json::json!({
                "type":"response","command":"prompt","success":false,
                "errorCode":"invalid_stream_event","error":error.to_string(),
            });
            if let Some(session_id) = record.get("sessionId").filter(|id| id.is_string()) {
                failure["sessionId"] = session_id.clone();
            }
            (
                crate::jsonl::serialize_json_line(&failure)?,
                Some(INVALID_STREAM_EVENT_EXIT_CODE),
            )
        }
    };
    output.write_all(line.as_bytes()).await?;
    Ok(exit)
}
async fn finish_command(
    output: &mut (impl tokio::io::AsyncWrite + Unpin),
    events: &mut tokio::sync::mpsc::UnboundedReceiver<Result<serde_json::Value, serde_json::Error>>,
    response: Result<Option<String>, serde_json::Error>,
) -> std::io::Result<Option<i32>> {
    use tokio::io::AsyncWriteExt;
    // Capture a finite prefix. Awaited writes may synchronously enqueue more events.
    let pending = events.len();
    for _ in 0..pending {
        let Ok(event) = events.try_recv() else {
            break;
        };
        // senpi `createRpcStdoutSink`: a refused event ends the host at once, so nothing is written after its
        // refusal - neither later events nor this command's response.
        if let Some(code) = write_event(output, event).await? {
            return Ok(Some(code));
        }
    }
    if let Some(response) = response? {
        output.write_all(response.as_bytes()).await?;
    }
    Ok(None)
}
async fn pump(
    handler: &crate::connection_handler::RpcConnectionHandler,
    mut input: impl tokio::io::AsyncRead + Unpin,
    output: &mut (impl tokio::io::AsyncWrite + Unpin),
    events: &mut tokio::sync::mpsc::UnboundedReceiver<Result<serde_json::Value, serde_json::Error>>,
    signal: &mut (impl std::future::Future<Output = i32> + Unpin),
) -> std::io::Result<i32> {
    use std::{future::Future, pin::Pin, task::Poll};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    type CommandFuture<'a> =
        Pin<Box<dyn Future<Output = Result<Option<String>, serde_json::Error>> + 'a>>;
    let mut commands: Vec<CommandFuture<'_>> = Vec::new();
    let mut reader = crate::jsonl::JsonlLineReader::new(crate::jsonl::MAX_RPC_LINE_CHARACTERS)
        .expect("positive line limit");
    let mut bytes = [0u8; 8192];
    let mut eof = false;
    loop {
        // Poll newly received commands before handling EOF, including a final unterminated line.
        let completed = std::future::poll_fn(|cx| {
            for (index, command) in commands.iter_mut().enumerate() {
                if let Poll::Ready(response) = command.as_mut().poll(cx) {
                    return Poll::Ready(Some((index, response)));
                }
            }
            Poll::Ready(None)
        })
        .await;
        if let Some((index, response)) = completed {
            drop(commands.remove(index));
            if let Some(code) = finish_command(output, events, response).await? {
                return Ok(code);
            }
            if handler.is_shutdown_requested() {
                return Ok(0);
            }
            continue;
        }
        // Dropping this owned future drops every pending command and the sole writer.
        if eof {
            let exit = finish_command(output, events, Ok(None)).await?;
            return Ok(exit.unwrap_or(0));
        }
        let count = tokio::select! {
            code=&mut *signal=>return Ok(code),
            event=events.recv()=>{let event=event.ok_or_else(||std::io::Error::other("RPC event channel closed while subscribed"))?;if let Some(code)=write_event(output,event).await?{return Ok(code);}continue;},
            completed=std::future::poll_fn(|cx|{
                for(index,command)in commands.iter_mut().enumerate(){if let Poll::Ready(response)=command.as_mut().poll(cx){return Poll::Ready((index,response));}}
                Poll::Pending
            }),if !commands.is_empty()=>{
                let(index,response)=completed;
                drop(commands.remove(index));
                if let Some(code)=finish_command(output,events,response).await?{return Ok(code);}
                if handler.is_shutdown_requested(){return Ok(0);}
                continue;
            },
            count=input.read(&mut bytes)=>count?,
        };
        let records = if count == 0 {
            reader.finish()
        } else {
            reader.push(&bytes[..count])
        };
        for record in records {
            match record {
                crate::jsonl::LineRecord::Line(line) => {
                    commands.push(Box::pin(
                        async move { handler.handle_input_line(&line).await },
                    ));
                }
                crate::jsonl::LineRecord::Oversized => {
                    let response = crate::jsonl::serialize_json_line(
                        &serde_json::json!({"type":"response","command":"parse","success":false,"error":format!("RPC input line exceeds {} characters.",crate::jsonl::MAX_RPC_LINE_CHARACTERS)}),
                    )?;
                    output.write_all(response.as_bytes()).await?;
                }
            }
        }
        eof = count == 0;
    }
}
/// One connection over supplied streams: the handler owns extension UI, capability-gated events
/// and the command loop; the returned code is 0 for EOF or an extension-requested shutdown, or the
/// code `signal` resolved with.
async fn serve(
    session: &maho_core::agent_session::AgentSession,
    capabilities: Vec<String>,
    tool_runtime: Option<crate::host_capabilities::ToolRuntimeKind>,
    input: impl tokio::io::AsyncRead + Unpin,
    output: &mut (impl tokio::io::AsyncWrite + Unpin),
    signal: &mut (impl std::future::Future<Output = i32> + Unpin),
) -> (
    crate::connection_handler::RpcConnectionHandler,
    std::io::Result<i32>,
) {
    let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let sender = events_tx.clone();
    let last_abort_source: crate::connection_handler::LastAbortSource = Default::default();
    let (event_session, event_abort_source) = (session.weak_accessor(), last_abort_source.clone());
    let subscription = session.subscribe(std::sync::Arc::new(move |event| {
        // `write_event` keeps only what `to_json_event` reads, so a `message_update` skips
        // serializing the cumulative `message`/`partial` snapshots it would drop.
        if let maho_ext_api::AgentSessionEvent::Agent(
            update @ maho_ext_api::AgentEvent::MessageUpdate {
                message,
                assistant_message_event,
                ..
            },
        ) = event
            && let Some(mut record) =
                crate::print_mode::stripped_message_update(message, assistant_message_event)
        {
            if let Ok(record) = &mut record
                && let Some(name) = event_session()
                    .and_then(|session| session.message_update_resolved_tool_name(update))
            {
                record["resolvedToolName"] = name.into();
            }
            let _ = sender.send(record);
            return;
        }
        let record = match event_session() {
            Some(session) => crate::connection_handler::rpc_session_event_record(
                &session,
                event,
                &event_abort_source,
            ),
            None => crate::session_binding::session_event_record(event),
        };
        let _ = sender.send(record);
    }));
    // The handler binds the RPC extension context, including `extension_error` records on the
    // same ordered stream as events and responses (senpi connection-handler.ts:937-945).
    let sink: crate::connection_handler::RpcRecordSink = std::sync::Arc::new(move |record| {
        let _ = events_tx.send(Ok(record));
    });
    let mut handler = crate::connection_handler::RpcConnectionHandler::create(
        session.clone(),
        sink,
        capabilities,
    )
    .await
    .with_tool_runtime(tool_runtime)
    .with_realtime_audio(true);
    handler.last_abort_source = last_abort_source;
    // senpi rpc-mode.ts `ClientAdmissions.sealQueuedOnReplace` / `EffectLedger.sealOnReplace`: the stdio session's
    // ledgers are keyed by its durable id, read as the outgoing session is replaced.
    // The route is read as the listener runs: each replacement gives the session a new durable id.
    let seal_session = session.weak_accessor();
    let seal = session.on_before_session_replace(std::sync::Arc::new(move || {
        if let Some(session) = seal_session() {
            crate::session_registry::seal_ledgers_on_replace(session.session_id())();
        }
    }));
    let result = pump(&handler, input, output, &mut events, signal).await;
    session.remove_before_session_replace(seal);
    drop(subscription);
    (handler, result)
}
/// The client capability flags a stdio host reads from `SENPI_RPC_CLIENT_CAPABILITIES` (senpi
/// `parseClientCapabilities(envValue("RPC_CLIENT_CAPABILITIES"))`).
pub fn env_client_capabilities() -> Vec<String> {
    crate::custom_capability::parse_client_capabilities(
        maho_core::brand::env_value("RPC_CLIENT_CAPABILITIES", &maho_core::config::current_env())
            .as_deref(),
    )
}
pub async fn run_command_stream(
    session: &maho_core::agent_session::AgentSession,
    input: impl tokio::io::AsyncRead + Unpin,
    mut output: impl tokio::io::AsyncWrite + Unpin,
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let (handler, result) = serve(
        session,
        env_client_capabilities(),
        None,
        input,
        &mut output,
        &mut std::future::pending::<i32>(),
    )
    .await;
    // The stream ends this connection only; the session outlives it.
    handler.release().await;
    match result {
        Ok(_) => output.flush().await,
        Err(error) => Err(error),
    }
}
/// SIGTERM ends with 143 and SIGHUP with 129 (senpi `registerSignalHandlers`).
#[cfg(unix)]
async fn termination_signal() -> i32 {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut term), Ok(mut hup)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::hangup()),
    ) else {
        return std::future::pending().await;
    };
    tokio::select! {_=term.recv()=>143,_=hup.recv()=>129}
}
#[cfg(not(unix))]
async fn termination_signal() -> i32 {
    // `tokio::signal::ctrl_c` covers only Ctrl+C. A Windows console also delivers Ctrl+Break when the
    // user presses it, and CTRL_CLOSE/CTRL_SHUTDOWN when the window closes or the machine shuts down;
    // leaving those unhandled let the process die without releasing the connection. senpi registers
    // SIGTERM and maps it to 143, so every Windows termination path reports that same code.
    use tokio::signal::windows::{ctrl_break, ctrl_close, ctrl_shutdown};
    let (Ok(mut brk), Ok(mut close), Ok(mut shutdown)) =
        (ctrl_break(), ctrl_close(), ctrl_shutdown())
    else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => 143,
        _ = brk.recv() => 143,
        _ = close.recv() => 143,
        _ = shutdown.recv() => 143,
    }
}
/// Run RPC mode over supplied streams: the transport-independent process entry
/// (senpi `runRpcMode`). EOF, an extension's `ctx.shutdown()` and SIGTERM/SIGHUP share one
/// shutdown that releases the connection and yields the exit code; disposing the session and
/// exiting the process belong to the host. `tool_runtime` is the resolved `--tool-runtime` (senpi
/// `runRpcMode(runtimeHost, toolRuntime)`), advertised as `tool_runtime:<value>` in `get_protocol_info`.
pub async fn run_rpc_mode(
    session: &maho_core::agent_session::AgentSession,
    tool_runtime: Option<crate::host_capabilities::ToolRuntimeKind>,
    input: impl tokio::io::AsyncRead + Unpin,
    output: impl tokio::io::AsyncWrite + Unpin,
) -> std::io::Result<i32> {
    run_rpc_mode_until(session, tool_runtime, input, output, termination_signal()).await
}
/// [`run_rpc_mode`] ended by `termination` (the process's SIGTERM/SIGHUP outside tests).
async fn run_rpc_mode_until(
    session: &maho_core::agent_session::AgentSession,
    tool_runtime: Option<crate::host_capabilities::ToolRuntimeKind>,
    input: impl tokio::io::AsyncRead + Unpin,
    mut output: impl tokio::io::AsyncWrite + Unpin,
    termination: impl std::future::Future<Output = i32>,
) -> std::io::Result<i32> {
    use tokio::io::AsyncWriteExt;
    // senpi's signal handler kills the tracked detached children before the shared shutdown runs.
    let mut signal = Box::pin(async {
        let code = termination.await;
        maho_tools::shell::kill_tracked_detached_children();
        code
    });
    let (handler, result) = serve(
        session,
        env_client_capabilities(),
        tool_runtime,
        input,
        &mut output,
        &mut signal,
    )
    .await;
    let code = match result {
        Ok(code) => code,
        Err(error) => {
            handler.release().await;
            return Err(error);
        }
    };
    let code = crate::shutdown::create_rpc_shutdown()
        .shutdown(code, || handler.release())
        .await;
    // senpi skips the stdout flush on SIGTERM only.
    if code != 143 {
        output.flush().await?;
    }
    Ok(code)
}
#[cfg(test)]
mod drain_tests {
    use super::*;
    use std::{
        pin::Pin,
        task::{Context, Poll},
    };
    struct ReplenishingWriter {
        sender: tokio::sync::mpsc::UnboundedSender<Result<serde_json::Value, serde_json::Error>>,
        records: Vec<serde_json::Value>,
        partial: Vec<u8>,
    }
    impl tokio::io::AsyncWrite for ReplenishingWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if self.records.len() >= 64 {
                return Poll::Ready(Err(std::io::Error::other(
                    "event drain exceeded its finite prefix",
                )));
            }
            for byte in bytes {
                if *byte == b'\n' {
                    let record: serde_json::Value = serde_json::from_slice(&self.partial).unwrap();
                    self.partial.clear();
                    if record["type"] != "response" {
                        self.sender
                            .send(Ok(serde_json::json!({"type":"agent_settled"})))
                            .unwrap();
                    }
                    self.records.push(record);
                } else {
                    self.partial.push(*byte);
                }
            }
            Poll::Ready(Ok(bytes.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
    /// senpi#7658 (rpc-invalid-stream-event.test.ts) through the pump: an unprojectable stream event ends it with
    /// exit code 1, and a command already waiting in the input buffer is never answered - the refusal is the only
    /// record written, whichever of the event and the buffered line the pump takes first.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_invalid_stream_event_ends_the_pump_before_buffered_input_is_answered() {
        use tokio::io::AsyncWriteExt;
        let handler = crate::connection_handler::RpcConnectionHandler::create(
            crate::connection_handler::test_support::session(),
            std::sync::Arc::new(|_| {}),
            Vec::new(),
        )
        .await;
        let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        let assistant =
            serde_json::json!({"role":"assistant","content":[],"usage":{"totalTokens":20}});
        events_tx
            .send(Ok(serde_json::json!({"type":"message_update","sessionId":"session-a","message":assistant,
                "assistantMessageEvent":{"type":"toolcall_start","contentIndex":0,"partial":assistant}})))
            .unwrap();
        let (mut input_write, input_read) = tokio::io::duplex(8192);
        input_write
            .write_all(b"{\"id\":\"later\",\"type\":\"get_state\"}\n")
            .await
            .unwrap();
        let mut output = Vec::new();
        let mut signal = std::future::pending::<i32>();
        let code = pump(&handler, input_read, &mut output, &mut events, &mut signal)
            .await
            .unwrap();
        assert_eq!(code, 1);
        let text = String::from_utf8(output).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 1, "only the refusal is written: {text}");
        let record: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(record["command"], "prompt");
        assert_eq!(record["success"], false);
        assert_eq!(record["errorCode"], "invalid_stream_event");
        assert_eq!(record["sessionId"], "session-a");
        drop(input_write);
    }
    #[tokio::test]
    async fn response_completes_when_each_event_write_synchronously_replenishes_queue() {
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        sender
            .send(Ok(serde_json::json!({"type":"agent_settled"})))
            .unwrap();
        let mut writer = ReplenishingWriter {
            sender,
            records: Vec::new(),
            partial: Vec::new(),
        };
        let response = crate::jsonl::serialize_json_line(
            &serde_json::json!({"type":"response","id":"req_1","success":true}),
        )
        .unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            finish_command(&mut writer, &mut events, Ok(Some(response))),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(writer.records.len(), 2);
        assert_eq!(writer.records[0]["type"], "agent_settled");
        assert_eq!(writer.records[1]["id"], "req_1");
        assert_eq!(events.len(), 1);
    }
    /// senpi#7658 (rpc-invalid-stream-event.test.ts): a stream event the JSON projection rejects is answered with
    /// `invalid_stream_event` (and the event's session) and ends the host with exit code 1; well-formed events pass
    /// through and keep it running.
    #[tokio::test]
    async fn a_rejected_stream_event_is_answered_and_ends_the_host() {
        let assistant =
            serde_json::json!({"role":"assistant","content":[],"usage":{"totalTokens":20}});
        for event in [
            serde_json::json!({"type":"message_update","sessionId":"session-a","message":assistant,
                "assistantMessageEvent":{"type":"toolcall_start","contentIndex":0,"partial":assistant}}),
            serde_json::json!({"type":"message_update","message":{"role":"user","content":"bad"}}),
        ] {
            let mut output = Vec::new();
            assert_eq!(
                write_event(&mut output, Ok(event.clone())).await.unwrap(),
                Some(1)
            );
            let record: serde_json::Value = serde_json::from_slice(&output).unwrap();
            assert_eq!(record["type"], "response");
            assert_eq!(record["command"], "prompt");
            assert_eq!(record["success"], false);
            assert_eq!(record["errorCode"], "invalid_stream_event");
            assert_ne!(record["error"], "");
            assert_eq!(record.get("sessionId"), event.get("sessionId"));
        }
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        for event in [
            serde_json::json!({"type":"agent_start"}),
            serde_json::json!({"type":"agent_end"}),
        ] {
            sender.send(Ok(event)).unwrap();
        }
        let mut output = Vec::new();
        assert_eq!(
            finish_command(&mut output, &mut events, Ok(None))
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "{\"type\":\"agent_start\"}\n{\"type\":\"agent_end\"}\n"
        );
    }
    /// senpi#7658 (rpc-invalid-stream-event.test.ts): through the pump itself, an unprojectable stream event ends
    /// the host with exit code 1 on its own - input is still open (no EOF, no line sent) - and the refusal is the
    /// only record written.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_invalid_stream_event_ends_the_pump_with_exit_code_1_while_input_is_open() {
        let session = crate::connection_handler::test_support::session();
        let handler = crate::connection_handler::RpcConnectionHandler::create(
            session,
            std::sync::Arc::new(|_| {}),
            Vec::new(),
        )
        .await;
        let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        let assistant =
            serde_json::json!({"role":"assistant","content":[],"usage":{"totalTokens":20}});
        events_tx
            .send(Ok(serde_json::json!({"type":"message_update","sessionId":"session-a","message":assistant,
                "assistantMessageEvent":{"type":"toolcall_start","contentIndex":0,"partial":assistant}})))
            .unwrap();
        // Input stays open with nothing written: the exit is driven by the event branch alone.
        let (_input_write, input_read) = tokio::io::duplex(8192);
        let mut output = Vec::new();
        let mut signal = std::future::pending::<i32>();
        let code = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            pump(&handler, input_read, &mut output, &mut events, &mut signal),
        )
        .await
        .expect("the pump ends on the invalid event")
        .unwrap();
        assert_eq!(code, 1);
        let text = String::from_utf8(output).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 1, "only the refusal is written: {text}");
        let record: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(record["type"], "response");
        assert_eq!(record["command"], "prompt");
        assert_eq!(record["success"], false);
        assert_eq!(record["errorCode"], "invalid_stream_event");
        assert_eq!(record["sessionId"], "session-a");
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::process::CommandExt;
    #[test]
    fn empty_chunks_do_not_emit_and_records_remain_individual_jsonl() {
        assert_eq!(linearize_output("\n\n").unwrap(), "");
        assert_eq!(
            linearize_output("{\"type\":\"agent_start\"}\n\n{\"type\":\"agent_idle\"}\n").unwrap(),
            "{\"type\":\"agent_start\"}\n{\"type\":\"agent_idle\"}\n"
        );
    }
    #[test]
    fn stdio_message_updates_remove_snapshots() {
        let line=serde_json::json!({"type":"message_update","message":{"role":"assistant","usage":{}},"assistantMessageEvent":{"type":"text_delta","delta":"a","partial":{}}}).to_string();
        let output = linearize_output(&line).unwrap();
        let value: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert!(value.get("message").is_none());
        assert_eq!(value["assistantMessageEvent"]["delta"], "a");
    }

    /// senpi rpc-mode.ts signal handler: a termination kills the tracked detached process groups before the
    /// shutdown, and answers 143 for SIGTERM.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_termination_kills_tracked_detached_children_before_shutdown() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = i32::try_from(child.id()).unwrap();
        maho_tools::shell::track_detached_child_pid(pid);
        let session = crate::connection_handler::test_support::session();
        let (_client, input) = tokio::io::duplex(64);
        let code = run_rpc_mode_until(&session, None, input, tokio::io::sink(), async { 143 })
            .await
            .unwrap();
        assert_eq!(code, 143);
        assert!(
            !maho_tools::shell::list_tracked_detached_children()
                .iter()
                .any(|entry| entry.pid == pid)
        );
        // SIGKILL reached the group: the child is reaped as killed by the signal.
        let status = child.wait().unwrap();
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&status),
            Some(9)
        );
    }
}
