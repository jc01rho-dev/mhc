//! The part of omo `packages/account-core/src/session.ts` that the sign-in flows use.
//!
//! `device-flow.ts`, `loopback.ts` and `login-routes.ts` take the TS `Session` structurally and call only `ready`,
//! `signal`, `request`, `exchange`, `save` and `removeForLimit`. The session itself (credential store, lock, refresh)
//! is a separate slice, so those six members are this trait and the real session adopts the flows by implementing it.
//! The abort signal, the boxed error and the timers that JavaScript supplies for free live here too.

use std::error::Error;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::FutureExt;
use futures::channel::oneshot;
use futures::future::BoxFuture;
use serde_json::Value;

use crate::device_keys::DeviceKeys;
use crate::protocol::{ApiRefusal, Credentials, Grant, JsonRequest, SignInError};

/// The refusal code that ends a sign-in without any retry (#6503).
pub(crate) const MACHINE_EXISTS: &str = "machine_exists";

/// What a flow throws: anything the TS code would `catch` and branch on with `instanceof`. Branch with
/// `downcast_ref`, as `service_refusal` does.
pub type LoginError = Box<dyn Error + Send + Sync>;

/// The `AbortError` that `signal.throwIfAborted()` throws.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Aborted;

impl fmt::Display for Aborted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("The operation was aborted.")
    }
}

impl Error for Aborted {}

pub(crate) fn aborted() -> LoginError {
    Box::new(Aborted)
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `AbortSignal`: a flag plus the listeners that run once when it is raised.
#[derive(Clone, Default)]
pub struct AbortSignal {
    state: Arc<AbortState>,
}

type Listener = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct AbortState {
    aborted: AtomicBool,
    next_listener: AtomicU64,
    listeners: Mutex<Vec<(u64, Listener)>>,
}

/// A listener's place on a signal. Dropping it removes the listener, as `removeEventListener` does.
#[must_use = "dropping the registration removes the listener"]
pub struct AbortRegistration {
    state: Option<Arc<AbortState>>,
    id: u64,
}

impl Drop for AbortRegistration {
    fn drop(&mut self) {
        if let Some(state) = &self.state {
            lock(&state.listeners).retain(|(id, _)| *id != self.id);
        }
    }
}

impl AbortSignal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_aborted(&self) -> bool {
        self.state.aborted.load(Ordering::SeqCst)
    }

    /// `signal.throwIfAborted()`.
    pub fn throw_if_aborted(&self) -> Result<(), LoginError> {
        if self.is_aborted() {
            Err(aborted())
        } else {
            Ok(())
        }
    }

    /// `controller.abort()`: raises the flag and runs each listener once.
    pub fn abort(&self) {
        if self.state.aborted.swap(true, Ordering::SeqCst) {
            return;
        }
        let listeners = std::mem::take(&mut *lock(&self.state.listeners));
        for (_, listener) in listeners {
            listener();
        }
    }

    /// `addEventListener("abort", listener, { once: true })`. A signal that is already aborted runs it at once.
    pub fn on_abort(&self, listener: impl FnOnce() + Send + 'static) -> AbortRegistration {
        let mut listeners = lock(&self.state.listeners);
        if self.is_aborted() {
            drop(listeners);
            listener();
            return AbortRegistration { state: None, id: 0 };
        }
        let id = self.state.next_listener.fetch_add(1, Ordering::SeqCst);
        listeners.push((id, Box::new(listener)));
        AbortRegistration {
            state: Some(Arc::clone(&self.state)),
            id,
        }
    }
}

pub(crate) fn throw_if_aborted(signal: Option<&AbortSignal>) -> Result<(), LoginError> {
    signal.map_or(Ok(()), AbortSignal::throw_if_aborted)
}

