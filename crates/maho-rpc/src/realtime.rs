//! senpi `modes/rpc/realtime.ts`: one private OpenAI Realtime audio stream per stdio connection. Audio and
//! transcripts never feed the session history or the host's event fanout; they leave only as `realtime_event`
//! records on this connection (senpi 1e72dc85b0).
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use maho_ai::api::openai_realtime::{
    RealtimeEvent, RealtimeEventHandler, RealtimeInput, RealtimeOptions, RealtimeSession,
    open_realtime_session,
};
use maho_ai::types::ProviderHeaders;
use maho_ai::utils::abort::AbortController;
use maho_core::agent_session::AgentSession;
use serde_json::Value;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The `start` input of the `realtime` command (senpi `RpcSessionCommand` realtime branch).
#[derive(Debug, Clone, Default, PartialEq)]
struct StartInput {
    model: Option<String>,
    instructions: Option<String>,
    voice: Option<String>,
    manual_turn: Option<bool>,
    transcription_model: Option<String>,
}

enum RealtimeRequest {
    Close,
    Start(StartInput),
    Input(RealtimeInput),
}

fn optional_string(input: &Value, field: &str) -> Result<Option<String>, String> {
    match input.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!("realtime input {field} must be a string")),
    }
}

fn parse_request(input: &Value) -> Result<RealtimeRequest, String> {
    let Some(fields) = input.as_object() else {
        return Err("realtime input must be an object".into());
    };
    let kind = fields
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| "realtime input needs a type".to_owned())?;
    match kind {
        "close" => Ok(RealtimeRequest::Close),
        "start" => Ok(RealtimeRequest::Start(StartInput {
            model: optional_string(input, "model")?.filter(|value| !value.is_empty()),
            instructions: optional_string(input, "instructions")?,
            voice: optional_string(input, "voice")?.filter(|value| !value.is_empty()),
            manual_turn: match input.get("manualTurn") {
                None | Some(Value::Null) => None,
                Some(Value::Bool(value)) => Some(*value),
                Some(_) => return Err("realtime input manualTurn must be a boolean".into()),
            },
            transcription_model: optional_string(input, "transcriptionModel")?
                .filter(|value| !value.is_empty()),
        })),
        "audio" | "text" | "commit" | "respond" | "cancel" | "clear" | "handoff"
        | "function_output" => serde_json::from_value::<RealtimeInput>(input.clone())
            .map(RealtimeRequest::Input)
            .map_err(|error| format!("invalid realtime input: {error}")),
        other => Err(format!("unknown realtime input type: {other}")),
    }
}

struct ActiveRealtime {
    id: u64,
    controller: AbortController,
    stream: Option<RealtimeSession>,
}

#[derive(Default)]
struct RealtimeState {
    next_id: u64,
    active: Option<ActiveRealtime>,
}

/// One connection's realtime stream (senpi `RpcRealtime`). The stdio rpc process owns one; a host binding has
/// none, so `realtime` is refused there.
#[derive(Default)]
pub struct RpcRealtime {
    state: Mutex<RealtimeState>,
}

impl RpcRealtime {
    /// Drops the stream and aborts a start still in setup (senpi `close`).
    pub fn close(&self) {
        let active = lock(&self.state).active.take();
        if let Some(active) = active {
            active.controller.abort(None);
            if let Some(stream) = &active.stream {
                stream.close();
            }
        }
    }

    fn close_if(&self, id: u64) {
        let active = {
            let mut state = lock(&self.state);
            if state.active.as_ref().is_some_and(|active| active.id == id) {
                state.active.take()
            } else {
                None
            }
        };
        if let Some(active) = active {
            active.controller.abort(None);
            if let Some(stream) = &active.stream {
                stream.close();
            }
        }
    }

    fn is_active(&self, id: u64) -> bool {
        lock(&self.state)
            .active
            .as_ref()
            .is_some_and(|active| active.id == id)
    }

    /// Handles one `realtime` command's `input`; events of a live stream go to `emit`.
    pub async fn handle(
        self: &Arc<Self>,
        session: &AgentSession,
        input: &Value,
        emit: RealtimeEventHandler,
    ) -> Result<(), String> {
        match parse_request(input)? {
            RealtimeRequest::Close => {
                self.close();
                Ok(())
            }
            RealtimeRequest::Input(input) => {
                let stream = lock(&self.state)
                    .active
                    .as_ref()
                    .and_then(|active| active.stream.clone());
                let Some(stream) = stream else {
                    return Err("Realtime session is not ready.".into());
                };
                stream.send(input)
            }
            RealtimeRequest::Start(start) => self.start(session, start, emit).await,
        }
    }

