//! Port of senpi packages/ai/src/api/openai-realtime.ts: an OpenAI Realtime session over WebSocket
//! that streams base64 PCM16 audio and both transcript directions, plus handoffs and function
//! outputs. The session is ready on `session.updated`, never on the HTTP upgrade.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_util::sync::CancellationToken;

use crate::api::openai_client_auth::resolve_openai_client_auth;
use crate::types::ProviderHeaders;
use crate::utils::abort::{AbortSignal, ListenerId};

const PCM_RATE: u32 = 24_000;
const SETUP_TIMEOUT: Duration = Duration::from_secs(15);
const SETUP_TIMEOUT_MESSAGE: &str = "Realtime session setup timed out";
const ABORTED_MESSAGE: &str = "Realtime session aborted";
const CLOSED_MESSAGE: &str = "Realtime session closed";
const SOCKET_ERROR_MESSAGE: &str = "Realtime WebSocket error";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RealtimeRole {
    User,
    Assistant,
}

/// `RealtimeInput`; serializes to the TS union's JSON shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum RealtimeInput {
    Audio {
        data: String,
    },
    Text {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role: Option<RealtimeRole>,
    },
    Commit,
    Respond,
    Cancel,
    Clear,
    Handoff {
        handoff_id: String,
        text: String,
    },
    FunctionOutput {
        call_id: String,
        text: String,
    },
}

/// `RealtimeEvent`; serializes to the TS union's JSON shape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum RealtimeEvent {
    Updated {
        session_id: String,
    },
    Audio {
        data: String,
        sample_rate: u32,
        channels: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        samples_per_channel: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item_id: Option<String>,
    },
    InputDelta {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item_id: Option<String>,
    },
    InputDone {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item_id: Option<String>,
    },
    OutputDelta {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item_id: Option<String>,
    },
    OutputDone {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item_id: Option<String>,
    },
    ItemAdded {
        item: Value,
    },
    ItemDone {
        item_id: String,
    },
    Handoff {
        handoff_id: String,
        item_id: String,
        text: String,
    },
    ResponseDone {
        status: String,
    },
    Error {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
    },
    Closed {
        code: u16,
    },
}

pub type RealtimeEventHandler = Arc<dyn Fn(RealtimeEvent) + Send + Sync>;

#[derive(Clone)]
pub struct RealtimeOptions {
    pub model: String,
    pub base_url: String,
    pub api_key: Option<String>,
    pub headers: Option<ProviderHeaders>,
    pub instructions: Option<String>,
    pub voice: Option<String>,
    pub manual_turn: bool,
    pub transcription_model: Option<String>,
    pub signal: Option<AbortSignal>,
    pub on_event: RealtimeEventHandler,
}

/// An open session. Clones share one socket.
#[derive(Clone)]
pub struct RealtimeSession {
    shared: Arc<Shared>,
    outbound: mpsc::UnboundedSender<String>,
}

impl RealtimeSession {
    /// Queues one input frame; fails once the session closed.
    pub fn send(&self, input: RealtimeInput) -> Result<(), String> {
        if self.shared.state().closed {
            return Err(CLOSED_MESSAGE.into());
        }
        self.outbound
            .send(outbound(&input).to_string())
            .map_err(|_| String::from(CLOSED_MESSAGE))
    }

    /// Closes the socket; the handler then sees `closed` once.
    pub fn close(&self) {
        self.shared.finish(1000, None);
    }
}

struct SessionState {
    closed: bool,
    ready: bool,
    ready_tx: Option<oneshot::Sender<Result<(), String>>>,
    close_reason: Option<String>,
    pending_events: std::collections::VecDeque<RealtimeEvent>,
    delivering: bool,
}

struct Shared {
    state: Mutex<SessionState>,
    on_event: RealtimeEventHandler,
    shutdown: CancellationToken,
    abort_listener: Mutex<Option<(AbortSignal, ListenerId)>>,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, SessionState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn drain_events(&self) {
        loop {
            let next = {
                let mut state = self.state();
                match state.pending_events.pop_front() {
                    Some(event) => event,
                    None => {
                        state.delivering = false;
                        return;
                    }
                }
            };
            (self.on_event)(next);
        }
    }

