use account_core::machine_device::{
    MachineAlreadySignedIn, MachineCredentialUnreadable, MachineDeviceOptions,
    MachineHeldByDeviceService, MachineRefusal, refuse_second_machine_device,
};
use account_core::protocol::{Credentials, DeviceRef, Grant, SignInError, Token};
use account_core::session::{
    AccessSnapshot, DeviceServiceHandoff, MachineDeviceState, SessionEnded, SessionError,
};
use futures::FutureExt;
use futures::executor::block_on;
use futures::future::BoxFuture;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const STEPS: &str = "To start over, remove this computer's device on the Devices page if it is still listed, then run omo account forget, then sign in again. omo account forget ends this computer's local sign-in and has its device service forget the device, without signing the device out on the OmO service.";

fn stored() -> Credentials {
    Credentials {
        grant: Grant {
            token: Token {
                access_token: "access".to_string(),
                access_token_expires_at: "2099-01-01T00:00:00.000Z".to_string(),
                refresh_token: "refresh".to_string(),
            },
            device: DeviceRef {
                id: "dev-machine".to_string(),
                name: "Studio Mac".to_string(),
            },
            offline_grant: None,
            owner: None,
            writer_floor: None,
            fresh_authorization_proof: None,
        },
        signing_private_key: "signing".to_string(),
        sealing_private_key: "sealing".to_string(),
        refresh_state: None,
        credential_generation: None,
        account_id: Some("acct_42".to_string()),
        refresh_attempt: None,
    }
}

type Read = Box<dyn Fn() -> Result<Option<Credentials>, SessionError> + Send + Sync>;
type Forget = Box<dyn Fn() -> Result<(), SessionError> + Send + Sync>;

struct Session {
    read: Read,
    forget_fn: Forget,
    forgotten: Arc<AtomicBool>,
    forget_calls: Arc<AtomicUsize>,
}

impl Session {
    fn with_forget(
        mut self,
        forget: impl Fn() -> Result<(), SessionError> + Send + Sync + 'static,
    ) -> Self {
        self.forget_fn = Box::new(forget);
        self
    }

    fn forget_calls(&self) -> usize {
        self.forget_calls.load(Ordering::SeqCst)
    }
}

impl AccessSnapshot for Session {
    fn access_snapshot(&self) -> BoxFuture<'_, Result<Option<Credentials>, SessionError>> {
        if self.forgotten.load(Ordering::SeqCst) {
            return async { Ok(None) }.boxed();
        }
        let read = self.read.as_ref();
        async move { read() }.boxed()
    }

    fn forget(&self) -> BoxFuture<'_, Result<(), SessionError>> {
        self.forget_calls.fetch_add(1, Ordering::SeqCst);
        let outcome = (self.forget_fn)();
        if outcome.is_ok() {
            self.forgotten.store(true, Ordering::SeqCst);
        }
        async move { outcome }.boxed()
    }
}

fn session(
    read: impl Fn() -> Result<Option<Credentials>, SessionError> + Send + Sync + 'static,
) -> Session {
    Session {
        read: Box::new(read),
        forget_fn: Box::new(|| Ok(())),
        forgotten: Arc::new(AtomicBool::new(false)),
        forget_calls: Arc::new(AtomicUsize::new(0)),
    }
}

fn nothing_stored() -> Session {
    session(|| Ok(None))
}

fn ended(code: &str) -> Session {
    let code = code.to_string();
    session(move || {
        Err(SessionError::Ended(SessionEnded::new(
            "ended",
            false,
            code.clone(),
        )))
    })
}

fn unreadable() -> Session {
    session(|| {
        Err(SessionError::InvalidState {
            message: "the stored sign-in does not parse".to_string(),
        })
    })
}

struct Service(MachineDeviceState);

impl DeviceServiceHandoff for Service {
    fn adopt<'a>(&'a self, _: &'a Credentials) -> BoxFuture<'a, ()> {
        async {}.boxed()
    }

    fn forget(&self) -> BoxFuture<'_, ()> {
        async {}.boxed()
    }

    fn machine_device(&self) -> BoxFuture<'_, MachineDeviceState> {
        async move { self.0.clone() }.boxed()
    }
}

fn service(state: MachineDeviceState) -> Service {
    Service(state)
}

fn desktop() -> MachineDeviceState {
    MachineDeviceState::Held {
        device: DeviceRef {
            id: "dev-desktop".to_string(),
            name: "OmO Desktop on Studio".to_string(),
        },
    }
}

fn timed_out() -> MachineDeviceState {
    MachineDeviceState::Unknown {
        reason: "timed_out".to_string(),
        endpoint: None,
    }
}

