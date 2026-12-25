//! An expired opening (`thread/wake/expired-opening.test.ts`, omo#16797): the opener disappeared between `start` and
//! `open_session`, and the carrier that takes the row over finishes the opening exactly as a wake would.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use maho_omo_gateway::thread::adapter::{
    AdmitResult, DrainWakeEvent, ExternalAdmissionKind, RuntimePhase, SessionAdmissionGate,
    SessionRuntimePort, WakeReason,
};
use maho_omo_gateway::thread::constants::WAKE_LEASE_MS;
use maho_omo_gateway::thread::drain::{InboxDrain, InboxDrainOptions};
use maho_omo_gateway::thread::session_wait_types::SessionWaitKind;
use maho_omo_gateway::thread::store::SqliteGatewayStore;
use maho_omo_gateway::thread::types::AdmissionLedger;
use maho_omo_gateway::thread::wake::carrier::{Carrier, CarrierOptions, create_carrier};
use maho_omo_gateway::thread::woken_types::{WakeStartOutcome, WokenSessionState};
use serde_json::{Value, json};

use crate::wake_support::{
    FakeEngineHost, FakeEngineOptions, WakeHarness, inert_schedule, stopped,
};

struct Abandoned {
    h: Arc<WakeHarness>,
    fake: FakeEngineHost,
    carrier: Carrier,
    path: std::path::PathBuf,
    replace: Arc<AtomicBool>,
}

/// The opener started the row and was gone before `open_session`; the clock stands one ms before its lease ends.
fn abandoned_opening(error_code: Option<&'static str>) -> Abandoned {
    let h = Arc::new(WakeHarness::new());
    let path = h.path("B");
    let owner: Arc<SqliteGatewayStore> = h.other_store();
    owner
        .woken()
        .request("B", &path.to_string_lossy())
        .expect("request");
    assert!(matches!(
        owner.woken().start("B").expect("start"),
        WakeStartOutcome::Started { .. }
    ));
    h.advance(WAKE_LEASE_MS - 1);
    let fake = FakeEngineHost::new(FakeEngineOptions {
        open_refusal: Some(Arc::new(move |_path: &str| -> Option<Value> {
            error_code.map(|code| json!({ "success": false, "error": code, "errorCode": code }))
        })),
        ..FakeEngineOptions::default()
    });
    let replace = Arc::new(AtomicBool::new(false));
    let ensure_host = {
        let h = h.clone();
        let replace = replace.clone();
        Arc::new(move || -> Result<(), String> {
            if replace.load(Ordering::SeqCst) {
                h.advance(WAKE_LEASE_MS);
                owner
                    .woken()
                    .take_over("B")
                    .map_err(|error| error.to_string())?;
            }
            Ok(())
        })
    };
    let carrier = create_carrier(CarrierOptions {
        store: h.store.clone(),
        sessions_directory: h.sessions(),
        ensure_host,
        connect: fake.connect(),
        wake_limit: Some(Arc::new(|| 0)),
        same_device: Some(Arc::new(|_cwd: &str| true)),
        remote_wake: None,
        admit_intake: None,
        memory_headroom: None,
        memory_floor: None,
        registration_pending: None,
        wait_for_registration: None,
        schedule: inert_schedule(),
        on_event: None,
        on_error: None,
    });
    Abandoned {
        h,
        fake,
        carrier,
        path,
        replace,
    }
}

fn runtime_for_drain(admitted: Arc<Mutex<Vec<String>>>) -> SessionRuntimePort {
    SessionRuntimePort {
        phase: Arc::new(|| RuntimePhase::Idle),
        admission_gate: Arc::new(|| SessionAdmissionGate {
            can_admit: true,
            hold_reason: None,
            editor_revision: 1,
            turn_epoch: 1,
        }),
        admit_external_message: {
            let admitted = admitted.clone();
            Arc::new(move |input| {
                admitted
                    .lock()
                    .expect("admitted")
                    .push(input.delivery_id.clone());
                Ok(AdmitResult {
                    kind: ExternalAdmissionKind::Started,
                    turn_epoch: 1,
                })
            })
        },
        reserve_turns_through: None,
        list_admitted_deliveries: Arc::new(move || AdmissionLedger {
            pending: Vec::new(),
            emitted: admitted.lock().expect("admitted").clone(),
        }),
    }
}

