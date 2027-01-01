//! [`EffectSession`] over a live `maho_core::agent_session::AgentSession`: the view the effect ledger and the
//! client-admission ledger read and write when a terminal (or any in-process host) serves effect commands
//! (senpi reads `AgentSession` directly). [`AgentEffectSession::observe`] forwards the session events the
//! ledgers react to, narrowed to [`EffectSessionEvent`].
//!
//! Gaps against upstream, named where they sit: restored queue entries retain their client identity and
//! order, under a fresh `queuedId`. Tracked model selections carry their `effectId` through `ModelChanged`
//! and `ModelChangeCancelled`, which `narrow` forwards so the ledger settles the matching `set_model` receipt.
use crate::client_admission_record::{PreparedAdmissionInput, PreparedInputMode};
use crate::client_admissions::{ClientAdmissions, DeliveryAdmission};
use crate::effect_ledger::EffectLedger;
use crate::effect_session::{
    EffectSession, EffectSessionEvent, ModelChangeCancelReason, QueuedChangeStatus,
    QueuedInputView, SetModelError,
};
use futures::future::BoxFuture;
use maho_core::agent_session::{AgentSession, AgentSessionSubscription, QueuedInputChange};
use maho_ext_api::{AbortSource, AgentEvent, AgentSessionEvent, InputSource};
use serde_json::Value;
use std::sync::Arc;

pub struct AgentEffectSession {
    session: AgentSession,
    route: String,
}

impl AgentEffectSession {
    /// `route` keys the ledgers (senpi keys the `AgentSession` object); one per live session.
    pub fn new(session: AgentSession, route: String) -> Self {
        Self { session, route }
    }

    /// Subscribe the ledgers of `effects` to `session`'s events. Dropping the subscription stops it.
    pub fn observe(
        session: &AgentSession,
        effects: Arc<dyn EffectSession>,
    ) -> AgentSessionSubscription {
        let route = effects.effect_route();
        session.subscribe(Arc::new(move |event: &AgentSessionEvent| {
            let Some(event) = narrow(event) else {
                return;
            };
            if let Some(admissions) = ClientAdmissions::existing(&route) {
                admissions.observe(&event);
            }
            if let Some(ledger) = EffectLedger::existing(&route) {
                ledger.observe(&event);
            }
        }))
    }
}

/// The session events the ledgers react to.
pub fn narrow(event: &AgentSessionEvent) -> Option<EffectSessionEvent> {
    Some(match event {
        AgentSessionEvent::Agent(AgentEvent::MessageStart {
            message: maho_ext_api::AgentMessage::Llm(maho_ai::types::Message::User(user)),
            ..
        }) => EffectSessionEvent::UserMessageStart {
            client_message_id: user.client_message_id.clone(),
        },
        AgentSessionEvent::Agent(AgentEvent::AgentStart) => EffectSessionEvent::AgentStart,
        AgentSessionEvent::AgentEnd {
            messages,
            will_retry,
            ..
        } => EffectSessionEvent::AgentEnd {
            will_retry: *will_retry,
            assistant_error: messages
                .last()
                .and_then(maho_ext_api::AgentMessage::as_assistant)
                .filter(|assistant| assistant.stop_reason == maho_ai::types::StopReason::Error)
                .map(|assistant| assistant.error_message.clone()),
        },
        AgentSessionEvent::AgentIdle => EffectSessionEvent::AgentIdle,
        AgentSessionEvent::SessionAbort { .. } => EffectSessionEvent::SessionAbort,
        AgentSessionEvent::QueueUpdate { ordered, .. } => EffectSessionEvent::QueueUpdate {
            queued_ids: ordered
                .iter()
                .map(|input| input.client_message_id.clone())
                .collect(),
        },
        AgentSessionEvent::ModelChangePending { .. } => EffectSessionEvent::ModelChangePending,
        AgentSessionEvent::ModelChanged { effect_id, .. } => EffectSessionEvent::ModelChanged {
            effect_id: effect_id.clone(),
        },
        AgentSessionEvent::ModelChangeCancelled {
            effect_id,
            reason,
            detail,
        } => EffectSessionEvent::ModelChangeCancelled {
            effect_id: effect_id.clone(),
            reason: match reason.as_str() {
                "context-budget" => ModelChangeCancelReason::ContextBudget,
                "superseded" => ModelChangeCancelReason::Superseded,
                _ => ModelChangeCancelReason::Error,
            },
            detail: detail.clone(),
        },
        _ => return None,
    })
}

