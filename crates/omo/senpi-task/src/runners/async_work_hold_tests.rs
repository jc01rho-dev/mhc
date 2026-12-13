use super::*;

fn work(source: &str, count: u32) -> PendingAsyncWork {
    PendingAsyncWork {
        sources: vec![PendingAsyncWorkSource {
            source: source.to_string(),
            active_count: count,
            labels: vec![],
        }],
        children: 0,
    }
}

fn timing(interval_ms: u64, stale_limit_ms: u64, wake_grace_ms: u64) -> HoldTiming {
    HoldTiming {
        interval_ms,
        stale_limit_ms,
        wake_grace_ms,
        max_unreadable: 3,
    }
}

#[test]
fn given_a_drained_idle_session_when_the_wake_grace_passes_then_the_hold_ends_as_async_work_pending()
 {
    // Three ticks of grace: the first quiet read opens the window, three reads stay inside it, and the
    // fourth is exactly one grace after the window opened.
    let mut hold = AsyncWorkHold::new(timing(10, 1_000, 30), work("monitor", 1));
    assert_eq!(hold.confirm(None, Some(true)), HoldStep::Wait);
    assert_eq!(hold.confirm(None, Some(true)), HoldStep::Wait);
    assert_eq!(hold.confirm(None, Some(true)), HoldStep::Wait);
    assert!(matches!(
        hold.confirm(None, Some(true)),
        HoldStep::Fail(why) if why.contains("nothing woke the child")
    ));
}

#[test]
fn given_child_activity_when_the_session_was_quiet_then_the_wake_grace_restarts() {
    let mut hold = AsyncWorkHold::new(timing(10, 1_000, 20), work("monitor", 1));
    assert_eq!(hold.confirm(None, Some(true)), HoldStep::Wait);
    hold.activity();
    // The window reopens: two ticks of grace again, the failure comes one grace after the last open.
    assert_eq!(hold.confirm(None, Some(true)), HoldStep::Wait);
    assert_eq!(hold.confirm(None, Some(true)), HoldStep::Wait);
    assert!(matches!(hold.confirm(None, Some(true)), HoldStep::Fail(_)));
}

#[test]
fn given_work_that_never_progresses_when_the_stale_limit_passes_then_the_hold_fails() {
    let mut hold = AsyncWorkHold::new(timing(10, 30, 60_000), work("terminal", 1));
    assert_eq!(
        hold.confirm(Some(work("terminal", 1)), Some(false)),
        HoldStep::Wait
    );
    assert_eq!(
        hold.confirm(Some(work("terminal", 1)), Some(false)),
        HoldStep::Wait
    );
    assert!(matches!(
        hold.confirm(Some(work("terminal", 1)), Some(false)),
        HoldStep::Fail(why) if why.contains("none of it progressed")
    ));
}

#[test]
fn given_work_that_changes_when_it_is_confirmed_then_the_stale_bound_restarts() {
    let mut hold = AsyncWorkHold::new(timing(10, 20, 60_000), work("terminal", 2));
    assert_eq!(
        hold.confirm(Some(work("terminal", 2)), Some(false)),
        HoldStep::Wait
    );
    assert_eq!(
        hold.confirm(Some(work("terminal", 1)), Some(false)),
        HoldStep::Wait
    );
    assert_eq!(
        hold.confirm(Some(work("terminal", 1)), Some(false)),
        HoldStep::Wait
    );
    assert!(matches!(
        hold.confirm(Some(work("terminal", 1)), Some(false)),
        HoldStep::Fail(_)
    ));
}

#[test]
fn given_an_unreadable_session_when_it_stays_unreadable_then_the_hold_fails() {
    let mut hold = AsyncWorkHold::new(timing(10, 60_000, 60_000), work("terminal", 1));
    assert_eq!(hold.confirm(None, None), HoldStep::Wait);
    assert_eq!(hold.confirm(None, None), HoldStep::Wait);
    assert!(matches!(
        hold.confirm(None, None),
        HoldStep::Fail(why) if why.contains("could not be read")
    ));
}

#[test]
fn given_pending_work_when_it_is_named_then_the_outcome_says_what_the_child_left_behind() {
    let mut pending = work("eval", 2);
    pending.sources[0].labels = vec!["build".into(), "tests".into()];
    pending.children = 1;

    let outcome = async_work_pending_outcome(&pending, "none of it progressed for 1 min");

    let RunnerOutcome::Error { failure, .. } = outcome else {
        panic!("expected a failure");
    };
    assert_eq!(failure.kind, RunnerFailureKind::AsyncWorkPending);
    assert!(
        failure
            .message
            .contains("eval: 2 [build, tests]; child tasks: 1"),
        "{}",
        failure.message
    );
}
