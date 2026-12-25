//! The fixed gate order answers before a route refusal: a stop latch, the lock, the target, the
//! input permission and consent outrank the Route gate even where no background route serves.

use std::sync::atomic::Ordering;

use omo_computer_core::backend::{Backend, InputEvent, PermissionProbe, WindowFilter};
use omo_computer_core::methods::Method;
use omo_computer_core::params::Point;
use omo_computer_core::requests::CallAuthority;
use omo_computer_core::results::PermissionState;
use omo_computer_safety::{Call, TargetRef, VerbKind};
use serde_json::{json, Value};

use super::{params, wire, Probe, Refused, Run, SCENARIO};
use crate::mutate::{route_for, Mutation};
use crate::Session;

/// A session over `backend`, opened in object mode with the stop path armed.
fn armed(run: &Run, backend: Box<dyn Backend>) -> Session {
    let mut session = Session::for_roots(backend, &run.roots());
    session
        .open(params(json!({"reportMode":"object"})))
        .expect("open");
    session.stop_path_start(params(json!({})));
    session
}

fn passthrough(run: &Run, scenario: &Value) -> Probe {
    Probe::new(
        run.fake_of(&scenario.to_string(), super::Persona::host()),
        Box::new(|inner, input, route| inner.post_input(input, route)),
    )
}

fn scenario() -> Value {
    serde_json::from_str(SCENARIO).expect("scenario")
}

fn hover(session: &mut Session) -> Refused {
    session
        .move_pointer(params(json!({"target":"101","x":10,"y":10})))
        .expect_err("no background route serves a hover")
}

/// A hover whose first window listing is the route selection's: no frame lookup runs before it.
fn hover_unframed(session: &mut Session) -> Refused {
    let point = Point { x: 10.0, y: 10.0 };
    let call = Call {
        verb: VerbKind::Pointer,
        target: TargetRef::read(Some("101")),
        points: vec![point],
        chord: None,
        force: false,
    };
    session
        .mutate(Mutation::exec(
            Method::Move,
            call,
            vec![InputEvent::PointerMove(point)],
            route_for(Some("101"), None),
            None,
            &CallAuthority::default(),
        ))
        .expect_err("no background route serves a hover")
}

fn next_call(refused: &Refused) -> Option<String> {
    refused
        .detail
        .as_deref()?
        .get("nextCall")?
        .as_str()
        .map(str::to_owned)
}

#[test]
fn a_stopped_session_refuses_hover_before_its_route_does() {
    let run = Run::new();
    let mut session = armed(&run, Box::new(passthrough(&run, &scenario())));
    // A posted stop latches `api`: only the physical listener latches `hotkey`.
    session
        .guard
        .stop(Some("api"), &mut omo_computer_safety::NoHolds);
    let refused = hover(&mut session);
    assert_eq!(wire(&refused), ("Suspended", Some("api")));
    assert_eq!(next_call(&refused), None);
    assert!(run.sink.is_empty(), "{:?}", run.sink.lines());
    let lines = run.audit_lines();
    let last = lines.last().expect("an audit line for the refused call");
    assert_eq!(last["gate"]["stage"], json!("Latch"), "{last}");
    assert_eq!(last["gate"]["code"], json!("Suspended"), "{last}");
}

#[test]
fn a_locked_screen_refuses_hover_before_its_route_does() {
    let run = Run::new();
    let mut locked = scenario();
    locked["session_timeline"] = json!([{"t_ms":0,"screen_locked":true}]);
    let mut session = armed(&run, Box::new(passthrough(&run, &locked)));
    let refused = hover(&mut session);
    assert_eq!(wire(&refused), ("ScreenLocked", Some("screen_locked")));
    assert_eq!(next_call(&refused), None);
    assert!(run.sink.is_empty(), "{:?}", run.sink.lines());
    let lines = run.audit_lines();
    let last = lines.last().expect("an audit line");
    assert_eq!(last["gate"]["stage"], json!("Lock"), "{last}");
}

#[test]
fn a_sleeping_display_answers_before_the_control_hint() {
    let run = Run::new();
    let mut asleep = scenario();
    asleep["session_timeline"] = json!([{"t_ms":0,"display_asleep":true}]);
    let mut session = armed(&run, Box::new(passthrough(&run, &asleep)));
    let refused = hover(&mut session);
    assert_eq!(wire(&refused), ("ControlRequired", Some("display_asleep")));
    assert_eq!(next_call(&refused), None);
    // A refused call stops the cell; the gates answer again in a new one.
    session.reset_cell();
    let pinned = session
        .move_pointer(params(
            json!({"target":"101","x":10,"y":10,"delivery":"background"}),
        ))
        .expect_err("a pinned hover never takes the foreground");
    assert_eq!(wire(&pinned), ("BackgroundUnavailable", Some("pointer_hw")));
    assert_eq!(next_call(&pinned), None);
    assert!(run.sink.is_empty(), "{:?}", run.sink.lines());
}

