//! Port of `extension/kernel-globals-ledger.ts` (senpi#8106, senpi#8167).
//!
//! The user globals a session's kernel holds, as its newest result reported them, plus the most
//! recent succeeded `%load` paths, kept in memory and in the session's artifacts directory
//! (`<artifacts>/kernels/<language>-globals.json`). A death names them in its restart notice; a later
//! session-manager generation (reload, host restart, resume) reads the file and names what its
//! predecessor took with it. The file is a diagnostic: when it cannot be read or written the notice
//! names fewer globals, nothing else.

use crate::kernels::shared::kernel_death::{
    LostGlobals, MAX_LOST_LOADED_PATHS, append_loaded_path, has_lost_state,
};
use crate::tool::types::EvalLanguage;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub struct KernelGlobalsLedger {
    path: Option<PathBuf>,
    current: LostGlobals,
    inherited: LostGlobals,
    written: String,
}

impl KernelGlobalsLedger {
    pub fn in_memory() -> Self {
        Self::new(None, LostGlobals::default())
    }

    /// PERF-DIVERGENCE(senpi kernel-globals-ledger): upstream reads and writes the file through an
    /// async promise chain; this port reads it once on open and writes each change synchronously
    /// (a staged write plus rename of a few hundred bytes), so `flush` has nothing to wait for.
    pub fn open(artifacts_dir: Option<&Path>, language: EvalLanguage) -> Self {
        let Some(artifacts_dir) = artifacts_dir else {
            return Self::in_memory();
        };
        let language = match language {
            EvalLanguage::Js => "js",
        };
        let path = artifacts_dir
            .join("kernels")
            .join(format!("{language}-globals.json"));
        let inherited = read_ledger(&path);
        Self::new(Some(path), inherited)
    }

    fn new(path: Option<PathBuf>, inherited: LostGlobals) -> Self {
        let written = serialize(&inherited);
        Self {
            path,
            current: LostGlobals::default(),
            inherited,
            written,
        }
    }

    /// What an earlier kernel of this session held when it ended, once; empty when it held nothing.
    pub fn take_inherited(&mut self) -> LostGlobals {
        let inherited = std::mem::take(&mut self.inherited);
        if has_lost_state(Some(&inherited)) {
            let current = self.current.clone();
            self.record(current);
        }
        inherited
    }

    pub fn take_lost(&mut self) -> LostGlobals {
        let lost = self.current.clone();
        self.record(LostGlobals::default());
        lost
    }

    /// `loaded_path` counts only when the result succeeded.
    pub fn observe(&mut self, result: &Value, loaded_path: Option<&str>) {
        let names = global_names(result);
        let loaded = (result["ok"] == true)
            .then_some(loaded_path)
            .flatten()
            .filter(|path| !path.is_empty());
        if names.is_none() && loaded.is_none() {
            return;
        }
        let loaded_paths = match loaded {
            Some(path) => append_loaded_path(&self.current.loaded_paths, Some(path)),
            None => self.current.loaded_paths.clone(),
        };
        let (names, count) = match names {
            Some(names) => {
                let count = result["globalCount"]
                    .as_u64()
                    .map_or(names.len(), |count| count as usize);
                (names, count)
            }
            None => (self.current.names.clone(), self.current.count),
        };
        self.record(LostGlobals {
            names,
            count,
            loaded_paths,
        });
    }

    /// A reset discards every global on purpose: nothing is lost that a later notice should name.
    pub fn clear(&mut self) {
        self.inherited = LostGlobals::default();
        self.record(LostGlobals::default());
    }

    fn record(&mut self, globals: LostGlobals) {
        let text = serialize(&globals);
        self.current = globals;
        let Some(path) = &self.path else {
            return;
        };
        if text == self.written {
            return;
        }
        if let Err(error) = write_ledger(path, &text) {
            maho_ext_api::diagnostic(&format!(
                "codemode kernel globals ledger {} could not be written: {error}",
                path.display()
            ));
        }
        self.written = text;
    }
}

fn global_names(result: &Value) -> Option<Vec<String>> {
    let names = result.get("globalNames")?.as_array()?;
    Some(
        names
            .iter()
            .filter_map(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

fn serialize(globals: &LostGlobals) -> String {
    let mut value = json!({"names": globals.names, "count": globals.count});
    if !globals.loaded_paths.is_empty() {
        value["loadedPaths"] = json!(globals.loaded_paths);
    }
    value.to_string()
}

fn write_ledger(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut staging = path.as_os_str().to_owned();
    staging.push(format!(".{}.tmp", std::process::id()));
    std::fs::write(&staging, text)?;
    std::fs::rename(&staging, path)
}

fn read_ledger(path: &Path) -> LostGlobals {
    let Ok(text) = std::fs::read_to_string(path) else {
        return LostGlobals::default();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
        return LostGlobals::default();
    };
    if !parsed.is_object() {
        return LostGlobals::default();
    }
    let strings = |key: &str| -> Vec<String> {
        parsed[key].as_array().map_or_else(Vec::new, |items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect()
        })
    };
    let names = strings("names");
    let count = parsed["count"]
        .as_u64()
        .map_or(names.len(), |count| count as usize);
    let mut loaded_paths = strings("loadedPaths");
    if loaded_paths.len() > MAX_LOST_LOADED_PATHS {
        loaded_paths.drain(..loaded_paths.len() - MAX_LOST_LOADED_PATHS);
    }
    LostGlobals {
        count: count.max(names.len()),
        names,
        loaded_paths,
    }
}

#[cfg(test)]
#[path = "kernel_globals_ledger_tests.rs"]
mod tests;
