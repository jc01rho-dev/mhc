//! A thread this device's endpoint holds, controlled through the endpoint that listed it.
//!
//! Upstream counterpart: `thread/control/local-control.ts`. Every method is one engine record on the session's
//! command channel (`host_view::SessionCommandPort`), read with the same frame rules the live surface applies.

use std::path::Path;
use std::sync::Arc;

use serde_json::{Map, Value, json};

use crate::thread::adapter::BoxFuture;
use crate::thread::address_book::AddressEntry;
use crate::thread::addressing::ThreadAddressEntry;
use crate::thread::contracts_results::{ThreadResultSummary, thread_link};
use crate::thread::contracts_state::{ThreadModel, ThreadState};
use crate::thread::host_view::{SessionCommandPort, ThreadHostSession};
use crate::thread::live_surface::data_record;
use crate::thread::local_entry_page::{LocalEntryPageOutcome, local_entry_page};
use crate::thread::local_read_failure::{
    large_transcript, local_read_failure_from_transport, transcript_too_large,
};
use crate::thread::model_match::ModelChoice;
use crate::thread::paged_reader::EntryRead;
use crate::thread::thread_row::live_row;
use crate::thread::thread_state::thread_state;
use crate::thread::types::GatewayEndpointKind;

use super::close_ladder::{RecordAnswer, close_ladder, session_gone_reason};
use super::in_use::{ThreadInUse, in_use_of};
use super::interrupt::{InterruptOutcome, interrupt_outcome, interrupt_request};
use super::port::{
    CloseAnswer, CloseOptions, ControlError, ControlResult, ModelCatalog,
    SESSION_ONLY_THINKING_SCOPE, SessionControl, SessionModelState, refuse, session_model_state,
    session_permission_preset,
};

const THINKING_LEVEL_UNSUPPORTED: &str = "thinking_level_unsupported:";
const ARCHIVE_UNSUPPORTED: &str = "unsupported:set_session_archived";
const GET_ENTRIES_UNSUPPORTED: &str = "unsupported:get_entries";

/// One record on the session's endpoint, answered with its reply data.
async fn command(
    port: Arc<dyn SessionCommandPort>,
    command_type: &'static str,
    session_id: String,
    mut fields: Map<String, Value>,
) -> ControlResult<Map<String, Value>> {
    fields.insert("type".into(), json!(command_type));
    fields.insert("sessionId".into(), json!(session_id));
    let frame = port
        .send(Value::Object(fields))
        .await
        .map_err(ControlError::Transport)?;
    data_record(&frame, command_type).map_err(ControlError::Transport)
}

/// One ladder record's answer: the reply data, `Gone` for a session the endpoint no longer holds.
fn ladder_answer(frame: &Value) -> ControlResult<RecordAnswer> {
    if frame.get("success").and_then(Value::as_bool) == Some(true) {
        return Ok(RecordAnswer::Ok(
            frame
                .get("data")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
        ));
    }
    let code = frame
        .get("errorCode")
        .and_then(Value::as_str)
        .or_else(|| frame.get("error").and_then(Value::as_str))
        .unwrap_or_default();
    match session_gone_reason(code) {
        Some(reason) => Ok(RecordAnswer::Gone(reason.to_owned())),
        None => Err(ControlError::Transport(format!(
            "thread RPC request failed: {}",
            frame
                .get("error")
                .map_or_else(|| frame.to_string(), Value::to_string)
        ))),
    }
}

/// The controls of one session on this device's endpoint.
pub struct LocalControl {
    port: Arc<dyn SessionCommandPort>,
    session: ThreadHostSession,
    thread_id: String,
    title: String,
    visible: Vec<ThreadAddressEntry>,
    entry: Option<AddressEntry>,
    now: String,
}

impl LocalControl {
    /// `visible` is the threads a rename must not collide with; `entry` is the session's address book entry, which
    /// supplies its listing facts; `now` stands in for a creation time nothing reports.
    pub fn new(
        port: Arc<dyn SessionCommandPort>,
        session: ThreadHostSession,
        title: String,
        visible: Vec<ThreadAddressEntry>,
        entry: Option<AddressEntry>,
        now: String,
    ) -> Self {
        Self {
            thread_id: session.thread_id().to_owned(),
            port,
            session,
            title,
            visible,
            entry,
            now,
        }
    }

