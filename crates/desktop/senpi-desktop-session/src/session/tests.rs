use std::future::Future;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use senpi_desktop_core::backend::ScreenProbe;
use senpi_desktop_core::error::ErrorCode;
use senpi_desktop_core::types::{DisplaySelector, ScreenLockState, ScreenState};
use senpi_desktop_safety::{FakeClock, Supervisor};

use super::{Pending, PendingKind, Response};

#[tokio::test]
async fn submitted_long_holds_keep_the_duration_aware_deadline() {
    // Given a real session with a three-second operation margin.
    let session = super::Session::start(
        crate::selection::BackendSelection::FakeScenario(Box::default()),
        crate::timeouts::SessionTimeouts {
            operation: Duration::from_secs(3),
            close: Duration::from_secs(2),
        },
    )
    .unwrap();
    // When a 100-second hold is submitted (no backend input is admitted).
    let pending = session.submit(crate::request::Op::HoldKeys(
        senpi_desktop_core::protocol_params::HoldKeysParams {
            target: "101".into(),
            keys: vec!["shift".into()],
            duration: 100.0,
            opts: None,
        },
    ));
    // Then submit uses the hold budget, not the ordinary operation deadline.
    assert_eq!(pending.budget, Duration::from_secs(103));
    drop(pending);
    session.close().wait().await.unwrap();
}

