//! A scripted host session: `prompt` blocks until the test releases it, like the TS fakes whose
//! prompt promise settles only when the test calls `resolvePrompt`.

use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use serde_json::Value;

use crate::host::HostError;
use crate::manager::child_handle::{InputIdentity, Unsubscribe};
use crate::runners::async_work_hold::{HoldTiming, PendingAsyncWork};
use crate::runners::in_process::child_handle::{
    ChildSession, ChildSessionListener, WorkpoolChildIdentity,
};

#[derive(Default)]
struct FakeState {
    prompt_calls: usize,
    releases: usize,
    follow_up_calls: Vec<String>,
    last_text: Option<String>,
    rejections: Vec<(usize, String)>,
    steer_calls: Vec<String>,
    abort_calls: usize,
    cleared_queues: usize,
    listeners: Vec<(usize, ChildSessionListener)>,
    next_listener: usize,
    disposed: usize,
    workpool_identity: Option<WorkpoolChildIdentity>,
    /// `kind:clientMessageId` for each identified input.
    identities: Vec<String>,
    /// `kind:expand:asText:clientMessageId` for each input that carried text options.
    text_options: Vec<String>,
    pending_work: Option<PendingAsyncWork>,
    idle: Option<bool>,
    streaming: Option<bool>,
    hold_timing: Option<HoldTiming>,
    pending_polls: usize,
    model: Option<crate::runners::pinned_model_equivalence::ModelIdentity>,
    pairing: Option<Arc<dyn crate::runners::pinned_model_equivalence::PriorityPairingRegistry>>,
    dispose_fails: bool,
    /// While set, `wait_until_settled` blocks.
    settling: bool,
    /// How many `wait_until_settled` calls have been entered.
    settle_waits: usize,
}

pub(super) type OnPrompt = Box<dyn Fn() + Send + Sync>;

#[derive(Default)]
pub(super) struct FakeSession {
    session_id: String,
    immediate: Option<OnPrompt>,
    state: Mutex<FakeState>,
    changed: Condvar,
}

impl FakeSession {
    pub(super) fn new(session_id: &str) -> Arc<Self> {
        Arc::new(Self {
            session_id: session_id.to_string(),
            ..Self::default()
        })
    }

