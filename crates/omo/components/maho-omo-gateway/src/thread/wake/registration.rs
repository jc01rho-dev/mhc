//! Foreground sessions that are still publishing their control endpoint (omo f71ce15948).
//!
//! A session_start can queue the session's first delivery before its endpoint and incarnation are
//! published. A wake in that window would open a second host attachment for the same session, so the
//! carrier waits here first. The registry belongs to the process because the wake that reads it does.

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// How long one wake waits. Upstream awaits without a bound; here the wait holds a thread, and a wake
/// that gives up answers `registration_pending` and is retried by the carrier's sweep.
pub const REGISTRATION_WAIT: Duration = Duration::from_secs(10);

#[derive(Default)]
pub struct Registrations {
    /// Registrations in progress by durable id; a reload can start one before the last one ended.
    running: Mutex<BTreeMap<String, usize>>,
    ended: Condvar,
}

/// Every foreground registration of this process.
pub fn process_registrations() -> &'static Arc<Registrations> {
    static REGISTRATIONS: LazyLock<Arc<Registrations>> = LazyLock::new(Arc::default);
    &REGISTRATIONS
}

impl Registrations {
    /// The registration lasts until the guard is dropped, whether it succeeded or failed.
    pub fn begin(self: &Arc<Self>, durable_id: &str) -> RegistrationGuard {
        *self.running().entry(durable_id.to_owned()).or_default() += 1;
        RegistrationGuard {
            registrations: self.clone(),
            durable_id: durable_id.to_owned(),
        }
    }

    pub fn is_pending(&self, durable_id: &str) -> bool {
        self.running().contains_key(durable_id)
    }

    /// Returns when no registration of `durable_id` is left, or after `limit`.
    pub fn wait(&self, durable_id: &str, limit: Duration) {
        self.wait_checking(durable_id, limit, || {});
    }

    /// `checking` runs under the lock before each park, so a test knows when its waiter is about to park.
    fn wait_checking(&self, durable_id: &str, limit: Duration, mut checking: impl FnMut()) {
        drop(
            self.ended
                .wait_timeout_while(self.running(), limit, |running| {
                    checking();
                    running.contains_key(durable_id)
                }),
        );
    }

    fn running(&self) -> MutexGuard<'_, BTreeMap<String, usize>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub struct RegistrationGuard {
    registrations: Arc<Registrations>,
    durable_id: String,
}

impl Drop for RegistrationGuard {
    fn drop(&mut self) {
        let mut running = self.registrations.running();
        if let Some(count) = running.get_mut(&self.durable_id) {
            *count -= 1;
            if *count == 0 {
                running.remove(&self.durable_id);
            }
        }
        drop(running);
        self.registrations.ended.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_is_pending_until_its_last_registration_ends() {
        let registrations = Arc::new(Registrations::default());
        let first = registrations.begin("s1");
        let reloaded = registrations.begin("s1");
        assert!(!registrations.is_pending("s2"));
        drop(first);
        assert!(registrations.is_pending("s1"));
        drop(reloaded);
        assert!(!registrations.is_pending("s1"));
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
