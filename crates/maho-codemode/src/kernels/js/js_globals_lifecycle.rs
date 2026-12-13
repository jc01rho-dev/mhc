//! Port of `kernels/js/js-globals-lifecycle.ts` (senpi#8106, senpi#8167): the JS kernel's view of
//! the session globals ledger. A worker that is lost (crash, forced restart, memory recycle) leaves a
//! restart notice naming its globals and recent `%load` paths for the next settled result; a kernel
//! started by a later session generation names what the previous one held, once.

use crate::extension::kernel_globals_ledger::KernelGlobalsLedger;
use crate::kernels::shared::kernel_death::{
    has_lost_state, lost_global_names, replaced_kernel_notice, restart_notice,
};
use crate::tool::types::EvalLanguage;
use serde_json::{Value, json};
use std::path::Path;

struct PendingRestartNotice {
    notice: String,
    lost_globals: Vec<String>,
}

pub struct JsGlobalsLifecycle {
    ledger: KernelGlobalsLedger,
    pending: Option<PendingRestartNotice>,
}

impl Default for JsGlobalsLifecycle {
    /// An in-memory ledger: no artifacts directory, nothing inherited.
    fn default() -> Self {
        Self::new(None)
    }
}

impl JsGlobalsLifecycle {
    pub fn new(artifacts_dir: Option<&Path>) -> Self {
        Self {
            ledger: KernelGlobalsLedger::open(artifacts_dir, EvalLanguage::Js),
            pending: None,
        }
    }

    /// The worker is gone with its globals. `announce_if_empty` keeps the process-mode contract that a
    /// replaced child always says so, even when it held nothing.
    pub fn on_worker_lost(&mut self, reason: &str, announce_if_empty: bool) {
        let lost = self.ledger.take_lost();
        if !has_lost_state(Some(&lost)) && !announce_if_empty {
            return;
        }
        self.pending = Some(PendingRestartNotice {
            notice: restart_notice(EvalLanguage::Js, reason, Some(&lost)),
            lost_globals: lost_global_names(Some(&lost)),
        });
    }

    pub fn on_reset(&mut self) {
        self.ledger.clear();
        self.pending = None;
    }

    /// `observed` is the worker's own result frame (it carries `globalNames`), `result` what the cell
    /// settles with (an interrupt result may replace it).
    pub fn annotate_settled(
        &mut self,
        result: Value,
        observed: &Value,
        loaded_path: Option<&str>,
    ) -> Value {
        let loaded_path = if result["ok"] == true {
            loaded_path
        } else {
            None
        };
        self.ledger.observe(observed, loaded_path);
        let inherited = self.ledger.take_inherited();
        if let Some(PendingRestartNotice {
            notice,
            lost_globals,
        }) = self.pending.take()
        {
            return restarted(result, notice, lost_globals);
        }
        if has_lost_state(Some(&inherited)) {
            let lost_globals = lost_global_names(Some(&inherited));
            return restarted(
                result,
                replaced_kernel_notice(EvalLanguage::Js, &inherited),
                lost_globals,
            );
        }
        result
    }
}

fn restarted(mut result: Value, notice: String, lost_globals: Vec<String>) -> Value {
    // Keep a notice the result already carries (memory recycle, interrupt), as the idle-parking kernel does.
    result["notice"] = match result["notice"].as_str() {
        Some(existing) => json!(format!("{notice}\n{existing}")),
        None => json!(notice),
    };
    result["kernelState"] = json!("restarted");
    if !lost_globals.is_empty() {
        result["lostGlobals"] = json!(lost_globals);
    }
    result
}

#[cfg(test)]
#[path = "js_globals_lifecycle_tests.rs"]
mod tests;
