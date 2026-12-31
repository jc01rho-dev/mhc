//! `waitFor({window})` resolves from the observer event, never from a listing.

use omo_computer_core::error::Reason;
use omo_computer_core::observation::SettleOutcome;
use omo_computer_core::results::WaitOutcome;
use serde_json::json;

use super::{params, Rig};

#[test]
fn wait_for_window_appeared_lists_only_for_the_consent_admission() {
    let call = json!({
        "target": "101",
        "predicate": {"window": {"state": "appeared", "title": "Save"}},
        "timeout": 1000
    });
    let mut rig = Rig::new(json!({
        "ax_notification_timeline": [{"t_ms": 300, "window": "102", "kind": "AXWindowCreated"}]
    }));
    let result = rig.session.wait_for(params(call.clone())).expect("waitFor");
    assert_eq!(result.outcome, WaitOutcome::Matched);
    // The one listing is the consent admission of the target before the call waits (the app key
    // of a window is only known from the listing); the wait itself lists nothing.
    assert_eq!(rig.listings(), 1, "no windows() listing in the wait");
    let mut withheld = Rig::new(json!({}));
    let result = withheld.session.wait_for(params(call)).expect("waitFor");
    assert_eq!(result.outcome, WaitOutcome::Timeout);
    assert!(withheld.clock.now_ms() >= 1_000 && withheld.listings() == 1);
}

/// Review M1 (#13370): the call's `timeout` bounds a `waitFor({settle})`, and the busy wait and
/// the quiet window share that one bound.
#[test]
fn wait_for_settle_is_bounded_by_the_call_timeout() {
    // A change every 100 ms never goes quiet: the wait ends at the call's 300 ms.
    let events: Vec<_> = (1..20)
        .map(|i| json!({"t_ms": 100 * i, "window": "101", "kind": "AXValueChanged"}))
        .collect();
    let mut rig = Rig::new(json!({ "ax_notification_timeline": events }));
    let result = rig
        .session
        .wait_for(params(
            json!({"target": "101", "predicate": {"settle": {}}, "timeout": 300}),
        ))
        .expect("waitFor");
    let settle = result.observation.settle.expect("the settle it ran");
    assert_eq!(
        (settle.outcome, settle.waited_ms),
        (SettleOutcome::Pending, 300),
        "never past the call's timeout"
    );
    // Busy until 800 ms, then never quiet: busy and quiet share the regime's 1,000 ms cap.
    let events: Vec<_> = (9..30)
        .map(|i| json!({"t_ms": 100 * i, "window": "101", "kind": "AXValueChanged"}))
        .collect();
    let mut rig = Rig::new(json!({
        "busy_timeline": [
            {"t_ms": 0, "window": "101", "busy": true, "indicator": "spinner"},
            {"t_ms": 800, "window": "101", "busy": false}
        ],
        "ax_notification_timeline": events
    }));
    let result = rig
        .session
        .wait_for(params(
            json!({"target": "101", "predicate": {"settle": {}}}),
        ))
        .expect("waitFor");
    let settle = result.observation.settle.expect("the settle it ran");
    assert_eq!(
        (settle.outcome, settle.waited_ms),
        (SettleOutcome::Pending, 1_000),
        "one cap for the busy wait and the quiet window together"
    );
}

