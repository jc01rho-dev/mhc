//! Port of senpi packages/coding-agent/src/core/session-history-reduce.ts (senpi#2537).
//!
//! A fold over a session's whole history, in append order. Per-turn readers that only need "the
//! latest X" or "everything since the last Y" keep only their own state: the history is read once
//! per session load, and every later call folds just the entries appended since. A reducer must be
//! a stable (`static`) object because its state is memoized per reducer address, and must not rely
//! on `parentId`: an entry kept across a compaction can arrive with its link rewritten.

use std::any::Any;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use serde_json::Value;

pub struct HistoryReducer<S> {
    pub initial: fn() -> S,
    /// May update the state in place; callers treat the returned state as read-only.
    pub add: fn(&mut S, &Value),
}

/// One reducer folded while a session file loads (senpi `foldAtLoad`, `foldWindowAtLoad`,
/// `foldBranchAtLoad`): the load already holds the history, so a reader answers without another read.
pub trait LoadFold: Send {
    fn add(&mut self, entry: &Value);
    /// Feeds the active leaf path's entry ids, root first, as the file holds it before any trim relinks it.
    fn select_branch(&mut self, _path: &[String]) {}
    fn seed(self: Box<Self>, reductions: &HistoryReductions, generation: u64, count: usize);
}

type LoadFoldFactory = Box<dyn Fn() -> Box<dyn LoadFold> + Send + Sync>;

struct LoadFoldRegistration {
    key: usize,
    initial_fn: usize,
    add_fn: usize,
    factory: LoadFoldFactory,
}

fn registry() -> &'static Mutex<Vec<LoadFoldRegistration>> {
    static REGISTRY: OnceLock<Mutex<Vec<LoadFoldRegistration>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Vec::new()))
}

/// Registers a fold the session manager runs at load. Registering the same key, initial and add
/// functions twice is a no-op, so every registration point can be called more than once.
pub fn register_load_fold(
    key: usize,
    initial_fn: usize,
    add_fn: usize,
    create: impl Fn() -> Box<dyn LoadFold> + Send + Sync + 'static,
) {
    let mut list = registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if list
        .iter()
        .any(|fold| fold.key == key && fold.initial_fn == initial_fn && fold.add_fn == add_fn)
    {
        return;
    }
    list.push(LoadFoldRegistration {
        key,
        initial_fn,
        add_fn,
        factory: Box::new(create),
    });
}

struct WholeFold<S> {
    key: usize,
    initial: fn() -> S,
    add: fn(&mut S, &Value),
    state: S,
}

impl<S: Clone + Send + 'static> LoadFold for WholeFold<S> {
    fn add(&mut self, entry: &Value) {
        (self.add)(&mut self.state, entry);
    }

    fn seed(self: Box<Self>, reductions: &HistoryReductions, generation: u64, count: usize) {
        let WholeFold {
            key,
            initial,
            add,
            state,
        } = *self;
        reductions.seed_keyed(
            key,
            initial as usize,
            add as usize,
            generation,
            count,
            state,
        );
    }
}

pub fn fold_at_load<S: Clone + Send + 'static>(
    key: usize,
    initial: fn() -> S,
    add: fn(&mut S, &Value),
) {
    register_load_fold(key, initial as usize, add as usize, move || {
        Box::new(WholeFold {
            key,
            initial,
            add,
            state: initial(),
        }) as Box<dyn LoadFold>
    });
}

/// `foldAtLoad` for a `'static` reducer read through `SessionManager::reduce_history`.
pub fn fold_reducer_at_load<S: Clone + Send + 'static>(reducer: &'static HistoryReducer<S>) {
    fold_at_load(
        std::ptr::from_ref(reducer) as usize,
        reducer.initial,
        reducer.add,
    );
}

struct JsonBranchFold {
    key: usize,
    initial: fn() -> Value,
    add: fn(&mut Value, &Value),
    project: fn(&Value) -> Option<Value>,
    apply: fn(&mut Value, Value),
    facts: HashMap<String, Value>,
    tip: Option<String>,
    state: Value,
}

impl LoadFold for JsonBranchFold {
    fn add(&mut self, entry: &Value) {
        if let Some(fact) = (self.project)(entry)
            && let Some(id) = entry.get("id").and_then(Value::as_str)
        {
            self.facts.insert(id.to_owned(), fact);
        }
    }

