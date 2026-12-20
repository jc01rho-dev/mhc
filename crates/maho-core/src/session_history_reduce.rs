//! Port of senpi packages/coding-agent/src/core/session-history-reduce.ts (senpi#2537).
//!
//! A fold over a session's whole history, in append order. Per-turn readers that only need "the
//! latest X" or "everything since the last Y" keep only their own state: the history is read once
//! per session load, and every later call folds just the entries appended since. A reducer must be
//! a stable (`static`) object because its state is memoized per reducer address, and must not rely
//! on `parentId`: an entry kept across a compaction can arrive with its link rewritten.

use std::any::Any;
use std::collections::HashMap;
use std::sync::Mutex;

use serde_json::Value;

pub struct HistoryReducer<S> {
    pub initial: fn() -> S,
    /// May update the state in place; callers treat the returned state as read-only.
    pub add: fn(&mut S, &Value),
}

pub trait HistorySource {
    /// Changes whenever the history is replaced (new session, file load, reload); never on append or mirror trim.
    fn generation(&self) -> u64;
    /// Entries in the whole history, including any a trim left only on disk.
    fn count(&self) -> usize;
    /// The entries appended after the first `count`, or `None` when the mirror cannot supply them.
    fn appended_since(&self, count: usize) -> Option<Vec<Value>>;
    /// Visits the whole history in order, each entry materialized only for its own visit.
    fn visit_all(&self, visit: &mut dyn FnMut(Value));
    /// Visits the path from the root to `tip` in root-first order over the whole history; an
    /// unknown id visits nothing.
    fn visit_branch(&self, tip: &str, visit: &mut dyn FnMut(Value));
}

struct Reduction {
    generation: u64,
    count: usize,
    initial_fn: usize,
    add_fn: usize,
    state: Box<dyn Any + Send>,
}

#[derive(Default)]
pub struct HistoryReductions {
    reductions: Mutex<HashMap<usize, Reduction>>,
}

impl Clone for HistoryReductions {
    /// A cloned manager has its own history, so it never shares memoized states.
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl std::fmt::Debug for HistoryReductions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("HistoryReductions")
    }
}