    fn finish(&self, code: u16, reason: Option<String>) {
        let close_reason =
            reason.unwrap_or_else(|| format!("Realtime closed during setup ({code})"));
        let (should_drain, ready_tx) = {
            let mut state = self.state();
            if state.closed {
                return;
            }
            state.closed = true;
            state.close_reason = Some(close_reason.clone());
            let ready_tx = state.ready_tx.take();
            let should_drain = if state.ready {
                state
                    .pending_events
                    .push_back(RealtimeEvent::Closed { code });
                if state.delivering {
                    false
                } else {
                    state.delivering = true;
                    true
                }
            } else {
                false
            };
            (should_drain, ready_tx)
        };
        let listener = self
            .abort_listener
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some((signal, listener)) = listener {
            signal.remove_abort_listener(listener);
        }
        self.shutdown.cancel();
        if should_drain {
            self.drain_events();
        }
        if let Some(ready_tx) = ready_tx {
            let _ = ready_tx.send(Err(close_reason));
        }
    }

    /// Ends setup on timeout only when `receive` has not already transitioned to `ready`.
    /// Returns `true` when setup timed out before becoming ready (never emitting `Closed`),
    /// or `false` when `ready` was already set so the caller can await `ready_rx`.
    fn try_timeout(&self) -> bool {
        let mut state = self.state();
        if state.ready {
            return false;
        }
        if !state.closed {
            state.closed = true;
            state.close_reason = Some(SETUP_TIMEOUT_MESSAGE.into());
            let _ = state.ready_tx.take();
        }
        drop(state);
        let listener = self
            .abort_listener
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some((signal, listener)) = listener {
            signal.remove_abort_listener(listener);
        }
        self.shutdown.cancel();
        true
    }

    fn receive(&self, parsed: serde_json::Result<Value>) {
        if self.state().closed {
            return;
        }
        let Ok(value) = parsed else {
            self.finish(1002, Some("Invalid Realtime JSON".into()));
            return;
        };
        let Some(event) = decode(&value) else {
            return;
        };
        let (should_drain, ready_tx) = {
            let mut state = self.state();
            if state.closed {
                return;
            }
            if !state.ready
                && let RealtimeEvent::Error { message, code } = &event
            {
                let reason = format!("{}: {message}", code.as_deref().unwrap_or("error"));
                drop(state);
                self.finish(1006, Some(reason));
                return;
            }
            let ready_tx = if !state.ready && matches!(event, RealtimeEvent::Updated { .. }) {
                state.ready = true;
                state.ready_tx.take()
            } else {
                None
            };
            state.pending_events.push_back(event);
            let should_drain = if state.delivering {
                false
            } else {
                state.delivering = true;
                true
            };
            (should_drain, ready_tx)
        };
        // Deliver `Updated` before resolving `open_realtime_session`, so an immediate `session.close()`
        // or concurrent abort always observes `Updated` before `Closed`.
        if should_drain {
            self.drain_events();
        }
        if let Some(ready_tx) = ready_tx {
            let closed_reason = {
                let state = self.state();
                state.closed.then(|| {
                    state
                        .close_reason
                        .clone()
                        .unwrap_or_else(|| ABORTED_MESSAGE.into())
                })
            };
            match closed_reason {
                Some(reason) => {
                    let _ = ready_tx.send(Err(reason));
                }
                None => {
                    let _ = ready_tx.send(Ok(()));
                }
            }
        }
    }
}