    async fn start(
        self: &Arc<Self>,
        session: &AgentSession,
        start: StartInput,
        emit: RealtimeEventHandler,
    ) -> Result<(), String> {
        let (id, signal) = {
            let mut state = lock(&self.state);
            if state.active.is_some() {
                return Err("Realtime session already active.".into());
            }
            let model = session.model();
            if model.provider != "openai" || model.api != "openai-responses" {
                return Err("Select an OpenAI Responses model before starting Realtime.".into());
            }
            state.next_id += 1;
            let controller = AbortController::new();
            let signal = controller.signal();
            state.active = Some(ActiveRealtime {
                id: state.next_id,
                controller,
                stream: None,
            });
            (state.next_id, signal)
        };
        let model = session.model();
        let auth = session
            .model_registry()
            .get_api_key_and_headers_for_session(&model, &session.session_id())
            .await;
        if signal.aborted() {
            self.close_if(id);
            return Err("Realtime session closed during setup.".into());
        }
        let auth = match auth {
            maho_core::model_registry::ResolvedRequestAuth::Resolved {
                auth,
                compatibility,
                ..
            } => (auth, compatibility.upstream_model_id),
            maho_core::model_registry::ResolvedRequestAuth::Failed { error, .. } => {
                self.close_if(id);
                return Err(error);
            }
        };
        let (auth, auth_upstream_model_id) = auth;
        let mut headers = ProviderHeaders::new();
        if let Some(model_headers) = &model.headers {
            for (name, value) in model_headers {
                headers.insert(name.clone(), Some(value.clone()));
            }
        }
        if let Some(auth_headers) = &auth.headers {
            for (name, value) in auth_headers {
                headers.insert(name.clone(), value.clone());
            }
        }
        let headers = (!headers.is_empty()).then_some(headers);
        let base_url = auth
            .base_url
            .clone()
            .or_else(|| Some(model.base_url.clone()))
            .unwrap_or_default();
        let realtime_model = start
            .model
            .or(auth_upstream_model_id)
            .or_else(|| model.upstream_model_id.clone())
            .unwrap_or_else(|| model.id.clone());
        let weak: Weak<RpcRealtime> = Arc::downgrade(self);
        let on_event: RealtimeEventHandler = Arc::new(move |event: RealtimeEvent| {
            let Some(realtime) = weak.upgrade() else {
                return;
            };
            let (deliver, closed) = realtime.deliver(id, &event);
            drop(closed);
            if deliver {
                emit(event);
            }
        });
        let opened = open_realtime_session(RealtimeOptions {
            model: realtime_model,
            base_url,
            api_key: auth.api_key.clone(),
            headers,
            instructions: start.instructions,
            voice: start.voice,
            manual_turn: start.manual_turn.unwrap_or(false),
            transcription_model: start.transcription_model,
            signal: Some(signal),
            on_event,
        })
        .await;
        if !self.is_active(id) {
            if let Ok(stream) = opened {
                stream.close();
            }
            return Err("Realtime session closed during setup.".into());
        }
        match opened {
            Ok(stream) => {
                let leftover = {
                    let mut state = lock(&self.state);
                    match state.active.as_mut() {
                        Some(active) if active.id == id => {
                            active.stream = Some(stream);
                            None
                        }
                        _ => Some(stream),
                    }
                };
                match leftover {
                    None => Ok(()),
                    Some(stream) => {
                        stream.close();
                        Err("Realtime session closed during setup.".into())
                    }
                }
            }
            Err(error) => {
                self.close_if(id);
                Err(error)
            }
        }
    }

    /// Whether an event of stream `id` still belongs to the live stream; a `closed` event ends that stream
    /// before it is delivered (senpi `onEvent`).
    fn deliver(&self, id: u64, event: &RealtimeEvent) -> (bool, Option<ActiveRealtime>) {
        let mut state = lock(&self.state);
        if !state.active.as_ref().is_some_and(|active| active.id == id) {
            return (false, None);
        }
        if matches!(event, RealtimeEvent::Closed { .. }) {
            return (true, state.active.take());
        }
        (true, None)
    }
}