/// The `RequestInit` the sign-in flows hand to the session: a bare GET, the POST that `jsonRequest` builds, or an
/// authenticated `DELETE` carrying the headers `sync_request_headers` built for a brand-new grant (#14190).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiCall {
    Get,
    Post(JsonRequest),
    /// `DELETE /v1/devices/<id>` with the new grant's own bearer, sent when storing that grant failed (#14190).
    Delete {
        headers: Vec<(String, String)>,
    },
}

/// A row of `deviceListSchema`: a device of the account that the person may pick to remove.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceChoice {
    pub id: String,
    pub name: String,
    pub revoked_at: Option<String>,
}

/// `ChooseDevice`: asked which listed device to remove; `None` declines and removes nothing, an error ends the
/// sign-in as the prompt's own failure.
pub type ChooseDevice = Arc<
    dyn Fn(&[DeviceChoice]) -> BoxFuture<'static, Result<Option<String>, LoginError>> + Send + Sync,
>;

/// The members of the TS `Session` that the sign-in flows call.
#[allow(async_fn_in_trait)]
pub trait LoginSession {
    /// `session.ready()`: the credential store can be read, so a sign-in never starts into a store that cannot keep it.
    async fn ready(&self) -> Result<(), LoginError>;

    /// `session.signal`: the cancellation of this sign-in, when its caller gave one.
    fn signal(&self) -> Option<AbortSignal>;

    /// `session.request`: a call that the session's signal cancels.
    async fn request(&self, path: &str, call: &ApiCall) -> Result<Value, LoginError>;

    /// `session.exchange`: the call that turns an approval into a granted device. A sign-in that is cancelled stops
    /// before this call, so a grant the service has already issued is not dropped after the request went out; the
    /// session must not abandon a request it has sent.
    async fn exchange(&self, path: &str, call: &ApiCall) -> Result<Value, LoginError>;

    /// `session.save`: stores the credential of a sign-in the service granted.
    async fn save(&self, credentials: &Credentials) -> Result<(), LoginError>;

    /// `session.removeForLimit` for a refusal that carries a device-limit detail: lists the account's devices under
    /// the refusal's management token, asks `choose`, and revokes the chosen one. `false` when `choose` declined.
    async fn remove_for_limit(
        &self,
        refusal: &ApiRefusal,
        choose: &ChooseDevice,
    ) -> Result<bool, LoginError>;
}

/// `parseReply` failing: the service answered with a shape the schema rejects.
pub(crate) fn invalid_response() -> LoginError {
    Box::new(SignInError::new(
        "The service returned an invalid response.",
        false,
    ))
}

/// `{ ...grant, ...keys.private }`: the credential a sign-in stores.
pub(crate) fn credentials_of(grant: Grant, keys: &DeviceKeys) -> Credentials {
    Credentials {
        grant,
        signing_private_key: keys.private.signing_private_key.clone(),
        sealing_private_key: keys.private.sealing_private_key.clone(),
        refresh_state: None,
        credential_generation: None,
        account_id: None,
        refresh_attempt: None,
    }
}

pub(crate) fn system_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Delivers the first of several competing outcomes and drops the rest, as a settled promise ignores later ones.
pub(crate) struct First<T> {
    sender: Mutex<Option<oneshot::Sender<T>>>,
}

impl<T> First<T> {
    pub(crate) fn new() -> (Arc<Self>, oneshot::Receiver<T>) {
        let (sender, receiver) = oneshot::channel();
        let first = Self {
            sender: Mutex::new(Some(sender)),
        };
        (Arc::new(first), receiver)
    }

    pub(crate) fn settle(&self, value: T) {
        let sender = lock(&self.sender).take();
        if let Some(sender) = sender {
            let _ = sender.send(value);
        }
    }
}

/// A latch a timer thread waits on, so finishing early releases the thread instead of leaving it asleep.
#[derive(Default)]
pub(crate) struct Gate {
    opened: Mutex<bool>,
    wake: Condvar,
    /// How many timer threads are inside the wait right now. A test that aborts a sleep has to know the
    /// timer thread is already waiting, or it proves only that the listener settled before the wait began.
    waiting: AtomicU64,
}