/// Resolves on `session.updated`, never on the HTTP upgrade. Frames are base64 PCM16 mono at 24 kHz.
pub async fn open_realtime_session(options: RealtimeOptions) -> Result<RealtimeSession, String> {
    let RealtimeOptions {
        model,
        base_url,
        api_key,
        headers,
        instructions,
        voice,
        manual_turn,
        transcription_model,
        signal,
        on_event,
    } = options;
    if let Some(signal) = &signal {
        signal
            .throw_if_aborted()
            .map_err(|reason| reason.to_string())?;
    }
    let url = realtime_url(&base_url, &model)?;
    let auth = resolve_openai_client_auth("openai", api_key.as_deref(), headers.as_ref())?;
    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(|error| error.to_string())?;
    apply_headers(request.headers_mut(), &auth.api_key, auth.headers.as_ref());
    let update = session_update(
        instructions.as_deref(),
        voice.as_deref(),
        manual_turn,
        transcription_model.as_deref(),
    );
    let (ready_tx, mut ready_rx) = oneshot::channel();
    let shared = Arc::new(Shared {
        state: Mutex::new(SessionState {
            closed: false,
            ready: false,
            ready_tx: Some(ready_tx),
            close_reason: None,
            pending_events: std::collections::VecDeque::new(),
            delivering: false,
        }),
        on_event,
        shutdown: CancellationToken::new(),
        abort_listener: Mutex::new(None),
    });
    if let Some(signal) = signal {
        let weak = Arc::downgrade(&shared);
        let listener = signal.add_abort_listener(move |_| {
            if let Some(shared) = weak.upgrade() {
                shared.finish(1000, Some(ABORTED_MESSAGE.into()));
            }
        });
        // A listener added after the abort never fires, so an abort that landed after the check
        // above is read back here.
        let aborted = signal.aborted();
        *shared
            .abort_listener
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((signal, listener));
        if aborted {
            shared.finish(1000, Some(ABORTED_MESSAGE.into()));
        }
    }
    let (outbound_tx, outbound_rx) = mpsc::unbounded_channel();
    tokio::spawn(drive(Arc::clone(&shared), request, update, outbound_rx));
    let session = RealtimeSession {
        shared: Arc::clone(&shared),
        outbound: outbound_tx,
    };
    match tokio::time::timeout(SETUP_TIMEOUT, &mut ready_rx).await {
        Ok(Ok(Ok(()))) => Ok(session),
        Ok(Ok(Err(reason))) => Err(reason),
        Ok(Err(_)) => Err(String::from("Realtime closed during setup")),
        Err(_) => match ready_rx.try_recv() {
            Ok(Ok(())) => Ok(session),
            Ok(Err(reason)) => Err(reason),
            Err(_) => {
                if shared.try_timeout() {
                    Err(SETUP_TIMEOUT_MESSAGE.into())
                } else {
                    match ready_rx.await {
                        Ok(Ok(())) => Ok(session),
                        Ok(Err(reason)) => Err(reason),
                        Err(_) => Err(String::from("Realtime closed during setup")),
                    }
                }
            }
        },
    }
}

fn realtime_url(base_url: &str, model: &str) -> Result<url::Url, String> {
    let mut url = url::Url::parse(base_url).map_err(|error| error.to_string())?;
    let scheme = match url.scheme() {
        "https" => Some("wss"),
        "http" => Some("ws"),
        _ => None,
    };
    if let Some(scheme) = scheme {
        url.set_scheme(scheme)
            .map_err(|()| format!("Invalid Realtime URL: {base_url}"))?;
    }
    // TS `/\/(?:responses|realtime)?\/?$/`: the leftmost match is the longest suffix.
    let path = url.path();
    let trimmed = [
        "/responses/",
        "/realtime/",
        "/responses",
        "/realtime",
        "//",
        "/",
    ]
    .iter()
    .find_map(|suffix| path.strip_suffix(suffix))
    .unwrap_or(path);
    let path = format!("{trimmed}/realtime");
    url.set_path(&path);
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(name, _)| name != "model")
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    url.query_pairs_mut()
        .clear()
        .extend_pairs(kept)
        .append_pair("model", model);
    Ok(url)
}

fn apply_headers(target: &mut http::HeaderMap, api_key: &str, headers: Option<&ProviderHeaders>) {
    if let Ok(value) = http::HeaderValue::from_str(&format!("Bearer {api_key}")) {
        target.insert(http::header::AUTHORIZATION, value);
    }
    for (name, value) in headers.into_iter().flatten() {
        let Ok(name) = http::HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        match value {
            None => {
                target.remove(&name);
            }
            Some(value) => {
                if let Ok(value) = http::HeaderValue::from_str(value) {
                    target.insert(name, value);
                }
            }
        }
    }
}