/// Review L1 (#13370): a window-gone wait matches only its tracked window, and an event wait
/// only events on its target window; an unrelated destroyed element matches neither.
#[test]
fn window_gone_and_event_waits_ignore_an_unrelated_destroyed_element() {
    let gone = json!({
        "target": "101",
        "predicate": {"window": {"state": "gone", "title": "Save"}},
        "timeout": 1000
    });
    let property =
        json!({"target": "101", "predicate": {"event": {"kind": "property"}}, "timeout": 1000});
    let unrelated = json!({"ax_notification_timeline": [
        {"t_ms": 100, "window": "101", "kind": "AXUIElementDestroyed"},
        {"t_ms": 200, "window": "102", "kind": "AXValueChanged"}
    ]});
    let mut rig = Rig::new(unrelated.clone());
    let result = rig.session.wait_for(params(gone.clone())).expect("waitFor");
    assert_eq!(
        result.outcome,
        WaitOutcome::Timeout,
        "an element of 101 is not the Save window"
    );
    let mut rig = Rig::new(unrelated);
    let result = rig
        .session
        .wait_for(params(property.clone()))
        .expect("waitFor");
    assert_eq!(
        result.outcome,
        WaitOutcome::Timeout,
        "the change was on 102, not 101"
    );
    let related = json!({"ax_notification_timeline": [
        {"t_ms": 100, "window": "101", "kind": "AXUIElementDestroyed"},
        {"t_ms": 200, "window": "101", "kind": "AXValueChanged"},
        {"t_ms": 300, "window": "102", "kind": "AXUIElementDestroyed", "closes": true}
    ]});
    let mut rig = Rig::new(related.clone());
    let result = rig.session.wait_for(params(gone)).expect("waitFor");
    assert_eq!(result.outcome, WaitOutcome::Matched);
    // The tree read after the wait costs fake time, so the clock is read as a range.
    assert!(
        (300..1_000).contains(&rig.clock.now_ms()),
        "matched on the Save window's close at 300 ms, not before: {}",
        rig.clock.now_ms()
    );
    let mut rig = Rig::new(related);
    let result = rig.session.wait_for(params(property)).expect("waitFor");
    assert_eq!(result.outcome, WaitOutcome::Matched);
    assert!(
        (200..300).contains(&rig.clock.now_ms()),
        "matched on the change of 101 at 200 ms: {}",
        rig.clock.now_ms()
    );
}

/// Review L2 of #13370 (at c72fac7d86): a gone wait that names its window by title cannot know
/// which windows it tracks when the listing fails; it answers the listing's refusal instead of
/// waiting the whole timeout for nothing.
#[test]
fn a_gone_wait_whose_listing_fails_refuses_instead_of_timing_out() {
    let mut rig = Rig::new(json!({
        "fail_next": [{"method": "windows", "code": "Internal"}]
    }));
    let refused = rig
        .session
        .wait_for(params(json!({
            "target": "101",
            "predicate": {"window": {"state": "gone", "title": "Save"}},
            "timeout": 1000
        })))
        .expect_err("the failed listing is answered, not waited out");
    assert_eq!(
        refused.refusal.code,
        omo_computer_core::error::EngineCode::Internal
    );
    assert!(
        rig.clock.now_ms() < 1_000,
        "no wait ran: {}",
        rig.clock.now_ms()
    );
}

/// Review L1 of #13370 (at c72fac7d86, ruling R70bg): a gone event is a hint, never the answer.
/// A child destroyed in the tracked window does not end a gone wait; the window closing does; a
/// listing that fails answers its refusal. (The tracked window is the Save dialog 102, so the
/// observation of the target 101 that every waitFor returns can still be read.)
#[test]
fn a_gone_wait_is_confirmed_by_the_listing() {
    let gone = json!({
        "target": "101",
        "predicate": {"window": {"state": "gone", "title": "Save"}},
        "timeout": 1000
    });
    let mut child = Rig::new(json!({"ax_notification_timeline": [
        {"t_ms": 100, "window": "102", "kind": "AXUIElementDestroyed"}
    ]}));
    let result = child
        .session
        .wait_for(params(gone.clone()))
        .expect("waitFor");
    assert_eq!(
        result.outcome,
        WaitOutcome::Timeout,
        "a destroyed child is not the window closing"
    );
    let mut closed = Rig::new(json!({"ax_notification_timeline": [
        {"t_ms": 100, "window": "102", "kind": "AXUIElementDestroyed"},
        {"t_ms": 300, "window": "102", "kind": "AXUIElementDestroyed", "closes": true}
    ]}));
    let result = closed
        .session
        .wait_for(params(gone.clone()))
        .expect("waitFor");
    assert_eq!(result.outcome, WaitOutcome::Matched);
    assert!(
        (300..1_000).contains(&closed.clock.now_ms()),
        "matched at the close: {}",
        closed.clock.now_ms()
    );
    // The consent admission (the first listing) and the tracking read (the second) succeed; the
    // confirming read (the third) fails.
    let mut failing = Rig::new(json!({"ax_notification_timeline": [
        {"t_ms": 100, "window": "102", "kind": "AXUIElementDestroyed", "closes": true}
    ]}));
    failing.fail_listings_after(3);
    let refused = failing
        .session
        .wait_for(params(gone))
        .expect_err("a failed confirming read is answered");
    assert_eq!(
        refused.refusal.code,
        omo_computer_core::error::EngineCode::Internal
    );
}

