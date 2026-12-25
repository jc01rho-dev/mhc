//! The effect-bearing RPC commands (senpi `rpc/effect-commands.ts`): `abort`, `set_model`,
//! `set_thinking_level`, `dequeue_message`, `edit_queued_message` and `get_effect_status`. With an `effectId`
//! each one is a ledger effect, written `accepted` before it is applied and answered with its status; a
//! same-id retry replays the stored answer and performs nothing.
use crate::abort_grace::{ABORT_DEFAULT_GRACE_MS, ABORT_MAX_GRACE_MS, is_abort_grace_in_range};
use crate::client_admissions::ClientAdmissions;
use crate::effect_ledger::{EffectBegin, EffectLedger, EffectLedgerError, EffectPatch};
use crate::effect_outcome_copy::{
    context_budget_outcome, effect_outcomes, model_switch_error_outcome,
    provider_unavailable_outcome, unknown_model_outcome, unsupported_thinking_level_outcome,
};
use crate::effect_record::{
    EffectActor, EffectCommandKind, EffectIdConflict, EffectOutcome, EffectOutcomeKind,
    EffectState, EffectStatus, QueuedChangeAnswer,
};
use crate::effect_session::{EffectSession, QueuedChangeStatus, SetModelError};
use crate::effect_transcript_lookup::{
    EffectLookup, TranscriptUnreadable, lookup_effect_in_transcript,
};
use crate::rpc_types::{
    RPC_ERROR_CONTEXT_BUDGET, RPC_ERROR_EFFECT_ID_CONFLICT, RPC_ERROR_INVALID_ARGUMENT,
    RPC_ERROR_MODEL_NOT_FOUND, RPC_ERROR_PROVIDER_UNAVAILABLE, RPC_ERROR_SESSION_IDENTITY_MISMATCH,
    RPC_ERROR_TRANSCRIPT_UNREADABLE,
};
use crate::session_control_actions_data::unsupported_thinking_level;
use futures::future::BoxFuture;
use serde_json::{Map, Value, json};
use std::sync::Arc;
use std::time::Duration;

pub struct EffectCommandContext {
    pub session: Arc<dyn EffectSession>,
    pub by: EffectActor,
    /// The routing handle this session is answered on, absent on a classic connection.
    pub session_id: Option<String>,
}

fn respond(id: &Value, command: &str, data: Option<Value>) -> Value {
    let mut response = Map::new();
    if !id.is_null() {
        response.insert("id".into(), id.clone());
    }
    response.insert("type".into(), "response".into());
    response.insert("command".into(), command.into());
    response.insert("success".into(), true.into());
    if let Some(data) = data {
        response.insert("data".into(), data);
    }
    Value::Object(response)
}

fn refuse(
    id: &Value,
    command: &str,
    message: &str,
    error_code: Option<&str>,
    error_data: Option<Value>,
) -> Value {
    let mut response = Map::new();
    if !id.is_null() {
        response.insert("id".into(), id.clone());
    }
    response.insert("type".into(), "response".into());
    response.insert("command".into(), command.into());
    response.insert("success".into(), false.into());
    response.insert("error".into(), message.into());
    if let Some(code) = error_code {
        response.insert("errorCode".into(), code.into());
    }
    if let Some(data) = error_data {
        response.insert("errorData".into(), data);
    }
    Value::Object(response)
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// senpi `effectAnswer`.
pub fn effect_answer(status: &EffectStatus, session_id: Option<&str>, replayed: bool) -> Value {
    let mut effect = status.clone();
    if session_id.is_some() {
        effect.session_id = session_id.map(str::to_owned);
    }
    let mut answer = json!({
        "effectId": status.effect_id,
        "state": status.state,
        "effect": effect,
    });
    if replayed {
        answer["replayed"] = true.into();
    }
    answer
}

/// senpi `beginEffect`: `Ok(begin)`, or `Err(response)` for an `effect_id_conflict`.
pub async fn begin_effect(
    ctx: &EffectCommandContext,
    kind: EffectCommandKind,
    command: &Value,
    effect_id: &str,
    model_request: Option<crate::effect_record::ModelRequest>,
) -> Result<Result<EffectBegin, Value>, EffectLedgerError> {
    let ledger = EffectLedger::for_session(&ctx.session).await;
    match ledger
        .begin(kind, effect_id, command, ctx.by.clone(), model_request)
        .await
    {
        Ok(begin) => Ok(Ok(begin)),
        Err(EffectLedgerError::Conflict(conflict)) => {
            Ok(Err(conflict_response(command, &conflict)))
        }
        Err(error) => Err(error),
    }
}

/// What a command carrying this effect id would be answered from the ledger, with nothing recorded (a dry run):
/// `Ok(Some(status))` to replay, `Ok(None)` for a fresh id, `Err(response)` for the `effect_id_conflict` of another
/// payload (senpi `recordedEffect`).
pub async fn recorded_effect(
    session: &Arc<dyn EffectSession>,
    kind: EffectCommandKind,
    command: &Value,
    effect_id: &str,
) -> Result<Result<Option<EffectStatus>, Value>, EffectLedgerError> {
    let ledger = EffectLedger::for_session(session).await;
    match ledger.recorded(kind, effect_id, command) {
        Ok(status) => Ok(Ok(status)),
        Err(EffectLedgerError::Conflict(conflict)) => {
            Ok(Err(conflict_response(command, &conflict)))
        }
        Err(error) => Err(error),
    }
}

fn conflict_response(command: &Value, conflict: &EffectIdConflict) -> Value {
    refuse(
        &command["id"],
        command["type"].as_str().unwrap_or_default(),
        &conflict.to_string(),
        Some(RPC_ERROR_EFFECT_ID_CONFLICT),
        Some(json!({
            "effectId": conflict.effect_id,
            "reason": EffectIdConflict::REASON,
            "action": EffectIdConflict::ACTION,
        })),
    )
}

/// senpi `isEffectBegin`.
pub fn is_effect_begin(value: &Result<EffectBegin, Value>) -> bool {
    value.is_ok()
}

fn invalid_grace(command: &Value) -> Option<Value> {
    let grace = command.get("graceMs").filter(|grace| !grace.is_null())?;
    if is_abort_grace_in_range(grace) {
        return None;
    }
    Some(refuse(
        &command["id"],
        "abort",
        &format!("graceMs must be an integer from 0 to {ABORT_MAX_GRACE_MS}"),
        Some(RPC_ERROR_INVALID_ARGUMENT),
        Some(json!({
            "reason": "invalid_grace_ms",
            "action": format!("send graceMs as a whole number of milliseconds from 0 to {ABORT_MAX_GRACE_MS}"),
        })),
    ))
}

/// Begin the effect when the command carries an id. `Err(response)` is the answer to send as is.
async fn begin_if_effect(
    ctx: &EffectCommandContext,
    kind: EffectCommandKind,
    command: &Value,
    model_request: Option<crate::effect_record::ModelRequest>,
) -> Result<Option<EffectBegin>, Value> {
    let Some(effect_id) = command["effectId"].as_str() else {
        return Ok(None);
    };
    match begin_effect(ctx, kind, command, effect_id, model_request).await {
        Ok(Ok(begin)) => Ok(Some(begin)),
        Ok(Err(response)) => Err(response),
        Err(error) => Err(refuse(
            &command["id"],
            command["type"].as_str().unwrap_or_default(),
            &error.to_string(),
            None,
            None,
        )),
    }
}

fn transitioned(
    ledger: Option<&Arc<EffectLedger>>,
    effect_id: Option<&str>,
    state: EffectState,
    patch: EffectPatch,
) -> Option<EffectStatus> {
    ledger?.transition(effect_id?, state, patch).ok()
}

/// `abort`: with `clearQueue` the queued inputs are drained (each gets a `cleared` receipt) before the
/// abort; with `awaitIdle` the answer waits until the session is idle or `graceMs` passes. `dispatch` runs
/// the abort and resolves once it settled; `idle` resolves on the next time the session is idle.
pub async fn run_abort(
    ctx: &EffectCommandContext,
    command: &Value,
    dispatch: BoxFuture<'static, ()>,
) -> Value {
    run_abort_dispatched(ctx, command, dispatch, None).await
}

/// run_abort with dispatched: fields the dispatch decided (a Stop's kept inputs, senpi#7985) added to the
/// answer. `dispatched` resolves once the dispatch decided them, so it is awaited only where the dispatch is
/// spawned: a replayed abort dispatches nothing and has nothing to add.
pub async fn run_abort_dispatched(
    ctx: &EffectCommandContext,
    command: &Value,
    dispatch: BoxFuture<'static, ()>,
    dispatched: Option<BoxFuture<'static, Value>>,
) -> Value {
    if let Some(invalid) = invalid_grace(command) {
        return invalid;
    }
    let id = &command["id"];
    let effect_id = command["effectId"].as_str();
    let await_idle = command["awaitIdle"] == true;
    let clear_queue = command["clearQueue"] == true;
    let quiesced = await_idle || clear_queue;
    match begin_if_effect(ctx, EffectCommandKind::Abort, command, None).await {
        Err(response) => return response,
        Ok(Some(EffectBegin::Replay(status))) => {
            return respond(
                id,
                "abort",
                Some(effect_answer(&status, ctx.session_id.as_deref(), true)),
            );
        }
        Ok(_) => {}
    }
    let admissions = ClientAdmissions::for_session(&ctx.session).await;
    let streaming = ctx.session.is_streaming();
    let mut cleared = 0;
    if clear_queue {
        admissions.clear_queued();
        cleared = ctx.session.clear_queue(true);
    }
    let noted = admissions.note_abort(ctx.by.clone(), effect_id.map(str::to_owned));
    // No turn to name: once this abort settled, forget it, unless a newer abort has been recorded since.
    let forgetting = admissions.clone();
    // Dispatched before the ledger moves, like senpi's `dispatch()`; it runs on past any grace window.
    let mut aborting = tokio::spawn(async move {
        dispatch.await;
        if !streaming {
            forgetting.forget_abort(&noted);
        }
    });
    let ledger = match effect_id {
        Some(_) => Some(EffectLedger::for_session(&ctx.session).await),
        None => None,
    };
    let mut status = if streaming {
        transitioned(
            ledger.as_ref(),
            effect_id,
            EffectState::Applied,
            EffectPatch::default(),
        )
    } else {
        transitioned(
            ledger.as_ref(),
            effect_id,
            EffectState::Done,
            EffectPatch {
                disposition: Some("no_active_turn".into()),
                ..Default::default()
            },
        )
    };
    // What the dispatch decided (a Stop's kept inputs), once it has run.
    let decided = futures::future::OptionFuture::from(dispatched).await;
    if !quiesced {
        let data = match (&status, decided) {
            (Some(status), Some(decided)) => {
                let mut data = object(effect_answer(status, ctx.session_id.as_deref(), false));
                data.extend(object(decided));
                Some(Value::Object(data))
            }
            (Some(status), None) => Some(effect_answer(status, ctx.session_id.as_deref(), false)),
            (None, Some(decided)) => Some(Value::Object(object(decided))),
            (None, None) => None,
        };
        return respond(id, "abort", data);
    }
    let idle = if await_idle {
        let grace = command["graceMs"]
            .as_f64()
            .map_or(ABORT_DEFAULT_GRACE_MS, |grace| grace as u64);
        let settled = tokio::time::timeout(Duration::from_millis(grace), &mut aborting).await;
        matches!(settled, Ok(Ok(()))) && !ctx.session.is_streaming()
    } else {
        !streaming
    };
    // The ledger moves an applied abort to `done` on `agent_idle`; read it again after the wait.
    if let (Some(ledger), Some(effect_id)) = (&ledger, effect_id) {
        status = ledger.status(effect_id, None).or(status);
    }
    let mut data = status
        .as_ref()
        .map(|status| object(effect_answer(status, ctx.session_id.as_deref(), false)))
        .unwrap_or_default();
    data.insert("stopped".into(), idle.into());
    data.insert("idle".into(), idle.into());
    data.insert("cleared".into(), cleared.into());
    if let Some(decided) = decided {
        data.extend(object(decided));
    }
    respond(id, "abort", Some(Value::Object(data)))
}

fn replayed_status(status: &EffectStatus, command: &str) -> &'static str {
    match status.outcome.as_ref().map(|outcome| outcome.kind) {
        Some(EffectOutcomeKind::AlreadyDelivered) => "already_delivered",
        Some(EffectOutcomeKind::NotFound) => "not_found",
        Some(EffectOutcomeKind::Conflict) => "conflict",
        _ if command == "dequeue_message" => "removed",
        _ => "edited",
    }
}

