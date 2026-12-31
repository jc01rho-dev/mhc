//! Observer registration (review M1): the caller's answer and the AX thread's kept set agree,
//! and an already-kept pid is not registered again.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use crate::ax::registration::{settle_registration, AxSeam, Kept, Registration};

const FAR: Duration = Duration::from_secs(600);

/// Counts how many made observers were released.
struct Probe(Rc<Cell<u32>>);

impl Drop for Probe {
    fn drop(&mut self) {
        self.0.set(self.0.get() + 1);
    }
}

#[test]
fn answer_given_in_time_is_the_callers_and_the_observer_is_kept() {
    let mut kept = Kept::default();
    let registration = Registration::new(Instant::now() + FAR);
    let made = kept.register((7, 1_000), &registration, |r| {
        assert!(
            r.left().is_some_and(|l| l <= FAR),
            "each IPC is bounded by the wait"
        );
        Some("observer")
    });
    assert_eq!(made, Some((&"observer", None)));
    assert!(registration.wait());
    assert!(kept.contains(7));
}

#[test]
fn caller_giving_up_mid_registration_keeps_nothing() {
    let released = Rc::new(Cell::new(0));
    let mut kept = Kept::default();
    let registration = Registration::new(Instant::now() + FAR);
    let made = kept.register((7, 1_000), &registration, |r| {
        // The slow app answers only after the caller stopped waiting.
        r.abandon();
        Some(Probe(Rc::clone(&released)))
    });
    assert!(made.is_none());
    assert!(!registration.wait(), "the caller answered false ...");
    assert!(!kept.contains(7), "... so the thread keeps no observer");
    assert_eq!(
        released.get(),
        1,
        "the late observer is released, not leaked"
    );
}

#[test]
fn overdue_request_makes_no_observer() {
    let mut kept: Kept<()> = Kept::default();
    let registration = Registration::new(Instant::now());
    assert!(
        !registration.wait(),
        "past its deadline the caller answers false"
    );
    let made = kept.register((7, 1_000), &registration, |_| {
        panic!("no IPC for an abandoned request")
    });
    assert!(made.is_none());
    assert!(kept.is_empty());
}

#[test]
fn already_kept_pid_answers_true_without_a_second_observer() {
    let mut kept = Kept::default();
    let first = Registration::new(Instant::now() + FAR);
    assert!(kept.register((7, 1_000), &first, |_| Some(1)).is_some());
    let again = Registration::new(Instant::now() + FAR);
    let made = kept.register((7, 1_000), &again, |_| {
        panic!("a kept pid is not registered again")
    });
    assert!(made.is_none());
    assert!(again.wait());
    assert_eq!(kept.len(), 1);
}

#[test]
fn another_process_under_a_kept_pid_replaces_the_observer() {
    let mut kept = Kept::default();
    let old = Registration::new(Instant::now() + FAR);
    assert!(kept.register((7, 1_000), &old, |_| Some(1)).is_some());
    let new = Registration::new(Instant::now() + FAR);
    let made = kept.register((7, 2_000), &new, |_| Some(2));
    assert_eq!(made, Some((&2, Some(1))), "the old one is handed back");
    assert!(new.wait());
    assert_eq!(kept.len(), 1);
}

#[test]
fn a_removed_pid_hands_its_observer_back() {
    let mut kept = Kept::default();
    let registration = Registration::new(Instant::now() + FAR);
    assert!(kept
        .register((7, 1_000), &registration, |_| Some("observer"))
        .is_some());
    assert_eq!(kept.remove(7), Some("observer"));
    assert!(!kept.contains(7));
    assert_eq!(kept.remove(7), None);
}

#[test]
fn a_refused_registration_answers_the_caller_false_at_once() {
    let registration = Registration::new(Instant::now() + FAR);
    assert!(!registration.answer(false));
    assert!(
        !registration.wait(),
        "the caller wakes on the thread's refusal"
    );
}

#[test]
fn refused_registration_answers_false_and_a_retry_can_keep() {
    let mut kept = Kept::default();
    let refused = Registration::new(Instant::now() + FAR);
    assert!(kept
        .register((7, 1_000), &refused, |_| None::<u8>)
        .is_none());
    assert!(!refused.wait());
    assert!(!kept.contains(7));
    let retry = Registration::new(Instant::now() + FAR);
    assert!(kept.register((7, 1_000), &retry, |_| Some(1)).is_some());
    assert!(retry.wait());
}

#[test]
fn caller_on_another_thread_reads_the_threads_answer() {
    let (send, requests) = channel::<Registration>();
    let thread = std::thread::spawn(move || {
        let mut kept = Kept::default();
        let registration = requests.recv().ok()?;
        let made = kept.register((7, 1_000), &registration, |_| Some(()));
        made.map(|(made, _)| *made)
    });
    let registration = Registration::new(Instant::now() + FAR);
    assert!(send.send(registration.clone()).is_ok());
    assert!(
        registration.wait(),
        "the waiting caller wakes on the thread's answer"
    );
    assert_eq!(thread.join().ok().flatten(), Some(()));
}

