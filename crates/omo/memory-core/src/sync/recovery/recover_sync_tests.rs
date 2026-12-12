//! Source: packages/omo-native/test/sync-cli-recover-switch.test.ts (the engine half).

use super::{
    RecoveryError, bridge::create_recovery_bridge, recover::*, recover_sync::*, testing::*,
    write_hold::*,
};
use crate::sync::{
    account::{
        device_switch::{is_device_sync_off, is_device_sync_off_for_device},
        http::create_account_http,
        pairing_http::*,
    },
    crypto::{entry::SyncAuthor, rejection::RejectionCounter, signatures::sha256_b64},
    engine::{
        adapters::http_transport::{
            HttpClient, HttpRequest, HttpResponse, HttpTransportOptions, StreamResponse,
        },
        error::EngineError,
        ports::PortFuture,
    },
    keyring_port::DeviceKeyring,
};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

struct Service {
    /// A path substring that answers 503 instead of 204, so that switch call fails.
    fail: RefCell<Option<&'static str>>,
    /// Every request this service answered, in call order: method, path, body.
    seen: RefCell<Vec<(String, String, Value)>>,
}

impl HttpClient for Service {
    fn send(&self, request: HttpRequest) -> PortFuture<'_, HttpResponse> {
        Box::pin(async move {
            let path = request.url.replace("https://test.invalid", "");
            let body: Value = match request.body.as_deref() {
                Some(raw) => serde_json::from_slice(raw)
                    .map_err(|error| RecoveryError::Port(Box::new(error)))?,
                None => Value::Null,
            };
            self.seen
                .borrow_mut()
                .push((request.method.to_string(), path.clone(), body));
            let fail = *self.fail.borrow();
            let failed = fail.is_some_and(|fail| path.contains(fail));
            Ok(HttpResponse {
                status: if failed { 503 } else { 204 },
                body: Vec::new(),
            })
        })
    }
    fn open_stream(&self, _request: HttpRequest) -> PortFuture<'_, StreamResponse> {
        Box::pin(async { Err(EngineError::Other("unused stream".into())) })
    }
}

fn pairing(service: Rc<Service>) -> PairingHttp {
    create_pairing_http(create_account_http(HttpTransportOptions {
        base_url: "https://test.invalid".into(),
        token: Rc::new(|| Box::pin(async { Ok("token".into()) })),
        client: service,
    }))
}

/// Attributes the fixture server's appends to `fresh`, so the join and rotation it stores are that
/// device's.
fn author_as(server: &mut Server, fresh: &dyn DeviceKeyring) {
    let p = principal(fresh);
    server.author = SyncAuthor::Device {
        id: p.id,
        sealing_public_key: p.sealing_public_key,
        signing_public_key: p.signing_public_key,
    };
}

fn off_mark(pin_dir: &Path, account: &str) -> PathBuf {
    pin_dir
        .join("sync-off")
        .join(sha256_b64(account.as_bytes()))
}

/// The mark `disable_sync` leaves: the service device id that is now switched off.
fn mark_sync_off(pin_dir: &Path, account: &str, service_device_id: &str) {
    let mark = off_mark(pin_dir, account);
    std::fs::create_dir_all(mark.parent().expect("mark parent")).expect("mark dir");
    std::fs::write(mark, service_device_id.as_bytes()).expect("mark");
}