    fn select_branch(&mut self, path: &[String]) {
        self.tip = path.last().cloned();
        if self.facts.is_empty() {
            return;
        }
        self.state = (self.initial)();
        for id in path {
            if let Some(fact) = self.facts.remove(id) {
                (self.apply)(&mut self.state, fact);
            }
        }
        self.facts.clear();
    }

    fn seed(self: Box<Self>, reductions: &HistoryReductions, generation: u64, count: usize) {
        let JsonBranchFold {
            key,
            initial,
            add,
            tip,
            state,
            ..
        } = *self;
        if let Some(tip) = tip {
            reductions.seed_branch(
                key,
                initial as usize,
                add as usize,
                generation,
                count,
                tip,
                state,
            );
        }
    }
}

/// `foldBranchAtLoad`: a branch reducer whose load fold keeps only the facts of the active branch.
/// `add` is the same reducer's whole-entry fold (`project` then `apply`); the load seed applies
/// `apply` along the leaf path, and later appends fold `add` over the tail chain.
pub fn fold_branch_at_load_json(
    key: usize,
    initial: fn() -> Value,
    add: fn(&mut Value, &Value),
    project: fn(&Value) -> Option<Value>,
    apply: fn(&mut Value, Value),
) {
    register_load_fold(key, initial as usize, add as usize, move || {
        Box::new(JsonBranchFold {
            key,
            initial,
            add,
            project,
            apply,
            facts: HashMap::new(),
            tip: None,
            state: initial(),
        }) as Box<dyn LoadFold>
    });
}

fn branch_id_path(entries: &[Value], leaf_id: Option<&str>) -> Vec<String> {
    let Some(leaf_id) = leaf_id else {
        return Vec::new();
    };
    let mut by_id: HashMap<&str, &Value> = HashMap::new();
    for entry in entries {
        if entry.get("type").and_then(Value::as_str) != Some("session")
            && let Some(id) = entry.get("id").and_then(Value::as_str)
        {
            by_id.insert(id, entry);
        }
    }
    let mut path = Vec::new();
    let mut visited = std::collections::HashSet::new();
    let mut current = Some(leaf_id);
    while let Some(id) = current {
        if !visited.insert(id) {
            break;
        }
        let Some(entry) = by_id.get(id) else {
            break;
        };
        path.push(id.to_owned());
        current = entry.get("parentId").and_then(Value::as_str);
    }
    path.reverse();
    path
}

fn register_core_load_folds() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        fold_reducer_at_load(&crate::session_holders::HAS_ASSISTANT_REPLY);
        fold_reducer_at_load(&crate::repository_identity::LATEST_RECORDED_IDENTITY);
    });
}

/// Makes sure the core reducers are registered before a session load, so a caller that registers
/// extension folds can rely on the core ones being present too.
pub fn register_load_folds() {
    register_core_load_folds();
}

/// The registered folds for one load (senpi `LoadFolds`); `seed` hands their states to the loaded session's
/// reductions, so the first reader answers without IO.
pub struct LoadFolds {
    folds: Vec<Box<dyn LoadFold>>,
}

impl LoadFolds {
    pub fn create() -> Self {
        register_core_load_folds();
        let list = registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self {
            folds: list.iter().map(|fold| (fold.factory)()).collect(),
        }
    }

    /// `entry` carries its real strings, never resident-store tokens: a fold reads message bodies.
    pub fn add(&mut self, entry: &Value) {
        if entry.get("type").and_then(Value::as_str) == Some("session") {
            return;
        }
        for fold in &mut self.folds {
            fold.add(entry);
        }
    }

    /// `entries` supplies only the id links of the path to `leaf_id`, before a trim relinks them.
    pub fn seed(
        self,
        reductions: &HistoryReductions,
        entries: &[Value],
        leaf_id: Option<&str>,
        generation: u64,
        count: usize,
    ) {
        let path = branch_id_path(entries, leaf_id);
        for mut fold in self.folds {
            fold.select_branch(&path);
            fold.seed(reductions, generation, count);
        }
    }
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

struct BranchReduction {
    generation: u64,
    count: usize,
    tip: String,
    initial_fn: usize,
    add_fn: usize,
    state: Box<dyn Any + Send>,
}

#[derive(Default)]
pub struct HistoryReductions {
    reductions: Mutex<HashMap<usize, Reduction>>,
    branches: Mutex<HashMap<usize, BranchReduction>>,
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