fn answer_fields(data: &mut Map<String, Value>, answer: Option<&QueuedChangeAnswer>) {
    if let Some(answer) = answer {
        data.extend(object(serde_json::to_value(answer).unwrap_or(Value::Null)));
    }
}

/// `dequeue_message` / `edit_queued_message`: one queued input, by `queuedId`.
pub async fn run_queued_input_change(ctx: &EffectCommandContext, command: &Value) -> Value {
    let id = &command["id"];
    let name = command["type"].as_str().unwrap_or_default();
    let dequeue = name == "dequeue_message";
    let kind = if dequeue {
        EffectCommandKind::Dequeue
    } else {
        EffectCommandKind::EditQueued
    };
    let effect_id = command["effectId"].as_str();
    let queued_id = command["queuedId"].as_str().unwrap_or_default();
    match begin_if_effect(ctx, kind, command, None).await {
        Err(response) => return response,
        Ok(Some(EffectBegin::Replay(replay))) => {
            let mut data = Map::new();
            data.insert("queuedId".into(), queued_id.into());
            data.insert("status".into(), replayed_status(&replay, name).into());
            answer_fields(&mut data, replay.answer.as_ref());
            if let Some(outcome) = &replay.outcome {
                data.insert("reason".into(), json!(outcome.reason));
                data.insert("action".into(), json!(outcome.action));
            }
            data.extend(object(effect_answer(
                &replay,
                ctx.session_id.as_deref(),
                true,
            )));
            return respond(id, name, Some(Value::Object(data)));
        }
        Ok(_) => {}
    }
    let client_message_id = ctx
        .session
        .queued_inputs()
        .into_iter()
        .find(|input| input.queued_id == queued_id)
        .and_then(|input| input.client_message_id);
    let text = (!dequeue).then(|| command["text"].as_str().unwrap_or_default().to_owned());
    let status = match ctx
        .session
        .change_queued_input(
            queued_id,
            text.clone(),
            command["expectedRevision"].as_u64(),
            effect_id.map(str::to_owned),
        )
        .await
    {
        Ok(status) => status,
        Err(error) => return refuse(id, name, &error, None, None),
    };
    // Read right after the change: the revision the answer reports is the one it made or met.
    let current = ctx
        .session
        .queued_inputs()
        .into_iter()
        .find(|input| input.queued_id == queued_id);
    // A durable input is restored from its admission record on reopen: that record must carry the edit.
    if status == QueuedChangeStatus::Edited
        && let (Some(client_message_id), Some(text)) = (&client_message_id, &text)
    {
        ClientAdmissions::for_session(&ctx.session)
            .await
            .edit_queued_text(client_message_id, text);
    }
    let outcome = match status {
        QueuedChangeStatus::AlreadyDelivered => {
            Some(effect_outcomes::QUEUED_INPUT_ALREADY_DELIVERED.outcome())
        }
        QueuedChangeStatus::NotFound => Some(effect_outcomes::QUEUED_INPUT_NOT_FOUND.outcome()),
        QueuedChangeStatus::Conflict => Some(effect_outcomes::QUEUED_INPUT_CONFLICT.outcome()),
        _ => None,
    };
    let answer = match (status, &current) {
        (QueuedChangeStatus::Edited, Some(current)) => Some(QueuedChangeAnswer {
            text: Some(current.text.clone()),
            revision: Some(current.revision),
            current_revision: None,
        }),
        (QueuedChangeStatus::Conflict, Some(current)) => Some(QueuedChangeAnswer {
            text: None,
            revision: None,
            current_revision: Some(current.revision),
        }),
        _ => None,
    };
    // The receipt keeps the answer too: a same-id retry must answer exactly as this call did.
    let ledger = match effect_id {
        Some(_) => Some(EffectLedger::for_session(&ctx.session).await),
        None => None,
    };
    let recorded = match &outcome {
        None => transitioned(
            ledger.as_ref(),
            effect_id,
            EffectState::Done,
            EffectPatch {
                disposition: Some(status.as_str().into()),
                outcome: None,
                answer: answer.clone(),
                ..Default::default()
            },
        ),
        Some(outcome) => transitioned(
            ledger.as_ref(),
            effect_id,
            EffectState::Failed,
            EffectPatch {
                disposition: None,
                outcome: Some(outcome.clone()),
                answer: answer.clone(),
                ..Default::default()
            },
        ),
    };
    let mut data = Map::new();
    data.insert("queuedId".into(), queued_id.into());
    data.insert("status".into(), status.as_str().into());
    answer_fields(&mut data, answer.as_ref());
    if let Some(outcome) = &outcome {
        data.insert("reason".into(), json!(outcome.reason));
        data.insert("action".into(), json!(outcome.action));
    }
    if let Some(recorded) = &recorded {
        data.extend(object(effect_answer(
            recorded,
            ctx.session_id.as_deref(),
            false,
        )));
    }
    respond(id, name, Some(Value::Object(data)))
}