#[test]
fn the_engines_own_window_and_a_denied_app_refuse_hover_first() {
    let run = Run::new();
    let mut own = scenario();
    own["self_set"] = json!([4242]);
    // The fake itself: the probe wrapper does not forward the scripted self chain.
    let fake = run.fake_of(&own.to_string(), super::Persona::host());
    let mut session = armed(&run, Box::new(fake));
    let refused = hover(&mut session);
    assert_eq!(wire(&refused), ("ProtectedProcess", Some("self_target")));
    assert_eq!(next_call(&refused), None);

    let run = Run::new();
    let mut denied = scenario();
    denied["consent"] = json!({"stopHotkey": null, "apps": {"deny": ["Notes"]}});
    let mut session = armed(&run, Box::new(passthrough(&run, &denied)));
    let refused = hover(&mut session);
    assert_eq!(wire(&refused), ("ControlRequired", Some("denied_app")));
    assert_eq!(
        refused
            .detail
            .as_deref()
            .and_then(|detail| detail.get("app")),
        Some(&json!("Notes"))
    );
    assert_eq!(next_call(&refused), None);
    assert!(run.sink.is_empty(), "{:?}", run.sink.lines());
}

#[test]
fn a_denied_input_permission_refuses_hover_first() {
    let run = Run::new();
    let probe = passthrough(&run, &scenario()).input_permission(PermissionProbe {
        capture: PermissionState::Granted,
        input: PermissionState::Denied,
        accessibility: PermissionState::Granted,
    });
    let mut session = armed(&run, Box::new(probe));
    let refused = hover(&mut session);
    assert_eq!(wire(&refused), ("PermissionDenied", None));
    assert_eq!(next_call(&refused), None);
    assert!(run.sink.is_empty(), "{:?}", run.sink.lines());
}

#[test]
fn a_failed_window_listing_is_answered_not_masked_as_an_unknown_target() {
    let run = Run::new();
    let probe = passthrough(&run, &scenario());
    let failing = probe.fail_listing.clone();
    let mut session = armed(&run, Box::new(probe));
    failing.store(true, Ordering::SeqCst);
    let refused = hover_unframed(&mut session);
    assert_eq!(wire(&refused), ("Internal", Some("windows_unsupported")));
    assert_eq!(next_call(&refused), None);

    session.reset_cell();
    session
        .guard
        .stop(Some("hotkey"), &mut omo_computer_safety::NoHolds);
    failing.store(true, Ordering::SeqCst);
    assert_eq!(wire(&hover_unframed(&mut session)).0, "Suspended");
    assert!(run.sink.is_empty(), "{:?}", run.sink.lines());
}

#[test]
fn an_exited_window_stays_window_not_found_over_the_target_gate() {
    let run = Run::new();
    let mut exiting = scenario();
    exiting["target_exit"] = json!([{"after_call":"windows","window":"101","exit_code":0}]);
    let mut backend = passthrough(&run, &exiting);
    assert!(
        backend.windows(&WindowFilter::default()).is_ok(),
        "the read that fires the exit"
    );
    let mut session = armed(&run, Box::new(backend));
    let refused = hover(&mut session);
    assert_eq!(wire(&refused), ("WindowNotFound", None));
    assert_eq!(next_call(&refused), None);
    assert!(run.sink.is_empty(), "{:?}", run.sink.lines());
}

#[test]
fn an_unservable_route_with_nothing_earlier_to_refuse_still_names_control_acquire() {
    let run = Run::new();
    let mut session = armed(&run, Box::new(passthrough(&run, &scenario())));
    session
        .capture_frame("101", true, None)
        .expect("a frame of window 101");
    let refused = hover(&mut session);
    assert_eq!(
        wire(&refused),
        ("BackgroundUnavailable", Some("pointer_hw"))
    );
    assert_eq!(
        next_call(&refused).as_deref(),
        Some("computer.control.acquire({ reason })")
    );
    session.control_grant(params(json!({"reason":"approved"})));
    assert_eq!(
        wire(&hover(&mut session)),
        ("ControlRequired", Some("needs_observe")),
        "the grant does not reopen a stopped cell"
    );
    session.reset_cell();
    let answer = session
        .move_pointer(params(json!({"target":"101","x":10,"y":10})))
        .expect("hover under a grant");
    assert_eq!(
        serde_json::to_value(answer).expect("report")["route"],
        "foreground_hid"
    );
}