fn refuse(session: &Session, service: Option<&Service>) -> Result<(), MachineRefusal> {
    block_on(refuse_second_machine_device(
        session,
        service.map(|service| service as &dyn DeviceServiceHandoff),
        MachineDeviceOptions::default(),
    ))
}

fn refuse_with(
    session: &Session,
    service: Option<&Service>,
    options: MachineDeviceOptions,
) -> Result<(), MachineRefusal> {
    block_on(refuse_second_machine_device(
        session,
        service.map(|service| service as &dyn DeviceServiceHandoff),
        options,
    ))
}

fn already(result: Result<(), MachineRefusal>) -> MachineAlreadySignedIn {
    match result {
        Err(MachineRefusal::AlreadySignedIn(refusal)) => refusal,
        other => panic!("expected MachineAlreadySignedIn, got {other:?}"),
    }
}

fn unreadable_refusal(result: Result<(), MachineRefusal>) -> MachineCredentialUnreadable {
    match result {
        Err(MachineRefusal::CredentialUnreadable(refusal)) => refusal,
        other => panic!("expected MachineCredentialUnreadable, got {other:?}"),
    }
}

fn held_by_device_service(result: Result<(), MachineRefusal>) -> MachineHeldByDeviceService {
    match result {
        Err(MachineRefusal::HeldByDeviceService(refusal)) => refusal,
        other => panic!("expected MachineHeldByDeviceService, got {other:?}"),
    }
}

#[test]
fn a_usable_stored_sign_in_refuses_a_new_device_and_names_the_machines_device() {
    let session = session(|| Ok(Some(stored())));
    let refusal = already(refuse(&session, Some(&service(MachineDeviceState::Absent))));
    assert_eq!(
        refusal.message,
        "This computer is already signed in to OmO as Studio Mac, and omo uses that device. Run omo logout first to sign in again."
    );
}

#[test]
fn a_stored_device_name_is_stripped_of_terminal_controls_in_the_refusal() {
    let session = session(|| {
        let mut credentials = stored();
        credentials.grant.device.name = "\x1b[31mStudio\x1b[0m Mac".to_string();
        Ok(Some(credentials))
    });
    assert!(
        already(refuse(&session, None))
            .message
            .contains("as Studio Mac,")
    );
}

#[test]
fn a_device_the_device_service_already_holds_refuses_a_new_device_even_with_an_empty_store() {
    let refusal = already(refuse(&nothing_stored(), Some(&service(desktop()))));
    assert!(refusal.message.contains("OmO Desktop on Studio"));
    assert!(
        refusal
            .message
            .starts_with("This computer's OmO device service already holds its device,")
    );
}

#[test]
fn a_device_service_that_exists_but_cannot_be_read_is_not_absence() {
    let refusal = already(refuse(&nothing_stored(), Some(&service(timed_out()))));
    assert!(
        refusal
            .message
            .contains("is installed but did not answer (timed_out)")
    );
    assert!(!refusal.message.contains("leftover file"));
}

#[test]
fn an_unreadable_device_service_names_its_leftover_endpoint_file() {
    let state = MachineDeviceState::Unknown {
        reason: "refused".to_string(),
        endpoint: Some("/run/omo/device.sock".to_string()),
    };
    let refusal = already(refuse(&nothing_stored(), Some(&service(state))));
    assert!(refusal.message.ends_with(
        "If the device service was removed, delete its leftover file /run/omo/device.sock first."
    ));
}

#[test]
fn an_uncertain_refresh_with_no_device_service_orders_the_start_over_steps() {
    let refusal = already(refuse(
        &ended("refresh_recovery_expired"),
        Some(&service(MachineDeviceState::Absent)),
    ));
    assert_eq!(
        refusal.message,
        format!(
            "This computer's OmO sign-in has a refresh whose outcome is unknown. omo kept its credential and keys and did not register another device. {STEPS}"
        )
    );
}

#[test]
fn an_uncertain_refresh_leads_with_the_desktop_share_when_the_device_service_holds_the_device() {
    let session = ended("refresh_recovery_expired");
    let message = already(refuse(&session, Some(&service(desktop())))).message;
    assert!(message.contains("OmO Desktop on Studio"));
    let share = message.find("share it with omo");
    let forget = message.find("omo account forget");
    assert!(share.is_some() && share < forget);
    assert!(message.contains("so these steps also sign out the device service"));
    assert!(message.contains("If this refusal still appears afterwards, to start over,"));
}

