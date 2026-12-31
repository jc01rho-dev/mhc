//! Checked CF reads on real CoreFoundation values (review L1, L2), the run loop's idle
//! signal the AX thread blocks on (review L3), and the observer source replacement order.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use super::ffi;
use super::observer::{run_slice, settle_registration, AxSeam};
use super::token::data_bytes;
use super::values::ax_elements;
use crate::ax::registration::{Kept, Registration};
use crate::capture::os::cf::{cf_string, CfRef, Owned};

fn array_of(values: &[CfRef]) -> Option<Owned> {
    // SAFETY: valid CF values; the array retains them with the CFType callbacks.
    Owned::new(unsafe {
        ffi::CFArrayCreate(
            std::ptr::null(),
            values.as_ptr(),
            isize::try_from(values.len()).ok()?,
            std::ptr::addr_of!(ffi::kCFTypeArrayCallBacks),
        )
    })
}

fn own_app() -> Option<Owned> {
    // SAFETY: plain call; +1 application element (no IPC).
    Owned::new(unsafe {
        ffi::AXUIElementCreateApplication(i32::try_from(std::process::id()).ok()?)
    })
}

#[test]
fn a_non_array_windows_value_reads_as_no_elements() {
    let text = cf_string(c"AXWindows").expect("a CFString");
    assert!(ax_elements(text.get()).is_empty());
}

#[test]
fn only_the_ax_elements_of_an_array_are_taken() {
    let app = own_app().expect("an application element");
    let text = cf_string(c"not an element").expect("a CFString");
    let array = array_of(&[text.get(), app.get()]).expect("a CFArray");
    let elements = ax_elements(array.get());
    assert_eq!(elements.len(), 1, "the CFString entry is skipped");
    // SAFETY: both are live CF references.
    assert!(unsafe { crate::capture::os::cf::CFEqual(elements[0].get(), app.get()) });
}

#[test]
fn a_token_that_is_not_cf_data_is_refused() {
    let text = cf_string(c"not data").expect("a CFString");
    assert_eq!(data_bytes(text.get()), None);
}

#[test]
fn cf_data_token_bytes_are_copied() {
    let bytes = [1u8, 2, 3];
    // SAFETY: `bytes` holds 3 bytes; +1 CFData.
    let data = Owned::new(unsafe { ffi::CFDataCreate(std::ptr::null(), bytes.as_ptr(), 3) })
        .expect("a CFData");
    assert_eq!(data_bytes(data.get()), Some(bytes.to_vec()));
}

#[test]
fn a_run_loop_without_sources_reports_finished_so_the_thread_blocks() {
    let outcome = std::thread::spawn(run_slice).join().expect("the slice ran");
    assert_eq!(outcome, ffi::RUN_LOOP_FINISHED);
}

/// A recording run-loop seam: the observer ids it made and every source operation in order.
struct RecordingSeam {
    starts: BTreeMap<u32, Option<u64>>,
    next: u32,
    ops: Vec<String>,
}

impl AxSeam for RecordingSeam {
    type KeptObserver = u32;

    fn process_start(&mut self, pid: u32) -> Option<u64> {
        self.starts.get(&pid).and_then(|start| *start)
    }

    fn make_observer(&mut self, _pid: u32, _registration: &Registration) -> Option<u32> {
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

const FAR: Duration = Duration::from_secs(600);

/// A reused pid replaces its observer: the old run-loop source is removed before the new one
/// is added, so the stale observer can never fire while the new one is installed.
#[test]
fn a_reused_pid_removes_the_old_source_before_adding_the_new_one() {
    let mut kept = Kept::<u32>::default();
    let mut seam = RecordingSeam {
        starts: BTreeMap::from([(7, Some(1_000))]),
        next: 0,
        ops: Vec::new(),
    };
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
    let mut seam = RecordingSeam {
        starts: BTreeMap::from([(7, Some(1_000))]),
        next: 0,
        ops: Vec::new(),
    };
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
