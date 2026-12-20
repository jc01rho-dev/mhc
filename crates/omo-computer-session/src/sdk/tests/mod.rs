//! Shared fixtures of the v3 SDK tests: action-report JSON and a closure fake engine.

mod eval;
mod session;

use omo_computer_core::report::ActionReport;
use serde_json::{Value, json};

use crate::sdk::{ComputerStep, EngineFailure, FakeEngine, TypeTextStepParams};

/// A delivered, unverifiable action report with one audit ID.
pub(super) fn receipt_value(id: &str) -> Value {
    json!({
        "auditIds": [id],
        "disposition": { "delivery": "delivered_unverified", "retry": "unsafe" },
        "effect": "unverifiable",
        "evidence": [],
        "observation": { "untrustedText": true },
        "route": "background_window",
    })
}

/// `receipt_value` parsed into the core's validated `ActionReport`.
pub(super) fn receipt(id: &str) -> ActionReport {
    serde_json::from_value(receipt_value(id)).expect("a valid action report")
}

/// A delivered report whose effect did not hold (`suspected_noop`).
pub(super) fn noop_receipt_value(id: &str) -> Value {
    let mut value = receipt_value(id);
    value["effect"] = json!("suspected_noop");
    value
}

pub(super) fn noop_receipt(id: &str) -> ActionReport {
    serde_json::from_value(noop_receipt_value(id)).expect("a valid suspected_noop report")
}

/// One `typeText` step targeting window 101.
pub(super) fn type_step(text: &str) -> ComputerStep {
    ComputerStep::TypeText {
        params: TypeTextStepParams {
            target: "101".to_owned(),
            text: text.to_owned(),
        },
    }
}

/// A `FakeEngine` over a closure, for tests that keep counters in atomics or a barrier.
pub(super) struct CallbackEngine<F> {
    backend: &'static str,
    handler: F,
}

impl<F> CallbackEngine<F>
where
    F: Fn(&ComputerStep) -> Result<Value, EngineFailure> + Send + Sync,
{
    pub(super) fn fake(handler: F) -> Self {
        Self {
            backend: "fake",
            handler,
        }
    }

    pub(super) fn with_backend(backend: &'static str, handler: F) -> Self {
        Self { backend, handler }
    }
}

impl<F> FakeEngine for CallbackEngine<F>
where
    F: Fn(&ComputerStep) -> Result<Value, EngineFailure> + Send + Sync,
{
    fn backend(&self) -> &str {
        self.backend
    }

    fn request(&self, step: &ComputerStep) -> Result<Value, EngineFailure> {
        (self.handler)(step)
    }
}