#[test]
fn an_uncertain_refresh_with_an_unreadable_device_service_does_not_order_forget() {
    let refusal = already(refuse(
        &ended("refresh_recovery_expired"),
        Some(&service(timed_out())),
    ));
    assert!(
        refusal
            .message
            .contains("is installed but did not answer (timed_out)")
    );
    assert!(!refusal.message.contains("forget"));
}

#[test]
fn a_locked_store_blocks_a_new_device_and_names_the_unlock() {
    let session = session(|| {
        Err(SessionError::Store {
            message: "locked".to_string(),
        })
    });
    let refusal = unreadable_refusal(refuse(&session, Some(&service(MachineDeviceState::Absent))));
    assert_eq!(
        refusal.message,
        "omo could not read this computer's OmO sign-in (locked), so it did not register another device. Unlock the credential store, then sign in again."
    );
    assert!(!refusal.message.contains("--new-device"));
}

#[test]
fn a_store_message_is_stripped_of_terminal_controls_before_it_is_printed() {
    let session = session(|| {
        Err(SessionError::Store {
            message: "\x1b[2Jlocked".to_string(),
        })
    });
    let refusal = unreadable_refusal(refuse(&session, None));
    assert!(refusal.message.contains("sign-in (locked), so"));
}

#[test]
fn an_unreadable_stored_sign_in_refuses_with_one_recovery_chosen_by_what_the_device_service_holds()
{
    let session = unreadable();
    let absent_message = format!(
        "omo could not read this computer's stored OmO sign-in, so it did not register another device. {STEPS}"
    );
    assert_eq!(
        unreadable_refusal(refuse(&session, Some(&service(MachineDeviceState::Absent)))).message,
        absent_message
    );
    assert_eq!(
        unreadable_refusal(refuse(&session, None)).message,
        absent_message
    );
    assert_eq!(
        unreadable_refusal(refuse(&session, Some(&service(desktop())))).message,
        format!(
            "{absent_message} This computer's OmO device service holds that device, OmO Desktop on Studio, so these steps also sign out the device service, and the OmO desktop app if it is installed, on this computer."
        )
    );
    let unknown = already(refuse(&session, Some(&service(timed_out()))));
    assert!(
        unknown
            .message
            .contains("is installed but did not answer (timed_out)")
    );
}

#[test]
fn an_unreadable_stored_sign_in_never_prints_the_stores_own_sentence() {
    let refusal = unreadable_refusal(refuse(&unreadable(), None));
    assert!(!refusal.message.contains("does not parse"));
}

#[test]
fn a_machine_with_no_device_anywhere_may_enroll() {
    assert!(
        refuse(
            &nothing_stored(),
            Some(&service(MachineDeviceState::Absent))
        )
        .is_ok()
    );
    assert!(refuse(&nothing_stored(), None).is_ok());
}

#[test]
fn a_device_service_that_does_not_report_a_device_holds_none() {
    struct Bare;
    impl DeviceServiceHandoff for Bare {
        fn adopt<'a>(&'a self, _: &'a Credentials) -> BoxFuture<'a, ()> {
            async {}.boxed()
        }

        fn forget(&self) -> BoxFuture<'_, ()> {
            async {}.boxed()
        }
    }
    let result = block_on(refuse_second_machine_device(
        &nothing_stored(),
        Some(&Bare as &dyn DeviceServiceHandoff),
        MachineDeviceOptions::default(),
    ));
    assert!(result.is_ok());
}

#[test]
fn a_stored_sign_in_the_service_ended_no_longer_counts_so_the_machine_may_enroll_again() {
    for code in ["device_revoked", "account_deleted", "reauth_required"] {
        let session =
            session(move || Err(SessionError::Ended(SessionEnded::new("ended", true, code))));
        assert!(refuse(&session, Some(&service(MachineDeviceState::Absent))).is_ok());
    }
}

#[test]
fn an_ended_sign_in_still_meets_a_device_the_device_service_holds() {
    let refusal = already(refuse(&ended("device_revoked"), Some(&service(desktop()))));
    assert!(refusal.message.contains("OmO Desktop on Studio"));
}

#[test]
fn any_other_read_error_is_passed_through_unchanged() {
    let session = session(|| {
        Err(SessionError::Other(Box::new(SignInError::new(
            "boom", true,
        ))))
    });
    match refuse(&session, Some(&service(desktop()))) {
        Err(MachineRefusal::Session(SessionError::Other(error))) => {
            assert_eq!(error.to_string(), "boom");
        }
        other => panic!("expected the read error, got {other:?}"),
    }
}

