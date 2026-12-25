//! The fixed gate order answers before a route refusal: a stop latch, the lock, the target, the
//! input permission and consent outrank the Route gate even where no background route serves.

use omo_computer_core::backend::PermissionProbe;
use omo_computer_core::results::PermissionState;
use serde_json::{json, Value};

use super::{params, wire, Probe, Refused, Run, SCENARIO};
use crate::Session;

/// A session over `probe`, opened in object mode with the stop path armed and a frame of 101.
fn session(run: &Run, probe: Probe) -> Session {
    let mut session = Session::for_roots(Box::new(probe), &run.roots());
    session
        .open(params(json!({"reportMode":"object"})))
        .expect("open");
    session.stop_path_start(params(json!({})));
    session.capture_frame("101", true, None).expect("frame");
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
    let mut session = session(&run, passthrough(&run, &scenario()));
    session
        .guard
        .stop(Some("hotkey"), &mut omo_computer_safety::NoHolds);
    let refused = hover(&mut session);
    assert_eq!(wire(&refused), ("Suspended", None));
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
    let mut session = session(&run, passthrough(&run, &locked));
    let refused = hover(&mut session);
    assert_eq!(wire(&refused), ("ScreenLocked", Some("screen_locked")));
    assert_eq!(next_call(&refused), None);
    assert!(run.sink.is_empty(), "{:?}", run.sink.lines());
    let lines = run.audit_lines();
    let last = lines.last().expect("an audit line");
    assert_eq!(last["gate"]["stage"], json!("Lock"), "{last}");
}

#[test]
fn a_sleeping_display_refuses_hover_before_its_route_does() {
    let run = Run::new();
    let mut asleep = scenario();
    asleep["session_timeline"] = json!([{"t_ms":0,"display_asleep":true}]);
    let mut session = session(&run, passthrough(&run, &asleep));
    let refused = hover(&mut session);
    assert_eq!(wire(&refused), ("ControlRequired", Some("display_asleep")));
    assert_eq!(next_call(&refused), None);
    assert!(run.sink.is_empty(), "{:?}", run.sink.lines());
}

#[test]
fn the_engines_own_window_and_a_denied_app_refuse_hover_first() {
    let run = Run::new();
    let mut own = scenario();
    own["self_set"] = json!([4242]);
    let mut session = session(&run, passthrough(&run, &own));
    let refused = hover(&mut session);
    assert_eq!(wire(&refused), ("ProtectedProcess", None));
    assert_eq!(next_call(&refused), None);

    let run = Run::new();
    let mut denied = scenario();
    denied["consent"] = json!({"stopHotkey": null, "apps": {"deny": ["Notes"]}});
    let mut session = session(&run, passthrough(&run, &denied));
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
    let mut session = session(&run, probe);
    let refused = hover(&mut session);
    assert_eq!(wire(&refused), ("PermissionDenied", None));
    assert_eq!(next_call(&refused), None);
    assert!(run.sink.is_empty(), "{:?}", run.sink.lines());
}

#[test]
fn a_failed_window_listing_is_answered_not_masked_as_an_unknown_target() {
    let run = Run::new();
    let mut failing = scenario();
    failing["fail_next"] = json!([
        {"method": "windows", "code": "Internal", "reason": "windows_unsupported"}
    ]);
    let mut session = session(&run, passthrough(&run, &failing));
    let refused = hover(&mut session);
    assert_eq!(wire(&refused), ("Internal", Some("windows_unsupported")));
    assert_eq!(next_call(&refused), None);
    assert!(run.sink.is_empty(), "{:?}", run.sink.lines());

    let run = Run::new();
    let mut failing = scenario();
    failing["fail_next"] = json!([
        {"method": "windows", "code": "Internal", "reason": "windows_unsupported"}
    ]);
    let mut session = session(&run, passthrough(&run, &failing));
    session
        .guard
        .stop(Some("hotkey"), &mut omo_computer_safety::NoHolds);
    assert_eq!(wire(&hover(&mut session)).0, "Suspended");
    assert!(run.sink.is_empty(), "{:?}", run.sink.lines());
}

#[test]
fn an_unservable_route_with_nothing_earlier_to_refuse_still_names_control_acquire() {
    let run = Run::new();
    let mut session = session(&run, passthrough(&run, &scenario()));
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
    let answer = session
        .move_pointer(params(json!({"target":"101","x":10,"y":10})))
        .expect("hover under a grant");
    assert_eq!(
        serde_json::to_value(answer).expect("report")["route"],
        "foreground_hid"
    );
}