/// A recording registration seam: the observer ids it made and every source operation in order.
struct RecordingSeam {
    starts: BTreeMap<u32, Option<u64>>,
    next: u32,
    ops: Vec<String>,
    fail_make: bool,
    abandon_next: bool,
}

impl AxSeam for RecordingSeam {
    type KeptObserver = u32;

    fn process_start(&mut self, pid: u32) -> Option<u64> {
        self.starts.get(&pid).and_then(|start| *start)
    }

    fn make_observer(&mut self, _pid: u32, registration: &Registration) -> Option<u32> {
        if self.abandon_next {
            self.abandon_next = false;
            registration.abandon();
        }
        if self.fail_make {
            self.fail_make = false;
            return None;
        }
        self.next += 1;
        Some(self.next)
    }

    fn remove_source(&mut self, observer: &u32) {
        self.ops.push(format!("remove {observer}"));
    }

    fn add_source(&mut self, observer: &u32) {
        self.ops.push(format!("add {observer}"));
    }
}

fn seam_with(start: u64) -> RecordingSeam {
    RecordingSeam {
        starts: BTreeMap::from([(7, Some(start))]),
        next: 0,
        ops: Vec::new(),
        fail_make: false,
        abandon_next: false,
    }
}

/// A reused pid replaces its observer: the old run-loop source is removed before the new one
/// is added, so the stale observer can never fire while the new one is installed.
#[test]
fn a_reused_pid_removes_the_old_source_before_adding_the_new_one() {
    let mut kept = Kept::<u32>::default();
    let mut seam = seam_with(1_000);
    let first = Registration::new(Instant::now() + FAR);
    settle_registration(&mut kept, (7, first.clone()), &mut seam);
    assert!(first.wait());
    assert_eq!(seam.ops, vec!["add 1".to_owned()]);

    // The process exits and another one takes the same pid with a new start time.
    seam.starts.insert(7, Some(2_000));
    let second = Registration::new(Instant::now() + FAR);
    settle_registration(&mut kept, (7, second.clone()), &mut seam);
    assert!(second.wait());
    assert_eq!(
        seam.ops,
        vec![
            "add 1".to_owned(),
            "remove 1".to_owned(),
            "add 2".to_owned()
        ]
    );
    assert_eq!(kept.len(), 1);
}

/// A process that is gone drops the observer an earlier process under its pid left and answers
/// the caller at once, with no new source added.
#[test]
fn a_gone_process_removes_the_old_source_and_refuses() {
    let mut kept = Kept::<u32>::default();
    let mut seam = seam_with(1_000);
    let first = Registration::new(Instant::now() + FAR);
    settle_registration(&mut kept, (7, first.clone()), &mut seam);
    assert!(first.wait());

    seam.starts.insert(7, None);
    let gone = Registration::new(Instant::now() + FAR);
    settle_registration(&mut kept, (7, gone.clone()), &mut seam);
    assert!(!gone.wait(), "the caller is refused at once");
    assert_eq!(seam.ops, vec!["add 1".to_owned(), "remove 1".to_owned()]);
    assert!(kept.is_empty());
}

/// The old process's source is removed even when the new observer cannot be created.
#[test]
fn a_reused_pid_removes_the_old_source_when_the_new_observer_fails() {
    let mut kept = Kept::<u32>::default();
    let mut seam = seam_with(1_000);
    let first = Registration::new(Instant::now() + FAR);
    settle_registration(&mut kept, (7, first.clone()), &mut seam);
    assert!(first.wait());

    seam.starts.insert(7, Some(2_000));
    seam.fail_make = true;
    let failed = Registration::new(Instant::now() + FAR);
    settle_registration(&mut kept, (7, failed.clone()), &mut seam);
    assert!(!failed.wait(), "the refused registration answers false");
    assert_eq!(seam.ops, vec!["add 1".to_owned(), "remove 1".to_owned()]);
    assert!(kept.is_empty(), "the old observer is not left behind");
}

/// The old process's source is removed even when the caller gives up during creation.
#[test]
fn a_reused_pid_removes_the_old_source_when_the_caller_gives_up() {
    let mut kept = Kept::<u32>::default();
    let mut seam = seam_with(1_000);
    let first = Registration::new(Instant::now() + FAR);
    settle_registration(&mut kept, (7, first.clone()), &mut seam);
    assert!(first.wait());

    seam.starts.insert(7, Some(2_000));
    seam.abandon_next = true;
    let abandoned = Registration::new(Instant::now() + FAR);
    settle_registration(&mut kept, (7, abandoned.clone()), &mut seam);
    assert!(
        !abandoned.wait(),
        "the abandoned registration answers false"
    );
    assert_eq!(seam.ops, vec!["add 1".to_owned(), "remove 1".to_owned()]);
    assert!(kept.is_empty(), "the old observer is not left behind");
}
