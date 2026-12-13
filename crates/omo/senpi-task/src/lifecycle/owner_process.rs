//! `lifecycle/owner-process.ts`: who owns a record, judged by more than a pid.
//!
//! A record's `host_pid` names the process that claimed it, but a bare liveness probe cannot tell that
//! process from a later one the OS gave the same pid. The claimant stamps `host_claim` with its own
//! start identity, so a process now under that pid with a different identity is never its owner.
//! Identities come from one reader on both sides and are compared as values, never as clock times: a
//! wall-clock step between the stamp and the check must not make a live owner look like a newcomer.

use std::sync::{Arc, OnceLock};

use crate::state::TaskRecord;

/// What the OS says about the process now holding a pid.
pub trait OwnerProcessView: Send + Sync {
    /// Whether the process now under `pid` started differently from the claimant's recorded start.
    /// Without evidence either way (no identity readable) it does not differ.
    fn start_differs(&self, pid: i64, claimed_start: &str) -> bool;
}

/// Reads the start identity from the OS (`/proc`, `ps`, ...) on every check.
pub struct OsOwnerProcessView;

impl OwnerProcessView for OsOwnerProcessView {
    fn start_differs(&self, pid: i64, claimed_start: &str) -> bool {
        let Ok(pid) = u32::try_from(pid) else {
            return false;
        };
        if pid == 0 {
            return false;
        }
        isolation_core::get_process_start_identity(pid)
            .is_some_and(|actual| conflicts(claimed_start, &actual))
    }
}

/// An injected liveness probe answers for pids that are not real processes here; real start times
/// would contradict it, so such a caller learns nothing from the OS unless it injects its own view.
pub struct NoStartEvidence;

impl OwnerProcessView for NoStartEvidence {
    fn start_differs(&self, _pid: i64, _claimed_start: &str) -> bool {
        false
    }
}

/// Whether two start identities name different processes.
pub fn conflicts(claimed: &str, actual: &str) -> bool {
    isolation_core::start_identities_conflict(claimed, actual)
}

pub fn owner_process_view_for(
    injected_liveness: bool,
    injected_view: Option<Arc<dyn OwnerProcessView>>,
) -> Arc<dyn OwnerProcessView> {
    injected_view.unwrap_or_else(|| {
        if injected_liveness {
            Arc::new(NoStartEvidence)
        } else {
            Arc::new(OsOwnerProcessView)
        }
    })
}

/// True only while the process that claimed `record` can still be running under its `host_pid`.
/// Without the owner's own stamp for that pid there is no evidence against a live pid, so it stays
/// the owner.
pub fn record_owner_alive(
    is_alive: &dyn Fn(i64) -> bool,
    view: &dyn OwnerProcessView,
    record: &TaskRecord,
) -> bool {
    let Some(pid) = record.host_pid else {
        return false;
    };
    if !is_alive(pid) {
        return false;
    }
    !claimed_start_differs(view, record)
}

/// Whether the process now under `record.host_pid` is contradicted by the owner's own stamp: the
/// stamp names that pid and a start identity the process there does not have. Only a stamp can be
/// contradicted, so a record without one (or one without a start) is never.
pub fn claimed_start_differs(view: &dyn OwnerProcessView, record: &TaskRecord) -> bool {
    let (Some(pid), Some(claim)) = (record.host_pid, record.host_claim.as_ref()) else {
        return false;
    };
    match claim.start.as_deref() {
        Some(start) if claim.pid == pid => view.start_differs(pid, start),
        _ => false,
    }
}

/// This process's own start identity, read once: a record this process writes is stamped with it.
pub fn own_start_identity() -> Option<&'static str> {
    static OWN_START: OnceLock<Option<String>> = OnceLock::new();
    OWN_START
        .get_or_init(|| isolation_core::get_process_start_identity(std::process::id()))
        .as_deref()
}

/// When this process first stamped a record: a stamp under this pid from before that came from an
/// earlier holder of the pid.
fn process_origin_ms() -> i64 {
    static ORIGIN: OnceLock<i64> = OnceLock::new();
    *ORIGIN.get_or_init(|| i64::try_from(crate::state::system_now_ms()).unwrap_or(i64::MAX))
}

/// The record as it is stored: a record naming this process as its host carries this process's own
/// stamp (bound to this pid, replacing a stamp an earlier holder of the pid left), and a record that
/// names no host stores none, so whatever releases `host_pid` releases the claim with it.
pub fn with_host_claim(
    record: &TaskRecord,
    now_iso: impl FnOnce() -> String,
) -> Option<TaskRecord> {
    let own_pid = i64::from(std::process::id());
    match record.host_pid {
        None => record.host_claim.is_some().then(|| TaskRecord {
            host_claim: None,
            ..record.clone()
        }),
        Some(pid) if pid != own_pid => None,
        Some(_) => {
            let start = own_start_identity().map(str::to_string);
            let origin = process_origin_ms();
            let kept = record.host_claim.as_ref().is_some_and(|claim| {
                claim.pid == own_pid
                    && claim.start == start
                    && chrono::DateTime::parse_from_rfc3339(&claim.at)
                        .is_ok_and(|at| at.timestamp_millis() >= origin)
            });
            if kept {
                return None;
            }
            Some(TaskRecord {
                host_claim: Some(crate::state::HostClaim {
                    pid: own_pid,
                    at: now_iso(),
                    start,
                }),
                ..record.clone()
            })
        }
    }
}