    fn routed(&self) -> (Arc<dyn SessionCommandPort>, String) {
        (self.port.clone(), self.session.session_id.clone())
    }

    /// The close ladder on this session (`close_ladder.rs`); `record` false drops the unload's `effectId` (omo#14648),
    /// so senpi writes no `rpc_effect` unload entry (`thread_restart`, #15901).
    fn close_with(
        &self,
        options: CloseOptions,
        record: bool,
    ) -> BoxFuture<ControlResult<CloseAnswer>> {
        // A terminal closes its own session only gracefully and exits by itself afterwards (#14313).
        if self.session.endpoint_kind == GatewayEndpointKind::Tui && !options.graceful {
            let thread_id = self.thread_id.clone();
            return Box::pin(async move {
                Err(refuse(
                    "unsupported",
                    format!(
                        "Thread {thread_id} belongs to an interactive terminal, which closes only gracefully."
                    ),
                    "Close it with graceful: true (the terminal exits once its turn ends), or use thread_interrupt (tool.thread_interrupt() in an eval cell) to stop its turn.",
                    Some(json!({ "command": "close_session", "retry_with": { "graceful": true } })),
                ))
            });
        }
        let (port, session_id) = self.routed();
        Box::pin(async move {
            let send = move |frame: Value, _wait_ms: Option<i64>| {
                let port = port.clone();
                let frame = if record {
                    frame
                } else {
                    without_close_effect(frame)
                };
                async move {
                    match port.send(frame).await {
                        Ok(frame) => ladder_answer(&frame),
                        Err(error) => match session_gone_reason(&error) {
                            Some(reason) => Ok(RecordAnswer::Gone(reason.to_owned())),
                            None => Err(ControlError::Transport(error)),
                        },
                    }
                }
            };
            close_ladder(&session_id, send, options, None).await
        })
    }
}

/// An unload with no `effectId` on it: a close on request is not recorded for a session the caller did not ask to
/// close (`thread_restart`'s unload, #15901), so senpi writes no `rpc_effect` unload entry.
fn without_close_effect(mut frame: Value) -> Value {
    if frame.get("type").and_then(Value::as_str) == Some("unload_session")
        && let Some(fields) = frame.as_object_mut()
    {
        fields.remove("effectId");
    }
    frame
}

impl SessionControl for LocalControl {
    fn thread_id(&self) -> &str {
        &self.thread_id
    }

    fn device(&self) -> Option<&str> {
        None
    }

    fn title(&self) -> &str {
        &self.title
    }

    fn visible(&self) -> BoxFuture<ControlResult<Vec<ThreadAddressEntry>>> {
        let visible = self.visible.clone();
        Box::pin(async move { Ok(visible) })
    }

    fn interrupt(&self, turn_id: Option<String>) -> BoxFuture<ControlResult<InterruptOutcome>> {
        let (port, session_id) = self.routed();
        Box::pin(async move {
            let data = command(
                port,
                "interrupt",
                session_id,
                interrupt_request(turn_id.as_deref()),
            )
            .await?;
            Ok(interrupt_outcome(&Value::Object(data)))
        })
    }

    fn close(&self, options: CloseOptions) -> BoxFuture<ControlResult<CloseAnswer>> {
        self.close_with(options, true)
    }

    fn close_for_restart(&self) -> BoxFuture<ControlResult<CloseAnswer>> {
        self.close_with(CloseOptions::default(), false)
    }

    fn set_name(&self, name: String) -> BoxFuture<ControlResult<()>> {
        let (port, session_id) = self.routed();
        Box::pin(async move {
            let mut fields = Map::new();
            fields.insert("name".into(), json!(name));
            command(port, "set_session_name", session_id, fields).await?;
            Ok(())
        })
    }