/// Core's `QueuedInputChange` as the effect seam names it.
fn queued_change_status(change: QueuedInputChange) -> QueuedChangeStatus {
    match change {
        QueuedInputChange::Removed => QueuedChangeStatus::Removed,
        QueuedInputChange::Edited => QueuedChangeStatus::Edited,
        QueuedInputChange::AlreadyDelivered => QueuedChangeStatus::AlreadyDelivered,
        QueuedInputChange::NotFound => QueuedChangeStatus::NotFound,
        QueuedInputChange::Conflict => QueuedChangeStatus::Conflict,
    }
}

pub(crate) fn abort_source_name(source: AbortSource) -> &'static str {
    match source {
        AbortSource::User => "user",
        AbortSource::System => "system",
        AbortSource::Provider => "provider",
    }
}

impl EffectSession for AgentEffectSession {
    fn durable_session_id(&self) -> String {
        self.session.session_id()
    }

    fn effect_route(&self) -> String {
        self.route.clone()
    }

    fn admitted_delivery(&self, raw_id: &str) -> Option<DeliveryAdmission> {
        let note = self.session.external_admission().delivery_note(raw_id)?;
        Some(DeliveryAdmission {
            digest: note.digest,
            started: note.started,
        })
    }

    fn entries(&self) -> Vec<Value> {
        self.session
            .with_session_manager(|manager| manager.entries())
    }

    fn entries_of_types(&self, kinds: &[&str]) -> Vec<Value> {
        self.session
            .with_session_manager(|manager| manager.entries_of_types(kinds))
    }

    fn append_custom_entry(&self, custom_type: &str, data: Value) {
        let entry = self
            .session
            .with_session_manager_mut(|manager| manager.append_custom(custom_type, Some(data)));
        drop(entry);
    }

