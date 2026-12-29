//! Port of senpi packages/coding-agent/src/core/agent-settled-delivery.ts.

use std::sync::{Arc, Mutex};

use tokio::sync::{oneshot, watch};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeferredTurnDisposition {
    Started,
    Delegated,
    FinishedWithoutStart,
}

/// A deferred turn that resolves once its disposition is known. Resolving twice is a no-op, so a
/// cancelled claim keeps its first disposition.
#[derive(Debug)]
pub struct DeferredTurnClaim {
    resolve: Arc<Mutex<Option<oneshot::Sender<DeferredTurnDisposition>>>>,
    receiver: Arc<tokio::sync::Mutex<Option<oneshot::Receiver<DeferredTurnDisposition>>>>,
}

impl DeferredTurnClaim {
    pub fn new() -> Self {
        let (sender, receiver) = oneshot::channel();
        Self {
            resolve: Arc::new(Mutex::new(Some(sender))),
            receiver: Arc::new(tokio::sync::Mutex::new(Some(receiver))),
        }
    }

    pub fn resolve(&self, disposition: DeferredTurnDisposition) {
        if let Some(sender) = self
            .resolve
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = sender.send(disposition);
        }
    }

    /// Awaits the disposition; returns None when the sender was dropped without resolving.
    pub async fn disposition(&self) -> Option<DeferredTurnDisposition> {
        let receiver = self.receiver.lock().await.take();
        match receiver {
            Some(receiver) => receiver.await.ok(),
            None => None,
        }
    }
}

impl Default for DeferredTurnClaim {
    fn default() -> Self {
        Self::new()
    }
}

pub type DeferredAgentSettledAction = Box<dyn FnOnce() + Send>;

#[derive(Default)]
pub struct DeferredAgentSettledBatch {
    pub actions: Vec<DeferredAgentSettledAction>,
    pub turn_claims: Vec<Arc<DeferredTurnClaim>>,
}

/// Collects actions deferred until the agent settles for one abort generation; when a person stopped the session
/// meanwhile, finish drops the ones that start a turn and still returns the others.
#[derive(Default)]
pub struct AgentSettledDelivery {
    generation: Option<u64>,
    /// In order; `true` marks an action that starts a turn.
    actions: Vec<(bool, DeferredAgentSettledAction)>,
    turn_claims: Vec<Arc<DeferredTurnClaim>>,
    next_window: u64,
    current_window: Option<u64>,
    yield_signal: Option<watch::Sender<bool>>,
}

impl AgentSettledDelivery {
    pub fn new() -> Self {
        Self::default()
    }

    /// True while `agent_settled` handlers run: a turn they trigger is deferred until the window closes.
    pub fn active(&self) -> bool {
        self.generation.is_some()
    }

    pub fn begin(&mut self, user_abort_generation: u64) {
        self.begin_window(user_abort_generation);
    }

    pub fn begin_window(&mut self, user_abort_generation: u64) -> u64 {
        self.cancel();
        self.next_window = self.next_window.wrapping_add(1);
        let window = self.next_window;
        self.current_window = Some(window);
        self.yield_signal = Some(watch::channel(false).0);
        self.generation = Some(user_abort_generation);
        self.actions.clear();
        self.turn_claims.clear();
        window
    }

    pub fn yield_receiver(&self, window: u64) -> Option<watch::Receiver<bool>> {
        if self.current_window != Some(window) {
            return None;
        }
        self.yield_signal.as_ref().map(watch::Sender::subscribe)
    }

    pub fn yield_observers(&self) {
        if let Some(signal) = &self.yield_signal {
            signal.send_replace(true);
        }
    }

    pub fn defer(&mut self, action: DeferredAgentSettledAction) -> bool {
        if self.generation.is_none() {
            return false;
        }
        self.actions.push((false, action));
        true
    }

    pub fn defer_trigger_turn(
        &mut self,
        action: impl FnOnce(Arc<DeferredTurnClaim>) + Send + 'static,
    ) -> bool {
        if self.generation.is_none() {
            return false;
        }
        let claim = Arc::new(DeferredTurnClaim::new());
        self.turn_claims.push(Arc::clone(&claim));
        self.actions.push((true, Box::new(move || action(claim))));
        true
    }

    pub fn finish(&mut self, user_abort_generation: u64) -> DeferredAgentSettledBatch {
        let Some(window) = self.current_window else {
            return DeferredAgentSettledBatch::default();
        };
        self.finish_window(window, user_abort_generation)
    }

    pub fn finish_window(
        &mut self,
        window: u64,
        user_abort_generation: u64,
    ) -> DeferredAgentSettledBatch {
        if self.current_window != Some(window) {
            return DeferredAgentSettledBatch::default();
        }
        let stopped = self.generation != Some(user_abort_generation);
        let mut turn_claims = std::mem::take(&mut self.turn_claims);
        if stopped {
            for claim in turn_claims.drain(..) {
                claim.resolve(DeferredTurnDisposition::FinishedWithoutStart);
            }
        }
        let batch = DeferredAgentSettledBatch {
            actions: std::mem::take(&mut self.actions)
                .into_iter()
                .filter(|(starts_turn, _)| !(stopped && *starts_turn))
                .map(|(_, action)| action)
                .collect(),
            turn_claims,
        };
        self.generation = None;
        self.current_window = None;
        self.yield_signal = None;
        self.actions.clear();
        self.turn_claims.clear();
        batch
    }

