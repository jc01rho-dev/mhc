//! Reopen locate refusals on the relay session host and the helpers that classify them
//! (omo:34d7dc9d38, `reopen-followups-14181.test.ts` L1/L2, `service_lacks_locate` / `engine_lacks_record`).
//!
//! A reopen whose `open_session` succeeds on the far device and whose `locate` is then refused must say what to do:
//! `sign_in_required`/`signed_out` is this device's missing sign-in (`device_unavailable`); a locate reason an omo
//! update can change is `unsupported` with `remedy: update_omo`; every other reason stays `not_resumable` but names the
//! session the far device may still hold and no longer tells the caller to open the thread again.

use std::sync::{Arc, Mutex, PoisonError};

use futures::executor::block_on;
use serde_json::{Value, json};

use maho_omo_gateway::thread::adapter::BoxFuture;
use maho_omo_gateway::thread::contracts_results::ThreadResultSummary;
use maho_omo_gateway::thread::control::port::{
    ControlError, ControlResult, SessionHost, SessionOpenOptions, SessionOpenRequest,
};
use maho_omo_gateway::thread::control::relay_session_host::create_relay_session_host;
use maho_omo_gateway::thread::errors::ThreadToolFailure;
use maho_omo_gateway::thread::remote::outcome::{engine_lacks_record, service_lacks_locate};
use maho_omo_gateway::thread::remote::ports::{
    ClientDeviceRow, RemoteClient, RemoteCommandOutcome, RemoteFailure, RemoteLocateOutcome,
    RemoteSessionRow, RemoteSessionsPort, RemoteThreadSurface, ServiceStatus,
};

const DEVICE: &str = "dev-c";
const THREAD_ID: &str = "0195f0c2-1a2b-7c3d-8e4f-00000000b181";

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn listed_ended_row() -> RemoteSessionRow {
    RemoteSessionRow {
        device: DEVICE.to_owned(),
        session_id: "old-key".to_owned(),
        durable_id: Some(THREAD_ID.to_owned()),
        title: "reopen test".to_owned(),
        project: "repo".to_owned(),
        path: "/repo".to_owned(),
        state: "ended".to_owned(),
        updated_ms: 1_000,
        ..RemoteSessionRow::default()
    }
}

/// The `data` map an `open_session` reply carries for a reopen of [`THREAD_ID`] on [`DEVICE`].
fn opened_reply() -> Value {
    json!({
        "sessionId": "route-new",
        "state": {
            "durableSessionId": THREAD_ID,
            "sessionId": THREAD_ID,
            "cwd": "/repo",
        },
    })
}

/// A far device whose `open_session` succeeds and whose `locate` answers with one scripted refusal reason.
struct LocateRemote {
    reason: String,
    open_data: Value,
    located: Mutex<Vec<(String, String)>>,
}

impl LocateRemote {
    fn new(reason: &str, open_data: Value) -> Arc<Self> {
        Arc::new(Self {
            reason: reason.to_owned(),
            open_data,
            located: Mutex::new(Vec::new()),
        })
    }

    fn refusing(reason: &str) -> Arc<Self> {
        Self::new(reason, opened_reply())
    }
}

impl RemoteClient for LocateRemote {
    fn devices_list(&self) -> BoxFuture<Result<Vec<ClientDeviceRow>, String>> {
        Box::pin(async {
            Ok(vec![
                ClientDeviceRow {
                    id: "here".to_owned(),
                    name: "here".to_owned(),
                    online: true,
                    is_self: true,
                    last_seen_ms: None,
                },
                ClientDeviceRow {
                    id: DEVICE.to_owned(),
                    name: DEVICE.to_owned(),
                    online: true,
                    is_self: false,
                    last_seen_ms: None,
                },
            ])
        })
    }

    fn service_status(&self) -> BoxFuture<Result<ServiceStatus, RemoteFailure>> {
        Box::pin(async {
            Ok(ServiceStatus {
                state: "connected".to_owned(),
                device_id: Some("here".to_owned()),
            })
        })
    }
}

impl RemoteSessionsPort for LocateRemote {
    fn sessions(
        &self,
        _device: Option<String>,
    ) -> BoxFuture<Result<Vec<RemoteSessionRow>, String>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn locate(&self, device: String, engine_id: String) -> BoxFuture<RemoteLocateOutcome> {
        lock(&self.located).push((device, engine_id));
        let reason = self.reason.clone();
        Box::pin(async move { RemoteLocateOutcome::Refused { reason } })
    }

    fn endpoint_command(&self, _device: String, _rpc: Value) -> BoxFuture<RemoteCommandOutcome> {
        let data = self.open_data.clone();
        Box::pin(async move {
            RemoteCommandOutcome::Ok {
                response: json!({ "success": true, "data": data }),
                local: false,
                located: None,
            }
        })
    }
}

/// Opens the ended thread's session file on [`DEVICE`] through the relay session host, which reopens and then locates.
fn reopen(
    remote: &Arc<LocateRemote>,
    listed: Option<RemoteSessionRow>,
) -> ControlResult<ThreadResultSummary> {
    let surface = Arc::new(RemoteThreadSurface::new(
        remote.clone(),
        remote.clone(),
        None,
    ));
    let host = create_relay_session_host(surface, DEVICE, listed);
    block_on(host.open(
        SessionOpenRequest {
            session_path: Some("/repo/.senpi/session.jsonl".to_owned()),
            cwd: Some("/repo".to_owned()),
            ..Default::default()
        },
        SessionOpenOptions::default(),
    ))
}

