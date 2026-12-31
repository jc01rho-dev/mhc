//! Steering: send / interrupt / cancel delivery to child tasks (`steering/` in TypeScript).

mod engine;
mod types;

pub use engine::SteeringEngine;
pub(crate) use engine::closed_isolation_denial;
pub use types::{
    CANCEL_PENDING_REASON, CancelAbort, CancelOptions, CancelOutcome, DestructionPort,
    InterruptOutcome, RevivalAdmission, SendInput, SendOutcome, SteeringError, SteeringPort,
};

#[cfg(test)]
mod engine_tests;