/// Item 11 of the follow-up (ruling R70bi): when a wait matches because its target window is
/// gone, the reply is `matched` with an observation of nothing (no frame, no tree, 0 nodes, no
/// cuts, complete): the engine does not observe a window it just confirmed gone, and never
/// answers `WindowNotFound` for it.
#[test]
fn a_wait_that_matches_on_its_target_closing_answers_an_empty_observation() {
    let closes = json!({"ax_notification_timeline": [
        {"t_ms": 200, "window": "101", "kind": "AXUIElementDestroyed", "closes": true}
    ]});
    for predicate in [
        json!({"window": {"state": "gone"}}),
        json!({"event": {"kind": "window_closed"}}),
    ] {
        let mut rig = Rig::new(closes.clone());
        let result = rig
            .session
            .wait_for(params(
                json!({"target": "101", "predicate": predicate.clone(), "timeout": 1000}),
            ))
            .unwrap_or_else(|refused| panic!("{predicate}: matched, not {refused:?}"));
        assert_eq!(result.outcome, WaitOutcome::Matched, "{predicate}");
        let observed = &result.observation;
        assert_eq!(
            (
                observed.frame.is_none(),
                observed.tree.is_none(),
                observed.nodes_observed,
                observed.cuts.is_empty(),
                observed.complete
            ),
            (true, true, 0, true, true),
            "{predicate}: an observation of nothing"
        );
    }
}

/// Review L2 of #13391 (at c2a47beb10, ruling R70bw): an event `window_closed` wait is a hint
/// too. A destroyed child on the target, the window still listed, does not match; the close does.
#[test]
fn an_event_window_closed_wait_is_confirmed_by_the_listing() {
    let closed = json!({"target": "101", "predicate": {"event": {"kind": "window_closed"}}, "timeout": 1000});
    let mut child = Rig::new(json!({"ax_notification_timeline": [
        {"t_ms": 100, "window": "101", "kind": "AXUIElementDestroyed"}
    ]}));
    let result = child
        .session
        .wait_for(params(closed.clone()))
        .expect("waitFor");
    assert_eq!(
        result.outcome,
        WaitOutcome::Timeout,
        "a destroyed child is not the window closing"
    );
    let mut real = Rig::new(json!({"ax_notification_timeline": [
        {"t_ms": 100, "window": "101", "kind": "AXUIElementDestroyed"},
        {"t_ms": 300, "window": "101", "kind": "AXUIElementDestroyed", "closes": true}
    ]}));
    let result = real.session.wait_for(params(closed)).expect("waitFor");
    assert_eq!(result.outcome, WaitOutcome::Matched);
    assert!(
        (300..1_000).contains(&real.clock.now_ms()),
        "matched at the close: {}",
        real.clock.now_ms()
    );
}

/// Ruling R70ca: a failed confirming read answers THAT READ'S OWN refusal unchanged (code,
/// reason), never matched, never timeout, never re-mapped. A listing refused because its
/// permission was revoked arrives as `PermissionDenied{revoked}`.
#[test]
fn a_failed_confirming_read_answers_its_own_refusal_unchanged() {
    use omo_computer_core::backend::Refusal;
    use omo_computer_core::error::{EngineCode, Reason};
    let mut rig = Rig::new(json!({"ax_notification_timeline": [
        {"t_ms": 100, "window": "102", "kind": "AXUIElementDestroyed", "closes": true}
    ]}));
    let revoked = Refusal::new(EngineCode::PermissionDenied, Reason::Revoked);
    rig.refuse_listings_after(2, revoked.clone());
    let refused = rig
        .session
        .wait_for(params(json!({
            "target": "101",
            "predicate": {"window": {"state": "gone", "title": "Save"}},
            "timeout": 1000
        })))
        .expect_err("the refused confirming read is answered");
    assert_eq!(refused.refusal, revoked, "the listing's refusal, unchanged");
}