struct TrackedModelRequest {
    id: Value,
    effect_id: String,
    provider: String,
    model_id: String,
    expected_durable: String,
    session_id: Option<String>,
}

fn is_tracked_current(
    ledger: &EffectLedger,
    session: &dyn EffectSession,
    effect_id: &str,
    expected_durable: &str,
) -> bool {
    session.durable_session_id() == expected_durable
        && ledger
            .status(effect_id, None)
            .is_some_and(|status| status.state == EffectState::Accepted)
}

fn defer_tracked_model(
    ledger: &Arc<EffectLedger>,
    session: &Arc<dyn EffectSession>,
    req: TrackedModelRequest,
) -> Value {
    if session.durable_session_id() != req.expected_durable {
        return refuse(
            &req.id,
            "set_model",
            "Session identity changed",
            Some(RPC_ERROR_SESSION_IDENTITY_MISMATCH),
            None,
        );
    }
    // Capture the runtime handle while on an async worker so an `AgentIdle` emitted from a
    // non-Tokio thread can still schedule the deferred delivery.
    let runtime = tokio::runtime::Handle::try_current().ok();
    // A deferred selection is installed only once its receipt is accepted; a refused request must
    // never supersede the waiting entry left by an earlier selection.
    let Ok(status) = ledger.transition(
        &req.effect_id,
        EffectState::Accepted,
        EffectPatch {
            disposition: Some("turn_active".into()),
            ..Default::default()
        },
    ) else {
        return refuse(
            &req.id,
            "set_model",
            "Model change receipt is no longer pending",
            None,
            None,
        );
    };
    let answer = respond(
        &req.id,
        "set_model",
        Some(effect_answer(&status, req.session_id.as_deref(), false)),
    );
    // The waiting-model closures live inside the ledger, so they hold it weakly: a strong capture
    // would keep the ledger and its session alive forever if the entry is never taken.
    let cancel_ledger = Arc::downgrade(ledger);
    let cancel_session = Arc::clone(session);
    let cancel_effect_id = req.effect_id.clone();
    let cancel_expected = req.expected_durable.clone();
    let on_cancel: Arc<dyn Fn(EffectOutcome) + Send + Sync> = Arc::new(move |outcome| {
        let Some(cancel_ledger) = cancel_ledger.upgrade() else {
            return;
        };
        if is_tracked_current(
            &cancel_ledger,
            cancel_session.as_ref(),
            &cancel_effect_id,
            &cancel_expected,
        ) {
            let _ = cancel_ledger.transition(
                &cancel_effect_id,
                EffectState::Failed,
                EffectPatch {
                    outcome: Some(outcome),
                    ..Default::default()
                },
            );
        }
    });
    let resume_ledger = Arc::downgrade(ledger);
    let resume_session = Arc::clone(session);
    let resume_runtime = runtime.clone();
    let on_idle: Arc<dyn Fn(u64) + Send + Sync> = Arc::new(move |waiting_id| {
        let Some(handle) = resume_runtime
            .clone()
            .or_else(|| tokio::runtime::Handle::try_current().ok())
        else {
            return;
        };
        let Some(ledger) = resume_ledger.upgrade() else {
            return;
        };
        let session = Arc::clone(&resume_session);
        let resume_req = TrackedModelRequest {
            id: req.id.clone(),
            effect_id: req.effect_id.clone(),
            provider: req.provider.clone(),
            model_id: req.model_id.clone(),
            expected_durable: req.expected_durable.clone(),
            session_id: req.session_id.clone(),
        };
        handle.spawn(async move {
            let ledger_for_delivery = Arc::clone(&ledger);
            ledger
                .order_model(async move {
                    if !ledger_for_delivery.take_waiting_model_if(waiting_id) {
                        return;
                    }
                    if is_tracked_current(
                        &ledger_for_delivery,
                        session.as_ref(),
                        &resume_req.effect_id,
                        &resume_req.expected_durable,
                    ) {
                        let _ =
                            deliver_tracked_model_locked(ledger_for_delivery, session, resume_req)
                                .await;
                    }
                })
                .await;
        });
    });
    let waiting_id = ledger.install_waiting_model(Arc::clone(&on_cancel), Arc::clone(&on_idle));
    // Re-check streaming/abort state after installation so an `AgentIdle` or `SessionAbort` that
    // raced with the synchronous `turn_active` transition cannot strand the receipt.
    if session.current_abort_source().is_some() {
        if ledger.take_waiting_model_if(waiting_id) {
            on_cancel(EffectOutcome {
                kind: EffectOutcomeKind::Refused,
                reason: Some("interrupted".into()),
                detail: None,
                action: None,
                abort_source: None,
                aborted_by: None,
            });
        }
    } else if !session.is_streaming() {
        // Compaction is read once: it can end between two reads, and then neither branch would run.
        if session.is_compacting() {
            // Compaction settling without an active streaming turn does not emit `AgentIdle` (senpi#3931):
            // wait for the session's work to settle, then apply the held switch.
            if let Some(handle) = runtime
                .clone()
                .or_else(|| tokio::runtime::Handle::try_current().ok())
            {
                let wait_session = Arc::clone(session);
                let wait_on_idle = Arc::clone(&on_idle);
                handle.spawn(async move {
                    wait_session.wait_for_session_work().await;
                    wait_on_idle(waiting_id);
                });
            } else if ledger.take_waiting_model_if(waiting_id) {
                // Unlike the idle path, no later `AgentIdle` would retry this switch: fail it now.
                on_cancel(EffectOutcome {
                    kind: EffectOutcomeKind::Error,
                    reason: Some("no_runtime".into()),
                    detail: Some("no async runtime could wait for compaction to settle".into()),
                    action: Some("send set_model again with a new effectId".into()),
                    abort_source: None,
                    aborted_by: None,
                });
            }
        } else {
            on_idle(waiting_id);
        }
    }
    answer
}