fn refusal_of(result: ControlResult<ThreadResultSummary>) -> ThreadToolFailure {
    match result {
        Err(ControlError::Refused(failure)) => *failure,
        Err(ControlError::Transport(message)) => {
            panic!("expected a typed refusal, got a transport failure: {message}")
        }
        Ok(row) => panic!("expected a typed refusal, got opened thread {}", row.thread),
    }
}

#[test]
fn engine_lacks_record_names_only_the_engines_unknown_record_reasons() {
    for reason in [
        "method_unclassified",
        "delegation_unclassified",
        "unknown_command",
        "engine_capability_missing",
        "unsupported_command",
        "method_unknown",
        "Unknown command",
        "Unknown command: locate",
    ] {
        assert!(engine_lacks_record(reason), "{reason}");
    }
    for reason in [
        // The device service's own missing-capability reasons are not the engine's.
        "unsupported",
        "unknown_type",
        "unknown_method",
        "not_supported",
        // A device that answered about the session, this device's sign-in, and unrelated refusals stay actionable.
        "session_not_found",
        "unknown_session",
        "sign_in_required",
        "signed_out",
        "not_found",
        "capability_missing",
        "",
    ] {
        assert!(!engine_lacks_record(reason), "{reason}");
    }
}

#[test]
fn service_lacks_locate_covers_the_service_reasons_and_the_engine_lacks_record_reasons() {
    for reason in [
        "unsupported",
        "unknown_type",
        "unknown_method",
        "not_supported",
        "method_unclassified",
        "delegation_unclassified",
        "unknown_command",
        "engine_capability_missing",
        "unsupported_command",
        "method_unknown",
        "Unknown command: x",
    ] {
        assert!(service_lacks_locate(reason), "{reason}");
    }
    for reason in [
        "session_not_found",
        "unknown_session",
        "sign_in_required",
        "signed_out",
        "not_found",
        "capability_missing",
        "unnamed_session",
        "",
    ] {
        assert!(!service_lacks_locate(reason), "{reason}");
    }
}

#[test]
fn a_missing_session_refusal_names_the_retained_session_and_drops_open_again() {
    let remote = LocateRemote::refusing("session_not_found");
    let failure = refusal_of(reopen(&remote, Some(listed_ended_row())));

    assert_eq!(failure.code.as_str(), "not_resumable");
    assert_eq!(
        failure.details.as_ref(),
        Some(&json!({
            "device": DEVICE,
            "thread": THREAD_ID,
            "retained": true,
            "reason": "session_not_found",
        }))
    );
    assert!(failure.message.contains(THREAD_ID), "{}", failure.message);
    assert!(failure.message.contains("hold"), "{}", failure.message);
    assert!(
        !failure.next_action.contains("then open the thread"),
        "{}",
        failure.next_action
    );
    assert_eq!(
        *lock(&remote.located),
        vec![(DEVICE.to_owned(), THREAD_ID.to_owned())]
    );
}

#[test]
fn a_reopen_locate_refusal_naming_an_older_device_service_is_unsupported_with_the_update_remedy() {
    for reason in [
        "unsupported",
        "unknown_type",
        "unknown_method",
        "not_supported",
        "method_unclassified",
        "delegation_unclassified",
        "unknown_command",
        "engine_capability_missing",
        "unsupported_command",
        "method_unknown",
        "Unknown command: x",
    ] {
        let remote = LocateRemote::refusing(reason);
        let failure = refusal_of(reopen(&remote, Some(listed_ended_row())));

        assert_eq!(failure.code.as_str(), "unsupported", "{reason}");
        assert_eq!(
            failure.details.as_ref(),
            Some(&json!({
                "device": DEVICE,
                "thread": THREAD_ID,
                "retained": true,
                "reason": reason,
                "remedy": "update_omo",
            })),
            "{reason}"
        );
        assert!(
            failure.next_action.contains("Update omo"),
            "{reason}: {}",
            failure.next_action
        );
        assert!(
            !failure.next_action.contains("then open the thread"),
            "{reason}: {}",
            failure.next_action
        );
    }
}

#[test]
fn a_reopen_locate_refusal_for_a_missing_sign_in_is_device_unavailable() {
    for reason in ["sign_in_required", "signed_out"] {
        let remote = LocateRemote::refusing(reason);
        let failure = refusal_of(reopen(&remote, Some(listed_ended_row())));

        assert_eq!(failure.code.as_str(), "device_unavailable", "{reason}");
        let details = failure.details.as_ref().expect("details");
        assert_eq!(details["device"], json!(DEVICE), "{reason}");
        assert_eq!(details["reason"], json!(reason), "{reason}");
    }
}

#[test]
fn a_reopen_whose_open_names_no_session_is_not_resumable_without_a_thread_detail() {
    let remote = LocateRemote::new("unnamed_session", json!({}));
    let failure = refusal_of(reopen(&remote, None));

    assert_eq!(failure.code.as_str(), "not_resumable");
    assert_eq!(
        failure.details.as_ref(),
        Some(&json!({
            "device": DEVICE,
            "retained": true,
            "reason": "unnamed_session",
        }))
    );
    assert!(failure.message.contains("(unnamed)"), "{}", failure.message);
    assert!(
        !failure.next_action.contains("then open the thread"),
        "{}",
        failure.next_action
    );
    assert!(
        lock(&remote.located).is_empty(),
        "no locate is sent for an unnamed session"
    );
}
