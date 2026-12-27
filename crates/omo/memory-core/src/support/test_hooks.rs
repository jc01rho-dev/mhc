//! Test-only fault-injection seam for the watermark temporary-file cleanup path.
//! The temporary name is random, so a test cannot pre-create the path it will clean up;
//! arming this hook makes the cleanup removal fail deterministically (#11353).
//!
//! The arm is thread-local and held by an RAII guard: `write_watermark` runs synchronously on
//! the caller's thread (no spawn or async boundary), so only the arming test's own calls see it,
//! parallel tests never observe each other's arm, and the guard's drop disarms it even when the
//! test panics.

use std::cell::Cell;
use std::marker::PhantomData;

thread_local! {
    static REMOVE_FAILURE_ARMED: Cell<bool> = const { Cell::new(false) };
}

/// Keeps the cleanup-removal failure armed on this thread until dropped.
pub(crate) struct WatermarkRemoveFailureGuard {
    // `!Send`: the arm belongs to the thread that created it.
    _thread_bound: PhantomData<*const ()>,
}

impl Drop for WatermarkRemoveFailureGuard {
    fn drop(&mut self) {
        REMOVE_FAILURE_ARMED.with(|armed| armed.set(false));
    }
}

/// Arms watermark cleanup removals on this thread to fail until the returned guard drops.
pub(crate) fn arm_watermark_remove_failure() -> WatermarkRemoveFailureGuard {
    REMOVE_FAILURE_ARMED.with(|armed| armed.set(true));
    WatermarkRemoveFailureGuard {
        _thread_bound: PhantomData,
    }
}

pub(crate) fn watermark_remove_failure_armed() -> bool {
    REMOVE_FAILURE_ARMED.with(Cell::get)
}

/// The deterministic cleanup failure: EACCES, matching upstream's injected `code`.
pub(crate) fn watermark_cleanup_error() -> std::io::Error {
    #[cfg(unix)]
    {
        std::io::Error::from_raw_os_error(libc::EACCES)
    }
    // Windows has no POSIX errno value; a permission failure is the closest equivalent.
    #[cfg(not(unix))]
    {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "injected cleanup failure",
        )
    }
}

/// The `error.code` the injected cleanup failure reports on this platform.
pub(crate) fn watermark_cleanup_failure_code() -> String {
    crate::support::errno::io_error_code(&watermark_cleanup_error())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_arm_is_scoped_to_the_guard_and_to_this_thread() {
        assert!(!watermark_remove_failure_armed());
        let guard = arm_watermark_remove_failure();
        assert!(watermark_remove_failure_armed());
        let other = std::thread::spawn(watermark_remove_failure_armed)
            .join()
            .expect("probe thread");
        assert!(!other, "another thread must not see this thread's arm");
        drop(guard);
        assert!(!watermark_remove_failure_armed());
    }

    #[test]
    fn a_panic_while_armed_still_disarms() {
        let outcome = std::panic::catch_unwind(|| {
            let _guard = arm_watermark_remove_failure();
            if watermark_remove_failure_armed() {
                panic!("test body failed while armed");
            }
        });
        assert!(outcome.is_err());
        assert!(!watermark_remove_failure_armed());
    }
}
