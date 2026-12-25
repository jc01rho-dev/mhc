//! `runners/rpc-host/session-close-proof.ts`: a close acknowledgement may only detach our
//! attachment; the host's live session table owns absence.

use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use super::host_command_dispatch::HostRpcClient;
use super::session_wire::host_session_unresponsive_error;
use crate::host::HostError;

/// `HostSessionDetachedError("confirm close_session")`.
fn detached() -> HostError {
    HostError {
        message: "the host session holds no connection (confirm close_session)".to_string(),
    }
}

const FIRST_LISTING_DELAY: Duration = Duration::from_millis(50);
const MAX_LISTING_DELAY: Duration = Duration::from_secs(1);

/// `confirmHostSessionAbsent`: send `close_session` and succeed only when the host's live session
/// table (`include_workers: true`) no longer lists `routing_id`. The table is also read while the
/// close is unanswered (omo#17695): the host sends the connection that asked for a close no
/// `session_closed` frame, so when that answer is late or lost, asking again is the only way to
/// learn of the end. Only a listing asked for after the close attempt ended may refuse.
pub fn confirm_host_session_absent(
    client: &Arc<dyn HostRpcClient>,
    routing_id: &str,
    connected: &dyn Fn() -> bool,
) -> Result<(), HostError> {
    confirm_with_delay(client, routing_id, connected, FIRST_LISTING_DELAY)
}