/// Runs tracked model admission, availability refresh, switch and receipt settlement under `model_tail`.
fn deliver_tracked_model_locked(
    ledger: Arc<EffectLedger>,
    session: Arc<dyn EffectSession>,
    req: TrackedModelRequest,
) -> BoxFuture<'static, Value> {
    Box::pin(async move {
        if session.durable_session_id() != req.expected_durable {
            return refuse(
                &req.id,
                "set_model",
                "Session identity changed",
                Some(RPC_ERROR_SESSION_IDENTITY_MISMATCH),
                None,
            );
        }
        if !is_tracked_current(
            &ledger,
            session.as_ref(),
            &req.effect_id,
            &req.expected_durable,
        ) {
            return match ledger.status(&req.effect_id, None) {
                Some(status) => respond(
                    &req.id,
                    "set_model",
                    Some(effect_answer(&status, req.session_id.as_deref(), false)),
                ),
                None => refuse(
                    &req.id,
                    "set_model",
                    "Session identity changed",
                    Some(RPC_ERROR_SESSION_IDENTITY_MISMATCH),
                    None,
                ),
            };
        }
        if session.is_streaming() || session.is_compacting() {
            return defer_tracked_model(&ledger, &session, req);
        }
        if !session.has_availability_snapshot() {
            session.refresh_availability().await;
            if session.durable_session_id() != req.expected_durable {
                return refuse(
                    &req.id,
                    "set_model",
                    "Session identity changed",
                    Some(RPC_ERROR_SESSION_IDENTITY_MISMATCH),
                    None,
                );
            }
            if !is_tracked_current(
                &ledger,
                session.as_ref(),
                &req.effect_id,
                &req.expected_durable,
            ) {
                return match ledger.status(&req.effect_id, None) {
                    Some(status) => respond(
                        &req.id,
                        "set_model",
                        Some(effect_answer(&status, req.session_id.as_deref(), false)),
                    ),
                    None => refuse(
                        &req.id,
                        "set_model",
                        "Model not found or unavailable",
                        None,
                        None,
                    ),
                };
            }
            if !session.has_availability_snapshot() {
                // cold tracked request: do not fall back to a blocking registry read.
                let failed = ledger
                    .transition(
                        &req.effect_id,
                        EffectState::Failed,
                        EffectPatch {
                            outcome: Some(EffectOutcome {
                                kind: EffectOutcomeKind::Error,
                                reason: None,
                                detail: None,
                                action: None,
                                abort_source: None,
                                aborted_by: None,
                            }),
                            ..Default::default()
                        },
                    )
                    .ok();
                return refuse(
                    &req.id,
                    "set_model",
                    "Model not found or unavailable",
                    None,
                    failed.map(|failed| effect_answer(&failed, req.session_id.as_deref(), false)),
                );
            }
            if session.is_streaming() || session.is_compacting() {
                return defer_tracked_model(&ledger, &session, req);
            }
        }
        let model = match session
            .find_available_model(&req.provider, &req.model_id)
            .await
        {
            Ok(model) => model,
            Err(error) => {
                let failed = ledger
                    .transition(
                        &req.effect_id,
                        EffectState::Failed,
                        EffectPatch {
                            outcome: Some(model_switch_error_outcome(&error)),
                            ..Default::default()
                        },
                    )
                    .ok();
                return refuse(
                    &req.id,
                    "set_model",
                    &error,
                    None,
                    failed.map(|failed| effect_answer(&failed, req.session_id.as_deref(), false)),
                );
            }
        };
        if !is_tracked_current(
            &ledger,
            session.as_ref(),
            &req.effect_id,
            &req.expected_durable,
        ) {
            return match ledger.status(&req.effect_id, None) {
                Some(status) if session.durable_session_id() == req.expected_durable => respond(
                    &req.id,
                    "set_model",
                    Some(effect_answer(&status, req.session_id.as_deref(), false)),
                ),
                _ => refuse(
                    &req.id,
                    "set_model",
                    "Session identity changed",
                    Some(RPC_ERROR_SESSION_IDENTITY_MISMATCH),
                    None,
                ),
            };
        }
        if session.is_streaming() || session.is_compacting() {
            return defer_tracked_model(&ledger, &session, req);
        }
        let Some(model) = model else {
            let failed = ledger
                .transition(
                    &req.effect_id,
                    EffectState::Failed,
                    EffectPatch {
                        outcome: Some(unknown_model_outcome(&req.provider, &req.model_id)),
                        ..Default::default()
                    },
                )
                .ok();
            return refuse(
                &req.id,
                "set_model",
                &format!("Model not found: {}/{}", req.provider, req.model_id),
                Some(RPC_ERROR_MODEL_NOT_FOUND),
                failed.map(|failed| effect_answer(&failed, req.session_id.as_deref(), false)),
            );
        };
        let system_prompt_name = match session
            .set_model(&req.provider, &req.model_id, Some(req.effect_id.clone()))
            .await
        {
            Ok(name) => name,
            Err(SetModelError::Other(message)) => {
                let failed = ledger
                    .transition(
                        &req.effect_id,
                        EffectState::Failed,
                        EffectPatch {
                            outcome: Some(model_switch_error_outcome(&message)),
                            ..Default::default()
                        },
                    )
                    .ok();
                return refuse(
                    &req.id,
                    "set_model",
                    &message,
                    None,
                    failed.map(|failed| effect_answer(&failed, req.session_id.as_deref(), false)),
                );
            }
            Err(error) => {
                let (outcome, code, message) = match error {
                    SetModelError::ContextBudget(message) => (
                        context_budget_outcome(&message),
                        RPC_ERROR_CONTEXT_BUDGET,
                        message,
                    ),
                    SetModelError::ProviderUnavailable(message) => (
                        provider_unavailable_outcome(&message),
                        RPC_ERROR_PROVIDER_UNAVAILABLE,
                        message,
                    ),
                    SetModelError::Other(_) => unreachable!("handled above"),
                };
                let failed = ledger
                    .transition(
                        &req.effect_id,
                        EffectState::Failed,
                        EffectPatch {
                            outcome: Some(outcome),
                            ..Default::default()
                        },
                    )
                    .ok();
                return refuse(
                    &req.id,
                    "set_model",
                    &message,
                    Some(code),
                    failed.map(|failed| effect_answer(&failed, req.session_id.as_deref(), false)),
                );
            }
        };
        // Still holding `model_tail`: check pending compaction hold and settle the receipt atomically
        // so no concurrent selection can interleave between `set_model` and `transition`.
        if session.has_pending_model_switch() {
            let _ = ledger.transition(
                &req.effect_id,
                EffectState::Accepted,
                EffectPatch {
                    disposition: Some("compaction".into()),
                    ..Default::default()
                },
            );
        } else if ledger
            .status(&req.effect_id, None)
            .is_none_or(|status| status.state != EffectState::Done)
        {
            let _ = ledger.transition(
                &req.effect_id,
                EffectState::Done,
                EffectPatch {
                    disposition: Some("applied".into()),
                    ..Default::default()
                },
            );
        }
        let mut data = object(model);
        data.insert("systemPromptName".into(), json!(system_prompt_name));
        if let Some(status) = ledger.status(&req.effect_id, None) {
            data.extend(object(effect_answer(
                &status,
                req.session_id.as_deref(),
                false,
            )));
        }
        respond(&req.id, "set_model", Some(Value::Object(data)))
    })
}