/// Review M (PR #304 re-review): a waitFor aimed at a window outside the consent scope is refused
/// at admission, before any settle or observation reads that window's tree.
#[test]
fn a_wait_for_a_window_outside_the_scope_is_refused_before_it_waits() {
    let mut rig = Rig::with_object(
        json!({
            "consent": { "scope": ["Mail"], "stopHotkey": null },
            "windows": [
                {"id": "101", "title": "Untitled - Notes", "app": "Notes", "pid": 4242, "x": 100, "y": 120, "width": 800, "height": 600, "focused": true, "elevated": null},
                {"id": "102", "title": "Save", "app": "Notes", "pid": 4242, "x": 300, "y": 300, "width": 300, "height": 200, "focused": false, "elevated": null},
                {"id": "201", "title": "Inbox", "app": "Mail", "pid": 4343, "x": 0, "y": 0, "width": 400, "height": 300, "focused": false, "elevated": null}
            ]
        }),
        true,
    );
    let refused = rig
        .session
        .wait_for(params(json!({
            "target": "101",
            "predicate": {"text": "Bold"},
            "timeout": 100
        })))
        .expect_err("the target app is not in the scope");
    assert_eq!(
        (refused.refusal.code.wire(), refused.refusal.reason),
        ("ControlRequired", Some(Reason::AppScope))
    );
    assert_eq!(
        rig.listings(),
        2,
        "the scope bind at open and the read admission; the wait never ran"
    );
}

/// A label that counts up is the same element: it is gone when it left, not at its first change.
#[test]
fn an_element_with_a_new_label_is_not_gone() {
    let loading = |title: &str| {
        json!({"role": "window", "title": "Untitled - Notes", "children": [{
            "role": "button", "native_role": "AXButton", "native_id": "progress", "title": title,
        }]})
    };
    let empty = || json!({"role": "window", "title": "Untitled - Notes", "children": []});
    let timeline = json!([
        {"t_ms": 1_100, "window": "101", "kind": "AXValueChanged"},
        {"t_ms": 1_200, "window": "101", "kind": "AXValueChanged"},
    ]);
    for (last, outcome) in [
        (loading("Loading 5%"), WaitOutcome::Timeout),
        (empty(), WaitOutcome::Matched),
    ] {
        let mut rig = Rig::new(json!({
            "ax": {"101": loading("Loading 3%"), "102": empty()},
            "ax_versions": {"101": [loading("Loading 4%"), last]},
            "ax_notification_timeline": timeline,
        }));
        let tree = rig
            .session
            .observe(params(json!({"target": "101"})))
            .expect("observe")
            .tree;
        let tree = tree.expect("tree");
        let line = tree
            .lines()
            .find(|line| line.contains("Loading"))
            .expect("line");
        let reference = line
            .split("[ref=")
            .nth(1)
            .and_then(|rest| rest.split(']').next())
            .expect("ref");
        let result = rig
            .session
            .wait_for(params(json!({
                "target": "101",
                "predicate": {"ref": reference, "state": "gone"},
                "timeout": 5000
            })))
            .expect("waitFor");
        assert_eq!(result.outcome, outcome);
    }
}

/// A lookalike that took the element's number is not the element the wait follows.
#[test]
fn a_wait_never_moves_to_a_lookalike() {
    let button = |title: &str, object: Option<u64>, native_id: Option<&str>| {
        let mut node = json!({"role": "button", "native_role": "AXButton", "title": title});
        if let Some(object) = object {
            node["object"] = json!(object);
        }
        if let Some(id) = native_id {
            node["native_id"] = json!(id);
        }
        node
    };
    let window = |children: Vec<serde_json::Value>| json!({"role": "window", "title": "Untitled - Notes", "children": children});
    let cases = [
        (
            "a twin",
            window(vec![button("Loading 3%", None, Some("progress"))]),
            window(vec![
                button("Loading 4%", None, Some("progress")),
                button("Loading 5%", None, Some("progress")),
            ]),
            WaitOutcome::Matched,
        ),
        (
            "another native object",
            window(vec![button("Loading 3%", Some(10), Some("progress"))]),
            window(vec![button("Loading 4%", Some(11), Some("progress"))]),
            WaitOutcome::Matched,
        ),
        (
            // No object, native id or label difference: the evidence tuple re-identifies it as
            // the same element, so a gone wait keeps waiting instead of calling it gone.
            "an element re-identified by evidence is the element",
            window(vec![button("Delete", None, None)]),
            window(vec![button("Delete", None, None)]),
            WaitOutcome::Timeout,
        ),
        (
            "the same native object with a new label",
            window(vec![button("Loading 3%", Some(10), Some("progress"))]),
            window(vec![button("Loading 4%", Some(10), Some("progress"))]),
            WaitOutcome::Timeout,
        ),
    ];
    for (why, first, next, outcome) in cases {
        let mut rig = Rig::new(json!({
            "ax": {"101": first, "102": window(Vec::new())},
            "ax_versions": {"101": [next]},
        }));
        let tree = rig
            .session
            .observe(params(json!({"target": "101"})))
            .expect("observe")
            .tree
            .expect("tree");
        let reference = tree
            .lines()
            .find(|line| line.contains("Loading") || line.contains("Delete"))
            .and_then(|line| line.split("[ref=").nth(1))
            .and_then(|rest| rest.split(']').next())
            .expect("ref");
        let result = rig
            .session
            .wait_for(params(json!({
                "target": "101",
                "predicate": {"ref": reference, "state": "gone"},
                "timeout": 1000
            })))
            .expect("waitFor");
        assert_eq!(result.outcome, outcome, "{why}");
    }
}