    /// Prompts settle at once with last text "done", after running `on_prompt`.
    pub(super) fn immediate(session_id: &str, on_prompt: Option<OnPrompt>) -> Arc<Self> {
        Arc::new(Self {
            session_id: session_id.to_string(),
            immediate: Some(on_prompt.unwrap_or_else(|| Box::new(|| {}))),
            ..Self::default()
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn emit(&self, event: &Value) {
        let listeners: Vec<ChildSessionListener> = self
            .lock()
            .listeners
            .iter()
            .map(|(_, listener)| Arc::clone(listener))
            .collect();
        for listener in listeners {
            listener(event);
        }
    }

    pub(super) fn resolve_prompt(&self) {
        self.lock().releases += 1;
        self.changed.notify_all();
    }

    pub(super) fn set_model(&self, model: crate::runners::pinned_model_equivalence::ModelIdentity) {
        self.lock().model = Some(model);
    }

    pub(super) fn set_pairing(
        &self,
        pairing: Arc<dyn crate::runners::pinned_model_equivalence::PriorityPairingRegistry>,
    ) {
        self.lock().pairing = Some(pairing);
    }

    pub(super) fn fail_dispose(&self) {
        self.lock().dispose_fails = true;
    }

    pub(super) fn set_pending_work(&self, work: Option<PendingAsyncWork>) {
        self.lock().pending_work = work;
    }

    pub(super) fn set_settling(&self, settling: bool) {
        self.lock().settling = settling;
        self.changed.notify_all();
    }

    /// Blocks until `wait_until_settled` has been entered `count` times.
    pub(super) fn wait_settle_waits(&self, count: usize) {
        let (_state, timeout) = self
            .changed
            .wait_timeout_while(self.lock(), Duration::from_secs(5), |state| {
                state.settle_waits < count
            })
            .unwrap_or_else(PoisonError::into_inner);
        assert!(!timeout.timed_out(), "settle wait #{count} never started");
    }

    /// How often the hold asked the session for its pending work.
    pub(super) fn pending_polls(&self) -> usize {
        self.lock().pending_polls
    }

    pub(super) fn set_idle(&self, idle: Option<bool>) {
        self.lock().idle = idle;
    }

    pub(super) fn set_streaming(&self, streaming: Option<bool>) {
        self.lock().streaming = streaming;
    }

    pub(super) fn set_hold_timing(&self, timing: HoldTiming) {
        self.lock().hold_timing = Some(timing);
    }

    pub(super) fn set_last_text(&self, text: &str) {
        self.lock().last_text = Some(text.to_string());
    }

    pub(super) fn reject_prompt(&self, message: &str) {
        let mut state = self.lock();
        let ticket = state.releases + 1;
        state.rejections.push((ticket, message.to_string()));
        state.releases = ticket;
        drop(state);
        self.changed.notify_all();
    }

    pub(super) fn steer_calls(&self) -> Vec<String> {
        self.lock().steer_calls.clone()
    }

    pub(super) fn abort_calls(&self) -> usize {
        self.lock().abort_calls
    }

    pub(super) fn identities(&self) -> Vec<String> {
        self.lock().identities.clone()
    }

    pub(super) fn text_options(&self) -> Vec<String> {
        self.lock().text_options.clone()
    }

    pub(super) fn cleared_queues(&self) -> usize {
        self.lock().cleared_queues
    }

    pub(super) fn follow_up_calls(&self) -> Vec<String> {
        self.lock().follow_up_calls.clone()
    }

    pub(super) fn workpool_identity(&self) -> Option<WorkpoolChildIdentity> {
        self.lock().workpool_identity.clone()
    }

    pub(super) fn disposed(&self) -> usize {
        self.lock().disposed
    }

    pub(super) fn prompt_calls(&self) -> usize {
        self.lock().prompt_calls
    }

    pub(super) fn wait_prompt_calls(&self, count: usize) {
        let state = self.lock();
        let (state, timeout) = self
            .changed
            .wait_timeout_while(state, Duration::from_secs(5), |state| {
                state.prompt_calls < count
            })
            .unwrap_or_else(PoisonError::into_inner);
        assert!(!timeout.timed_out(), "prompt #{count} never started");
        assert_eq!(state.prompt_calls, count);
    }
}

impl crate::runners::pinned_model_equivalence::PriorityPairingRegistry for FakeSession {
    fn get_service_tier(
        &self,
        model: &crate::runners::pinned_model_equivalence::ModelIdentity,
    ) -> Option<String> {
        let pairing = self.lock().pairing.clone()?;
        pairing.get_service_tier(model)
    }

    fn get_upstream_model_id(
        &self,
        model: &crate::runners::pinned_model_equivalence::ModelIdentity,
    ) -> Option<String> {
        let pairing = self.lock().pairing.clone()?;
        pairing.get_upstream_model_id(model)
    }

    fn get_api(
        &self,
        model: &crate::runners::pinned_model_equivalence::ModelIdentity,
    ) -> Option<String> {
        let pairing = self.lock().pairing.clone()?;
        pairing.get_api(model)
    }

    fn has_pairing_accessors(&self) -> bool {
        self.lock()
            .pairing
            .as_ref()
            .is_some_and(|pairing| pairing.has_pairing_accessors())
    }
}

impl ChildSession for FakeSession {
    fn priority_pairing_registry(
        &self,
    ) -> Option<&dyn crate::runners::pinned_model_equivalence::PriorityPairingRegistry> {
        self.lock().pairing.is_some().then_some(
            self as &dyn crate::runners::pinned_model_equivalence::PriorityPairingRegistry,
        )
    }

    fn session_id(&self) -> String {
        self.session_id.clone()
    }

    fn model(&self) -> Option<crate::runners::pinned_model_equivalence::ModelIdentity> {
        self.lock().model.clone()
    }

    fn dispose_checked(&self) -> Result<(), String> {
        if self.lock().dispose_fails {
            return Err("dispose exploded".to_string());
        }
        self.dispose();
        Ok(())
    }

    fn prompt(&self, _text: &str) -> Result<(), HostError> {
        if let Some(on_prompt) = &self.immediate {
            on_prompt();
            let mut state = self.lock();
            state.prompt_calls += 1;
            state.last_text = Some("done".to_string());
            return Ok(());
        }
        let mut state = self.lock();
        state.prompt_calls += 1;
        let ticket = state.prompt_calls;
        self.changed.notify_all();
        let state = self
            .changed
            .wait_while(state, |state| state.releases < ticket)
            .unwrap_or_else(PoisonError::into_inner);
        match state.rejections.iter().find(|(at, _)| *at == ticket) {
            Some((_, message)) => Err(HostError {
                message: message.clone(),
            }),
            None => Ok(()),
        }
    }

    fn pending_async_work(&self) -> Option<PendingAsyncWork> {
        let mut state = self.lock();
        state.pending_polls += 1;
        state.pending_work.clone()
    }

    fn is_idle(&self) -> Option<bool> {
        self.lock().idle
    }

    fn is_streaming(&self) -> Option<bool> {
        self.lock().streaming
    }

    fn wait_until_settled(&self) {
        let mut state = self.lock();
        state.settle_waits += 1;
        self.changed.notify_all();
        drop(
            self.changed
                .wait_while(state, |state| state.settling)
                .unwrap_or_else(PoisonError::into_inner),
        );
    }

    fn async_work_hold_timing(&self) -> HoldTiming {
        self.lock().hold_timing.unwrap_or_default()
    }

    fn steer(&self, text: &str) -> Result<(), HostError> {
        self.lock().steer_calls.push(text.to_string());
        Ok(())
    }

    fn follow_up(&self, text: &str) -> Result<(), HostError> {
        self.lock().follow_up_calls.push(text.to_string());
        Ok(())
    }

    fn prompt_with_identity(&self, text: &str, identity: &InputIdentity) -> Result<(), HostError> {
        self.lock()
            .identities
            .push(format!("prompt:{}", identity.client_message_id));
        self.prompt(text)
    }

    fn steer_with_identity(&self, text: &str, identity: &InputIdentity) -> Result<(), HostError> {
        self.lock()
            .identities
            .push(format!("steer:{}", identity.client_message_id));
        self.steer(text)
    }

    fn follow_up_with_identity(
        &self,
        text: &str,
        identity: &InputIdentity,
    ) -> Result<(), HostError> {
        self.lock()
            .identities
            .push(format!("followUp:{}", identity.client_message_id));
        self.follow_up(text)
    }

    fn prompt_with_text_options(
        &self,
        text: &str,
        identity: Option<&InputIdentity>,
        options: &crate::runners::message_text::MessageTextOptions,
    ) -> Result<(), HostError> {
        self.lock().text_options.push(format!(
            "prompt:{:?}:{}:{}",
            options.expand_prompt_templates,
            options.unknown_command_as_text,
            identity.map_or("none", |identity| identity.client_message_id.as_str())
        ));
        match identity {
            Some(identity) => self.prompt_with_identity(text, identity),
            None => self.prompt(text),
        }
    }

    fn steer_with_text_options(
        &self,
        text: &str,
        identity: Option<&InputIdentity>,
        options: &crate::runners::message_text::MessageTextOptions,
    ) -> Result<(), HostError> {
        self.lock().text_options.push(format!(
            "steer:{:?}:{}:{}",
            options.expand_prompt_templates,
            options.unknown_command_as_text,
            identity.map_or("none", |identity| identity.client_message_id.as_str())
        ));
        match identity {
            Some(identity) => self.steer_with_identity(text, identity),
            None => self.steer(text),
        }
    }

    fn follow_up_with_text_options(
        &self,
        text: &str,
        identity: Option<&InputIdentity>,
        options: &crate::runners::message_text::MessageTextOptions,
    ) -> Result<(), HostError> {
        self.lock().text_options.push(format!(
            "followUp:{:?}:{}:{}",
            options.expand_prompt_templates,
            options.unknown_command_as_text,
            identity.map_or("none", |identity| identity.client_message_id.as_str())
        ));
        match identity {
            Some(identity) => self.follow_up_with_identity(text, identity),
            None => self.follow_up(text),
        }
    }

    fn rebind_workpool_identity(
        &self,
        identity: WorkpoolChildIdentity,
    ) -> Option<Result<(), HostError>> {
        self.lock().workpool_identity = Some(identity);
        Some(Ok(()))
    }

    fn abort(&self) -> Result<(), HostError> {
        self.lock().abort_calls += 1;
        Ok(())
    }

    fn clear_queued_input(&self) {
        self.lock().cleared_queues += 1;
    }

    fn subscribe(&self, listener: ChildSessionListener) -> Unsubscribe {
        let mut state = self.lock();
        let id = state.next_listener;
        state.next_listener += 1;
        state.listeners.push((id, listener));
        Box::new(|| {})
    }

    fn get_last_assistant_text(&self) -> Option<String> {
        self.lock().last_text.clone()
    }

    fn dispose(&self) {
        self.lock().disposed += 1;
    }
}
