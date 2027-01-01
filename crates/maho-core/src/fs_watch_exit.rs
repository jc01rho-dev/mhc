//! File watches at the end of a process (senpi `utils/fs-watch.ts`, senpi deb548609).
//!
//! Once the process is certain to exit, its exit ends every watch at once. Closing a watch right
//! before it can make the exit wait for the OS watcher to answer, so a watcher dropped after
//! [`leave_watches_to_process_exit`] is left open instead.

use std::sync::atomic::{AtomicBool, Ordering};

static PROCESS_EXITING: AtomicBool = AtomicBool::new(false);

/// Marks the process as certain to exit: every watcher dropped from now on is left to the exit.
pub fn leave_watches_to_process_exit() {
    PROCESS_EXITING.store(true, Ordering::SeqCst);
}

/// Whether the process is certain to exit, so its watchers are left open.
pub fn watches_end_with_process() -> bool {
    PROCESS_EXITING.load(Ordering::SeqCst)
}

/// A file watcher whose close is skipped once the process is certain to exit.
pub struct LeavableWatcher<W: 'static> {
    inner: Option<W>,
}

impl<W: 'static> LeavableWatcher<W> {
    pub fn new(watcher: W) -> Self {
        Self {
            inner: Some(watcher),
        }
    }

    /// Drops the watcher, or leaves it to the process exit when `exiting`.
    fn release(&mut self, exiting: bool) {
        if let Some(watcher) = self.inner.take()
            && exiting
        {
            std::mem::forget(watcher);
        }
    }
}

impl<W> std::ops::Deref for LeavableWatcher<W> {
    type Target = W;

    fn deref(&self) -> &W {
        match self.inner.as_ref() {
            Some(watcher) => watcher,
            None => unreachable!("a watcher is held until it is dropped"),
        }
    }
}

impl<W> std::ops::DerefMut for LeavableWatcher<W> {
    fn deref_mut(&mut self) -> &mut W {
        match self.inner.as_mut() {
            Some(watcher) => watcher,
            None => unreachable!("a watcher is held until it is dropped"),
        }
    }
}

impl<W: 'static> Drop for LeavableWatcher<W> {
    fn drop(&mut self) {
        self.release(watches_end_with_process());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    struct Tracked(Arc<AtomicUsize>);

    impl Drop for Tracked {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// A watch closed before the process is certain to exit; one dropped after it is left to the
    /// exit, which ends every watch at once.
    #[test]
    fn a_watcher_is_closed_before_the_exit_and_left_open_after_it() {
        let dropped = Arc::new(AtomicUsize::new(0));
        let mut closed = LeavableWatcher::new(Tracked(dropped.clone()));
        closed.release(false);
        assert_eq!(dropped.load(Ordering::SeqCst), 1);

        let mut left = LeavableWatcher::new(Tracked(dropped.clone()));
        left.release(true);
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }

    /// The watcher is used through the wrapper as its own type.
    #[test]
    fn the_wrapper_hands_out_the_watcher() {
        let mut watcher = LeavableWatcher::new(String::from("watch"));
        watcher.push_str("er");
        assert_eq!(watcher.as_str(), "watcher");
    }
}