/// A different-role element that took the element's number is a lookalike, not the element the
/// wait follows: a visible/enabled wait must not match it, while a gone wait sees the element
/// itself leave.
#[test]
fn a_different_role_element_that_took_the_number_is_not_the_element() {
    let node = |role: &str, title: &str| {
        json!({
            "role": role,
            "native_role": "AXButton",
            "title": title,
            "object": 10,
        })
    };
    let window = |child: serde_json::Value| json!({"role": "window", "title": "Untitled - Notes", "children": [child]});
    let cases = [
        (
            "a different role took the number",
            "text",
            "enabled",
            WaitOutcome::Timeout,
        ),
        (
            "the same role with a new label",
            "button",
            "enabled",
            WaitOutcome::Matched,
        ),
        (
            "a different role took the number (gone)",
            "text",
            "gone",
            WaitOutcome::Matched,
        ),
    ];
    for (why, role, state, outcome) in cases {
        let mut rig = Rig::new(json!({
            "ax": {
                "101": window(node("button", "Loading 3%")),
                "102": json!({"role": "window", "title": "Untitled - Notes", "children": []}),
            },
            "ax_versions": {"101": [window(node(role, "Loading 4%"))]},
        }));
        let tree = rig
            .session
            .observe(params(json!({"target": "101"})))
            .expect("observe")
            .tree
            .expect("tree");
        let reference = tree
            .lines()
            .find(|line| line.contains("Loading"))
            .and_then(|line| line.split("[ref=").nth(1))
            .and_then(|rest| rest.split(']').next())
            .expect("ref");
        let result = rig
            .session
            .wait_for(params(json!({
                "target": "101",
                "predicate": {"ref": reference, "state": state},
                "timeout": 1000
            })))
            .expect("waitFor");
        assert_eq!(result.outcome, outcome, "{why}");
    }
}

/// The same native object that moved among its siblings and changed its label is still the
/// element: a gone wait must not report it gone.
#[test]
fn a_same_object_that_moved_and_relabelled_is_not_gone() {
    let button = |title: &str, object: Option<u64>| {
        let mut node = json!({
            "role": "button",
            "native_role": "AXButton",
            "native_id": "progress",
            "title": title,
        });
        if let Some(object) = object {
            node["object"] = json!(object);
        }
        node
    };
    let window = |children: Vec<serde_json::Value>| json!({"role": "window", "title": "Untitled - Notes", "children": children});
    let mut rig = Rig::new(json!({
        "ax": {
            "101": window(vec![button("Loading 3%", Some(10))]),
            "102": window(Vec::new()),
        },
        "ax_versions": {"101": [window(vec![
            button("Inserted", None),
            button("Loading 4%", Some(10)),
        ])]},
    }));
    let tree = rig
        .session
        .observe(params(json!({"target": "101"})))
        .expect("observe")
        .tree
        .expect("tree");
    let reference = tree
        .lines()
        .find(|line| line.contains("Loading"))
        .and_then(|line| line.split("[ref=").nth(1))
        .and_then(|rest| rest.split(']').next())
        .expect("ref");
    let result = rig
        .session
        .wait_for(params(json!({
            "target": "101",
            "predicate": {"ref": reference, "state": "gone"},
            "timeout": 1000
        })))
        .expect("waitFor");
    assert_eq!(
        result.outcome,
        WaitOutcome::Timeout,
        "the same native object stayed in the tree"
    );
}

