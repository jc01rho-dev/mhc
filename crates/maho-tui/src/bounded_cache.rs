//! Byte-bounded render caches sharing a process-wide budget.
//!
//! Like senpi, sizes are estimates: two bytes per UTF-16 code unit plus a fixed
//! per-entry overhead. The inserting cache evicts only its own entries.

use std::collections::BTreeMap;
use std::hash::Hash;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use indexmap::IndexMap;

use crate::process_env;

const MIB: usize = 1024 * 1024;
pub const CACHE_ENTRY_OVERHEAD_BYTES: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundedCacheTotals {
    pub name: String,
    pub entries: usize,
    pub bytes: usize,
    pub max_bytes: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheLedgerTotals {
    pub bytes: usize,
    pub budget_bytes: usize,
    pub caches: Vec<BoundedCacheTotals>,
}

struct Ledger {
    bytes: usize,
    budget_bytes: usize,
    next_id: u64,
    accounts: BTreeMap<u64, BoundedCacheTotals>,
}

type SharedLedger = Arc<Mutex<Ledger>>;

fn ledger(budget_bytes: usize) -> SharedLedger {
    Arc::new(Mutex::new(Ledger {
        bytes: 0,
        budget_bytes,
        next_id: 0,
        accounts: BTreeMap::new(),
    }))
}

fn configured_budget_bytes() -> usize {
    let megabytes = process_env::var("SENPI_TUI_CACHE_BUDGET_MB")
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
        .unwrap_or(64.0);
    (megabytes * MIB as f64).floor() as usize
}

static CACHE_LEDGER: LazyLock<SharedLedger> = LazyLock::new(|| ledger(configured_budget_bytes()));

fn snapshot(ledger: &SharedLedger) -> CacheLedgerTotals {
    let ledger = ledger
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    CacheLedgerTotals {
        bytes: ledger.bytes,
        budget_bytes: ledger.budget_bytes,
        caches: ledger.accounts.values().cloned().collect(),
    }
}

/// Current process-wide ledger, including the budget and every live cache account.
pub fn bounded_cache_snapshot() -> CacheLedgerTotals {
    snapshot(&CACHE_LEDGER)
}

pub fn bounded_cache_totals() -> Vec<BoundedCacheTotals> {
    bounded_cache_snapshot().caches
}

struct Account {
    ledger: SharedLedger,
    id: u64,
}

impl Drop for Account {
    fn drop(&mut self) {
        let mut ledger = self
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(account) = ledger.accounts.remove(&self.id) {
            ledger.bytes -= account.bytes;
        }
    }
}

/// A shared account can be cloned for storage split across multiple threads.
#[derive(Clone)]
pub struct CacheBudget {
    account: Arc<Account>,
}

impl CacheBudget {
    pub fn new(name: impl Into<String>, max_bytes: usize) -> Self {
        Self::with_ledger(&CACHE_LEDGER, name.into(), max_bytes)
    }

    #[cfg(test)]
    pub(crate) fn isolated(name: &str, max_bytes: usize, budget_bytes: usize) -> Self {
        Self::with_ledger(&ledger(budget_bytes), name.into(), max_bytes)
    }

    fn with_ledger(ledger: &SharedLedger, name: String, max_bytes: usize) -> Self {
        let mut state = ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id = state.next_id;
        state.next_id += 1;
        state.accounts.insert(
            id,
            BoundedCacheTotals {
                name,
                entries: 0,
                bytes: 0,
                max_bytes,
            },
        );
        drop(state);
        Self {
            account: Arc::new(Account {
                ledger: Arc::clone(ledger),
                id,
            }),
        }
    }

    /// Atomically reserves both the per-cache and global capacity.
    pub fn try_charge(&self, bytes: usize, entries: usize) -> bool {
        let mut ledger = self
            .account
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let account = &ledger.accounts[&self.account.id];
        if bytes > ledger.budget_bytes - ledger.bytes || bytes > account.max_bytes - account.bytes {
            return false;
        }
        ledger.bytes += bytes;
        let Some(account) = ledger.accounts.get_mut(&self.account.id) else {
            unreachable!("live cache account must be registered");
        };
        account.bytes += bytes;
        account.entries += entries;
        true
    }

    /// Checks whether an insertion could fit after releasing this owner's entries.
    pub fn can_fit_after_releasing(&self, bytes: usize, reclaimable: usize) -> bool {
        let ledger = self
            .account
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let account = &ledger.accounts[&self.account.id];
        bytes <= ledger.budget_bytes - (ledger.bytes - reclaimable)
            && bytes <= account.max_bytes - (account.bytes - reclaimable)
    }

    pub fn release(&self, bytes: usize, entries: usize) {
        let mut ledger = self
            .account
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ledger.bytes -= bytes;
        let Some(account) = ledger.accounts.get_mut(&self.account.id) else {
            unreachable!("live cache account must be registered");
        };
        account.bytes -= bytes;
        account.entries -= entries;
    }
}

pub fn utf16_bytes(value: &str) -> usize {
    value.encode_utf16().count() * 2
}

pub type EvictionCallback<K, V> = Box<dyn FnMut(&K, &V) + Send>;

pub struct BoundedCacheOptions<K, V> {
    pub name: String,
    pub max_entries: usize,
    pub max_bytes: usize,
    pub max_entry_bytes: Option<usize>,
    pub ttl: Option<Duration>,
    pub size_of: fn(&K, &V) -> usize,
    /// Equality used solely to avoid reporting a successfully re-stored value as evicted.
    pub same_value: fn(&V, &V) -> bool,
    pub on_evict: Option<EvictionCallback<K, V>>,
}

struct Entry<V> {
    value: V,
    bytes: usize,
    expires_at: Option<Instant>,
}

/// LRU eviction with lazy expiry; `has` does not change recency.
pub struct BoundedCache<K: Eq + Hash, V> {
    entries: IndexMap<K, Entry<V>>,
    bytes: usize,
    budget: CacheBudget,
    max_entries: usize,
    max_entry_bytes: usize,
    ttl: Option<Duration>,
    size_of: fn(&K, &V) -> usize,
    same_value: fn(&V, &V) -> bool,
    on_evict: Option<EvictionCallback<K, V>>,
    clock: Box<dyn Fn() -> Instant + Send + Sync>,
}

impl<K: Eq + Hash, V> BoundedCache<K, V> {
    pub fn new(options: BoundedCacheOptions<K, V>) -> Self {
        let budget = CacheBudget::new(options.name.clone(), options.max_bytes);
        Self::with_budget(options, budget)
    }

    fn with_budget(options: BoundedCacheOptions<K, V>, budget: CacheBudget) -> Self {
        Self {
            entries: IndexMap::new(),
            bytes: 0,
            budget,
            max_entries: options.max_entries,
            max_entry_bytes: options
                .max_entry_bytes
                .unwrap_or(options.max_bytes / 8)
                .min(options.max_bytes),
            ttl: options.ttl,
            size_of: options.size_of,
            same_value: options.same_value,
            on_evict: options.on_evict,
            clock: Box::new(Instant::now),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    fn live_index(&mut self, key: &K) -> Option<usize> {
        let index = self.entries.get_index_of(key)?;
        let expired = self
            .entries
            .get_index(index)
            .and_then(|(_, entry)| entry.expires_at)
            .is_some_and(|expires_at| (self.clock)() >= expires_at);
        if expired {
            self.remove_index(index);
            None
        } else {
            Some(index)
        }
    }

    pub fn has(&mut self, key: &K) -> bool {
        self.live_index(key).is_some()
    }

    pub fn get(&mut self, key: &K) -> Option<&V> {
        let index = self.live_index(key)?;
        let last = self.entries.len() - 1;
        self.entries.move_index(index, last);
        self.entries.get_index(last).map(|(_, entry)| &entry.value)
    }

    pub fn set(&mut self, key: K, value: V) -> bool {
        let previous = self
            .entries
            .get_index_of(&key)
            .and_then(|index| self.entries.shift_remove_index(index));
        let same_value = previous.as_ref().is_some_and(|(_, entry)| {
            self.on_evict.is_some() && (self.same_value)(&entry.value, &value)
        });
        if let Some((_, entry)) = &previous {
            self.bytes -= entry.bytes;
            self.budget.release(entry.bytes, 1);
        }
        let bytes = (self.size_of)(&key, &value).checked_add(CACHE_ENTRY_OVERHEAD_BYTES);
        let mut stored = false;
        if let Some(bytes) = bytes
            && bytes <= self.max_entry_bytes
            && self.max_entries > 0
            && self.budget.can_fit_after_releasing(bytes, self.bytes)
        {
            loop {
                if self.entries.len() < self.max_entries && self.budget.try_charge(bytes, 1) {
                    let expires_at = self.ttl.and_then(|ttl| (self.clock)().checked_add(ttl));
                    self.entries.insert(
                        key,
                        Entry {
                            value,
                            bytes,
                            expires_at,
                        },
                    );
                    self.bytes += bytes;
                    stored = true;
                    break;
                }
                if self.entries.is_empty() {
                    break;
                }
                self.remove_index(0);
            }
        }
        if let Some((old_key, old_entry)) = previous
            && !(stored && same_value)
        {
            self.notify(&old_key, &old_entry.value);
        }
        stored
    }

    pub fn delete(&mut self, key: &K) -> bool {
        if let Some(index) = self.entries.get_index_of(key) {
            self.remove_index(index);
            true
        } else {
            false
        }
    }

    pub fn clear(&mut self) {
        while !self.entries.is_empty() {
            self.remove_index(0);
        }
    }

    fn remove_index(&mut self, index: usize) {
        if let Some((key, entry)) = self.entries.shift_remove_index(index) {
            self.bytes -= entry.bytes;
            self.budget.release(entry.bytes, 1);
            self.notify(&key, &entry.value);
        }
    }

    fn notify(&mut self, key: &K, value: &V) {
        if let Some(on_evict) = &mut self.on_evict {
            on_evict(key, value);
        }
    }
}

impl<K: Eq + Hash, V> Drop for BoundedCache<K, V> {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
#[path = "bounded_cache_tests.rs"]
mod tests;