#[tokio::test]
async fn a_recovered_device_turns_both_switches_on_and_clears_its_off_mark() {
    // Given a fresh device that can recover, and an off mark an earlier disable left here.
    let dir = tempfile::tempdir().expect("state");
    let member = device(11);
    let fresh = device(12);
    let mut server = Server::new(&member, dir.path());
    author_as(&mut server, &fresh);
    let bridge = create_recovery_bridge(Arc::new(Authenticator::enrolled()), device(12));
    let mut rejections = RejectionCounter::default();
    let service = Rc::new(Service {
        fail: RefCell::new(None),
        seen: RefCell::new(Vec::new()),
    });
    let pairing = pairing(Rc::clone(&service));
    mark_sync_off(dir.path(), ACCOUNT, "svc-fresh");
    assert!(is_device_sync_off_for_device(dir.path(), ACCOUNT, "svc-fresh").expect("off mark"));
    // When recovery completes and the switches are turned on afterwards.
    let outcome = recover_and_turn_on_sync(RecoverSyncInput {
        recover: RecoverInput {
            account: ACCOUNT,
            rp_id: RP,
            keyring: &fresh,
            bridge: Some(&bridge),
            transport: &server,
            rejections: &mut rejections,
            state_dir: dir.path(),
            acknowledge_unknown_credential: false,
            on_event: None,
        },
        service_device_id: "svc-fresh",
        pairing: &pairing,
        on_switch_failed: None,
    })
    .await
    .expect("recover");
    // Then the recovery landed and both switches are on, in enable's order.
    assert_eq!(
        outcome,
        RecoverSyncOutcome {
            outcome: RecoverOutcome::Recovered {
                epoch: 2,
                credential_id: "first".into()
            },
            sync: Some(RecoverSync::On),
        }
    );
    assert_eq!(
        *service.seen.borrow(),
        vec![
            (
                "PUT".to_owned(),
                "/v1/account/sync".to_owned(),
                json!({"enabled": true})
            ),
            (
                "PUT".to_owned(),
                "/v1/devices/svc-fresh/sync".to_owned(),
                json!({"enabled": true})
            ),
        ]
    );
    assert!(!is_device_sync_off(dir.path(), ACCOUNT).expect("off mark"));
    assert!(!is_device_sync_off_for_device(dir.path(), ACCOUNT, "svc-fresh").expect("off mark"));
}

#[tokio::test]
async fn a_refused_recovery_touches_neither_switch() {
    // Given a bridge that cannot use a passkey, so recovery refuses before it starts.
    let dir = tempfile::tempdir().expect("state");
    let member = device(11);
    let fresh = device(12);
    let server = Server::new(&member, dir.path());
    let bridge = create_recovery_bridge(
        Arc::new(Authenticator {
            credential: "first".into(),
            supported: false,
        }),
        device(12),
    );
    let mut rejections = RejectionCounter::default();
    let service = Rc::new(Service {
        fail: RefCell::new(None),
        seen: RefCell::new(Vec::new()),
    });
    let pairing = pairing(Rc::clone(&service));
    // When the recover-and-switch path runs.
    let outcome = recover_and_turn_on_sync(RecoverSyncInput {
        recover: RecoverInput {
            account: ACCOUNT,
            rp_id: RP,
            keyring: &fresh,
            bridge: Some(&bridge),
            transport: &server,
            rejections: &mut rejections,
            state_dir: dir.path(),
            acknowledge_unknown_credential: false,
            on_event: None,
        },
        service_device_id: "svc-fresh",
        pairing: &pairing,
        on_switch_failed: None,
    })
    .await
    .expect("recover");
    // Then the refusal carries no switch answer and no request was sent.
    assert_eq!(
        outcome,
        RecoverSyncOutcome {
            outcome: RecoverOutcome::Refused(RecoverRefusalReason::Local(
                RecoverLocalRefusal::ApprovalRequired
            )),
            sync: None,
        }
    );
    assert!(service.seen.borrow().is_empty());
}

#[tokio::test]
async fn a_read_only_join_leaves_both_switches_off() {
    // Given a server that withholds the rotation, so the join lands read-only.
    let dir = tempfile::tempdir().expect("state");
    let member = device(11);
    let fresh = device(12);
    let mut server = Server::new(&member, dir.path());
    author_as(&mut server, &fresh);
    server.refuse_rotation = true;
    let bridge = create_recovery_bridge(Arc::new(Authenticator::enrolled()), device(12));
    let mut rejections = RejectionCounter::default();
    let service = Rc::new(Service {
        fail: RefCell::new(None),
        seen: RefCell::new(Vec::new()),
    });
    let pairing = pairing(Rc::clone(&service));
    // When the recover-and-switch path runs.
    let outcome = recover_and_turn_on_sync(RecoverSyncInput {
        recover: RecoverInput {
            account: ACCOUNT,
            rp_id: RP,
            keyring: &fresh,
            bridge: Some(&bridge),
            transport: &server,
            rejections: &mut rejections,
            state_dir: dir.path(),
            acknowledge_unknown_credential: false,
            on_event: None,
        },
        service_device_id: "svc-fresh",
        pairing: &pairing,
        on_switch_failed: None,
    })
    .await
    .expect("recover");
    // Then the read-only join keeps its write hold and neither switch changed.
    assert_eq!(
        outcome,
        RecoverSyncOutcome {
            outcome: RecoverOutcome::JoinedReadOnly {
                credential_id: "first".into()
            },
            sync: None,
        }
    );
    assert!(matches!(
        load_write_hold(dir.path(), ACCOUNT).expect("hold"),
        WriteHold::Held { .. }
    ));
    assert!(service.seen.borrow().is_empty());
}