fn confirm_with_delay(
    client: &Arc<dyn HostRpcClient>,
    routing_id: &str,
    connected: &dyn Fn() -> bool,
    first_delay: Duration,
) -> Result<(), HostError> {
    let (answer, closed) = mpsc::sync_channel(1);
    let closer = Arc::clone(client);
    let route = routing_id.to_string();
    std::thread::Builder::new()
        .name("senpi-task-host-session-close".to_string())
        .spawn(move || {
            // The receiver is gone once a listing already proved the end.
            let _ = answer.send(closer.close(&route));
        })
        .map_err(|error| HostError {
            message: error.to_string(),
        })?;
    let mut close_error = None;
    let mut delay = first_delay;
    loop {
        let attempt_ended = match closed.recv_timeout(delay) {
            Ok(result) => {
                close_error = result.err();
                true
            }
            Err(RecvTimeoutError::Timeout) => false,
            Err(RecvTimeoutError::Disconnected) => true,
        };
        if !connected() {
            return Err(detached());
        }
        let sessions = match client.list_sessions() {
            Ok(Some(sessions)) => Some(sessions),
            Ok(None) => {
                if !attempt_ended {
                    close_error = loop {
                        match closed.recv_timeout(MAX_LISTING_DELAY) {
                            Ok(result) => break result.err(),
                            Err(RecvTimeoutError::Disconnected) => {
                                break Some(host_session_unresponsive_error());
                            }
                            Err(RecvTimeoutError::Timeout) if connected() => {}
                            Err(RecvTimeoutError::Timeout) => return Err(detached()),
                        }
                    };
                }
                if !connected() {
                    return Err(detached());
                }
                return Err(close_error.unwrap_or_else(host_session_unresponsive_error));
            }
            Err(error) if attempt_ended => return Err(error),
            Err(_) => None,
        };
        if !connected() {
            return Err(detached());
        }
        if sessions.is_some_and(|sessions| !sessions.iter().any(|session| session == routing_id)) {
            return Ok(());
        }
        if attempt_ended {
            return Err(close_error.unwrap_or_else(host_session_unresponsive_error));
        }
        delay = (delay * 2).min(MAX_LISTING_DELAY);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::Value;

    use super::*;
    use crate::manager::child_handle::{ManagedChildListener, Unsubscribe};

    const ANSWERED_FIRST: Duration = Duration::from_secs(30);

    fn confirm<C: HostRpcClient + 'static>(
        client: &Arc<C>,
        connected: &dyn Fn() -> bool,
    ) -> Result<(), HostError> {
        let client: Arc<dyn HostRpcClient> = client.clone();
        confirm_with_delay(&client, "route", connected, ANSWERED_FIRST)
    }

    struct Host {
        close_fails: bool,
        listing: Option<Vec<String>>,
        calls: Mutex<Vec<&'static str>>,
    }

    impl HostRpcClient for Host {
        fn command(&self, _command: Value) -> Result<(), HostError> {
            Ok(())
        }
        fn on_event(&self, _listener: ManagedChildListener) -> Unsubscribe {
            Box::new(|| {})
        }
        fn close(&self, _routing_id: &str) -> Result<(), HostError> {
            self.calls.lock().expect("calls").push("close_session");
            if self.close_fails {
                return Err(HostError {
                    message: "close refused".into(),
                });
            }
            Ok(())
        }
        fn list_sessions(&self) -> Result<Option<Vec<String>>, HostError> {
            self.calls.lock().expect("calls").push("list_sessions");
            Ok(self.listing.clone())
        }
    }

    fn host(close_fails: bool, listing: Option<&[&str]>) -> Arc<Host> {
        Arc::new(Host {
            close_fails,
            listing: listing.map(|ids| ids.iter().map(|id| id.to_string()).collect()),
            calls: Mutex::new(Vec::new()),
        })
    }

    /// `session-confirmed-close.test.ts`: only the post-close listing releases ownership.
    #[test]
    fn absence_is_proven_by_the_listing_not_the_ack() {
        let gone = host(true, Some(&["other"]));
        assert!(confirm(&gone, &|| true).is_ok());
        assert_eq!(
            *gone.calls.lock().expect("calls"),
            vec!["close_session", "list_sessions"]
        );
        let still_listed = host(false, Some(&["route"]));
        let error = confirm(&still_listed, &|| true).expect_err("still live");
        assert!(crate::runners::rpc_host::session_wire::is_host_session_unresponsive(&error));
        let refused_and_listed = host(true, Some(&["route"]));
        assert_eq!(
            confirm(&refused_and_listed, &|| true)
                .expect_err("still live")
                .message,
            "close refused"
        );
    }

    #[test]
    fn an_engine_without_the_listing_cannot_prove_absence() {
        let blind = host(false, None);
        assert!(confirm(&blind, &|| true).is_err());
        let detached_host = host(false, Some(&[]));
        assert!(confirm(&detached_host, &|| false).is_err());
    }

    /// A host whose `close_session` answers are scripted per call; the listing reports `route`
    /// while it is still open. Every close names the routing id it was asked to close.
    struct ScriptedHost {
        closes: Mutex<std::collections::VecDeque<Result<(), HostError>>>,
        open: Mutex<bool>,
        closed_routes: Mutex<Vec<String>>,
        listings: Mutex<usize>,
    }

    impl ScriptedHost {
        fn new(closes: Vec<Result<(), HostError>>) -> Self {
            Self {
                closes: Mutex::new(closes.into()),
                open: Mutex::new(true),
                closed_routes: Mutex::new(Vec::new()),
                listings: Mutex::new(0),
            }
        }
    }

    impl HostRpcClient for ScriptedHost {
        fn command(&self, _command: Value) -> Result<(), HostError> {
            Ok(())
        }
        fn on_event(&self, _listener: ManagedChildListener) -> Unsubscribe {
            Box::new(|| {})
        }
        fn close(&self, routing_id: &str) -> Result<(), HostError> {
            self.closed_routes
                .lock()
                .expect("routes")
                .push(routing_id.to_string());
            let answer = self
                .closes
                .lock()
                .expect("closes")
                .pop_front()
                .unwrap_or(Ok(()));
            if answer.is_ok() {
                *self.open.lock().expect("open") = false;
            }
            answer
        }
        fn list_sessions(&self) -> Result<Option<Vec<String>>, HostError> {
            *self.listings.lock().expect("listings") += 1;
            Ok(Some(if *self.open.lock().expect("open") {
                vec!["route".to_string()]
            } else {
                Vec::new()
            }))
        }
    }

    /// A host whose connection is cut while `close_session` is withheld: the engine swallows the
    /// transport error (the close "succeeds"), and every later request fails as transport-gone.
    /// The session itself is still live on the host.
    struct CutHost {
        cut: Mutex<bool>,
        sessions: Mutex<Vec<String>>,
        calls: Mutex<Vec<&'static str>>,
    }

    impl HostRpcClient for CutHost {
        fn command(&self, _command: Value) -> Result<(), HostError> {
            Ok(())
        }
        fn on_event(&self, _listener: ManagedChildListener) -> Unsubscribe {
            Box::new(|| {})
        }
        fn close(&self, _routing_id: &str) -> Result<(), HostError> {
            self.calls.lock().expect("calls").push("close_session");
            *self.cut.lock().expect("cut") = true;
            Ok(())
        }
        fn list_sessions(&self) -> Result<Option<Vec<String>>, HostError> {
            self.calls.lock().expect("calls").push("list_sessions");
            if *self.cut.lock().expect("cut") {
                return Err(HostError {
                    message: "RPC transport is gone".into(),
                });
            }
            Ok(Some(self.sessions.lock().expect("sessions").clone()))
        }
    }

    /// `session-confirmed-close.test.ts` "a transport cut swallowed by the engine close never
    /// proves a retained session ended", at the `HostRpcClient` seam: the swallowed close is not
    /// proof, and neither the dead listing nor a detached connection confirms absence.
    #[test]
    fn a_transport_cut_swallowed_by_the_engine_close_never_proves_a_retained_session_ended() {
        let host = Arc::new(CutHost {
            cut: Mutex::new(false),
            sessions: Mutex::new(vec!["route".to_string()]),
            calls: Mutex::new(Vec::new()),
        });
        let cut = || !*host.cut.lock().expect("cut");
        let unconfirmed =
            confirm(&host, &|| true).expect_err("a cut transport cannot list the session away");
        assert_eq!(unconfirmed.message, "RPC transport is gone");
        assert_eq!(
            *host.calls.lock().expect("calls"),
            vec!["close_session", "list_sessions"]
        );
        *host.cut.lock().expect("cut") = false;
        host.calls.lock().expect("calls").clear();
        let gone = confirm(&host, &cut).expect_err("the connection that closed is gone");
        assert_eq!(gone.message, detached().message);
        assert_eq!(*host.calls.lock().expect("calls"), vec!["close_session"]);
        assert_eq!(*host.sessions.lock().expect("sessions"), vec!["route"]);
    }

    /// `session-confirmed-close.test.ts`: a refused close leaves the same route open, and a retry
    /// on that route is confirmed once the host no longer lists it.
    #[test]
    fn a_refused_confirmed_close_keeps_the_same_session_route_available_for_retry() {
        let host = Arc::new(ScriptedHost::new(vec![Err(HostError {
            message: "host_draining".into(),
        })]));
        let refused = confirm(&host, &|| true).expect_err("close refused");
        assert_eq!(refused.message, "host_draining");
        assert!(*host.open.lock().expect("open"));

        confirm(&host, &|| true).expect("retry confirmed");
        assert_eq!(
            *host.closed_routes.lock().expect("routes"),
            vec!["route".to_string(), "route".to_string()]
        );
        assert_eq!(*host.listings.lock().expect("listings"), 2);
    }

    type Listing = Result<Option<Vec<String>>, HostError>;

    /// `close_session` stays unanswered until the test releases it.
    struct HeldClose {
        release: Mutex<mpsc::Sender<()>>,
        held: Mutex<mpsc::Receiver<()>>,
        answered: Mutex<bool>,
        /// What a listing answers while the close is unanswered, releasing the close; without it the
        /// session is already gone.
        unanswered: Option<fn() -> Listing>,
    }

    impl HeldClose {
        fn new(unanswered: Option<fn() -> Listing>) -> Arc<Self> {
            let (release, held) = mpsc::channel();
            Arc::new(Self {
                release: Mutex::new(release),
                held: Mutex::new(held),
                answered: Mutex::new(false),
                unanswered,
            })
        }
    }

    impl HostRpcClient for HeldClose {
        fn command(&self, _command: Value) -> Result<(), HostError> {
            Ok(())
        }
        fn on_event(&self, _listener: ManagedChildListener) -> Unsubscribe {
            Box::new(|| {})
        }
        fn close(&self, _routing_id: &str) -> Result<(), HostError> {
            let released = self
                .held
                .lock()
                .expect("held")
                .recv_timeout(Duration::from_secs(10));
            *self.answered.lock().expect("answered") = true;
            released.map_err(|_| HostError {
                message: "never released".into(),
            })
        }
        fn list_sessions(&self) -> Result<Option<Vec<String>>, HostError> {
            let Some(unanswered) = self.unanswered else {
                return Ok(Some(Vec::new()));
            };
            if *self.answered.lock().expect("answered") {
                return Ok(Some(Vec::new()));
            }
            let _ = self.release.lock().expect("release").send(());
            unanswered()
        }
    }

    #[test]
    fn a_listing_without_the_session_settles_while_the_close_is_unanswered() {
        let host = HeldClose::new(None);
        let client: Arc<dyn HostRpcClient> = host.clone();

        confirm_host_session_absent(&client, "route", &|| true).expect("absent");

        assert!(!*host.answered.lock().expect("answered"));
        host.release
            .lock()
            .expect("release")
            .send(())
            .expect("close");
    }

    #[test]
    fn a_session_listed_before_the_close_answered_does_not_refuse() {
        let client: Arc<dyn HostRpcClient> =
            HeldClose::new(Some(|| Ok(Some(vec!["route".to_string()]))));

        confirm_host_session_absent(&client, "route", &|| true).expect("confirmed after answer");
    }

    #[test]
    fn a_failed_listing_before_the_close_answered_does_not_refuse() {
        let client: Arc<dyn HostRpcClient> = HeldClose::new(Some(|| {
            Err(HostError {
                message: "listing failed".into(),
            })
        }));

        confirm_host_session_absent(&client, "route", &|| true).expect("confirmed after answer");
    }

    #[test]
    fn a_host_without_a_listing_is_refused_once_the_close_answered_or_the_connection_is_lost() {
        let host = HeldClose::new(Some(|| Ok(None)));
        let client: Arc<dyn HostRpcClient> = host.clone();
        let refused = confirm_host_session_absent(&client, "route", &|| true)
            .expect_err("nothing proves the absence");
        assert!(crate::runners::rpc_host::session_wire::is_host_session_unresponsive(&refused));
        assert!(*host.answered.lock().expect("answered"));
    }
}
