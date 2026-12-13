//! Port of senpi packages/coding-agent/src/core/credential-pool/round-robin-state.ts.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use indexmap::IndexMap;

/// One affinity key's round-robin turn: the offset its order starts from and the account it holds.
#[derive(Debug, Clone, Default)]
pub struct RoundRobinSession {
    pub offset: usize,
    /// Shared with the state that keeps this turn, so holding an account here is what the next request reads.
    account: Arc<Mutex<Option<String>>>,
}

impl RoundRobinSession {
    fn starting_at(offset: usize) -> Self {
        Self {
            offset,
            account: Arc::default(),
        }
    }

    pub fn account(&self) -> Option<String> {
        self.account
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Holds `name` as this turn's account. A turn no affinity key keeps (a keyless request, or any peek) forgets it
    /// with the request.
    pub fn hold(&self, name: &str) {
        *self.account.lock().unwrap_or_else(PoisonError::into_inner) = Some(name.to_owned());
    }
}

/// Affinity keys one provider holds a turn for; the least recently used one is forgotten first.
pub const MAX_ROUND_ROBIN_SESSIONS: usize = 256;

#[derive(Default)]
struct ProviderTurns {
    next: usize,
    sessions: IndexMap<String, RoundRobinSession>,
}

/// Process-local cursors spread new affinity keys; remembered choices keep their prompt caches local.
#[derive(Default)]
pub struct RoundRobinState {
    providers: Mutex<HashMap<String, ProviderTurns>>,
}

impl RoundRobinState {
    /// The turn `affinity_key` holds, else the provider's next one. A key's turn is kept (most recently used last);
    /// a request without a key takes a fresh turn every time.
    pub fn session(&self, provider: &str, affinity_key: Option<&str>) -> RoundRobinSession {
        let mut providers = self
            .providers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let turns = providers.entry(provider.to_owned()).or_default();
        let held = affinity_key.and_then(|key| turns.sessions.shift_remove(key));
        let session = match held {
            Some(session) => session,
            None => {
                let session = RoundRobinSession::starting_at(turns.next);
                turns.next += 1;
                session
            }
        };
        if let Some(key) = affinity_key {
            turns.sessions.insert(key.to_owned(), session.clone());
            while turns.sessions.len() > MAX_ROUND_ROBIN_SESSIONS {
                turns.sessions.shift_remove_index(0);
            }
        }
        session
    }

    /// The turn a request would start from without taking one: a pinned request or one with account fallback off
    /// never advances the cursor (senpi#5100), so it reads the held turn or the next one. The turn is a copy: what
    /// such a request picks never replaces the account the key's own next turn starts on.
    pub fn peek(&self, provider: &str, affinity_key: Option<&str>) -> RoundRobinSession {
        let providers = self
            .providers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let turns = providers.get(provider);
        let held = affinity_key.and_then(|key| turns.and_then(|turns| turns.sessions.get(key)));
        match held {
            Some(session) => RoundRobinSession {
                offset: session.offset,
                account: Arc::new(Mutex::new(session.account())),
            },
            None => RoundRobinSession::starting_at(turns.map_or(0, |turns| turns.next)),
        }
    }
}

/// The round-robin turns every request in this process shares.
pub fn round_robin_state() -> &'static RoundRobinState {
    static STATE: LazyLock<RoundRobinState> = LazyLock::new(RoundRobinState::default);
    &STATE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_keys_take_consecutive_turns_and_a_key_keeps_its_own() {
        let state = RoundRobinState::default();
        let first = state.session("p", Some("a"));
        let second = state.session("p", Some("b"));
        assert_eq!((first.offset, second.offset), (0, 1));
        first.hold("alpha");
        let again = state.session("p", Some("a"));
        assert_eq!(again.offset, 0);
        assert_eq!(again.account().as_deref(), Some("alpha"));
        assert_eq!(state.session("other", Some("a")).offset, 0);
    }

    #[test]
    fn a_keyless_request_takes_a_fresh_turn_that_is_never_kept() {
        let state = RoundRobinState::default();
        let keyless = state.session("p", None);
        keyless.hold("alpha");
        assert_eq!(state.session("p", None).offset, 1);
        assert_eq!(state.session("p", Some("a")).account(), None);
    }

    #[test]
    fn a_peek_reads_the_held_or_next_turn_without_taking_one() {
        let state = RoundRobinState::default();
        assert_eq!(state.peek("p", Some("a")).offset, 0);
        let held = state.session("p", Some("a"));
        held.hold("beta");
        let peeked = state.peek("p", Some("a"));
        assert_eq!(
            (peeked.offset, peeked.account().as_deref()),
            (0, Some("beta"))
        );
        peeked.hold("gamma");
        assert_eq!(
            state.peek("p", Some("a")).account().as_deref(),
            Some("beta")
        );
        assert_eq!(state.peek("p", Some("unseen")).offset, 1);
        assert_eq!(state.peek("p", None).offset, 1);
        assert_eq!(state.session("p", Some("next")).offset, 1);
    }

    #[test]
    fn the_least_recently_used_key_is_forgotten_past_the_bound() {
        let state = RoundRobinState::default();
        state.session("p", Some("oldest")).hold("alpha");
        state.session("p", Some("kept")).hold("beta");
        for index in 0..MAX_ROUND_ROBIN_SESSIONS - 1 {
            if index == 1 {
                state.session("p", Some("kept"));
            }
            state.session("p", Some(&format!("filler-{index}")));
        }
        assert_eq!(
            state.session("p", Some("kept")).account().as_deref(),
            Some("beta")
        );
        assert_eq!(state.session("p", Some("oldest")).account(), None);
    }
}