#[tokio::test]
async fn a_failed_device_switch_still_reports_the_recovery_and_says_sync_is_off() {
    // Given a service whose device switch call fails.
    let dir = tempfile::tempdir().expect("state");
    let member = device(11);
    let fresh = device(12);
    let mut server = Server::new(&member, dir.path());
    author_as(&mut server, &fresh);
    let bridge = create_recovery_bridge(Arc::new(Authenticator::enrolled()), device(12));
    let mut rejections = RejectionCounter::default();
    let service = Rc::new(Service {
        fail: RefCell::new(Some("/v1/devices")),
        seen: RefCell::new(Vec::new()),
    });
    let pairing = pairing(Rc::clone(&service));
    let reported = RefCell::new(Vec::new());
    let report = |error: &EngineError| {
        reported.borrow_mut().push(match error {
            EngineError::Account(account) => Some((account.code.clone(), account.status)),
            _ => None,
        })
    };
    let on_switch_failed: &dyn Fn(&EngineError) = &report;
    // When the recover-and-switch path runs.
    let outcome = recover_and_turn_on_sync(RecoverSyncInput {
        recover: RecoverInput {
            account: ACCOUNT,
            rp_id: RP,
            keyring: &fresh,
            bridge: Some(&bridge),
            transport: &server,
            rejections: &mut rejections,
            state_dir: dir.path(),
            acknowledge_unknown_credential: false,
            on_event: None,
        },
        service_device_id: "svc-fresh",
        pairing: &pairing,
        on_switch_failed: Some(on_switch_failed),
    })
    .await
    .expect("recover");
    // Then the recovery is still complete, sync is off, and the cause was reported.
    assert_eq!(
        outcome,
        RecoverSyncOutcome {
            outcome: RecoverOutcome::Recovered {
                epoch: 2,
                credential_id: "first".into()
            },
            sync: Some(RecoverSync::Off),
        }
    );
    assert_eq!(
        *reported.borrow(),
        vec![Some(("unavailable".to_owned(), 503))]
    );
}

#[tokio::test]
async fn a_failed_account_switch_never_touches_the_device_switch() {
    // Given a service whose account switch call fails.
    let dir = tempfile::tempdir().expect("state");
    let member = device(11);
    let fresh = device(12);
    let mut server = Server::new(&member, dir.path());
    author_as(&mut server, &fresh);
    let bridge = create_recovery_bridge(Arc::new(Authenticator::enrolled()), device(12));
    let mut rejections = RejectionCounter::default();
    let service = Rc::new(Service {
        fail: RefCell::new(Some("/v1/account/sync")),
        seen: RefCell::new(Vec::new()),
    });
    let pairing = pairing(Rc::clone(&service));
    // When the recover-and-switch path runs.
    let outcome = recover_and_turn_on_sync(RecoverSyncInput {
        recover: RecoverInput {
            account: ACCOUNT,
            rp_id: RP,
            keyring: &fresh,
            bridge: Some(&bridge),
            transport: &server,
            rejections: &mut rejections,
            state_dir: dir.path(),
            acknowledge_unknown_credential: false,
            on_event: None,
        },
        service_device_id: "svc-fresh",
        pairing: &pairing,
        on_switch_failed: None,
    })
    .await
    .expect("recover");
    // Then only the account switch was attempted.
    assert_eq!(outcome.sync, Some(RecoverSync::Off));
    assert_eq!(service.seen.borrow().len(), 1);
    assert_eq!(service.seen.borrow()[0].1, "/v1/account/sync");
}
