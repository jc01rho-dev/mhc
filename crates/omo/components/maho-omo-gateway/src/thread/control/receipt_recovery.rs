//! The keys a receipt instance may still have to recover (#14623 review round 2 H1), as one book of slots.
//!
//! Upstream counterpart: `thread/control/receipt-recovery.ts`.

use std::collections::HashMap;

/// How many keys a surface keeps for recovering receipts whose admission reply was lost.
pub const RECEIPT_RECOVERY_MAX_KEYS: usize = 4_096;

/// The keys a receipt surface kept for recovering receipts whose admission reply was lost. A key whose admission failed
/// without a reply may have left a committed `prepared` row (the store worker exited after the commit), which a retry
/// would read as `in_progress` forever; nothing ran for such a call, so a retry that finds that row while no call of this
/// instance runs the key takes it up. Each key is kept until the receipt it may have left expires, at most `max_keys` at
/// once: when full, a call under a new key is refused before its admission, so no key that may still need recovering is
/// ever dropped. A key whose admission is awaiting the store holds a slot too, until the store answers.
#[derive(Debug)]
pub struct RecoverySlots {
    max_keys: usize,
    unanswered: HashMap<String, i64>,
    admitting: HashMap<String, usize>,
}

impl Default for RecoverySlots {
    fn default() -> Self {
        Self::new(RECEIPT_RECOVERY_MAX_KEYS)
    }
}

impl RecoverySlots {
    pub fn new(max_keys: usize) -> Self {
        Self {
            max_keys,
            unanswered: HashMap::new(),
            admitting: HashMap::new(),
        }
    }

    pub fn max_keys(&self) -> usize {
        self.max_keys
    }

    fn held(&self) -> usize {
        let admitting_only = self
            .admitting
            .keys()
            .filter(|key| !self.unanswered.contains_key(*key))
            .count();
        self.unanswered.len() + admitting_only
    }

    /// The key may still hold a committed reservation no call of this instance runs.
    pub fn recoverable(&mut self, key: &str, at: i64) -> bool {
        let expired = self.unanswered.get(key).is_some_and(|until| *until <= at);
        if expired {
            self.unanswered.remove(key);
        }
        self.unanswered.contains_key(key)
    }

    /// Every slot is held by a key that may still need recovering.
    pub fn full(&mut self, at: i64) -> bool {
        if self.held() < self.max_keys {
            return false;
        }
        self.unanswered.retain(|_, until| *until > at);
        self.held() >= self.max_keys
    }

    pub fn admitting(&self, key: &str) -> bool {
        self.admitting.contains_key(key)
    }

    /// Takes the key's slot before its admission is awaited, so overlapping calls cannot all pass the check.
    pub fn take(&mut self, key: &str) {
        *self.admitting.entry(key.to_owned()).or_insert(0) += 1;
    }

    /// The slot passes to the key's recovery entry when the failure left one; otherwise it is free again.
    pub fn release(&mut self, key: &str) {
        let calls = self.admitting.get(key).copied().unwrap_or(0);
        if calls <= 1 {
            self.admitting.remove(key);
        } else {
            self.admitting.insert(key.to_owned(), calls - 1);
        }
    }

    pub fn remember(&mut self, key: &str, until: i64) {
        self.unanswered.insert(key.to_owned(), until);
    }

    pub fn forget(&mut self, key: &str) {
        self.unanswered.remove(key);
    }

    pub fn clear(&mut self) {
        self.unanswered.clear();
    }
}