/// A partial observation cannot prove an element gone: a cut read is not a vanished element.
#[test]
fn a_gone_wait_is_not_matched_by_an_incomplete_observation() {
    let target = json!({
        "role": "window",
        "title": "Untitled - Notes",
        "children": [{"role": "button", "title": "Target"}],
    });
    let filler: Vec<_> = (0..2_100)
        .map(|i| json!({"role": "button", "title": format!("F{i}")}))
        .collect();
    let dense = json!({"role": "window", "title": "Untitled - Notes", "children": filler});
    let mut rig = Rig::new(json!({
        "ax": {
            "101": target,
            "102": json!({"role": "window", "title": "Untitled - Notes", "children": []}),
        },
        "ax_versions": {"101": [dense]},
    }));
    let tree = rig
        .session
        .observe(params(json!({"target": "101"})))
        .expect("observe")
        .tree
        .expect("tree");
    let reference = tree
        .lines()
        .find(|line| line.contains("Target"))
        .and_then(|line| line.split("[ref=").nth(1))
        .and_then(|rest| rest.split(']').next())
        .expect("ref");
    let result = rig
        .session
        .wait_for(params(json!({
            "target": "101",
            "predicate": {"ref": reference, "state": "gone"},
            "timeout": 1000
        })))
        .expect("waitFor");
    assert_eq!(
        result.outcome,
        WaitOutcome::Timeout,
        "an incomplete observation cannot prove the element gone"
    );
}

/// An ambiguous reference is waited out, not refused; a refusal other than timeout or
/// ambiguity is answered as the refusal it is.
#[test]
fn an_ambiguous_ref_keeps_waiting_and_other_refusals_are_answered() {
    let send = || json!({"role": "button", "native_role": "AXButton", "title": "Send"});
    let window = |children: Vec<serde_json::Value>| json!({"role": "window", "title": "Untitled - Notes", "children": children});
    let mut ambiguous = Rig::new(json!({
        "ax": {
            "101": window(vec![send()]),
            "102": window(Vec::new()),
        },
        "ax_versions": {"101": [window(vec![send(), send()])]},
    }));
    let tree = ambiguous
        .session
        .observe(params(json!({"target": "101"})))
        .expect("observe")
        .tree
        .expect("tree");
    let reference = tree
        .lines()
        .find(|line| line.contains("Send"))
        .and_then(|line| line.split("[ref=").nth(1))
        .and_then(|rest| rest.split(']').next())
        .expect("ref");
    let result = ambiguous
        .session
        .wait_for(params(json!({
            "target": "101",
            "predicate": {"ref": reference, "state": "gone"},
            "timeout": 1000
        })))
        .expect("an ambiguous ref is waited out, not refused");
    assert_eq!(result.outcome, WaitOutcome::Timeout);

    let ok = || json!({"role": "button", "native_role": "AXButton", "title": "OK"});
    let mut refused = Rig::new(json!({
        "ax": {
            "101": window(vec![ok(), ok()]),
            "102": window(Vec::new()),
        },
        "ax_versions": {"101": [window(vec![send()])]},
    }));
    let tree = refused
        .session
        .observe(params(json!({"target": "101"})))
        .expect("observe")
        .tree
        .expect("tree");
    let reference = tree
        .lines()
        .find(|line| line.contains("OK"))
        .and_then(|line| line.split("[ref=").nth(1))
        .and_then(|rest| rest.split(']').next())
        .expect("ref");
    let refused = refused
        .session
        .wait_for(params(json!({
            "target": "101",
            "predicate": {"ref": reference, "state": "gone"},
            "timeout": 1000
        })))
        .expect_err("a non-timeout refusal is answered");
    assert_eq!(
        (refused.refusal.code, refused.refusal.reason),
        (
            omo_computer_core::error::EngineCode::StaleRef,
            Some(Reason::NotUniqueAtCapture)
        )
    );
}

/// The wait ends at its deadline while observer events keep coming.
#[test]
fn a_wait_ends_at_its_deadline_while_events_keep_coming() {
    for predicate in [
        json!({"text": "never"}),
        json!({"window": {"state": "appeared", "title": "never"}}),
    ] {
        let mut rig = Rig::new(json!({}));
        rig.flood();
        let result = rig
            .session
            .wait_for(params(
                json!({"target": "101", "predicate": predicate, "timeout": 1_000}),
            ))
            .expect("waitFor");
        assert_eq!(result.outcome, WaitOutcome::Timeout, "{predicate}");
    }
}