fn session_update(
    instructions: Option<&str>,
    voice: Option<&str>,
    manual_turn: bool,
    transcription_model: Option<&str>,
) -> String {
    let pcm = json!({ "type": "audio/pcm", "rate": PCM_RATE });
    let mut input = Map::new();
    input.insert("format".into(), pcm.clone());
    input.insert(
        "turn_detection".into(),
        if manual_turn {
            Value::Null
        } else {
            json!({ "type": "server_vad", "interrupt_response": true, "create_response": true })
        },
    );
    if let Some(model) = transcription_model.filter(|model| !model.is_empty()) {
        input.insert("transcription".into(), json!({ "model": model }));
    }
    let mut output = Map::new();
    output.insert("format".into(), pcm);
    if let Some(voice) = voice {
        output.insert("voice".into(), json!(voice));
    }
    let mut session = Map::new();
    session.insert("type".into(), json!("realtime"));
    if let Some(instructions) = instructions {
        session.insert("instructions".into(), json!(instructions));
    }
    session.insert("output_modalities".into(), json!(["audio"]));
    session.insert("audio".into(), json!({ "input": input, "output": output }));
    json!({ "type": "session.update", "session": session }).to_string()
}

fn outbound(input: &RealtimeInput) -> Value {
    match input {
        RealtimeInput::Audio { data } => {
            json!({ "type": "input_audio_buffer.append", "audio": data })
        }
        RealtimeInput::Text { text, role } => {
            let (role, kind) = match role.unwrap_or(RealtimeRole::User) {
                RealtimeRole::User => ("user", "input_text"),
                RealtimeRole::Assistant => ("assistant", "output_text"),
            };
            json!({
                "type": "conversation.item.create",
                "item": { "type": "message", "role": role, "content": [{ "type": kind, "text": text }] },
            })
        }
        RealtimeInput::FunctionOutput { call_id, text } => json!({
            "type": "conversation.item.create",
            "item": { "type": "function_call_output", "call_id": call_id, "output": text },
        }),
        RealtimeInput::Handoff { handoff_id, text } => json!({
            "type": "conversation.handoff.append",
            "handoff_id": handoff_id,
            "output_text": text,
        }),
        RealtimeInput::Commit => json!({ "type": "input_audio_buffer.commit" }),
        RealtimeInput::Respond => json!({ "type": "response.create" }),
        RealtimeInput::Cancel => json!({ "type": "response.cancel" }),
        RealtimeInput::Clear => json!({ "type": "input_audio_buffer.clear" }),
    }
}

fn nullish(value: Option<&Value>) -> Option<&Value> {
    value.filter(|value| !value.is_null())
}

fn unsigned(value: Option<&Value>) -> Option<u32> {
    value?.as_u64().and_then(|value| u32::try_from(value).ok())
}

fn decode(value: &Value) -> Option<RealtimeEvent> {
    let object = value.as_object()?;
    let string = |key: &str| object.get(key).and_then(Value::as_str).map(str::to_owned);
    let item_id = string("item_id");
    let delta = object
        .get("delta")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let transcript = object
        .get("transcript")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let kind = object.get("type").and_then(Value::as_str)?;
    match kind {
        "session.updated" => {
            let session_id = object.get("session")?.as_object()?.get("id")?.as_str()?;
            Some(RealtimeEvent::Updated {
                session_id: session_id.to_owned(),
            })
        }
        "conversation.output_audio.delta"
        | "response.audio.delta"
        | "response.output_audio.delta" => {
            let data = nullish(object.get("delta"))
                .or_else(|| object.get("data"))?
                .as_str()?
                .to_owned();
            let (sample_rate, channels) = if kind == "conversation.output_audio.delta" {
                let channels =
                    nullish(object.get("channels")).or_else(|| object.get("num_channels"));
                (unsigned(object.get("sample_rate"))?, unsigned(channels)?)
            } else {
                (PCM_RATE, 1)
            };
            Some(RealtimeEvent::Audio {
                data,
                sample_rate,
                channels,
                samples_per_channel: unsigned(object.get("samples_per_channel")),
                item_id,
            })
        }
        "conversation.input_transcript.delta"
        | "conversation.item.input_audio_transcription.delta" => Some(RealtimeEvent::InputDelta {
            text: delta?,
            item_id,
        }),
        "conversation.input_transcript.turn_marked"
        | "conversation.item.input_audio_transcription.completed" => {
            Some(RealtimeEvent::InputDone {
                text: transcript?,
                item_id,
            })
        }
        "conversation.output_transcript.delta"
        | "response.output_text.delta"
        | "response.output_audio_transcript.delta" => Some(RealtimeEvent::OutputDelta {
            text: delta?,
            item_id,
        }),
        "response.output_audio_transcript.done" | "response.output_text.done" => {
            let text = nullish(object.get("transcript"))
                .or_else(|| object.get("text"))?
                .as_str()?
                .to_owned();
            Some(RealtimeEvent::OutputDone { text, item_id })
        }
        "conversation.item.added" => {
            let item = object.get("item").filter(|item| item.is_object())?;
            Some(RealtimeEvent::ItemAdded { item: item.clone() })
        }
        "conversation.item.done" => {
            let id = object.get("item")?.as_object()?.get("id")?.as_str()?;
            Some(RealtimeEvent::ItemDone {
                item_id: id.to_owned(),
            })
        }
        "conversation.handoff.requested" => Some(RealtimeEvent::Handoff {
            handoff_id: string("handoff_id")?,
            item_id: item_id.filter(|item_id| !item_id.is_empty())?,
            text: string("input_transcript")?,
        }),
        "response.done" => {
            let status = object
                .get("response")?
                .as_object()?
                .get("status")?
                .as_str()?;
            Some(RealtimeEvent::ResponseDone {
                status: status.to_owned(),
            })
        }
        "error" => {
            let error = object
                .get("error")
                .and_then(Value::as_object)
                .unwrap_or(object);
            Some(RealtimeEvent::Error {
                code: error.get("code").and_then(Value::as_str).map(str::to_owned),
                message: error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Realtime provider error")
                    .to_owned(),
            })
        }
        _ => None,
    }
}

