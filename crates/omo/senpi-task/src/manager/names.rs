//! Per-parent task name reservation (`manager/names.ts`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};

use crate::state::TaskRecord;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameRegistration {
    pub name: String,
    pub warning: Option<String>,
}

/// Unique-per-parent name registry. A collision keeps the requested stem and appends the lowest
/// free numeric suffix, returning a warning so the caller can surface the rename.
///
/// A reserved name remembers the task it was bound to, so a record that ends can release exactly
/// the name it still holds (omo 27b9bf7f55, TS `NameRegistry.bind`/`releaseTask`).
#[derive(Debug, Default)]
pub struct NameRegistry {
    by_parent: HashMap<String, HashMap<String, Option<String>>>,
}

fn normalize(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|trimmed| !trimmed.is_empty())
}

impl NameRegistry {
    pub fn register(
        &mut self,
        parent_session_id: &str,
        requested: Option<&str>,
        fallback: Option<&str>,
    ) -> NameRegistration {
        let taken = self
            .by_parent
            .entry(parent_session_id.to_string())
            .or_default();
        let desired = normalize(requested)
            .or(normalize(fallback))
            .map_or_else(|| format!("task-{}", taken.len() + 1), str::to_string);
        if !taken.contains_key(&desired) {
            taken.insert(desired.clone(), None);
            return NameRegistration {
                name: desired,
                warning: None,
            };
        }
        let mut suffix = 2;
        while taken.contains_key(&format!("{desired}-{suffix}")) {
            suffix += 1;
        }
        let resolved = format!("{desired}-{suffix}");
        taken.insert(resolved.clone(), None);
        NameRegistration {
            warning: Some(format!(
                "Task name \"{desired}\" already exists in this session; using \"{resolved}\"."
            )),
            name: resolved,
        }
    }

    pub fn is_available(&self, parent_session_id: &str, name: &str) -> bool {
        !self
            .by_parent
            .get(parent_session_id)
            .is_some_and(|taken| taken.contains_key(name))
    }

    /// Remembers which task record owns a reserved name.
    pub fn bind(&mut self, parent_session_id: &str, name: &str, task_id: &str) {
        if let Some(taken) = self.by_parent.get_mut(parent_session_id)
            && let Some(slot) = taken.get_mut(name)
        {
            *slot = Some(task_id.to_string());
        }
    }

    pub fn release(&mut self, parent_session_id: &str, name: &str) {
        if let Some(taken) = self.by_parent.get_mut(parent_session_id) {
            taken.remove(name);
            if taken.is_empty() {
                self.by_parent.remove(parent_session_id);
            }
        }
    }

    /// Releases the name a record still holds, and only that record's binding.
    pub fn release_task(&mut self, record: &TaskRecord) {
        let name = record
            .name
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(&record.task_id);
        let bound = self
            .by_parent
            .get(&record.parent_session_id)
            .and_then(|taken| taken.get(name))
            .and_then(|owner| owner.as_deref());
        if bound == Some(record.task_id.as_str()) {
            self.release(&record.parent_session_id, name);
        }
    }
}

/// The manager and the TTL lifecycle share one registry per state directory (omo 27b9bf7f55,
/// TS `namesForStore`): a name reserved by a start and a name freed by an expired record live in
/// the same index.
type SharedRegistries = Mutex<HashMap<PathBuf, Weak<Mutex<NameRegistry>>>>;

fn shared_registries() -> &'static SharedRegistries {
    static REGISTRIES: OnceLock<SharedRegistries> = OnceLock::new();
    REGISTRIES.get_or_init(Default::default)
}

pub fn names_for_state_dir(state_dir: &Path) -> Arc<Mutex<NameRegistry>> {
    let mut registries = shared_registries()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(registry) = registries.get(state_dir).and_then(Weak::upgrade) {
        return registry;
    }
    registries.retain(|_, registry| registry.strong_count() > 0);
    let registry = Arc::new(Mutex::new(NameRegistry::default()));
    registries.insert(state_dir.to_path_buf(), Arc::downgrade(&registry));
    registry
}

/// Drops the name an expunged record held in the registry shared for its store (omo 27b9bf7f55,
/// TS `releaseDeletedTaskName`). A store that never registered a name has nothing to free.
pub fn release_deleted_task_name(state_dir: &Path, record: &TaskRecord) {
    let registry = shared_registries()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(state_dir)
        .and_then(Weak::upgrade);
    if let Some(registry) = registry {
        registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .release_task(record);
    }
}
