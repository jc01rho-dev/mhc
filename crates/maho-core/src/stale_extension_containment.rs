//! Port of senpi packages/coding-agent/src/core/stale-extension-containment.ts.
//!
//! The runner's stale guard throws before a retired generation's operation runs, so the live session
//! must keep running: the stack is logged (it names the extension to fix) and the error stops there
//! (oh-my-openagent#7114). Upstream installs a process `uncaughtException` listener; Rust has no
//! process-level recoverable throw, so callers that catch a failure ask `contain_stale_extension_error`.

use crate::bootstrap_crash_listeners::CrashEvent;
use crate::hidden_stdout_log::append_debug_log_entry;

/// The stale-guard message prefix, shared with the goal extension's `stale_context`.
pub const STALE_EXTENSION_CONTEXT_ERROR_PREFIX: &str =
    "This extension ctx is stale after session replacement or reload.";

pub fn is_stale_extension_context_error(message: &str) -> bool {
    message.starts_with(STALE_EXTENSION_CONTEXT_ERROR_PREFIX)
}

/// True when the error was the stale-ctx guard and has been contained (logged, not rethrown).
pub fn contain_stale_extension_error(
    message: &str,
    stack: Option<&str>,
    origin: CrashEvent,
) -> bool {
    if !is_stale_extension_context_error(message) {
        return false;
    }
    let origin = match origin {
        CrashEvent::UncaughtException => "uncaughtException",
        CrashEvent::UnhandledRejection => "unhandledRejection",
    };
    append_debug_log_entry(
        &format!("contained stale extension ctx ({origin})"),
        stack.unwrap_or(message),
    );
    true
}

/// Whether a panic is the stale-ctx guard, contained the way upstream's `uncaughtException` listener
/// contains the throw: logged to the debug log and kept off stderr. The guard panics with an
/// [`maho_ext_api::ExtensionFailure`] when a retired generation's background task touches its ctx;
/// the panic already ends only that task, so the report on stderr made a finished task child look
/// like a crash.
pub fn contain_stale_extension_panic(info: &std::panic::PanicHookInfo<'_>) -> bool {
    let Some(failure) = info
        .payload()
        .downcast_ref::<maho_ext_api::ExtensionFailure>()
    else {
        return false;
    };
    let location = info.location().map(ToString::to_string);
    let stack = failure.stack.clone().or(location);
    contain_stale_extension_error(
        &failure.message,
        stack.as_deref(),
        CrashEvent::UncaughtException,
    )
}

/// Install [`contain_stale_extension_panic`] in front of the process panic hook. Every other panic
/// still reaches the hook that was installed before.
pub fn install_stale_extension_panic_containment() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if !contain_stale_extension_panic(info) {
            previous(info);
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex, PoisonError};

    const PROBE_THREAD: &str = "stale-probe";

    /// Runs `body` with `on_probe` as the panic hook of the probe threads; other threads keep the
    /// process hook. The hook is process-wide, so this holds the lock of every test that swaps it.
    /// `body` must not panic: a hook cannot be replaced from a panicking thread, so assert afterwards.
    fn with_probe_hook<T>(
        on_probe: impl Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync + 'static,
        body: impl FnOnce() -> T,
    ) -> T {
        let _serial = crate::output_guard::STDERR_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let previous = Arc::new(std::panic::take_hook());
        let forward = Arc::clone(&previous);
        std::panic::set_hook(Box::new(move |info| {
            if std::thread::current().name() == Some(PROBE_THREAD) {
                on_probe(info);
            } else {
                forward(info);
            }
        }));
        let result = body();
        drop(std::panic::take_hook());
        std::panic::set_hook(Box::new(move |info| previous(info)));
        result
    }

    /// A stale-ctx panic, another `ExtensionFailure` and a plain panic, each on a probe thread.
    /// True for each that unwound.
    fn panic_on_probe_threads() -> [bool; 3] {
        let probes: [fn(); 3] = [
            || {
                std::panic::panic_any(maho_ext_api::ExtensionFailure::new(format!(
                    "{STALE_EXTENSION_CONTEXT_ERROR_PREFIX} retired"
                )))
            },
            || std::panic::panic_any(maho_ext_api::ExtensionFailure::new("boom")),
            || panic!("plain"),
        ];
        probes.map(|probe| {
            std::thread::Builder::new()
                .name(PROBE_THREAD.to_owned())
                .spawn(probe)
                .is_ok_and(|thread| thread.join().is_err())
        })
    }

    /// A stale-ctx panic from a spawned task is contained; any other `ExtensionFailure` or plain
    /// panic is not.
    #[test]
    fn only_a_stale_context_panic_is_contained() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        let unwound = with_probe_hook(
            move |info| {
                record
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(contain_stale_extension_panic(info));
            },
            panic_on_probe_threads,
        );
        assert_eq!(unwound, [true; 3]);
        assert_eq!(
            *seen.lock().unwrap_or_else(PoisonError::into_inner),
            [true, false, false]
        );
    }

    #[test]
    fn the_installed_containment_hands_every_other_panic_to_the_earlier_hook() {
        let reached = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&reached);
        let unwound = with_probe_hook(
            move |info| {
                let payload = info.payload();
                let message = payload
                    .downcast_ref::<maho_ext_api::ExtensionFailure>()
                    .map(|failure| failure.message.clone())
                    .or_else(|| {
                        payload
                            .downcast_ref::<&str>()
                            .map(|text| (*text).to_owned())
                    });
                record
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(message);
            },
            || {
                install_stale_extension_panic_containment();
                panic_on_probe_threads()
            },
        );
        assert_eq!(unwound, [true; 3]);
        assert_eq!(
            *reached.lock().unwrap_or_else(PoisonError::into_inner),
            [Some("boom".to_owned()), Some("plain".to_owned())]
        );
    }

    #[test]
    fn contains_only_the_stale_context_error() {
        let stale = format!("{STALE_EXTENSION_CONTEXT_ERROR_PREFIX} retired");
        assert!(contain_stale_extension_error(
            &stale,
            None,
            CrashEvent::UncaughtException
        ));
        assert!(!contain_stale_extension_error(
            "boom",
            Some("at x"),
            CrashEvent::UnhandledRejection
        ));
    }
}