async fn next_outbound(outbound: &mut Option<mpsc::UnboundedReceiver<String>>) -> Option<String> {
    match outbound {
        Some(outbound) => outbound.recv().await,
        None => std::future::pending().await,
    }
}

async fn drive(
    shared: Arc<Shared>,
    request: http::Request<()>,
    update: String,
    outbound: mpsc::UnboundedReceiver<String>,
) {
    let connect = tokio::select! {
        biased;
        () = shared.shutdown.cancelled() => return,
        connect = crate::utils::http_client::connect_websocket(request) => connect,
    };
    let Ok((socket, _response)) = connect else {
        shared.finish(1006, Some(SOCKET_ERROR_MESSAGE.into()));
        return;
    };
    let (mut sink, mut stream) = socket.split();
    let closed = shared.state().closed;
    if closed {
        let _ = sink.close().await;
        return;
    }
    if sink.send(Message::Text(update.into())).await.is_err() {
        shared.finish(1006, Some("Could not send Realtime session update".into()));
        let _ = sink.close().await;
        return;
    }
    let mut outbound = Some(outbound);
    loop {
        tokio::select! {
            biased;
            () = shared.shutdown.cancelled() => {
                // TS `socket.send` is synchronous, so frames accepted before the close go out first.
                if let Some(outbound) = outbound.as_mut() {
                    while let Ok(text) = outbound.try_recv() {
                        if sink.send(Message::Text(text.into())).await.is_err() {
                            break;
                        }
                    }
                }
                let _ = sink.close().await;
                return;
            }
            frame = next_outbound(&mut outbound) => match frame {
                Some(text) => {
                    if sink.send(Message::Text(text.into())).await.is_err() {
                        shared.finish(1006, Some(SOCKET_ERROR_MESSAGE.into()));
                    }
                }
                None => outbound = None,
            },
            message = stream.next() => match message {
                Some(Ok(Message::Text(text))) => shared.receive(serde_json::from_str(text.as_str())),
                Some(Ok(Message::Binary(data))) => shared.receive(serde_json::from_slice(&data)),
                Some(Ok(Message::Close(frame))) => {
                    shared.finish(frame.map_or(1005, |frame| u16::from(frame.code)), None);
                }
                Some(Ok(_)) => {}
                Some(Err(_)) => shared.finish(1006, Some(SOCKET_ERROR_MESSAGE.into())),
                None => shared.finish(1006, None),
            },
        }
    }
}

#[cfg(test)]
#[path = "openai_realtime_tests.rs"]
mod tests;