fn gated_drain(h: &WakeHarness, admitted: Arc<Mutex<Vec<String>>>) -> InboxDrain {
    let store_for_gate = h.store.clone();
    InboxDrain::new(InboxDrainOptions {
        store: h.store.clone(),
        runtime: runtime_for_drain(admitted),
        durable_id: "B".into(),
        session_path: Arc::new(|| None),
        now: None,
        log: None,
        notify: None,
        on_admitted: None,
        on_notice_admitted: None,
        admit_intake: None,
        wake_gated: Some(Arc::new(move || {
            store_for_gate.woken().gated("B").unwrap_or(false)
        })),
    })
}

fn inbox_pass(drain: &InboxDrain) {
    drain
        .drain(&DrainWakeEvent {
            reason: WakeReason::Inbox,
            delivery_ids: None,
        })
        .expect("drain");
}

// The marker-inode assertion is not ported: the fork's store does not republish queued markers when an opening row
// ends (omo#15297 `republishQueuedMarkers`), so only the row's end and the single admission are checked.
#[test]
fn given_a_live_terminal_when_an_expired_opener_meets_its_owner_then_a_fresh_marker_admits_the_row_once()
 {
    let a = abandoned_opening(Some("session_path_in_use"));
    let admitted = Arc::new(Mutex::new(Vec::<String>::new()));
    let drain = gated_drain(&a.h, admitted.clone());
    a.carrier.sweep().expect("sweep");
    inbox_pass(&drain);
    assert!(admitted.lock().expect("admitted").is_empty());

    a.h.advance(1);
    a.carrier.sweep().expect("sweep");

    assert!(a.h.store.woken().list().expect("list").is_empty());
    inbox_pass(&drain);
    a.h.advance(WAKE_LEASE_MS);
    a.carrier.sweep().expect("sweep");
    inbox_pass(&drain);
    assert_eq!(*admitted.lock().expect("admitted"), vec!["to-B".to_owned()]);
}

#[test]
fn given_a_newer_lease_while_opening_when_the_stale_response_arrives_then_only_the_stale_attachment_is_released()
 {
    let a = abandoned_opening(None);
    a.replace.store(true, Ordering::SeqCst);
    a.h.advance(1);
    a.carrier.sweep().expect("sweep");
    let rows = a.h.store.woken().list().expect("list");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].generation, 3);
    assert_eq!(rows[0].state, WokenSessionState::Opening);
    assert_eq!(rows[0].opened_at, None);
    assert_eq!(a.h.store.woken().wake_count("B").expect("count"), 0);
    assert_eq!(a.fake.frames("release_attachment").len(), 1);
    assert!(a.fake.frames("wake").is_empty());
    assert!(a.fake.frames("release_session").is_empty());
}

#[test]
fn given_a_transient_takeover_refusal_when_the_sweep_returns_then_the_gate_is_down_and_a_retry_is_scheduled()
 {
    let a = abandoned_opening(Some("host_stopping"));
    a.h.advance(1);
    a.carrier.sweep().expect("sweep");
    let rows = a.h.store.woken().list().expect("list");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, WokenSessionState::Requested);
    assert_eq!(rows[0].attempts, 1);
    assert_eq!(rows[0].next_attempt_at, Some(a.h.now() + 10_000));
}

#[test]
fn given_an_expired_opening_when_the_replacement_opens_then_it_activates_before_asking_the_engine_to_drain()
 {
    let a = abandoned_opening(None);
    a.h.advance(1);
    a.carrier.sweep().expect("sweep");
    let rows = a.h.store.woken().list().expect("list");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, WokenSessionState::Open);
    assert_eq!(rows[0].generation, 2);
    assert_eq!(rows[0].opened_at, Some(a.h.now()));
    assert_eq!(a.fake.frames("wake").len(), 1);
}

#[test]
fn given_a_held_session_when_a_takeover_opens_it_then_it_stays_held_without_a_wake() {
    let a = abandoned_opening(None);
    a.fake.set_snapshot(&a.path, stopped());
    a.h.advance(1);
    a.carrier.sweep().expect("sweep");
    let wait =
        a.h.store
            .session_wait()
            .read("B")
            .expect("read")
            .expect("a stored hold");
    assert_eq!(wait.wait, SessionWaitKind::Held);
    assert!(a.fake.frames("wake").is_empty());
}

// given_a_promised_follow_up_when_a_terminal_draft_outlasts_takeover_then_its_promised_turn_starts_once_after_the_draft_clears:
// not ported, the fork has no FakeSessionRuntime with a typed draft and turn seats (upstream gateway/testing/fake-runtime).