pub async fn run_set_model(ctx: &EffectCommandContext, command: &Value) -> Value {
    let id = &command["id"];
    let effect_id_val = command.get("effectId").filter(|v| !v.is_null());
    let scope_val = command.get("scope").filter(|v| !v.is_null());
    let effect_id = effect_id_val.and_then(Value::as_str);
    let provider = command["provider"].as_str().unwrap_or_default();
    let model_id = command["modelId"].as_str().unwrap_or_default();
    let scope = scope_val.and_then(Value::as_str);
    let has_settings_revision = command
        .get("settingsRevision")
        .is_some_and(|v| !v.is_null());
    let has_expected_durable = command
        .get("expectedDurableSessionId")
        .is_some_and(|v| !v.is_null());
    let settings_revision = command["settingsRevision"].as_str();
    let expected_durable = command["expectedDurableSessionId"].as_str();
    let tracked = has_settings_revision || has_expected_durable;
    if tracked {
        if scope != Some("session")
            || !crate::model_apply_identity::valid_model_apply_id(effect_id)
            || !crate::model_apply_identity::valid_model_apply_id(settings_revision)
            || expected_durable.is_none_or(str::is_empty)
        {
            return refuse(
                id,
                "set_model",
                "Invalid session model request",
                Some(RPC_ERROR_INVALID_ARGUMENT),
                None,
            );
        }
        let expected = expected_durable.unwrap_or_default();
        if ctx.session.durable_session_id() != expected {
            return refuse(
                id,
                "set_model",
                "Session identity changed",
                Some(RPC_ERROR_SESSION_IDENTITY_MISMATCH),
                None,
            );
        }
        let effect_id_str = effect_id.unwrap_or_default();
        let revision_str = settings_revision.unwrap_or_default();
        let model_request = Some(crate::effect_record::ModelRequest {
            provider: provider.to_owned(),
            model_id: model_id.to_owned(),
            settings_revision: revision_str.to_owned(),
        });
        let ledger = EffectLedger::for_session(&ctx.session).await;
        let ledger_for_work = Arc::clone(&ledger);
        let session = Arc::clone(&ctx.session);
        return ledger
            .order_model(async move {
                if session.durable_session_id() != expected {
                    return refuse(
                        id,
                        "set_model",
                        "Session identity changed",
                        Some(RPC_ERROR_SESSION_IDENTITY_MISMATCH),
                        None,
                    );
                }
                match begin_if_effect(ctx, EffectCommandKind::SetModel, command, model_request)
                    .await
                {
                    Err(response) => return response,
                    Ok(Some(EffectBegin::Replay(status))) => {
                        return respond(
                            id,
                            "set_model",
                            Some(effect_answer(&status, ctx.session_id.as_deref(), true)),
                        );
                    }
                    Ok(_) => {}
                }
                if session.durable_session_id() != expected {
                    return refuse(
                        id,
                        "set_model",
                        "Session identity changed",
                        Some(RPC_ERROR_SESSION_IDENTITY_MISMATCH),
                        None,
                    );
                }
                ledger_for_work.supersede_waiting_model();
                deliver_tracked_model_locked(
                    ledger_for_work,
                    session,
                    TrackedModelRequest {
                        id: id.clone(),
                        effect_id: effect_id_str.to_owned(),
                        provider: provider.to_owned(),
                        model_id: model_id.to_owned(),
                        expected_durable: expected.to_owned(),
                        session_id: ctx.session_id.clone(),
                    },
                )
                .await
            })
            .await;
    }
    if effect_id_val.is_some_and(|v| !v.is_string()) || scope_val.is_some_and(|v| !v.is_string()) {
        return refuse(
            id,
            "set_model",
            "Invalid session model request",
            Some(RPC_ERROR_INVALID_ARGUMENT),
            None,
        );
    }
    match begin_if_effect(ctx, EffectCommandKind::SetModel, command, None).await {
        Err(response) => return response,
        Ok(Some(EffectBegin::Replay(status))) => {
            return respond(
                id,
                "set_model",
                Some(effect_answer(&status, ctx.session_id.as_deref(), true)),
            );
        }
        Ok(_) => {}
    }
    let ledger = match effect_id {
        Some(_) => Some(EffectLedger::for_session(&ctx.session).await),
        None => None,
    };
    let model = match ctx.session.find_available_model(provider, model_id).await {
        Ok(model) => model,
        Err(error) => return refuse(id, "set_model", &error, None, None),
    };
    let Some(model) = model else {
        let failed = transitioned(
            ledger.as_ref(),
            effect_id,
            EffectState::Failed,
            EffectPatch {
                outcome: Some(unknown_model_outcome(provider, model_id)),
                ..Default::default()
            },
        );
        return refuse(
            id,
            "set_model",
            &format!("Model not found: {provider}/{model_id}"),
            Some(RPC_ERROR_MODEL_NOT_FOUND),
            failed.map(|failed| effect_answer(&failed, ctx.session_id.as_deref(), false)),
        );
    };
    let (Some(ledger), Some(effect_id)) = (ledger, effect_id) else {
        return match ctx.session.set_model(provider, model_id, None).await {
            Ok(system_prompt_name) => {
                let mut data = object(model);
                data.insert("systemPromptName".into(), json!(system_prompt_name));
                respond(id, "set_model", Some(Value::Object(data)))
            }
            Err(
                SetModelError::ContextBudget(message)
                | SetModelError::ProviderUnavailable(message)
                | SetModelError::Other(message),
            ) => refuse(id, "set_model", &message, None, None),
        };
    };
    let ledger_for_work = Arc::clone(&ledger);
    let session = Arc::clone(&ctx.session);
    let session_id = ctx.session_id.clone();
    ledger
        .order_model(async move {
            let system_prompt_name = match session
                .set_model(provider, model_id, Some(effect_id.to_owned()))
                .await
            {
                Ok(name) => name,
                Err(SetModelError::Other(message)) => {
                    let _recorded = ledger_for_work.transition(
                        effect_id,
                        EffectState::Failed,
                        EffectPatch {
                            outcome: Some(model_switch_error_outcome(&message)),
                            ..Default::default()
                        },
                    );
                    return refuse(id, "set_model", &message, None, None);
                }
                Err(error) => {
                    let (outcome, code, message) = match error {
                        SetModelError::ContextBudget(message) => (
                            context_budget_outcome(&message),
                            RPC_ERROR_CONTEXT_BUDGET,
                            message,
                        ),
                        SetModelError::ProviderUnavailable(message) => (
                            provider_unavailable_outcome(&message),
                            RPC_ERROR_PROVIDER_UNAVAILABLE,
                            message,
                        ),
                        SetModelError::Other(_) => unreachable!("handled above"),
                    };
                    let failed = ledger_for_work
                        .transition(
                            effect_id,
                            EffectState::Failed,
                            EffectPatch {
                                outcome: Some(outcome),
                                ..Default::default()
                            },
                        )
                        .ok();
                    return refuse(
                        id,
                        "set_model",
                        &message,
                        Some(code),
                        failed.map(|failed| effect_answer(&failed, session_id.as_deref(), false)),
                    );
                }
            };
            if session.has_pending_model_switch() {
                let _ = ledger_for_work.transition(
                    effect_id,
                    EffectState::Accepted,
                    EffectPatch {
                        disposition: Some("compaction".into()),
                        ..Default::default()
                    },
                );
            } else if ledger_for_work
                .status(effect_id, None)
                .is_none_or(|status| status.state != EffectState::Done)
            {
                let _ = ledger_for_work.transition(
                    effect_id,
                    EffectState::Done,
                    EffectPatch {
                        disposition: Some("applied".into()),
                        ..Default::default()
                    },
                );
            }
            let mut data = object(model);
            data.insert("systemPromptName".into(), json!(system_prompt_name));
            if let Some(status) = ledger_for_work.status(effect_id, None) {
                data.extend(object(effect_answer(&status, session_id.as_deref(), false)));
            }
            respond(id, "set_model", Some(Value::Object(data)))
        })
        .await
}

pub async fn run_set_thinking_level(ctx: &EffectCommandContext, command: &Value) -> Value {
    let id = &command["id"];
    let effect_id = command["effectId"].as_str();
    let level = command["level"].as_str().unwrap_or_default();
    match begin_if_effect(ctx, EffectCommandKind::SetThinkingLevel, command, None).await {
        Err(response) => return response,
        Ok(Some(EffectBegin::Replay(status))) => {
            return respond(
                id,
                "set_thinking_level",
                Some(effect_answer(&status, ctx.session_id.as_deref(), true)),
            );
        }
        Ok(_) => {}
    }
    let ledger = match effect_id {
        Some(_) => Some(EffectLedger::for_session(&ctx.session).await),
        None => None,
    };
    let turn_scope = command["scope"] == "turn";
    // Validate BEFORE mutating: the session clamps an unsupported level, so applying first would leave a
    // rejected request's clamped level in place.
    if turn_scope
        && !ctx
            .session
            .available_thinking_levels()
            .iter()
            .any(|available| available == level)
    {
        let message = unsupported_thinking_level(&command["level"]);
        let failed = transitioned(
            ledger.as_ref(),
            effect_id,
            EffectState::Failed,
            EffectPatch {
                outcome: Some(unsupported_thinking_level_outcome(&message)),
                ..Default::default()
            },
        );
        return refuse(
            id,
            "set_thinking_level",
            &message,
            None,
            failed.map(|failed| effect_answer(&failed, ctx.session_id.as_deref(), false)),
        );
    }
    ctx.session
        .set_thinking_level(level, turn_scope, effect_id.map(str::to_owned));
    match transitioned(
        ledger.as_ref(),
        effect_id,
        EffectState::Done,
        EffectPatch {
            disposition: Some("applied".into()),
            ..Default::default()
        },
    ) {
        Some(done) => respond(
            id,
            "set_thinking_level",
            Some(effect_answer(&done, ctx.session_id.as_deref(), false)),
        ),
        None => respond(id, "set_thinking_level", None),
    }
}