impl Gate {
    pub(crate) fn open(&self) {
        *lock(&self.opened) = true;
        self.wake.notify_all();
    }

    /// Waits up to `timeout`; true when the time ran out before the gate opened.
    pub(crate) fn timed_out(&self, timeout: Duration) -> bool {
        // The count and its notification change under the mutex every waiter registers on. Outside it, a notify
        // sent after a test's predicate check but before its wait registered was lost, and the waiter slept out its
        // whole limit while the count it was waiting for had already changed.
        let guard = lock(&self.opened);
        self.waiting.fetch_add(1, Ordering::SeqCst);
        self.wake.notify_all();
        let (guard, result) = self
            .wake
            .wait_timeout_while(guard, timeout, |opened| !*opened)
            .unwrap_or_else(PoisonError::into_inner);
        self.waiting.fetch_sub(1, Ordering::SeqCst);
        self.wake.notify_all();
        let opened = *guard;
        drop(guard);
        result.timed_out() && !opened
    }

    /// True while a timer thread is inside the wait.
    #[cfg(test)]
    pub(crate) fn is_waiting(&self) -> bool {
        self.waiting.load(Ordering::SeqCst) > 0
    }

    /// Blocks until `done` holds, or `limit` passes. A test that aborts a sleep has to see the timer thread
    /// enter the wait and leave it again: an abort raised before the wait is settled by the listener and never
    /// reaches the condvar, and a broken notify leaves the thread asleep for the whole sleep.
    #[cfg(test)]
    pub(crate) fn wait_until(&self, limit: Duration, done: impl Fn(&Self) -> bool) -> bool {
        let guard = lock(&self.opened);
        let (guard, _) = self
            .wake
            .wait_timeout_while(guard, limit, |_| !done(self))
            .unwrap_or_else(PoisonError::into_inner);
        drop(guard);
        // The predicate is re-read once the wait is over: every change is made under this mutex, so a change that
        // landed as the limit passed must still count, and a notify that never came is the same false the
        // assertion is looking for.
        done(self)
    }
}

/// Opens the gate when the sleep future is dropped. The listener that opens it belongs to that same future, so a
/// cancelled sign-in (Ctrl-C, `select`, a dropped `block_on`) would otherwise leave its timer thread asleep for the
/// whole remaining code lifetime.
struct OpenOnDrop(Arc<Gate>);

impl Drop for OpenOnDrop {
    fn drop(&mut self) {
        self.0.open();
    }
}

/// `setTimeout(ms, undefined, { signal })`: sleeps `ms`, or fails with `Aborted` as soon as the signal is raised.
pub(crate) fn abortable_sleep(
    ms: u64,
    signal: Option<AbortSignal>,
) -> BoxFuture<'static, Result<(), LoginError>> {
    on_timer(ms, signal, Arc::new(Gate::default()))
}

/// The body of `abortable_sleep` with the timer latch passed in, so a test can watch the timer thread enter
/// the wait before it aborts: a signal raised before that proves only that the listener ran first.
fn on_timer(
    ms: u64,
    signal: Option<AbortSignal>,
    gate: Arc<Gate>,
) -> BoxFuture<'static, Result<(), LoginError>> {
    let (first, receiver) = First::<Result<(), LoginError>>::new();
    let registration = signal.map(|signal| {
        let (first, gate) = (Arc::clone(&first), Arc::clone(&gate));
        signal.on_abort(move || {
            first.settle(Err(aborted()));
            gate.open();
        })
    });
    let release_on_drop = OpenOnDrop(Arc::clone(&gate));
    thread::spawn(move || {
        if gate.timed_out(Duration::from_millis(ms)) {
            first.settle(Ok(()));
        }
    });
    async move {
        let _registration = registration;
        let _release_on_drop = release_on_drop;
        receiver.await.unwrap_or_else(|_| Err(aborted()))
    }
    .boxed()
}

#[cfg(test)]
#[path = "login_session_tests.rs"]
mod tests;