    /// Takes the state a load fold computed for this history (senpi `LoadFolds.seed`).
    pub fn seed_keyed<S: Clone + Send + 'static>(
        &self,
        key: usize,
        initial_fn: usize,
        add_fn: usize,
        generation: u64,
        count: usize,
        state: S,
    ) {
        self.store(key, generation, count, initial_fn, add_fn, &state);
    }

    /// Takes a branch state a load fold computed along the active path to `tip`.
    #[allow(clippy::too_many_arguments)]
    pub fn seed_branch<S: Clone + Send + 'static>(
        &self,
        key: usize,
        initial_fn: usize,
        add_fn: usize,
        generation: u64,
        count: usize,
        tip: String,
        state: S,
    ) {
        self.store_branch(key, generation, count, tip, initial_fn, add_fn, &state);
    }

    #[allow(clippy::too_many_arguments)]
    fn store_branch<S: Clone + Send + 'static>(
        &self,
        key: usize,
        generation: u64,
        count: usize,
        tip: String,
        initial_fn: usize,
        add_fn: usize,
        state: &S,
    ) {
        self.branches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                key,
                BranchReduction {
                    generation,
                    count,
                    tip,
                    initial_fn,
                    add_fn,
                    state: Box::new(state.clone()),
                },
            );
    }

    /// senpi `reduceBranch`: the branch state a load folded for `tip`, extended by a verbatim chain
    /// of entries appended since; any other tip folds its path from `visit_branch`, and that state is kept, so
    /// a session no load seeded walks its branch once.
    #[allow(clippy::too_many_arguments)]
    pub fn reduce_branch_keyed<S: Clone + Send + 'static>(
        &self,
        key: usize,
        initial: fn() -> S,
        add: fn(&mut S, &Value),
        tip: &str,
        generation: u64,
        count: usize,
        appended_since: impl FnOnce(usize) -> Option<Vec<Value>>,
        visit_branch: impl FnOnce(&str, &mut dyn FnMut(&Value)),
    ) -> S {
        let initial_fn = initial as usize;
        let add_fn = add as usize;
        let previous = self
            .branches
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
            if previous.tip == tip && previous.count == count {
                self.store_branch(
                    key,
                    generation,
                    count,
                    tip.to_owned(),
                    initial_fn,
                    add_fn,
                    &state,
                );
                return state;
            }
            if let Some(tail) = appended_since(previous.count)
                && tail
                    .last()
                    .and_then(|entry| entry.get("id"))
                    .and_then(Value::as_str)
                    == Some(tip)
                && tail.iter().enumerate().all(|(index, entry)| {
                    let expected = if index == 0 {
                        Some(previous.tip.as_str())
                    } else {
                        tail[index - 1].get("id").and_then(Value::as_str)
                    };
                    expected.is_some() && entry.get("parentId").and_then(Value::as_str) == expected
                })
            {
                for entry in &tail {
                    add(&mut state, entry);
                }
                self.store_branch(
                    key,
                    generation,
                    count,
                    tip.to_owned(),
                    initial_fn,
                    add_fn,
                    &state,
                );
                return state;
            }
        }
        let mut state = initial();
        visit_branch(tip, &mut |entry| add(&mut state, entry));
        self.store_branch(
            key,
            generation,
            count,
            tip.to_owned(),
            initial_fn,
            add_fn,
            &state,
        );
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
    fn a_seeded_reduction_answers_without_visiting_the_history() {
        let source = fake(&[1, 2]);
        let reductions = HistoryReductions::new();
        let key = std::ptr::from_ref(&SUM) as usize;
        reductions.seed_keyed(key, SUM.initial as usize, SUM.add as usize, 0, 2, 99_i64);
        assert_eq!(reductions.reduce(&SUM, &source), 99);
        assert_eq!(source.read_all_calls.get(), 0);
        source.entries.borrow_mut().push(json!({ "n": 1 }));
        assert_eq!(reductions.reduce(&SUM, &source), 100);
        assert_eq!(source.read_all_calls.get(), 0);
    }

    #[test]
    fn a_seeded_branch_extends_only_along_a_verbatim_tail_chain() {
        let reductions = HistoryReductions::new();
        let key = 0xbeefusize;
        reductions.seed_branch(
            key,
            SUM.initial as usize,
            SUM.add as usize,
            0,
            2,
            "b".into(),
            30_i64,
        );
        let mut visited = 0usize;
        let state = reductions.reduce_branch_keyed(
            key,
            SUM.initial,
            SUM.add,
            "c",
            0,
            3,
            |_| Some(vec![json!({"id":"c","parentId":"b","n":5})]),
            |_, visit| {
                visited += 1;
                visit(&json!({"n": 100}));
            },
        );
        assert_eq!(state, 35);
        assert_eq!(visited, 0, "a verbatim tail extends the seeded fold");
        let state = reductions.reduce_branch_keyed(
            key,
            SUM.initial,
            SUM.add,
            "c",
            0,
            3,
            |_| panic!("no append read when the branch did not move"),
            |_, _| panic!("no branch visit when the branch did not move"),
        );
        assert_eq!(state, 35);
        let state = reductions.reduce_branch_keyed(
            key,
            SUM.initial,
            SUM.add,
            "sib",
            0,
            3,
            |_| Some(vec![json!({"id":"sib","parentId":"a","n":7})]),
            |_, visit| visit(&json!({"n": 1})),
        );
        assert_eq!(state, 1, "a sibling tip folds its own path");
        let state = reductions.reduce_branch_keyed(
            key,
            SUM.initial,
            SUM.add,
            "sib",
            0,
            3,
            |_| panic!("no append read when the branch did not move"),
            |_, _| panic!("a walked branch is kept"),
        );
        assert_eq!(state, 1);
        let state = reductions.reduce_branch_keyed(
            key,
            SUM.initial,
            SUM.add,
            "d",
            0,
            4,
            |_| Some(vec![json!({"id":"d","parentId":"sib","n":2})]),
            |_, _| panic!("a walked branch extends along its tail"),
        );
        assert_eq!(state, 3);
    }

    fn load_fold_initial() -> i64 {
        0
    }

    fn load_fold_add(state: &mut i64, entry: &Value) {
        *state += entry.get("n").and_then(Value::as_i64).unwrap_or(0);
    }

    fn seed_from(
        reductions: &HistoryReductions,
        entries: &[Value],
        leaf_id: Option<&str>,
        generation: u64,
        count: usize,
    ) {
        let mut folds = LoadFolds::create();
        for entry in entries {
            folds.add(entry);
        }
        folds.seed(reductions, entries, leaf_id, generation, count);
    }

    #[test]
    fn load_folds_fold_a_registered_keyed_reducer_once_at_load() {
        let key = 0x10ad_f01dusize;
        fold_at_load(key, load_fold_initial, load_fold_add);
        let entries = vec![
            json!({"type":"session","id":"h"}),
            json!({"type":"message","id":"a","parentId":null,"n":1}),
            json!({"type":"message","id":"b","parentId":"a","n":2}),
        ];
        let reductions = HistoryReductions::new();
        seed_from(&reductions, &entries, Some("b"), 7, 2);
        let source = fake(&[1, 2]);
        source.generation.set(7);
        assert_eq!(
            reductions.reduce_keyed(key, load_fold_initial, load_fold_add, &source),
            3
        );
        assert_eq!(source.read_all_calls.get(), 0);
    }

    fn branch_fold_project(entry: &Value) -> Option<Value> {
        entry.get("n").cloned()
    }

    fn branch_fold_apply(state: &mut Value, fact: Value) {
        *state = json!(state.as_i64().unwrap_or(0) + fact.as_i64().unwrap_or(0));
    }

    #[test]
    fn load_folds_seed_a_branch_fold_along_the_active_path() {
        let key = 0x10ad_f02dusize;
        fold_branch_at_load_json(key, zero, sum_add, branch_fold_project, branch_fold_apply);
        let entries = vec![
            json!({"type":"session","id":"h"}),
            json!({"type":"message","id":"a","parentId":null,"n":1}),
            json!({"type":"message","id":"sib","parentId":"a","n":100}),
            json!({"type":"message","id":"b","parentId":"a","n":2}),
        ];
        let reductions = HistoryReductions::new();
        seed_from(&reductions, &entries, Some("b"), 9, 3);
        let state = reductions.reduce_branch_keyed(
            key,
            zero,
            sum_add,
            "b",
            9,
            3,
            |_| panic!("the seeded branch needs no append read"),
            |_, _| panic!("the seeded branch needs no path visit"),
        );
        assert_eq!(state, json!(3), "only the active path is folded");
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