/// `get_effect_status` on a loaded session; a `sessionPath` naming another transcript reads that file.
pub async fn run_get_effect_status(ctx: &EffectCommandContext, command: &Value) -> Value {
    let effect_id = command["effectId"].as_str().unwrap_or_default();
    if let Some(path) = command["sessionPath"].as_str()
        && Some(path) != ctx.session.session_file().as_deref()
    {
        return answer_effect_from_transcript(&command["id"], path, effect_id).await;
    }
    let status = EffectLedger::for_session(&ctx.session)
        .await
        .status(effect_id, ctx.session_id.as_deref());
    respond(
        &command["id"],
        "get_effect_status",
        Some(match status {
            None => json!({"found": false, "searched": "complete"}),
            Some(status) => json!({"found": true, "effect": status}),
        }),
    )
}

/// `get_effect_status { sessionPath }` for a session that is not loaded: an authoritative disk read, run
/// on the blocking pool.
pub async fn answer_effect_from_transcript(id: &Value, path: &str, effect_id: &str) -> Value {
    let (owned_path, owned_effect_id) = (std::path::PathBuf::from(path), effect_id.to_owned());
    let lookup = tokio::task::spawn_blocking(move || {
        lookup_effect_in_transcript(&owned_path, &owned_effect_id)
    })
    .await
    .unwrap_or_else(|join| {
        Err(TranscriptUnreadable {
            path: path.into(),
            reason: join.to_string(),
        })
    });
    match lookup {
        Ok(EffectLookup::Found(effect)) => respond(
            id,
            "get_effect_status",
            Some(json!({"found": true, "effect": effect})),
        ),
        Ok(EffectLookup::NotFoundComplete) => respond(
            id,
            "get_effect_status",
            Some(json!({"found": false, "searched": "complete"})),
        ),
        Err(unreadable) => refuse(
            id,
            "get_effect_status",
            &unreadable.to_string(),
            Some(RPC_ERROR_TRANSCRIPT_UNREADABLE),
            Some(json!({
                "path": unreadable.path,
                "reason": unreadable.reason,
                "action": TranscriptUnreadable::ACTION,
            })),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client_admissions::test_session::FakeSession;
    use crate::effect_session::QueuedInputView;
    use futures::FutureExt;

    fn context(route: &str) -> (Arc<FakeSession>, EffectCommandContext) {
        let fake = Arc::new(FakeSession::new(route));
        let session: Arc<dyn EffectSession> = fake.clone();
        (
            fake,
            EffectCommandContext {
                session,
                by: EffectActor {
                    connection_id: "c1".into(),
                },
                session_id: Some("rpc-1".into()),
            },
        )
    }

    fn forget(route: &str) {
        EffectLedger::forget(route);
        ClientAdmissions::forget(route);
    }

    #[tokio::test]
    async fn abort_validates_grace_and_replays_a_same_id_retry() {
        let (_fake, ctx) = context("ec-abort");
        let invalid = run_abort(
            &ctx,
            &json!({"id":"a","type":"abort","graceMs":60_001}),
            async {}.boxed(),
        )
        .await;
        assert_eq!(invalid["errorCode"], "invalid_argument");
        assert_eq!(invalid["errorData"]["reason"], "invalid_grace_ms");
        let command = json!({"id":"a","type":"abort","effectId":"e1","awaitIdle":true});
        let first = run_abort(&ctx, &command, async {}.boxed()).await;
        assert_eq!(first["data"]["state"], "done");
        assert_eq!(first["data"]["effect"]["disposition"], "no_active_turn");
        assert_eq!(first["data"]["idle"], true);
        assert_eq!(first["data"]["effect"]["sessionId"], "rpc-1");
        let replay = run_abort(
            &ctx,
            &command,
            async {
                unreachable!("a replay never dispatches");
            }
            .boxed(),
        )
        .await;
        assert_eq!(replay["data"]["replayed"], true);
        let conflict = run_abort(
            &ctx,
            &json!({"id":"a","type":"abort","effectId":"e1","clearQueue":true}),
            async {}.boxed(),
        )
        .await;
        assert_eq!(conflict["errorCode"], "effect_id_conflict");
        forget("ec-abort");
    }

    #[tokio::test(start_paused = true)]
    async fn an_await_idle_abort_reports_not_stopped_when_the_grace_runs_out() {
        let (fake, ctx) = context("ec-grace");
        fake.streaming
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let answer = run_abort(
            &ctx,
            &json!({"type":"abort","effectId":"e1","awaitIdle":true,"graceMs":5}),
            futures::future::pending().boxed(),
        )
        .await;
        assert_eq!(answer["data"]["state"], "applied");
        assert_eq!(answer["data"]["stopped"], false);
        forget("ec-grace");
    }

    #[tokio::test]
    async fn set_model_records_unknown_models_and_typed_refusals() {
        let (fake, ctx) = context("ec-model");
        let unknown = run_set_model(
            &ctx,
            &json!({"id":"m","type":"set_model","provider":"x","modelId":"y","effectId":"e1"}),
        )
        .await;
        assert_eq!(unknown["errorCode"], "model_not_found");
        assert_eq!(unknown["errorData"]["state"], "failed");
        *fake.set_model_error.lock().unwrap() =
            Some(SetModelError::ContextBudget("too small".into()));
        let budget = run_set_model(
            &ctx,
            &json!({"type":"set_model","provider":"anthropic","modelId":"claude","effectId":"e2"}),
        )
        .await;
        assert_eq!(budget["errorCode"], "context_budget");
        assert_eq!(
            budget["errorData"]["effect"]["outcome"]["kind"],
            "context_budget"
        );
        *fake.set_model_error.lock().unwrap() = None;
        // Script a switch that is held for compaction: the receipt stays accepted/compaction.
        fake.pending_switch
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let held = run_set_model(
            &ctx,
            &json!({"type":"set_model","provider":"anthropic","modelId":"claude","effectId":"e3"}),
        )
        .await;
        assert_eq!(held["success"], true);
        assert_eq!(held["data"]["state"], "accepted");
        assert_eq!(held["data"]["provider"], "anthropic");
        forget("ec-model");
    }

    #[tokio::test]
    async fn a_turn_scoped_unsupported_thinking_level_fails_before_mutating() {
        let (fake, ctx) = context("ec-thinking");
        let refused = run_set_thinking_level(
            &ctx,
            &json!({"type":"set_thinking_level","level":"xhigh","scope":"turn","effectId":"e1"}),
        )
        .await;
        assert_eq!(refused["success"], false);
        assert!(fake.thinking.lock().unwrap().is_empty());
        let applied = run_set_thinking_level(
            &ctx,
            &json!({"type":"set_thinking_level","level":"high","effectId":"e2"}),
        )
        .await;
        assert_eq!(applied["data"]["effect"]["disposition"], "applied");
        assert_eq!(
            fake.thinking.lock().unwrap().as_slice(),
            [("high".to_owned(), false, Some("e2".to_owned()))]
        );
        forget("ec-thinking");
    }

    #[tokio::test]
    async fn queued_changes_answer_and_replay_the_same_receipt() {
        let (fake, ctx) = context("ec-queue");
        fake.queued.lock().unwrap().push(QueuedInputView {
            queued_id: "q1".into(),
            client_message_id: None,
            text: "old".into(),
            revision: 1,
        });
        let command =
            json!({"type":"edit_queued_message","queuedId":"q1","text":"new","effectId":"e1"});
        let edited = run_queued_input_change(&ctx, &command).await;
        assert_eq!(edited["data"]["status"], "edited");
        assert_eq!(edited["data"]["text"], "new");
        assert_eq!(edited["data"]["revision"], 2);
        let replay = run_queued_input_change(&ctx, &command).await;
        assert_eq!(replay["data"]["status"], "edited");
        assert_eq!(replay["data"]["revision"], 2);
        assert_eq!(replay["data"]["replayed"], true);
        let missing = run_queued_input_change(
            &ctx,
            &json!({"type":"dequeue_message","queuedId":"gone","effectId":"e2"}),
        )
        .await;
        assert_eq!(missing["data"]["status"], "not_found");
        assert_eq!(missing["data"]["reason"], "not_found");
        assert_eq!(missing["data"]["state"], "failed");
        forget("ec-queue");
    }

    #[tokio::test]
    async fn get_effect_status_answers_loaded_and_unreadable_transcripts() {
        let (_fake, ctx) = context("ec-status");
        let missing =
            run_get_effect_status(&ctx, &json!({"type":"get_effect_status","effectId":"nope"}))
                .await;
        assert_eq!(
            missing["data"],
            json!({"found":false,"searched":"complete"})
        );
        let unreadable = run_get_effect_status(
            &ctx,
            &json!({"type":"get_effect_status","effectId":"e","sessionPath":"/nonexistent/x.jsonl"}),
        )
        .await;
        assert_eq!(unreadable["errorCode"], "transcript_unreadable");
        forget("ec-status");
    }

    #[tokio::test]
    async fn tracked_set_model_validates_non_string_fields_replays_and_checks_cold_catalog() {
        let (fake, ctx) = context("ec-tracked-validate");
        let durable = fake.durable_session_id();
        // Non-string settingsRevision or expectedDurableSessionId must never fall back to untracked.
        for bad in [
            json!({"type":"set_model","scope":"session","provider":"anthropic","modelId":"claude","effectId":"e-1","settingsRevision":123,"expectedDurableSessionId":durable}),
            json!({"type":"set_model","scope":"session","provider":"anthropic","modelId":"claude","effectId":"e-1","settingsRevision":"rev-1","expectedDurableSessionId":456}),
            json!({"type":"set_model","provider":"anthropic","modelId":"claude","effectId":"e-1","settingsRevision":"rev-1","expectedDurableSessionId":durable}),
            json!({"type":"set_model","scope":"session","provider":"anthropic","modelId":"claude","effectId":"bad id!","settingsRevision":"rev-1","expectedDurableSessionId":durable}),
        ] {
            let refused = run_set_model(&ctx, &bad).await;
            assert_eq!(refused["success"], false, "{bad}");
            assert_eq!(refused["errorCode"], RPC_ERROR_INVALID_ARGUMENT, "{bad}");
        }
        assert_eq!(
            fake.set_model_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );

        // Wrong durable session id -> session_identity_mismatch.
        let mismatch = run_set_model(
            &ctx,
            &json!({"type":"set_model","scope":"session","provider":"anthropic","modelId":"claude","effectId":"e-mis","settingsRevision":"rev-1","expectedDurableSessionId":"other-durable"}),
        )
        .await;
        assert_eq!(mismatch["errorCode"], RPC_ERROR_SESSION_IDENTITY_MISMATCH);

        // Cold availability snapshot that stays cold after refresh fails without calling set_model.
        fake.availability_snapshot
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let cold = run_set_model(
            &ctx,
            &json!({"type":"set_model","scope":"session","provider":"anthropic","modelId":"claude","effectId":"e-cold","settingsRevision":"rev-cold","expectedDurableSessionId":durable}),
        )
        .await;
        assert_eq!(cold["success"], false);
        assert_eq!(cold["errorData"]["state"], "failed");
        assert_eq!(
            fake.refresh_calls.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(
            fake.set_model_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );

        // Warm catalog succeeds once, persists modelRequest, and replays idempotently.
        fake.availability_snapshot
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let valid = json!({"type":"set_model","scope":"session","provider":"anthropic","modelId":"claude","effectId":"e-ok","settingsRevision":"rev-2","expectedDurableSessionId":durable});
        let applied = run_set_model(&ctx, &valid).await;
        assert_eq!(applied["success"], true);
        assert_eq!(applied["data"]["state"], "done");
        assert_eq!(
            applied["data"]["effect"]["modelRequest"]["settingsRevision"],
            "rev-2"
        );
        assert_eq!(
            fake.set_model_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );

        let replay = run_set_model(&ctx, &valid).await;
        assert_eq!(replay["data"]["replayed"], true);
        assert_eq!(
            fake.set_model_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        forget("ec-tracked-validate");
    }

    #[tokio::test]
    async fn tracked_set_model_defers_while_streaming_supersedes_and_resumes_on_idle() {
        let (fake, ctx) = context("ec-tracked-idle");
        let durable = fake.durable_session_id();
        fake.streaming
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let first = run_set_model(
            &ctx,
            &json!({"type":"set_model","scope":"session","provider":"anthropic","modelId":"claude","effectId":"e-wait-1","settingsRevision":"rev-1","expectedDurableSessionId":durable}),
        )
        .await;
        assert_eq!(first["success"], true);
        assert_eq!(first["data"]["state"], "accepted");
        assert_eq!(first["data"]["effect"]["disposition"], "turn_active");
        assert_eq!(
            fake.set_model_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );

        // A second tracked selection while streaming supersedes the first waiting pick.
        let second = run_set_model(
            &ctx,
            &json!({"type":"set_model","scope":"session","provider":"anthropic","modelId":"claude","effectId":"e-wait-2","settingsRevision":"rev-2","expectedDurableSessionId":durable}),
        )
        .await;
        assert_eq!(second["data"]["state"], "accepted");
        assert_eq!(second["data"]["effect"]["disposition"], "turn_active");
        let ledger = EffectLedger::for_session(&ctx.session).await;
        let first_status = ledger.status("e-wait-1", None).expect("first status");
        assert_eq!(first_status.state, EffectState::Failed);
        assert_eq!(
            first_status
                .outcome
                .as_ref()
                .and_then(|o| o.reason.as_deref()),
            Some(effect_outcomes::SET_MODEL_SUPERSEDED.reason)
        );

        // When the turn finishes and emits AgentIdle, the second waiting pick applies and settles done.
        fake.streaming
            .store(false, std::sync::atomic::Ordering::SeqCst);
        ledger.observe(&crate::effect_session::EffectSessionEvent::AgentIdle);
        // Yield to the spawned idle resume task until it settles under order_model.
        let settled = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(status) = ledger.status("e-wait-2", None)
                    && status.state == EffectState::Done
                {
                    return status;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("waiting model settled on idle");
        assert_eq!(settled.disposition.as_deref(), Some("applied"));
        assert_eq!(
            fake.set_model_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );

        // A waiting pick interrupted by SessionAbort fails with reason interrupted and never applies.
        fake.streaming
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let third = run_set_model(
            &ctx,
            &json!({"type":"set_model","scope":"session","provider":"anthropic","modelId":"claude","effectId":"e-wait-3","settingsRevision":"rev-3","expectedDurableSessionId":durable}),
        )
        .await;
        assert_eq!(third["data"]["effect"]["disposition"], "turn_active");
        ledger.observe(&crate::effect_session::EffectSessionEvent::SessionAbort);
        let aborted = ledger.status("e-wait-3", None).expect("third status");
        assert_eq!(aborted.state, EffectState::Failed);
        assert_eq!(
            aborted.outcome.as_ref().and_then(|o| o.reason.as_deref()),
            Some("interrupted")
        );
        forget("ec-tracked-idle");
    }

    #[tokio::test]
    async fn tracked_set_model_defers_while_compacting_and_applies_after_compaction_settles() {
        let (fake, ctx) = context("ec-tracked-compaction");
        let durable = fake.durable_session_id();
        let ledger = EffectLedger::for_session(&ctx.session).await;
        fake.compacting
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let deferred = run_set_model(
            &ctx,
            &json!({"type":"set_model","scope":"session","provider":"anthropic","modelId":"claude","effectId":"e-compacting","settingsRevision":"rev-1","expectedDurableSessionId":durable}),
        )
        .await;
        assert_eq!(deferred["data"]["effect"]["disposition"], "turn_active");
        assert_eq!(
            fake.set_model_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a switch must not apply while compaction holds the session"
        );
        // Compaction settling emits no AgentIdle (senpi#3931): the wait on session work applies it.
        fake.compacting
            .store(false, std::sync::atomic::Ordering::SeqCst);
        fake.compaction_settled.notify_one();
        let settled = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(status) = ledger.status("e-compacting", None)
                    && status.state == EffectState::Done
                {
                    return status;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("held switch settled after compaction");
        assert_eq!(settled.disposition.as_deref(), Some("applied"));
        assert_eq!(
            fake.set_model_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        forget("ec-tracked-compaction");
    }

    /// Compaction without a turn emits no `AgentIdle`, so a compaction that ends while the switch is being held
    /// must still apply it.
    #[tokio::test]
    async fn defer_tracked_model_applies_when_compaction_ends_while_the_switch_is_held() {
        let (fake, ctx) = context("ec-tracked-compaction-race");
        let durable = fake.durable_session_id();
        let ledger = EffectLedger::for_session(&ctx.session).await;
        let command = json!({"type":"set_model","scope":"session","provider":"anthropic","modelId":"claude","effectId":"e-compaction-race","settingsRevision":"rev-1","expectedDurableSessionId":durable});
        let _ = ledger
            .begin(
                EffectCommandKind::SetModel,
                "e-compaction-race",
                &command,
                ctx.by.clone(),
                Some(crate::effect_record::ModelRequest {
                    provider: "anthropic".into(),
                    model_id: "claude".into(),
                    settings_revision: "rev-1".into(),
                }),
            )
            .await
            .expect("begin e-compaction-race");
        fake.compaction_ends_after_next_read
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = defer_tracked_model(
            &ledger,
            &ctx.session,
            TrackedModelRequest {
                id: Value::Null,
                effect_id: "e-compaction-race".into(),
                provider: "anthropic".into(),
                model_id: "claude".into(),
                expected_durable: durable,
                session_id: None,
            },
        );
        let settled = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(status) = ledger.status("e-compaction-race", None)
                    && status.state == EffectState::Done
                {
                    return status;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("held switch applied although compaction ended mid-check");
        assert_eq!(settled.disposition.as_deref(), Some("applied"));
        forget("ec-tracked-compaction-race");
    }

    /// No `AgentIdle` follows a compaction without a turn, so a switch nothing can wait for must not stay held.
    #[tokio::test]
    async fn defer_tracked_model_fails_a_compaction_hold_that_no_runtime_can_wait_for() {
        let (fake, ctx) = context("ec-tracked-compaction-no-runtime");
        let durable = fake.durable_session_id();
        let ledger = EffectLedger::for_session(&ctx.session).await;
        let command = json!({"type":"set_model","scope":"session","provider":"anthropic","modelId":"claude","effectId":"e-no-runtime","settingsRevision":"rev-1","expectedDurableSessionId":durable});
        let _ = ledger
            .begin(
                EffectCommandKind::SetModel,
                "e-no-runtime",
                &command,
                ctx.by.clone(),
                Some(crate::effect_record::ModelRequest {
                    provider: "anthropic".into(),
                    model_id: "claude".into(),
                    settings_revision: "rev-1".into(),
                }),
            )
            .await
            .expect("begin e-no-runtime");
        fake.compacting
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let thread_ledger = Arc::clone(&ledger);
        let thread_session = Arc::clone(&ctx.session);
        std::thread::spawn(move || {
            let _ = defer_tracked_model(
                &thread_ledger,
                &thread_session,
                TrackedModelRequest {
                    id: Value::Null,
                    effect_id: "e-no-runtime".into(),
                    provider: "anthropic".into(),
                    model_id: "claude".into(),
                    expected_durable: durable,
                    session_id: None,
                },
            );
        })
        .join()
        .expect("non-tokio defer thread");
        let failed = ledger.status("e-no-runtime", None).expect("status");
        assert_eq!(failed.state, EffectState::Failed);
        assert_eq!(
            failed.outcome.as_ref().and_then(|o| o.reason.as_deref()),
            Some("no_runtime")
        );
        assert_eq!(
            fake.set_model_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        forget("ec-tracked-compaction-no-runtime");
    }

    #[tokio::test]
    async fn defer_tracked_model_resumes_from_non_tokio_thread_and_handles_missed_idle_or_abort() {
        let (fake, ctx) = context("ec-tracked-race");
        let durable = fake.durable_session_id();
        let ledger = EffectLedger::for_session(&ctx.session).await;

        // 1. AgentIdle emitted from a non-Tokio OS thread still resumes via the captured runtime handle.
        fake.streaming
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let deferred = run_set_model(
            &ctx,
            &json!({"type":"set_model","scope":"session","provider":"anthropic","modelId":"claude","effectId":"e-non-tokio","settingsRevision":"rev-1","expectedDurableSessionId":durable}),
        )
        .await;
        assert_eq!(deferred["data"]["effect"]["disposition"], "turn_active");
        fake.streaming
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let ledger_for_thread = Arc::clone(&ledger);
        std::thread::spawn(move || {
            ledger_for_thread.observe(&crate::effect_session::EffectSessionEvent::AgentIdle);
        })
        .join()
        .expect("non-tokio idle thread");
        let settled = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(status) = ledger.status("e-non-tokio", None)
                    && status.state == EffectState::Done
                {
                    return status;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("non-tokio AgentIdle resumed tracked model");
        assert_eq!(settled.disposition.as_deref(), Some("applied"));

        // 2. Lost-wakeup window: session already became idle before `install_waiting_model`.
        let cmd_idle = json!({"type":"set_model","scope":"session","provider":"anthropic","modelId":"claude","effectId":"e-lost-idle","settingsRevision":"rev-2","expectedDurableSessionId":durable});
        let _ = ledger
            .begin(
                EffectCommandKind::SetModel,
                "e-lost-idle",
                &cmd_idle,
                ctx.by.clone(),
                Some(crate::effect_record::ModelRequest {
                    provider: "anthropic".into(),
                    model_id: "claude".into(),
                    settings_revision: "rev-2".into(),
                }),
            )
            .await
            .expect("begin e-lost-idle");
        let _ = defer_tracked_model(
            &ledger,
            &ctx.session,
            TrackedModelRequest {
                id: Value::Null,
                effect_id: "e-lost-idle".into(),
                provider: "anthropic".into(),
                model_id: "claude".into(),
                expected_durable: durable.clone(),
                session_id: None,
            },
        );
        let settled_idle = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(status) = ledger.status("e-lost-idle", None)
                    && status.state == EffectState::Done
                {
                    return status;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("already-idle defer settled without a second AgentIdle");
        assert_eq!(settled_idle.disposition.as_deref(), Some("applied"));

        // 3. Lost-abort window: abort already recorded before `install_waiting_model`.
        fake.streaming
            .store(true, std::sync::atomic::Ordering::SeqCst);
        *fake.abort_source.lock().unwrap() = Some("user".into());
        let cmd_abort = json!({"type":"set_model","scope":"session","provider":"anthropic","modelId":"claude","effectId":"e-lost-abort","settingsRevision":"rev-3","expectedDurableSessionId":durable});
        let _ = ledger
            .begin(
                EffectCommandKind::SetModel,
                "e-lost-abort",
                &cmd_abort,
                ctx.by.clone(),
                Some(crate::effect_record::ModelRequest {
                    provider: "anthropic".into(),
                    model_id: "claude".into(),
                    settings_revision: "rev-3".into(),
                }),
            )
            .await
            .expect("begin e-lost-abort");
        let _ = defer_tracked_model(
            &ledger,
            &ctx.session,
            TrackedModelRequest {
                id: Value::Null,
                effect_id: "e-lost-abort".into(),
                provider: "anthropic".into(),
                model_id: "claude".into(),
                expected_durable: durable,
                session_id: None,
            },
        );
        let failed_abort = ledger.status("e-lost-abort", None).expect("abort status");
        assert_eq!(failed_abort.state, EffectState::Failed);
        assert_eq!(
            failed_abort
                .outcome
                .as_ref()
                .and_then(|o| o.reason.as_deref()),
            Some("interrupted")
        );
        forget("ec-tracked-race");
    }
}