    fn get_available_models(&self, _fresh: bool) -> BoxFuture<ControlResult<ModelCatalog>> {
        let (port, session_id) = self.routed();
        Box::pin(async move {
            let data = command(port, "get_available_models", session_id, Map::new()).await?;
            let models = data
                .get("models")
                .and_then(Value::as_array)
                .map(|models| {
                    models
                        .iter()
                        .filter_map(|model| {
                            Some(ModelChoice {
                                provider: model.get("provider")?.as_str()?.to_owned(),
                                id: model.get("id")?.as_str()?.to_owned(),
                                name: model.get("name").and_then(Value::as_str).map(str::to_owned),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(ModelCatalog {
                models,
                held: false,
            })
        })
    }

    fn get_model_state(&self) -> BoxFuture<ControlResult<Option<SessionModelState>>> {
        let (port, session_id) = self.routed();
        Box::pin(async move {
            let data = command(port, "get_state", session_id, Map::new()).await?;
            Ok(session_model_state(&Value::Object(data)))
        })
    }

    fn get_permission_preset(&self) -> BoxFuture<ControlResult<Option<String>>> {
        let (port, session_id) = self.routed();
        Box::pin(async move {
            let data = command(port, "get_state", session_id, Map::new()).await?;
            Ok(session_permission_preset(&Value::Object(data)))
        })
    }

    fn set_model(&self, provider: String, id: String) -> BoxFuture<ControlResult<ThreadModel>> {
        let (port, session_id) = self.routed();
        Box::pin(async move {
            let mut fields = Map::new();
            fields.insert("provider".into(), json!(provider));
            fields.insert("modelId".into(), json!(id));
            // `scope: "session"` switches only this session; without it the engine persists the device's default model.
            fields.insert("scope".into(), json!("session"));
            let data = command(port, "set_model", session_id, fields).await?;
            let named = |key: &str| data.get(key).and_then(Value::as_str).map(str::to_owned);
            Ok(ThreadModel {
                provider: named("provider").unwrap_or(provider),
                id: named("id").unwrap_or(id),
            })
        })
    }

    fn get_available_thinking_levels(&self) -> BoxFuture<ControlResult<Vec<String>>> {
        let (port, session_id) = self.routed();
        Box::pin(async move {
            let data = command(
                port,
                "get_available_thinking_levels",
                session_id,
                Map::new(),
            )
            .await?;
            Ok(data
                .get("levels")
                .and_then(Value::as_array)
                .map(|levels| {
                    levels
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default())
        })
    }

    fn set_thinking_level(&self, level: String) -> BoxFuture<ControlResult<()>> {
        let (port, session_id) = self.routed();
        Box::pin(async move {
            let mut fields = Map::new();
            fields.insert("level".into(), json!(level));
            fields.insert("scope".into(), json!(SESSION_ONLY_THINKING_SCOPE));
            match command(port, "set_thinking_level", session_id, fields).await {
                Ok(_) => Ok(()),
                Err(ControlError::Transport(error)) => {
                    let unsupported = error
                        .strip_prefix(THINKING_LEVEL_UNSUPPORTED)
                        .map(str::to_owned);
                    match unsupported {
                        Some(message) => Err(refuse(
                            "thinking_level_unsupported",
                            message,
                            "Choose a level from the supported list and retry.",
                            Some(json!({ "level": level })),
                        )),
                        None => Err(ControlError::Transport(error)),
                    }
                }
                Err(error) => Err(error),
            }
        })
    }

    fn read_entry_page(&self, read: EntryRead) -> BoxFuture<ControlResult<LocalEntryPageOutcome>> {
        let (port, session_id) = self.routed();
        Box::pin(async move {
            let outcome = local_entry_page(
                |mut request| {
                    let port = Arc::clone(&port);
                    let session_id = session_id.clone();
                    async move {
                        if let Some(object) = request.as_object_mut() {
                            object.insert("type".into(), json!("get_entries"));
                            object.insert("sessionId".into(), json!(session_id));
                        }
                        let frame = port.send(request).await?;
                        let data = data_record(&frame, "get_entries")?;
                        Ok(Value::Object(data))
                    }
                },
                &read,
            )
            .await;
            match outcome {
                Ok(page) => Ok(page),
                Err(msg) if msg == GET_ENTRIES_UNSUPPORTED => {
                    Ok(LocalEntryPageOutcome::Unsupported)
                }
                Err(msg)
                    if msg.starts_with("unsupported:")
                        || msg.starts_with("device_unavailable:") =>
                {
                    Err(ControlError::Transport(msg))
                }
                Err(msg) => Err(ControlError::Refused(Box::new(
                    local_read_failure_from_transport(&msg),
                ))),
            }
        })
    }

    fn get_messages(&self) -> BoxFuture<ControlResult<Vec<Value>>> {
        let session_path = self.session.session_path.clone();
        let (port, session_id) = self.routed();
        Box::pin(async move {
            match large_transcript(session_path.as_deref().map(Path::new)) {
                Ok(true) => return Err(ControlError::Refused(Box::new(transcript_too_large()))),
                Ok(false) => {}
                Err(io_err) => return Err(ControlError::Transport(io_err.to_string())),
            }
            let data = match command(port, "get_messages", session_id, Map::new()).await {
                Ok(data) => data,
                Err(ControlError::Transport(msg))
                    if !msg.starts_with("unsupported:")
                        && !msg.starts_with("device_unavailable:") =>
                {
                    return Err(ControlError::Refused(Box::new(
                        local_read_failure_from_transport(&msg),
                    )));
                }
                Err(error) => return Err(error),
            };
            Ok(data
                .get("messages")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default())
        })
    }

    fn running(&self) -> BoxFuture<ControlResult<bool>> {
        // The same rule thread_list applies: a queued or approval-waiting thread is mid-turn.
        let listed_running = thread_state(
            self.session.archived,
            true,
            false,
            self.session.activity.as_deref(),
        ) == ThreadState::Running;
        let (port, session_id) = self.routed();
        Box::pin(async move {
            if listed_running {
                return Ok(true);
            }
            let state = command(port, "get_state", session_id, Map::new()).await?;
            Ok(state.get("isStreaming").and_then(Value::as_bool) == Some(true))
        })
    }

    fn in_use(&self, engine_only: bool) -> BoxFuture<ControlResult<Option<ThreadInUse>>> {
        // The same rule `running` applies, read only when the caller did not ask for the engine alone: a read after an
        // interrupt must not trust the listing taken before it.
        let listed_running = !engine_only
            && thread_state(
                self.session.archived,
                true,
                false,
                self.session.activity.as_deref(),
            ) == ThreadState::Running;
        let (port, session_id) = self.routed();
        Box::pin(async move {
            let data = command(port, "get_state", session_id, Map::new()).await?;
            Ok(in_use_of(&Value::Object(data), listed_running))
        })
    }

    fn engine_version(&self) -> Option<String> {
        self.session.engine_version.clone()
    }

    fn set_archived(&self, archived: bool) -> BoxFuture<ControlResult<()>> {
        let (port, session_id) = self.routed();
        let thread_id = self.thread_id.clone();
        Box::pin(async move {
            let mut fields = Map::new();
            fields.insert("archived".into(), json!(archived));
            match command(port, "set_session_archived", session_id, fields).await {
                Ok(_) => Ok(()),
                Err(ControlError::Transport(error)) if error == ARCHIVE_UNSUPPORTED => Err(refuse(
                    "unsupported",
                    format!(
                        "The engine holding thread {thread_id} does not know set_session_archived: it runs a senpi from before archived threads."
                    ),
                    "Update the engine on this device and restart the session's host or terminal, then retry.",
                    Some(json!({ "command": "set_session_archived" })),
                )),
                Err(error) => Err(error),
            }
        })
    }

    fn listed(&self, archived: bool) -> BoxFuture<ControlResult<ThreadResultSummary>> {
        let mut session = self.session.clone();
        session.archived = archived;
        let mut row = live_row(&session, self.entry.as_ref(), &self.now);
        row.name = self.title.clone();
        row.link = thread_link(&self.thread_id, &self.title);
        Box::pin(async move { Ok(row) })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use futures::executor::block_on;

    use super::super::close_ladder::UNLOAD_GRACEFUL;
    use super::super::port::CloseOutcome;
    use super::*;

    struct ScriptedPort {
        replies: Mutex<VecDeque<Result<Value, String>>>,
        sent: Mutex<Vec<Value>>,
    }

    impl ScriptedPort {
        fn new(replies: Vec<Result<Value, String>>) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(replies.into()),
                sent: Mutex::new(Vec::new()),
            })
        }
    }

    impl SessionCommandPort for ScriptedPort {
        fn send(&self, command: Value) -> BoxFuture<Result<Value, String>> {
            self.sent.lock().expect("sent").push(command);
            let reply = self
                .replies
                .lock()
                .expect("replies")
                .pop_front()
                .unwrap_or_else(|| Err("unexpected command".into()));
            Box::pin(async move { reply })
        }
    }

    fn control_for(kind: GatewayEndpointKind, port: Arc<ScriptedPort>) -> LocalControl {
        let session = ThreadHostSession {
            session_id: "tui-1".into(),
            durable_session_id: Some("dur-tui".into()),
            session_path: None,
            cwd: "/work".into(),
            name: Some("tui".into()),
            status: None,
            kind: None,
            archived: false,
            dormant: false,
            busy_turn: false,
            activity: None,
            error_code: None,
            turn_id: None,
            model: None,
            waiting: None,
            engine_version: None,
            created_at: None,
            updated_at: None,
            endpoint_kind: kind,
            controls: Vec::new(),
            socket: "/run/tui.sock".into(),
        };
        LocalControl::new(
            port,
            session,
            "tui".into(),
            Vec::new(),
            None,
            "2026-11-20T00:00:00Z".into(),
        )
    }

    #[test]
    fn tui_session_refuses_non_graceful_close_and_closes_gracefully_when_asked() {
        let port = ScriptedPort::new(vec![
            Ok(json!({ "success": true, "data": { "capabilities": [UNLOAD_GRACEFUL] } })),
            Ok(
                json!({ "success": true, "data": { "outcome": "unloaded", "graceful": { "turn": 1, "waited_ms": 50 } } }),
            ),
        ]);
        let control = control_for(GatewayEndpointKind::Tui, port.clone());
        let refused =
            block_on(control.close(CloseOptions::default())).expect_err("refuse plain close");
        let failure = refused.refusal().expect("refusal");
        assert_eq!(failure.code.as_str(), "unsupported");
        assert_eq!(
            failure.details.as_ref().and_then(|d| d.get("retry_with")),
            Some(&json!({ "graceful": true }))
        );
        assert!(port.sent.lock().expect("sent").is_empty());

        let closed = block_on(control.close(CloseOptions {
            graceful: true,
            ..Default::default()
        }))
        .expect("graceful close");
        assert_eq!(closed.outcome, CloseOutcome::Closed);
        assert_eq!(closed.graceful.expect("graceful").turn, 1);
    }

    #[test]
    fn get_model_state_reads_model_and_thinking_level_from_get_state() {
        let port = ScriptedPort::new(vec![Ok(json!({
            "success": true,
            "data": {
                "model": { "provider": "anthropic", "id": "claude-opus" },
                "pendingModelSwitch": { "provider": "anthropic", "id": "claude-haiku" },
                "thinkingLevel": "medium",
            }
        }))]);
        let control = control_for(GatewayEndpointKind::RpcHost, port);
        assert_eq!(
            block_on(control.get_model_state()),
            Ok(Some(SessionModelState {
                model: ThreadModel {
                    provider: "anthropic".into(),
                    id: "claude-opus".into(),
                },
                thinking_level: "medium".into(),
                pending_model: Some(ThreadModel {
                    provider: "anthropic".into(),
                    id: "claude-haiku".into(),
                }),
            }))
        );
    }

    #[test]
    fn get_permission_preset_reads_the_mode_from_get_state() {
        let port = ScriptedPort::new(vec![Ok(json!({
            "success": true,
            "data": { "permissionPreset": "accept-edits", "permissionPresetSource": "client" }
        }))]);
        let control = control_for(GatewayEndpointKind::RpcHost, port);
        assert_eq!(
            block_on(control.get_permission_preset()),
            Ok(Some("accept-edits".to_owned()))
        );

        let port = ScriptedPort::new(vec![Ok(json!({ "success": true, "data": {} }))]);
        let control = control_for(GatewayEndpointKind::RpcHost, port);
        assert_eq!(block_on(control.get_permission_preset()), Ok(None));
    }

    #[test]
    fn read_entry_page_fetches_get_entries_and_maps_outcomes() {
        use crate::thread::paged_reader::EntryPageOutcome;

        let port = ScriptedPort::new(vec![Ok(json!({
            "success": true,
            "data": {
                "entries": [{
                    "id": "e1",
                    "type": "message",
                    "message": { "role": "user", "content": "hello" }
                }],
                "leafId": "e1",
                "hasMore": false
            }
        }))]);
        let control = control_for(GatewayEndpointKind::RpcHost, port.clone());
        let outcome = block_on(control.read_entry_page(EntryRead::default())).expect("page");
        let LocalEntryPageOutcome::Page(EntryPageOutcome::Ok {
            messages,
            truncated,
            next_cursor,
        }) = outcome
        else {
            panic!("expected paged entries");
        };
        assert_eq!(messages.len(), 1);
        assert!(!truncated);
        assert_eq!(next_cursor, None);
        let sent = port.sent.lock().expect("sent");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["type"], "get_entries");
        assert_eq!(sent[0]["sessionId"], "tui-1");
        assert_eq!(sent[0]["tail"], 256);
        assert_eq!(sent[0]["maxBytes"], 524_288);

        let unsupported_port = ScriptedPort::new(vec![
            Ok(
                json!({ "success": false, "errorCode": "unknown_command", "error": "Unknown command: get_entries" }),
            ),
            Err("unsupported:get_entries".into()),
        ]);
        let unsupported_control = control_for(GatewayEndpointKind::RpcHost, unsupported_port);
        assert_eq!(
            block_on(unsupported_control.read_entry_page(EntryRead::default())),
            Ok(LocalEntryPageOutcome::Unsupported)
        );
        assert_eq!(
            block_on(unsupported_control.read_entry_page(EntryRead::default())),
            Ok(LocalEntryPageOutcome::Unsupported)
        );

        let refused_port = ScriptedPort::new(vec![
            Ok(
                json!({ "success": false, "errorCode": "host_busy", "error": "private diagnostic" }),
            ),
            Err("device_unavailable:/run/rpc.sock".into()),
        ]);
        let refused_control = control_for(GatewayEndpointKind::RpcHost, refused_port);
        let busy = block_on(refused_control.read_entry_page(EntryRead::default()))
            .expect_err("host_busy refusal");
        let failure = busy.refusal().expect("typed refusal");
        assert_eq!(failure.code.as_str(), "overloaded");
        assert_eq!(
            failure.details.as_ref().and_then(|d| d.get("reason")),
            Some(&json!("host_busy"))
        );
        assert!(!failure.message.contains("private diagnostic"));

        let unavailable = block_on(refused_control.read_entry_page(EntryRead::default()))
            .expect_err("device_unavailable transport");
        assert_eq!(
            unavailable,
            ControlError::Transport("device_unavailable:/run/rpc.sock".into())
        );
    }

    #[test]
    fn get_messages_guards_large_transcripts_and_maps_refusals() {
        use crate::thread::local_read_failure::MAX_TRANSCRIPT_BYTES;

        let dir = tempfile::tempdir().expect("tempdir");
        let large_path = dir.path().join("large.jsonl");
        let file = std::fs::File::create(&large_path).expect("create large");
        file.set_len(MAX_TRANSCRIPT_BYTES + 1).expect("set len");

        let port = ScriptedPort::new(Vec::new());
        let session = ThreadHostSession::from_listing(
            &json!({
                "sessionId": "rpc-1",
                "durableSessionId": "dur-large",
                "sessionPath": large_path.to_string_lossy(),
                "cwd": "/work",
            }),
            "/run/rpc.sock",
            GatewayEndpointKind::RpcHost,
            &[],
        )
        .expect("session");
        let control = LocalControl::new(
            port.clone(),
            session,
            "large".into(),
            Vec::new(),
            None,
            "2026-11-20T00:00:00Z".into(),
        );
        let refused = block_on(control.get_messages()).expect_err("refuse large transcript");
        let failure = refused.refusal().expect("refusal");
        assert_eq!(failure.code.as_str(), "message_too_large");
        assert_eq!(
            failure.details.as_ref().and_then(|d| d.get("reason")),
            Some(&json!("transcript_too_large"))
        );
        assert!(port.sent.lock().expect("sent").is_empty());

        let error_port = ScriptedPort::new(vec![
            Ok(
                json!({ "success": false, "errorCode": "host_busy", "error": "private diagnostic" }),
            ),
            Err("device_unavailable:/run/rpc.sock".into()),
            Err("unsupported:get_messages".into()),
        ]);
        let error_control = control_for(GatewayEndpointKind::RpcHost, error_port);
        let busy = block_on(error_control.get_messages()).expect_err("host_busy");
        let failure = busy.refusal().expect("busy refusal");
        assert_eq!(failure.code.as_str(), "overloaded");
        assert_eq!(
            failure.details.as_ref().and_then(|d| d.get("reason")),
            Some(&json!("host_busy"))
        );
        assert_eq!(
            block_on(error_control.get_messages()),
            Err(ControlError::Transport(
                "device_unavailable:/run/rpc.sock".into()
            ))
        );
        assert_eq!(
            block_on(error_control.get_messages()),
            Err(ControlError::Transport("unsupported:get_messages".into()))
        );
    }
}