// #13858: a held uncertain refresh had no way forward but a terminal `omo account forget`, which
// an app acting for the owner must never run unasked. `startOver` is that owner-confirmed step,
// and it never signs another app out.
#[test]
fn start_over_with_no_device_service_holding_forgets_the_uncertain_item_and_proceeds() {
    let session = ended("refresh_recovery_expired");
    let result = refuse_with(
        &session,
        Some(&service(MachineDeviceState::Absent)),
        MachineDeviceOptions { start_over: true },
    );
    assert!(result.is_ok());
    assert_eq!(session.forget_calls(), 1);
    assert!(matches!(block_on(session.access_snapshot()), Ok(None)));
}

#[test]
fn start_over_fails_closed_when_forget_returns_a_store_error() {
    let session = ended("refresh_recovery_expired").with_forget(|| {
        Err(SessionError::Store {
            message: "keychain locked".to_string(),
        })
    });
    let result = refuse_with(
        &session,
        Some(&service(MachineDeviceState::Absent)),
        MachineDeviceOptions { start_over: true },
    );
    assert!(matches!(
        result,
        Err(MachineRefusal::Session(SessionError::Store { message })) if message == "keychain locked"
    ));
    assert_eq!(session.forget_calls(), 1);
    assert!(matches!(
        block_on(session.access_snapshot()),
        Err(SessionError::Ended(ended)) if ended.code == "refresh_recovery_expired"
    ));
}

#[test]
fn start_over_with_the_device_service_holding_refuses_and_forgets_nothing() {
    let session = ended("refresh_recovery_expired");
    let refusal = held_by_device_service(refuse_with(
        &session,
        Some(&service(desktop())),
        MachineDeviceOptions { start_over: true },
    ));
    assert!(refusal.message.contains("OmO Desktop on Studio"));
    assert!(refusal.message.contains("so omo did not start over"));
    assert_eq!(session.forget_calls(), 0);
    assert!(matches!(
        block_on(session.access_snapshot()),
        Err(SessionError::Ended(ended)) if ended.code == "refresh_recovery_expired"
    ));
}

#[test]
fn start_over_with_unknown_device_service_refuses_and_forgets_nothing() {
    let session = ended("refresh_recovery_expired");
    let refusal = already(refuse_with(
        &session,
        Some(&service(MachineDeviceState::Unknown {
            reason: "timed out".to_string(),
            endpoint: None,
        })),
        MachineDeviceOptions { start_over: true },
    ));
    assert!(refusal.message.contains("did not answer"));
    assert!(refusal.message.contains("timed out"));
    assert_eq!(session.forget_calls(), 0);
    assert!(matches!(
        block_on(session.access_snapshot()),
        Err(SessionError::Ended(ended)) if ended.code == "refresh_recovery_expired"
    ));
}

#[test]
fn start_over_with_unreadable_credential_refuses_and_forgets_nothing() {
    let session = session(|| {
        Err(SessionError::InvalidState {
            message: "corrupt".to_string(),
        })
    });
    let refusal = unreadable_refusal(refuse_with(
        &session,
        Some(&service(MachineDeviceState::Absent)),
        MachineDeviceOptions { start_over: true },
    ));
    assert!(
        refusal
            .message
            .contains("could not read this computer's stored OmO sign-in")
    );
    assert_eq!(session.forget_calls(), 0);
}

#[test]
fn a_usable_sign_in_is_never_started_over_it_refuses_as_already_signed_in() {
    let session = session(|| Ok(Some(stored())));
    let result = refuse_with(
        &session,
        Some(&service(MachineDeviceState::Absent)),
        MachineDeviceOptions { start_over: true },
    );
    assert!(matches!(result, Err(MachineRefusal::AlreadySignedIn(_))));
    assert_eq!(session.forget_calls(), 0);
    let stored = block_on(session.access_snapshot())
        .expect("read")
        .expect("stored");
    assert_eq!(stored.grant.device.id, "dev-machine");
}

#[test]
fn without_start_over_an_uncertain_item_still_refuses_with_the_terminal_steps() {
    let session = ended("refresh_recovery_expired");
    let refused = already(refuse(&session, Some(&service(MachineDeviceState::Absent))));
    assert_eq!(
        refused.message,
        format!(
            "This computer's OmO sign-in has a refresh whose outcome is unknown. omo kept its credential and keys and did not register another device. {STEPS}"
        )
    );
    assert_eq!(session.forget_calls(), 0);
    assert!(matches!(
        block_on(session.access_snapshot()),
        Err(SessionError::Ended(ended)) if ended.code == "refresh_recovery_expired"
    ));
}