#[tokio::test]
async fn hold_deadline_waits_for_worker_release_before_timeout_reply() {
    // Given an expired hold with a worker reply still outstanding.
    let supervisor = Supervisor::new(Arc::new(FakeClock::new(0)));
    let signal = supervisor.hold_signal();
    let (reply, replied) = flume::bounded(1);
    let mut pending = Pending::new(PendingKind::Reply(replied), Duration::ZERO);
    pending.deadline = tokio::time::Instant::now() - Duration::from_secs(1);
    pending.cancellation = Some(crate::cancel_on_drop::CancelOnDrop(Arc::clone(&signal)));
    pending.release_budget = Some(Duration::from_secs(2));
    let result = pending.wait();
    tokio::pin!(result);
    // When the deadline cancels the hold without dropping its receiver.
    std::future::poll_fn(|cx| {
        assert!(result.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    assert_eq!(
        signal.check(&supervisor).unwrap_err().code,
        ErrorCode::Cancelled
    );
    // Then it cannot report Timeout until the worker acknowledges cleanup.
    reply.send(Ok(Response::Unit)).unwrap();
    assert_eq!(result.await.unwrap_err().code, ErrorCode::Timeout);
}

#[tokio::test]
async fn a_timeout_names_the_sleep_of_the_display_the_request_aimed_at() {
    // Given a probe whose displays are asleep and a request aimed at display 2.
    let screen = crate::test_support::FakeScreen::default();
    screen.set(senpi_desktop_core::types::ScreenState {
        locked: false,
        display_asleep: true,
    });
    let notes = crate::screen_notes::ScreenNotes::default();
    notes.install(Some(Arc::new(screen.clone())));
    let (_reply, replied) = flume::bounded(1);
    let mut pending = Pending::new(PendingKind::Reply(replied), Duration::ZERO);
    let display = senpi_desktop_core::types::DisplaySelector::Id("2".to_owned());
    pending.notes = Some((notes, Some(display.clone())));
    // When its deadline passes with no reply.
    let error = pending.wait().await.unwrap_err();
    // Then the Timeout says the display is asleep, read for that display.
    assert_eq!(error.code, ErrorCode::Timeout);
    assert!(
        error.message.ends_with(" (the display is asleep)"),
        "{}",
        error.message
    );
    assert_eq!(screen.asked(), [Some(display)]);
}

mod canary {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use senpi_desktop_core::ax::AxBackend;
    use senpi_desktop_core::backend::{Backend, DeliveryMode, PointerEvent};
    use senpi_desktop_core::error::{CoreResult, DesktopError};
    use senpi_desktop_core::frame::FrameGeometry;
    use senpi_desktop_core::keys::KeyName;
    use senpi_desktop_core::types::{
        CaptureCaps, DesktopCapabilities, DesktopDisplay, DesktopSessionOptions, DesktopWindow,
        Target,
    };

    /// Failed while the flag is set. With a gate, re-arming waits until the
    /// test drops its sender, like a backend stuck in the OS.
    struct CanaryBackend(Arc<AtomicBool>, Option<flume::Receiver<()>>);

    impl Backend for CanaryBackend {
        fn capabilities(&mut self) -> DesktopCapabilities {
            DesktopCapabilities {
                stop_reason: self
                    .0
                    .load(Ordering::SeqCst)
                    .then(|| "skylight-canary-failed".into()),
                ..DesktopCapabilities::unavailable()
            }
        }
        fn displays(&mut self) -> CoreResult<Vec<DesktopDisplay>> {
            Ok(Vec::new())
        }
        fn windows(&mut self) -> CoreResult<Vec<DesktopWindow>> {
            Ok(Vec::new())
        }
        fn capture(
            &mut self,
            _: &Target,
            _: &CaptureCaps,
            _: &[String],
        ) -> CoreResult<(image::RgbaImage, FrameGeometry)> {
            Err(DesktopError::capture_failed("unused"))
        }
        fn pointer(
            &mut self,
            _: &Target,
            _: PointerEvent,
            _: &FrameGeometry,
            _: DeliveryMode,
        ) -> CoreResult<()> {
            Ok(())
        }
        fn type_text(&mut self, _: &Target, _: &str, _: DeliveryMode) -> CoreResult<()> {
            Ok(())
        }
        fn key_chord(&mut self, _: &Target, _: &[KeyName], _: DeliveryMode) -> CoreResult<()> {
            Ok(())
        }
        fn raise_window(&mut self, _: &str) -> CoreResult<()> {
            Ok(())
        }
        fn ax(&mut self) -> Option<&mut dyn AxBackend> {
            None
        }
        fn resume_canary(&mut self) {
            if let Some(gate) = &self.1 {
                // Returns once the test drops the sender.
                gate.recv().unwrap_or(());
            }
            self.0.store(false, Ordering::SeqCst);
        }
    }

    struct Factory(Arc<AtomicBool>, Option<flume::Receiver<()>>);

    impl crate::selection::BackendFactory for Factory {
        fn create(&self, _: &DesktopSessionOptions) -> CoreResult<Box<dyn Backend>> {
            Ok(Box::new(CanaryBackend(Arc::clone(&self.0), self.1.clone())))
        }
    }

    #[tokio::test]
    async fn resume_canary_clears_backend_failure_and_refreshes_capabilities() {
        // Given a session whose backend reports a failed canary.
        let failed = Arc::new(AtomicBool::new(true));
        let session = crate::session::Session::start(
            Factory(Arc::clone(&failed), None),
            crate::timeouts::SessionTimeouts::default(),
        )
        .unwrap();
        assert_eq!(
            session.capabilities().stop_reason.as_deref(),
            Some("skylight-canary-failed")
        );
        // When the canary is re-armed.
        assert!(session.resume_canary());
        // Then the cached capabilities are already refreshed on return.
        assert!(!failed.load(Ordering::SeqCst));
        assert_eq!(session.capabilities().stop_reason, None);
        // And a closed session answers at once that nothing was re-armed.
        session.close().wait().await.unwrap();
        assert!(!session.resume_canary());
    }

    #[tokio::test]
    async fn resume_canary_gives_up_on_a_stuck_backend_and_applies_later() {
        // Given a backend that does not come back from re-arming.
        let failed = Arc::new(AtomicBool::new(true));
        let (release, gate) = flume::bounded(0);
        let session = crate::session::Session::start(
            Factory(Arc::clone(&failed), Some(gate)),
            crate::timeouts::SessionTimeouts::default(),
        )
        .unwrap();
        // When the close budget runs out, the caller gets an answer.
        assert!(!session.resume_canary());
        assert_eq!(
            session.capabilities().stop_reason.as_deref(),
            Some("skylight-canary-failed")
        );
        // Then the queued re-arm still applies once the backend returns.
        drop(release);
        session.close().wait().await.unwrap();
        assert_eq!(session.capabilities().stop_reason, None);
    }
}

#[tokio::test]
async fn capabilities_refresh_live_lock_transition_with_denied_capture() {
    struct Probe(std::sync::Arc<std::sync::Mutex<ScreenLockState>>);
    impl ScreenProbe for Probe {
        fn display_status(&self) -> (Option<ScreenLockState>, bool) {
            (Some(*self.0.lock().unwrap()), false)
        }

        fn screen_state(&self, _display: Option<&DisplaySelector>) -> ScreenState {
            ScreenState::default()
        }
    }

    let mut scenario = senpi_desktop_backend_fake::FakeScenario::default();
    scenario.capabilities.capture = false;
    scenario.capabilities.capture_permission = "denied".into();
    let session = super::Session::start(
        crate::selection::BackendSelection::FakeScenario(Box::new(scenario)),
        crate::timeouts::SessionTimeouts::default(),
    )
    .unwrap();
    let state = std::sync::Arc::new(std::sync::Mutex::new(ScreenLockState::Locked));
    session
        .notes
        .install(Some(std::sync::Arc::new(Probe(std::sync::Arc::clone(
            &state,
        )))));

    let locked = session.capabilities();
    assert_eq!(locked.screen_lock_state, Some(ScreenLockState::Locked));
    assert!(locked.screen_locked);
    assert_eq!(locked.display_count, 0);
    assert!(!locked.capture);
    assert_eq!(locked.capture_permission, "denied");

    *state.lock().unwrap() = ScreenLockState::Unknown;
    let unknown = session.capabilities();
    assert_eq!(unknown.screen_lock_state, Some(ScreenLockState::Unknown));
    assert!(!unknown.screen_locked);

    *state.lock().unwrap() = ScreenLockState::Unlocked;
    let unlocked = session.capabilities();
    assert_eq!(unlocked.screen_lock_state, Some(ScreenLockState::Unlocked));
    assert!(!unlocked.screen_locked);

    session.close().wait().await.unwrap();
}