impl HistoryReductions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reduce<S: Clone + Send + 'static>(
        &self,
        reducer: &'static HistoryReducer<S>,
        source: &dyn HistorySource,
    ) -> S {
        self.reduce_keyed(
            std::ptr::from_ref(reducer) as usize,
            reducer.initial,
            reducer.add,
            source,
        )
    }

    /// Folds the path from the root to `tip` without reading or writing the append-order memo.
    /// An unknown id visits nothing and yields the initial state.
    pub fn reduce_branch<S: Clone + Send + 'static>(
        &self,
        reducer: &'static HistoryReducer<S>,
        tip: &str,
        source: &dyn HistorySource,
    ) -> S {
        let mut state = (reducer.initial)();
        source.visit_branch(tip, &mut |entry| (reducer.add)(&mut state, &entry));
        state
    }

    /// `reduce` for a fold the caller keys itself (senpi#7600, PR #7602): the extension-side fold is a `'static`
    /// object whose address is its key, so its state is memoized exactly like a core reducer's. The key addresses the
    /// state, the `initial`/`add` pair names the fold: two extensions that pass the same key fold separately rather
    /// than inherit each other's state.
    pub fn reduce_keyed<S: Clone + Send + 'static>(
        &self,
        key: usize,
        initial: fn() -> S,
        add: fn(&mut S, &Value),
        source: &dyn HistorySource,
    ) -> S {
        let generation = source.generation();
        let count = source.count();
        let initial_fn = initial as usize;
        let add_fn = add as usize;
        // Taking the memo out first means a fold that panics leaves none behind: the next call starts over.
        let previous = self
            .reductions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&key);
        if let Some(previous) = previous
            && previous.generation == generation
            && previous.count <= count
            && previous.initial_fn == initial_fn
            && previous.add_fn == add_fn
            && let Ok(state) = previous.state.downcast::<S>()
        {
            let mut state = *state;
            if previous.count == count {
                self.store(key, generation, count, initial_fn, add_fn, &state);
                return state;
            }
            if let Some(appended) = source.appended_since(previous.count) {
                for entry in &appended {
                    add(&mut state, entry);
                }
                self.store(key, generation, count, initial_fn, add_fn, &state);
                return state;
            }
        }
        let mut state = initial();
        source.visit_all(&mut |entry| add(&mut state, &entry));
        self.store(key, generation, count, initial_fn, add_fn, &state);
        state
    }

    fn store<S: Clone + Send + 'static>(
        &self,
        key: usize,
        generation: u64,
        count: usize,
        initial_fn: usize,
        add_fn: usize,
        state: &S,
    ) {
        self.reductions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                key,
                Reduction {
                    generation,
                    count,
                    initial_fn,
                    add_fn,
                    state: Box::new(state.clone()),
                },
            );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::Cell;

    struct Fake {
        generation: Cell<u64>,
        entries: std::cell::RefCell<Vec<Value>>,
        appended_available: Cell<bool>,
        read_all_calls: Cell<usize>,
        branch: std::cell::RefCell<Vec<Value>>,
        branch_calls: Cell<usize>,
    }

    impl HistorySource for Fake {
        fn generation(&self) -> u64 {
            self.generation.get()
        }
        fn count(&self) -> usize {
            self.entries.borrow().len()
        }
        fn appended_since(&self, count: usize) -> Option<Vec<Value>> {
            self.appended_available
                .get()
                .then(|| self.entries.borrow()[count..].to_vec())
        }
        fn visit_all(&self, visit: &mut dyn FnMut(Value)) {
            self.read_all_calls.set(self.read_all_calls.get() + 1);
            self.entries.borrow().iter().cloned().for_each(visit);
        }
        fn visit_branch(&self, tip: &str, visit: &mut dyn FnMut(Value)) {
            self.branch_calls.set(self.branch_calls.get() + 1);
            if tip == "absent" {
                return;
            }
            self.branch.borrow().iter().cloned().for_each(visit);
        }
    }

    static SUM: HistoryReducer<i64> = HistoryReducer {
        initial: || 0,
        add: |state, entry| *state += entry.get("n").and_then(Value::as_i64).unwrap_or(0),
    };

    fn fake(values: &[i64]) -> Fake {
        Fake {
            generation: Cell::new(0),
            entries: std::cell::RefCell::new(values.iter().map(|n| json!({ "n": n })).collect()),
            appended_available: Cell::new(true),
            read_all_calls: Cell::new(0),
            branch: std::cell::RefCell::new(Vec::new()),
            branch_calls: Cell::new(0),
        }
    }

    #[test]
    fn later_calls_fold_only_the_appended_entries() {
        let source = fake(&[1, 2]);
        let reductions = HistoryReductions::new();
        assert_eq!(reductions.reduce(&SUM, &source), 3);
        source.entries.borrow_mut().push(json!({ "n": 4 }));
        assert_eq!(reductions.reduce(&SUM, &source), 7);
        assert_eq!(source.read_all_calls.get(), 1);
    }

    fn zero() -> Value {
        json!(0)
    }

    fn sum_add(state: &mut Value, entry: &Value) {
        let total =
            state.as_i64().unwrap_or(0) + entry.get("n").and_then(Value::as_i64).unwrap_or(0);
        *state = json!(total);
    }

    fn count_add(state: &mut Value, _entry: &Value) {
        *state = json!(state.as_i64().unwrap_or(0) + 1);
    }

    /// Two extensions may key their folds with the same `usize` (a chosen constant, an address the allocator reuses).
    /// Both folds produce a `Value`, so a memo addressed only by the key would hand one fold the other's state.
    #[test]
    fn one_key_shared_by_two_folds_keeps_their_states_apart() {
        let source = fake(&[1, 2]);
        let reductions = HistoryReductions::new();
        let key = 0xdead_beef;
        let sum = || reductions.reduce_keyed(key, zero, sum_add, &source);
        let count = || reductions.reduce_keyed(key, zero, count_add, &source);
        assert_eq!(sum(), json!(3));
        assert_eq!(
            count(),
            json!(2),
            "the second fold never inherits the first one's state"
        );
        assert_eq!(sum(), json!(3));
        assert_eq!(count(), json!(2));
    }

    #[test]
    fn a_new_generation_or_missing_tail_refolds_the_whole_history() {
        let source = fake(&[1, 2]);
        let reductions = HistoryReductions::new();
        reductions.reduce(&SUM, &source);
        source.generation.set(1);
        assert_eq!(reductions.reduce(&SUM, &source), 3);
        source.entries.borrow_mut().push(json!({ "n": 5 }));
        source.appended_available.set(false);
        assert_eq!(reductions.reduce(&SUM, &source), 8);
        assert_eq!(source.read_all_calls.get(), 3);
    }

    #[test]
    fn a_branch_fold_reads_its_path_without_touching_the_append_memo() {
        let source = fake(&[1, 2]);
        *source.branch.borrow_mut() = vec![json!({ "n": 10 }), json!({ "n": 20 })];
        let reductions = HistoryReductions::new();
        assert_eq!(reductions.reduce_branch(&SUM, "tip", &source), 30);
        assert!(
            reductions
                .reductions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
        assert_eq!(reductions.reduce_branch(&SUM, "tip", &source), 30);
        assert_eq!(source.branch_calls.get(), 2);
        assert_eq!(reductions.reduce_branch(&SUM, "absent", &source), 0);
        assert_eq!(reductions.reduce(&SUM, &source), 3);
        assert_eq!(
            reductions
                .reductions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            1
        );
        assert_eq!(reductions.reduce_branch(&SUM, "tip", &source), 30);
        assert_eq!(
            reductions
                .reductions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            1
        );
        assert_eq!(reductions.reduce(&SUM, &source), 3);
        assert_eq!(source.read_all_calls.get(), 1);
    }
}