    fn persist_header_now(&self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.session
                .with_session_manager_mut(|manager| manager.persist_header_now())
        })
    }

    fn session_file(&self) -> Option<String> {
        self.session.session_file()
    }

    fn is_streaming(&self) -> bool {
        self.session.is_streaming()
    }

    fn is_compacting(&self) -> bool {
        self.session.is_compacting()
    }

    fn wait_for_session_work(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.session.wait_for_session_work().await;
        })
    }

    fn has_pending_model_switch(&self) -> bool {
        self.session.pending_model_switch().is_some()
    }

    fn has_availability_snapshot(&self) -> bool {
        self.session.model_runtime().has_availability_snapshot()
    }

    fn refresh_availability(&self) -> BoxFuture<'_, ()> {
        let session = self.session.clone();
        Box::pin(async move {
            let _ = session.model_runtime().get_available(None).await;
        })
    }

    fn current_abort_source(&self) -> Option<String> {
        self.session
            .current_abort_source()
            .map(|source| abort_source_name(source).to_owned())
    }

    fn streaming_client_message_id(&self) -> Option<String> {
        self.session.streaming_client_message_id()
    }

    fn restore_queued_input(
        &self,
        prepared: PreparedAdmissionInput,
    ) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let images = prepared.images.map(|images| {
                images
                    .into_iter()
                    .map(|image| maho_ai::types::ImageContent {
                        data: image.data,
                        mime_type: image.mime_type,
                    })
                    .collect()
            });
            let media = prepared
                .content
                .map(|parts| {
                    parts
                        .into_iter()
                        .map(|part| {
                            if part.r#type == "audio" {
                                maho_ai::types::ContentBlock::Audio(maho_ai::types::AudioContent {
                                    data: part.data,
                                    mime_type: part.mime_type,
                                })
                            } else {
                                maho_ai::types::ContentBlock::Video(maho_ai::types::VideoContent {
                                    data: part.data,
                                    mime_type: part.mime_type,
                                })
                            }
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            self.session.restore_prepared_input(
                maho_core::client_message_identity::PreparedClientInput {
                    identity: maho_core::client_message_identity::ClientMessageIdentity {
                        client_message_id: prepared.client_message_id,
                        client_turn_id: prepared.client_turn_id,
                    },
                    text: prepared.text,
                    images,
                    media,
                    mode: match prepared.mode {
                        PreparedInputMode::Steer => {
                            maho_core::client_message_identity::QueueMode::Steer
                        }
                        PreparedInputMode::FollowUp => {
                            maho_core::client_message_identity::QueueMode::FollowUp
                        }
                    },
                    enqueue_order: prepared.enqueue_order as u64,
                    source: Some(InputSource::Rpc),
                },
            );
            Ok(())
        })
    }

    fn queued_input_restored(&self) {
        self.session.queued_input_restored();
    }

    fn drain_held(&self) -> bool {
        self.session.drain_held()
    }

    fn clear_queue(&self, abort_will_follow: bool) -> usize {
        let cleared = self.session.clear_queue(abort_will_follow);
        cleared.steering.len() + cleared.follow_up.len()
    }

    fn queued_inputs(&self) -> Vec<QueuedInputView> {
        self.session
            .get_queued_inputs()
            .into_iter()
            .map(|input| QueuedInputView {
                queued_id: input.queued_id,
                client_message_id: input.client_message_id,
                text: input.text,
                revision: input.revision,
            })
            .collect()
    }

    fn change_queued_input(
        &self,
        queued_id: &str,
        text: Option<String>,
        expected_revision: Option<u64>,
        effect_id: Option<String>,
    ) -> BoxFuture<'_, Result<QueuedChangeStatus, String>> {
        let queued_id = queued_id.to_owned();
        Box::pin(async move {
            self.session
                .change_queued_input(&queued_id, text, expected_revision, effect_id)
                .await
                .map(queued_change_status)
        })
    }

    fn find_available_model(
        &self,
        provider: &str,
        model_id: &str,
    ) -> BoxFuture<'_, Result<Option<Value>, String>> {
        // senpi#6511: a model switch acts on the sign-ins as another process saved them.
        let session = self.session.clone();
        let provider = provider.to_owned();
        let model_id = model_id.to_owned();
        Box::pin(async move {
            let mut runtime = session.model_runtime().clone();
            runtime.refresh_if_credentials_changed().await;
            session
                .model_registry()
                .get_available()
                .into_iter()
                .find(|model| model.provider == provider && model.id == model_id)
                .map(|model| serde_json::to_value(model).map_err(|error| error.to_string()))
                .transpose()
        })
    }

    fn set_model(
        &self,
        provider: &str,
        model_id: &str,
        effect_id: Option<String>,
    ) -> BoxFuture<'_, Result<Option<String>, SetModelError>> {
        let model = self.session.model_registry().find(provider, model_id);
        let missing = format!("Model not found: {provider}/{model_id}");
        Box::pin(async move {
            let model = model.ok_or(SetModelError::Other(missing))?;
            // Session-scoped: an RPC switch never rewrites the machine-wide default model. The
            // effect id rides along on model_changed so the durable receipt settles (senpi#8714).
            self.session
                .set_session_model_tracked(model, effect_id.as_deref())
                .await
                .map(|change| change.and_then(|change| change.system_prompt_name))
                .map_err(SetModelError::Other)
        })
    }

    fn available_thinking_levels(&self) -> Vec<String> {
        self.session
            .get_available_thinking_levels()
            .into_iter()
            .map(|level| level.as_str().to_owned())
            .collect()
    }

    fn set_thinking_level(&self, level: &str, turn_scope: bool, _effect_id: Option<String>) {
        let Some(level) = self
            .session
            .get_available_thinking_levels()
            .into_iter()
            .find(|candidate| candidate.as_str() == level)
        else {
            return;
        };
        if turn_scope {
            self.session.set_session_thinking_level(level);
        } else {
            self.session.set_thinking_level(level);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn assistant(stop: &str, error: Option<&str>) -> maho_ext_api::AgentMessage {
        let message: maho_ai::types::AssistantMessage = serde_json::from_value(json!({
            "role": "assistant", "content": [], "api": "faux", "provider": "faux", "model": "faux-1",
            "usage": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
                "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}},
            "stopReason": stop, "errorMessage": error, "timestamp": 0
        }))
        .expect("assistant message");
        maho_ext_api::AgentMessage::Llm(maho_ai::types::Message::Assistant(std::sync::Arc::new(
            message,
        )))
    }

    fn user(client_message_id: Option<&str>) -> maho_ext_api::AgentMessage {
        let message: maho_ai::types::UserMessage = serde_json::from_value(json!({
            "role": "user", "content": "hi", "timestamp": 0,
            "clientMessageId": client_message_id
        }))
        .expect("user message");
        maho_ext_api::AgentMessage::Llm(maho_ai::types::Message::User(message))
    }

    #[test]
    fn a_user_message_start_carries_the_client_message_id() {
        // The host attributes a turn to the request that asked it from this id: without it the lane's progress
        // lines and settle arrive unattributed (2026-11-12: a plan reached its execution model only on the
        // recovery tick, and a running lane showed nothing in the owner's thread).
        assert_eq!(
            narrow(&AgentSessionEvent::Agent(AgentEvent::MessageStart {
                message: user(Some("sl:C1:1.2")),
                streaming: None,
            })),
            Some(EffectSessionEvent::UserMessageStart {
                client_message_id: Some("sl:C1:1.2".to_owned()),
            })
        );
        assert_eq!(
            narrow(&AgentSessionEvent::Agent(AgentEvent::MessageStart {
                message: user(None),
                streaming: None,
            })),
            Some(EffectSessionEvent::UserMessageStart {
                client_message_id: None,
            })
        );
    }

    fn agent_end(last: maho_ext_api::AgentMessage, will_retry: bool) -> AgentSessionEvent {
        AgentSessionEvent::AgentEnd {
            messages: vec![last],
            aborted: false,
            will_retry,
            abort_source: None,
        }
    }

    #[test]
    fn an_agent_end_carries_the_last_assistant_error() {
        assert_eq!(
            narrow(&agent_end(assistant("error", Some("boom")), false)),
            Some(EffectSessionEvent::AgentEnd {
                will_retry: false,
                assistant_error: Some(Some("boom".into())),
            })
        );
        assert_eq!(
            narrow(&agent_end(assistant("stop", None), true)),
            Some(EffectSessionEvent::AgentEnd {
                will_retry: true,
                assistant_error: None,
            })
        );
    }

    #[test]
    fn lifecycle_and_queue_events_are_forwarded_and_others_dropped() {
        assert_eq!(
            narrow(&AgentSessionEvent::Agent(AgentEvent::AgentStart)),
            Some(EffectSessionEvent::AgentStart)
        );
        assert_eq!(
            narrow(&AgentSessionEvent::AgentIdle),
            Some(EffectSessionEvent::AgentIdle)
        );
        assert_eq!(
            narrow(&AgentSessionEvent::QueueUpdate {
                steering: vec!["a".into()],
                follow_up: Vec::new(),
                ordered: vec![
                    maho_ext_api::QueuedInput {
                        text: "a".into(),
                        mode: maho_ext_api::StreamingBehavior::Steer,
                        enqueue_order: 1,
                        queued_id: "q_1".into(),
                        revision: 1,
                        client_message_id: None,
                    },
                    maho_ext_api::QueuedInput {
                        text: "b".into(),
                        mode: maho_ext_api::StreamingBehavior::FollowUp,
                        enqueue_order: 2,
                        queued_id: "q_2".into(),
                        revision: 1,
                        client_message_id: Some("c-2".into()),
                    },
                ],
            }),
            Some(EffectSessionEvent::QueueUpdate {
                queued_ids: vec![None, Some("c-2".into())]
            })
        );
        assert_eq!(narrow(&AgentSessionEvent::AgentSettled), None);
    }

    #[test]
    fn abort_sources_use_the_wire_names() {
        assert_eq!(abort_source_name(AbortSource::User), "user");
        assert_eq!(abort_source_name(AbortSource::System), "system");
        assert_eq!(abort_source_name(AbortSource::Provider), "provider");
    }

    #[test]
    fn model_events_and_session_abort_are_narrowed_for_effect_ledger() {
        let model: maho_ai::model::Model = serde_json::from_value(json!({
            "id": "m1",
            "name": "m1",
            "api": "faux",
            "provider": "faux",
            "baseUrl": "",
            "reasoning": false,
            "input": [],
            "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0},
            "contextWindow": 0,
            "maxTokens": 0
        }))
        .expect("model");
        assert_eq!(
            narrow(&AgentSessionEvent::ModelChanged {
                model,
                thinking_level: maho_ai::types::ThinkingLevel::Low,
                source: maho_ext_api::ModelSelectSource::Set,
                effect_id: Some("eff-1".into()),
            }),
            Some(EffectSessionEvent::ModelChanged {
                effect_id: Some("eff-1".into()),
            })
        );
        assert_eq!(
            narrow(&AgentSessionEvent::ModelChangeCancelled {
                effect_id: Some("eff-2".into()),
                reason: "context-budget".into(),
                detail: Some("too small".into()),
            }),
            Some(EffectSessionEvent::ModelChangeCancelled {
                effect_id: Some("eff-2".into()),
                reason: ModelChangeCancelReason::ContextBudget,
                detail: Some("too small".into()),
            })
        );
        assert_eq!(
            narrow(&AgentSessionEvent::SessionAbort {
                abort_source: None,
                abort_cause: None,
            }),
            Some(EffectSessionEvent::SessionAbort)
        );
    }
}
