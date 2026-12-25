//! A backend that shows presence but samples no foreground (`Backend::foreground` is `None` by
//! default): the lease is still taken and ended, and no report claims an origin nobody sampled.

use omo_computer_core::backend::Backend;
use omo_computer_core::methods::Method;
use omo_computer_core::params::Point;
use omo_computer_core::report::{FocusRestoration, Route};
use serde_json::{json, Value};

use super::{click, params, wire, Probe, Run, SCENARIO};
use crate::consent::EvalRequest;
use crate::Session;

fn scenario() -> Value {
    serde_json::from_str(SCENARIO).expect("scenario")
}

/// An object-mode session under a grant over the fake without its foreground surface.
fn untracked(run: &Run, scenario: &Value) -> Session {
    let fake = run.fake_of(&scenario.to_string(), super::Persona::host());
    let backend = Probe::new(
        fake,
        Box::new(|inner, input, route| inner.post_input(input, route)),
    );
    let mut session = Session::for_roots(Box::new(backend), &run.roots());
    session
        .open(params(json!({"reportMode":"object"})))
        .expect("open");
    session.stop_path_start(params(json!({})));
    session
        .capture_frame("101", true, None)
        .expect("a frame of window 101");
    session.control_grant(params(json!({"reason":"approved"})));
    session
}

/// What the next background report says about the focus and the Space.
fn restorations(
    session: &mut Session,
    call_id: &str,
) -> (Option<FocusRestoration>, Option<FocusRestoration>) {
    let reply = session.click(click(call_id)).expect("background click");
    let report = reply.0.expect("report");
    (report.focus_restoration(), report.space_restoration())
}

#[test]
fn foreground_input_runs_under_a_lease_that_tracks_no_origin() {
    let run = Run::new();
    let mut session = untracked(&run, &scenario());
    session.control_acquire().expect("lease");
    assert!(session.holds_lease());
    let typed = session
        .type_text(params(json!({"target":"desktop","text":"hi"})))
        .expect("desktop input");
    let clicked = session
        .click(params(
            json!({"target":"101","x":10,"y":10,"delivery":"foreground"}),
        ))
        .expect("the window in front");
    let hovered = session
        .move_pointer(params(json!({"target":"101","x":10,"y":20})))
        .expect("escalated hover");
    for reply in [typed, clicked, hovered] {
        assert_eq!(reply.0.expect("report").route(), Route::ForegroundHid);
    }
    session.control_release();
    let lines = run.sink.lines();
    assert_eq!(lines.first().map(String::as_str), Some("presence show"));
    assert_eq!(lines.last().map(String::as_str), Some("presence hide"));
    assert_eq!(restorations(&mut session, "after-release"), (None, None));
    session.control_acquire().expect("lease again");
    session.display_release();
    assert_eq!(
        restorations(&mut session, "after-user-end"),
        (Some(FocusRestoration::UserMovedOn), None),
        "an end under the user is still reported"
    );
}

#[test]
fn a_window_behind_another_is_refused_where_nothing_can_activate_it() {
    let run = Run::new();
    let mut scenario = scenario();
    let mut front = scenario["windows"][0].clone();
    front["id"] = json!("202");
    scenario["windows"][0]["focused"] = json!(false);
    scenario["windows"]
        .as_array_mut()
        .expect("windows")
        .push(front);
    let mut session = untracked(&run, &scenario);
    let refused = session
        .click(params(
            json!({"target":"101","x":10,"y":10,"delivery":"foreground"}),
        ))
        .expect_err("the input would land in window 202");
    assert_eq!(wire(&refused), ("SpaceUnsupported", None));
    assert!(!session.holds_lease());
    assert_eq!(run.sink.lines(), ["presence show", "presence hide"]);
}

#[test]
fn acquire_without_a_presence_surface_still_names_presence() {
    let run = Run::new();
    let mut scenario = scenario();
    scenario["presence_surface"] = json!(false);
    let mut session = untracked(&run, &scenario);
    let refused = session.control_acquire().expect_err("no presence surface");
    assert_eq!(
        wire(&refused),
        ("ControlRequired", Some("no_presence_surface"))
    );
    assert!(!session.holds_lease());
    assert!(run.sink.is_empty(), "{:?}", run.sink.lines());
}

#[test]
fn an_eval_click_is_admitted_under_a_lease_that_tracks_no_origin() {
    let run = Run::new();
    let mut session = untracked(&run, &scenario());
    let mut admission = session
        .admit_eval(&EvalRequest {
            method: Method::Click,
            target: Some("101".to_owned()),
            points: vec![Point { x: 110.0, y: 130.0 }],
            mutation: true,
            action_seq: 1,
        })
        .expect("admitted");
    assert!(admission.took_lease());
    assert!(session.holds_lease());
    session.relinquish_eval(&mut admission);
    assert!(!session.holds_lease());
}