    pub fn cancel(&mut self) {
        for claim in &self.turn_claims {
            claim.resolve(DeferredTurnDisposition::FinishedWithoutStart);
        }
        self.generation = None;
        self.current_window = None;
        self.yield_signal = None;
        self.actions.clear();
        self.turn_claims.clear();
    }

    pub fn cancel_window(&mut self, window: u64) {
        if self.current_window == Some(window) {
            self.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn active_is_true_only_while_a_generation_is_open() {
        let mut delivery = AgentSettledDelivery::new();
        assert!(!delivery.active());
        delivery.begin(1);
        assert!(delivery.active());
        delivery.finish(1);
        assert!(!delivery.active());
    }

    #[test]
    fn an_older_window_cannot_finish_or_cancel_a_newer_window() {
        let mut delivery = AgentSettledDelivery::new();
        let first = delivery.begin_window(1);
        let first_yield = delivery.yield_receiver(first).expect("first yield");
        let second = delivery.begin_window(1);
        let second_yield = delivery.yield_receiver(second).expect("second yield");
        delivery.yield_observers();
        assert!(!*first_yield.borrow());
        assert!(*second_yield.borrow());
        assert!(delivery.defer(Box::new(|| {})));
        assert!(delivery.finish_window(first, 1).actions.is_empty());
        delivery.cancel_window(first);
        assert!(delivery.active());
        assert_eq!(delivery.finish_window(second, 1).actions.len(), 1);
    }

    #[test]
    fn deferring_before_begin_is_refused() {
        let mut delivery = AgentSettledDelivery::new();
        assert!(!delivery.defer(Box::new(|| {})));
    }

    #[test]
    fn a_matching_generation_returns_the_batch() {
        let mut delivery = AgentSettledDelivery::new();
        let ran = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&ran);
        delivery.begin(1);
        assert!(delivery.defer(Box::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        })));
        let mut batch = delivery.finish(1);
        assert_eq!(batch.actions.len(), 1);
        for action in batch.actions.drain(..) {
            action();
        }
        assert_eq!(ran.load(Ordering::SeqCst), 1);
    }

    /// senpi#9657: a person's stop drops the turns it held back, not the notes.
    #[tokio::test]
    async fn a_generation_mismatch_drops_only_the_turns() {
        let mut delivery = AgentSettledDelivery::new();
        delivery.begin(1);
        let ran = Arc::new(std::sync::Mutex::new(Vec::new()));
        let note = |name: &'static str| {
            let ran = ran.clone();
            Box::new(move || ran.lock().unwrap().push(name))
        };
        let turn = note("turn");
        assert!(delivery.defer(note("first")));
        assert!(delivery.defer_trigger_turn(move |_| turn()));
        let claim = delivery.turn_claims[0].clone();
        assert!(delivery.defer(note("second")));
        let batch = delivery.finish(2);
        assert!(batch.turn_claims.is_empty());
        for action in batch.actions {
            action();
        }
        assert_eq!(*ran.lock().unwrap(), ["first", "second"]);
        assert_eq!(
            claim.disposition().await,
            Some(DeferredTurnDisposition::FinishedWithoutStart)
        );
    }

    #[tokio::test]
    async fn cancelling_resolves_pending_turn_claims() {
        let mut delivery = AgentSettledDelivery::new();
        delivery.begin(1);
        let ran = Arc::new(AtomicUsize::new(0));
        let counter = ran.clone();
        assert!(delivery.defer_trigger_turn(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        }));
        let claim = delivery.turn_claims[0].clone();
        delivery.cancel();
        claim.resolve(DeferredTurnDisposition::Started);
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(1), claim.disposition())
                .await
                .expect("bounded cancellation disposition"),
            Some(DeferredTurnDisposition::FinishedWithoutStart)
        );
        assert!(delivery.generation.is_none());
        let batch = delivery.finish(1);
        assert!(batch.actions.is_empty());
        assert!(batch.turn_claims.is_empty());
        assert_eq!(ran.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn replacement_and_mismatched_finish_settle_claims_without_late_start() {
        for replacement in [false, true] {
            let mut delivery = AgentSettledDelivery::new();
            delivery.begin(1);
            let ran = Arc::new(AtomicUsize::new(0));
            let counter = ran.clone();
            assert!(delivery.defer_trigger_turn(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
            }));
            let claim = delivery.turn_claims[0].clone();
            if replacement {
                delivery.begin(2);
            }
            let batch = delivery.finish(2);
            assert!(batch.actions.is_empty());
            delivery.cancel();
            delivery.cancel();
            claim.resolve(DeferredTurnDisposition::Started);
            assert_eq!(
                tokio::time::timeout(std::time::Duration::from_secs(1), claim.disposition())
                    .await
                    .expect("bounded retirement"),
                Some(DeferredTurnDisposition::FinishedWithoutStart)
            );
            assert_eq!(ran.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn a_turn_claim_resolves_once() {
        let claim = DeferredTurnClaim::new();
        claim.resolve(DeferredTurnDisposition::Started);
        claim.resolve(DeferredTurnDisposition::Delegated);
        assert_eq!(
            claim.disposition().await,
            Some(DeferredTurnDisposition::Started)
        );
    }
}
