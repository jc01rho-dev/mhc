use std::cell::RefCell;

use super::*;
use crate::sync::engine::error::EngineError;
use crate::sync::engine::ports::{Cancel, Clock};
use crate::sync::engine::test_device::{NoStore, device};

/// A clock whose timers fire only when the test releases them, each with the delay it was armed
/// with: deterministic, no sleeps.
/// One armed timer: its callback until it fires or is cancelled.
type ArmedSlot = std::rc::Rc<RefCell<Option<Box<dyn FnOnce()>>>>;

#[derive(Default)]
struct ReleasingClock {
    armed: RefCell<Vec<(u64, ArmedSlot)>>,
}

impl Clock for ReleasingClock {
    fn now(&self) -> i64 {
        0
    }
    fn after(&self, ms: u64, f: Box<dyn FnOnce()>) -> Cancel {
        let slot = std::rc::Rc::new(RefCell::new(Some(f)));
        self.armed.borrow_mut().push((ms, slot.clone()));
        Box::new(move || {
            slot.borrow_mut().take();
        })
    }
}

impl ReleasingClock {
    fn delays(&self) -> Vec<u64> {
        self.armed.borrow().iter().map(|(ms, _)| *ms).collect()
    }
    /// Fires the oldest armed timer, if it is still armed.
    fn release_first(&self) -> bool {
        let slot = self.armed.borrow().first().map(|(_, slot)| slot.clone());
        match slot.and_then(|slot| slot.borrow_mut().take()) {
            Some(f) => {
                f();
                true
            }
            None => false,
        }
    }
    /// Fires the newest armed timer, if it is still armed.
    fn release_last(&self) -> bool {
        let slot = self.armed.borrow().last().map(|(_, slot)| slot.clone());
        let fired = slot.and_then(|slot| slot.borrow_mut().take());
        match fired {
            Some(f) => {
                f();
                true
            }
            None => false,
        }
    }
}

/// An engine on a fresh device, with the given clock in place of the manual one. The returned
/// directory keeps the engine's repository alive, and the store lets a test refuse its loads.
fn engine_with_clock(
    clock: std::rc::Rc<ReleasingClock>,
) -> Result<(SyncEngine, tempfile::TempDir, std::rc::Rc<NoStore>), Box<dyn std::error::Error>> {
    let crate::sync::engine::test_device::Device {
        _dir: dir,
        deps,
        store,
        ..
    } = device(0, 64)?;
    let deps = EngineDeps { clock, ..deps };
    Ok((SyncEngine::new(deps), dir, store))
}

#[test]
fn a_local_commit_runs_a_cycle_after_the_300_ms_debounce_and_a_second_one_rearms_it()
-> Result<(), Box<dyn std::error::Error>> {
    let clock = std::rc::Rc::new(ReleasingClock::default());
    let (engine, _dir, _store) = engine_with_clock(clock.clone())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, async {
        engine.notify_local_commit();
        assert_eq!(clock.delays(), vec![LOCAL_DEBOUNCE_MS]);
        // A second commit inside the window cancels the first timer and arms a fresh one, so the
        // first one can no longer fire.
        engine.notify_local_commit();
        assert_eq!(clock.delays(), vec![LOCAL_DEBOUNCE_MS, LOCAL_DEBOUNCE_MS]);
        assert!(!clock.release_first(), "the superseded timer was cancelled");
        assert!(clock.release_last());
        // The fired debounce requests a cycle on the local set; the report is that cycle's.
        let report = tokio::time::timeout(std::time::Duration::from_secs(10), engine.next_cycle())
            .await
            .map_err(|_| EngineError::Other("the debounce never requested a cycle".into()))??;
        assert!(!report.waiting);
        assert_eq!(engine.cycles_run(), 1);
        Ok::<_, EngineError>(())
    })?;
    Ok(())
}

#[test]
fn a_floored_device_runs_no_cycle_until_the_paced_recheck() -> Result<(), Box<dyn std::error::Error>>
{
    let clock = std::rc::Rc::new(ReleasingClock::default());
    let (engine, _dir, store) = engine_with_clock(clock.clone())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, async {
        // The service's client floor (HTTP 426) refuses the cycle.
        store.load_failures.set(1);
        assert!(engine.run_cycle().await.is_err());
        assert_eq!(engine.cycles_run(), 0);
        // The next trigger is the paced recheck, not a cycle on every edit.
        assert_eq!(clock.delays(), vec![CLIENT_UPDATE_RECHECK_MS]);
        engine.notify_local_commit();
        assert!(clock.release_last(), "the debounce fires");
        assert_eq!(engine.cycles_run(), 0, "a floored device starts no cycle");
        // The recheck runs one cycle, which succeeds now that the floor is gone.
        assert!(clock.release_first(), "the recheck fires");
        let report = tokio::time::timeout(std::time::Duration::from_secs(10), engine.next_cycle())
            .await
            .map_err(|_| EngineError::Other("the recheck never requested a cycle".into()))??;
        assert!(!report.waiting);
        assert_eq!(engine.cycles_run(), 1);
        Ok::<_, EngineError>(())
    })?;
    Ok(())
}

#[test]
fn a_refused_stream_says_why_and_that_the_poll_stands_in() {
    // When the update stream is refused, sync keeps checking instead of going quiet, and the
    // reason is logged (#14493).
    assert_eq!(
        stream_line(false, Some("HTTP 429")),
        format!("down (HTTP 429), polling every {} s", POLL_MS / 1000)
    );
    assert_eq!(
        stream_line(false, None),
        format!("down (dropped), polling every {} s", POLL_MS / 1000)
    );
    assert_eq!(stream_line(true, None), "connected");
}

#[test]
fn with_the_stream_up_and_nothing_announced_past_the_applied_cursor_a_cycle_skips_the_pull() {
    // The stream is up, the store is loaded, nothing is journaled and the announced head is not
    // past what this device applied: the push goes out without the pull before it (#14476).
    assert!(!should_pull(true, true, false, 4, 4));
    // A head announced past the applied cursor is pulled.
    assert!(should_pull(true, true, false, 5, 4));
    // A first cycle loads the store and pulls.
    assert!(should_pull(true, false, false, 4, 4));
    // A journaled cycle to resume pulls first.
    assert!(should_pull(true, true, true, 4, 4));
    // While the stream is down the poll pulls.
    assert!(should_pull(false, true, false, 4, 4));
}
