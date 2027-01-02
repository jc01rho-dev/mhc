//! Foreground sessions of this process that are their own control endpoint (omo#17475, 2996ae53a2).
//!
//! A standalone terminal session starts its control endpoint registration while it already holds the
//! session file. Until the engine's endpoint is recorded, and after it is, this process is its own
//! foreground holder: a wake that the process's carrier takes for it would start a host for a session
//! the engine refuses as held and gate the session's own drain. The carrier resolves the holder
//! against the session-holder records before it leaves the wake to this drain; the registry only
//! names which sessions of this process are their own holders.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

#[derive(Default)]
pub struct Registrations {
    /// Registrations in progress by durable id; a reload can start one before the last one ended.
    registering: Mutex<BTreeMap<String, usize>>,
    /// Sessions whose endpoint registered as this terminal's own TUI control endpoint.
    registered: Mutex<BTreeSet<String>>,
    ended: Condvar,
}

/// Every foreground registration of this process.
pub fn process_registrations() -> &'static Arc<Registrations> {
    static REGISTRATIONS: LazyLock<Arc<Registrations>> = LazyLock::new(Arc::default);
    &REGISTRATIONS
}

impl Registrations {
    /// The registration lasts until the guard is dropped. Only a registration whose endpoint registered as
    /// this terminal's own control endpoint (marked on the guard) keeps the process the session's
    /// foreground holder after the guard is dropped.
    pub fn begin(self: &Arc<Self>, durable_id: &str) -> RegistrationGuard {
        *self.registering().entry(durable_id.to_owned()).or_default() += 1;
        RegistrationGuard {
            registrations: self.clone(),
            durable_id: durable_id.to_owned(),
            registered: false,
        }
    }

    pub fn is_pending(&self, durable_id: &str) -> bool {
        self.registering().contains_key(durable_id)
    }

    /// True while this process is a standalone terminal whose control endpoint for `durable_id` is
    /// registering or registered.
    pub fn is_foreground_holder(&self, durable_id: &str) -> bool {
        self.registering().contains_key(durable_id) || self.registered().contains(durable_id)
    }

    /// The session is no longer this process's foreground holder (its endpoint is disposed).
    pub fn end_foreground_holder(&self, durable_id: &str) {
        self.registered().remove(durable_id);
    }

    /// Returns when no registration of `durable_id` is left, or after `limit`.
    pub fn wait(&self, durable_id: &str, limit: Duration) {
        self.wait_checking(durable_id, limit, || {});
    }

    /// `checking` runs under the lock before each park, so a test knows when its waiter is about to park.
    fn wait_checking(&self, durable_id: &str, limit: Duration, mut checking: impl FnMut()) {
        drop(
            self.ended
                .wait_timeout_while(self.registering(), limit, |registering| {
                    checking();
                    registering.contains_key(durable_id)
                }),
        );
    }

    fn registering(&self) -> MutexGuard<'_, BTreeMap<String, usize>> {
        self.registering
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn registered(&self) -> MutexGuard<'_, BTreeSet<String>> {
        self.registered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

pub struct RegistrationGuard {
    registrations: Arc<Registrations>,
    durable_id: String,
    registered: bool,
}

impl RegistrationGuard {
    /// The endpoint registered as this terminal's own TUI control endpoint: this process stays the
    /// session's foreground holder after the registration ends.
    pub fn mark_registered(&mut self) {
        self.registered = true;
    }
}

impl Drop for RegistrationGuard {
    fn drop(&mut self) {
        let mut registering = self.registrations.registering();
        if let Some(count) = registering.get_mut(&self.durable_id) {
            *count -= 1;
            if *count == 0 {
                registering.remove(&self.durable_id);
            }
        }
        if self.registered {
            self.registrations
                .registered()
                .insert(self.durable_id.clone());
        }
        drop(registering);
        self.registrations.ended.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_is_foreground_while_its_registration_is_pending() {
        let registrations = Arc::new(Registrations::default());
        let first = registrations.begin("s1");
        let reloaded = registrations.begin("s1");
        assert!(!registrations.is_foreground_holder("s2"));
        drop(first);
        assert!(registrations.is_foreground_holder("s1"));
        drop(reloaded);
        assert!(!registrations.is_foreground_holder("s1"));
    }

    #[test]
    fn a_standalone_registration_keeps_the_process_the_foreground_holder_after_it_ends() {
        let registrations = Arc::new(Registrations::default());
        let mut guard = registrations.begin("s1");
        guard.mark_registered();
        drop(guard);
        assert!(registrations.is_foreground_holder("s1"));
        registrations.end_foreground_holder("s1");
        assert!(!registrations.is_foreground_holder("s1"));
    }

    #[test]
    fn a_host_registration_leaves_the_session_to_the_normal_wake() {
        let registrations = Arc::new(Registrations::default());
        drop(registrations.begin("s1"));
        assert!(!registrations.is_foreground_holder("s1"));
    }

    #[test]
    fn a_wait_ends_with_the_registration() {
        let registrations = Arc::new(Registrations::default());
        let guard = registrations.begin("s1");
        let (checked, about_to_park) = std::sync::mpsc::channel();
        let limit = Duration::from_secs(10);
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                let started = std::time::Instant::now();
                registrations.wait_checking("s1", limit, || {
                    let _ = checked.send(());
                });
                started.elapsed()
            });
            about_to_park
                .recv_timeout(Duration::from_secs(5))
                .expect("the waiter reads the registration");
            // The check holds the lock until the waiter parks, so this drop can only wake a parked waiter.
            drop(guard);
            let waited = waiting.join().expect("waiter");
            assert!(waited < limit, "the end did not wake the wait: {waited:?}");
        });
        assert!(!registrations.is_pending("s1"));
    }

    #[test]
    fn a_registration_that_never_ends_releases_the_wait() {
        let registrations = Arc::new(Registrations::default());
        let _guard = registrations.begin("s1");
        registrations.wait("s1", Duration::from_millis(1));
        assert!(registrations.is_pending("s1"));
    }
}
