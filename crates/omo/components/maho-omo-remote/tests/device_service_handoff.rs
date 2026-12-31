//! omo#14471 hand-off failure reporting, ported from the upstream
//! `omo-native/test/device-service-handoff.test.ts` and the hand-off part of
//! `login-handover-failure.test.ts`: a key hand-over that does not reach the device
//! service says so with the typed cause and the step that clears it, instead of
//! being flattened into "not running".
//!
//! The component-level persisted `notHanded()` getter from row 10 is not ported
//! here: it would need a new field on `CliDeviceServiceHandoff`, which the
//! exhaustive struct literals in `tests/account_cli.rs` cannot accept. The log line, which is the behaviour the fork delivers and the
//! hosted login guard would read, is asserted instead.

use std::sync::{Arc, Mutex, PoisonError};

use device_service_core::hand_device_keys::device_service_endpoint_path;
use device_service_core::local_api::LocalApiError;
use maho_omo_remote::account_store::{BoxFuture, Credentials};
use maho_omo_remote::context::LineSink;
use maho_omo_remote::device_service_handoff::{
    CliDeviceServiceHandoff, DeviceServiceHandoff, HandoffClient, HeldDeviceCredential,
    forget_device_service,
};
use serde_json::{Value, json};
use tempfile::TempDir;

const REFUSED_ADOPT: &str = "synthetic adopt refusal";

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn credential(account_id: Option<&str>) -> Credentials {
    let mut value = json!({
        "accessToken": "at-dev-self",
        "accessTokenExpiresAt": "2099-01-01T00:00:00Z",
        "refreshToken": "rt-1",
        "device": { "id": "dev-self", "name": "This Mac" },
        "signingPrivateKey": "c2lnbmluZw==",
        "sealingPrivateKey": "c2VhbGluZw==",
    });
    if let Some(account_id) = account_id {
        value["accountId"] = json!(account_id);
    }
    Credentials::parse(&value).expect("valid credential")
}

fn endpoint_dir() -> (TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_dir = dir.path().join("ds");
    std::fs::create_dir_all(&state_dir).expect("state dir");
    let endpoint = device_service_endpoint_path(&state_dir);
    std::fs::write(&endpoint, b"").expect("endpoint file");
    (dir, state_dir)
}

struct FakeHandoffClient {
    adopted: Arc<Mutex<Vec<String>>>,
    refuse_reason: Option<String>,
}

impl HandoffClient for FakeHandoffClient {
    fn service_version(&self) -> &str {
        "0.1.3"
    }

    fn status(&self) -> BoxFuture<'_, Result<Value, LocalApiError>> {
        Box::pin(async { Ok(json!({ "state": "connected", "device": { "id": "dev-self" } })) })
    }

    fn adopt(
        &self,
        credential: &HeldDeviceCredential,
    ) -> BoxFuture<'_, Result<Value, LocalApiError>> {
        let adopted = Arc::clone(&self.adopted);
        let refuse = self.refuse_reason.clone();
        let account = credential.account.clone();
        Box::pin(async move {
            lock(&adopted).push(account);
            match refuse {
                Some(reason) => Err(LocalApiError::new("refused", reason)),
                None => Ok(json!({ "adopted": true })),
            }
        })
    }

    fn forget(&self) -> BoxFuture<'_, Result<(), LocalApiError>> {
        Box::pin(async { Ok(()) })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

#[tokio::test]
async fn dead_endpoint_connect_failure_names_cause_and_remediation() {
    let (_tmp, state_dir) = endpoint_dir();
    let logs = Arc::new(Mutex::new(Vec::new()));
    let logs_ref = Arc::clone(&logs);
    let handoff = CliDeviceServiceHandoff {
        api: "http://127.0.0.1:9".into(),
        state_dir,
        log: Arc::new(move |line: &str| lock(&logs_ref).push(line.to_owned())),
        connect: Arc::new(|| {
            Box::pin(async {
                Err(LocalApiError::new(
                    "service_not_running",
                    "connect ECONNREFUSED 127.0.0.1:1",
                ))
            })
        }),
        fetch_account: Arc::new(|_, _| {
            Box::pin(async { Ok("acct_should_not_be_fetched".to_owned()) })
        }),
    };

    handoff.adopt(&credential(Some("acct_42"))).await;

    let lines = lock(&logs).clone();
    let expected = "OmO device service: this sign-in did not reach it, so remote sessions stay signed out on this device: the device service is not running (dead_endpoint: connect ECONNREFUSED 127.0.0.1:1). Run `mhc remote enable`, then start mhc once to hand the sign-in over.";
    assert_eq!(lines, vec![expected]);
}

#[tokio::test]
async fn account_read_failure_is_reported_as_not_handed() {
    let (_tmp, state_dir) = endpoint_dir();
    let logs = Arc::new(Mutex::new(Vec::new()));
    let connect_calls = Arc::new(Mutex::new(0u32));
    let logs_ref = Arc::clone(&logs);
    let connect_calls_ref = Arc::clone(&connect_calls);
    let handoff = CliDeviceServiceHandoff {
        api: "http://127.0.0.1:9".into(),
        state_dir,
        log: Arc::new(move |line: &str| lock(&logs_ref).push(line.to_owned())),
        connect: Arc::new(move || {
            *lock(&connect_calls_ref) += 1;
            Box::pin(async {
                Err(LocalApiError::new(
                    "failed",
                    "never reached: the account read fails first",
                ))
            })
        }),
        fetch_account: Arc::new(|_, _| {
            Box::pin(async { Err::<String, String>("the account read failed (500)".to_owned()) })
        }),
    };

    // No account id: adopt reads it from the service, and that read fails.
    handoff.adopt(&credential(None)).await;

    let lines = lock(&logs).clone();
    let expected = "OmO device service: this sign-in did not reach it, so remote sessions stay signed out on this device: the account read failed (500). Run `mhc remote enable`, then start mhc once to hand the sign-in over.";
    assert_eq!(lines, vec![expected]);
    // The connect closure must never run: the account read fails first.
    assert_eq!(*lock(&connect_calls), 0);
}

#[tokio::test]
async fn refused_adopt_is_reported_with_the_refusal_and_remediation() {
    let (_tmp, state_dir) = endpoint_dir();
    let logs = Arc::new(Mutex::new(Vec::new()));
    let adopted = Arc::new(Mutex::new(Vec::new()));
    let logs_ref = Arc::clone(&logs);
    let adopted_ref = Arc::clone(&adopted);
    let handoff = CliDeviceServiceHandoff {
        api: "http://127.0.0.1:9".into(),
        state_dir,
        log: Arc::new(move |line: &str| lock(&logs_ref).push(line.to_owned())),
        connect: Arc::new(move || {
            let adopted = Arc::clone(&adopted_ref);
            Box::pin(async move {
                Ok(Box::new(FakeHandoffClient {
                    adopted,
                    refuse_reason: Some(REFUSED_ADOPT.to_owned()),
                }) as Box<dyn HandoffClient>)
            })
        }),
        fetch_account: Arc::new(|_, _| Box::pin(async { Ok("acct_42".to_owned()) })),
    };

    handoff.adopt(&credential(Some("acct_42"))).await;

    let lines = lock(&logs).clone();
    assert_eq!(lines.len(), 1, "expected one remediation line: {lines:?}");
    let line = &lines[0];
    assert!(line.contains("did not reach it"), "line was: {line}");
    assert!(line.contains(REFUSED_ADOPT), "line was: {line}");
    assert!(line.contains("mhc remote enable"), "line was: {line}");
    assert!(
        line.contains("signed out"),
        "the sign-in is told remote sessions stay signed out: {line}"
    );
    // The fake service saw exactly one adopt attempt carrying the in-memory account.
    let seen = lock(&adopted).clone();
    assert_eq!(seen, vec!["acct_42".to_owned()]);
}

#[tokio::test]
async fn running_service_adopt_reports_no_failure() {
    let (_tmp, state_dir) = endpoint_dir();
    let logs = Arc::new(Mutex::new(Vec::new()));
    let adopted = Arc::new(Mutex::new(Vec::new()));
    let logs_ref = Arc::clone(&logs);
    let adopted_ref = Arc::clone(&adopted);
    let handoff = CliDeviceServiceHandoff {
        api: "http://127.0.0.1:9".into(),
        state_dir,
        log: Arc::new(move |line: &str| lock(&logs_ref).push(line.to_owned())),
        connect: Arc::new(move || {
            let adopted = Arc::clone(&adopted_ref);
            Box::pin(async move {
                Ok(Box::new(FakeHandoffClient {
                    adopted,
                    refuse_reason: None,
                }) as Box<dyn HandoffClient>)
            })
        }),
        fetch_account: Arc::new(|_, _| Box::pin(async { Ok("acct_42".to_owned()) })),
    };

    handoff.adopt(&credential(Some("acct_42"))).await;

    assert!(
        lock(&logs).is_empty(),
        "a successful adopt logs no failure line"
    );
    assert_eq!(lock(&adopted).len(), 1);
}

/// omo#17814: logout with no device service running clears the local identity file OmO Desktop reads,
/// so the signed-out device is not shown as still held by the service.
#[tokio::test]
async fn logout_without_a_running_service_clears_the_local_device_identity() {
    let (_tmp, state_dir) = endpoint_dir();
    let endpoint = device_service_endpoint_path(&state_dir);
    std::fs::remove_file(&endpoint).expect("remove endpoint");
    let identity = state_dir.join("device-identity.json");
    std::fs::write(&identity, b"{}").expect("identity file");
    let logs = Arc::new(Mutex::new(Vec::new()));
    let logs_ref = Arc::clone(&logs);
    let log: LineSink = Arc::new(move |line: &str| lock(&logs_ref).push(line.to_owned()));

    forget_device_service::<FakeHandoffClient, _, _>(
        &state_dir,
        || {
            Box::pin(async {
                Err::<FakeHandoffClient, _>(LocalApiError::new("failed", "connect must not run"))
            })
        },
        Some(&log),
    )
    .await
    .expect("forget succeeds without a running service");

    assert!(
        !identity.exists(),
        "the stale local device identity is gone"
    );
    assert_eq!(
        lock(&logs).clone(),
        vec![
            "OmO device service: it was not running during logout; cleared the local device identity"
                .to_owned()
        ]
    );
}

/// omo#17814: the endpoint file is there but nothing answers on it (a stopped service): the identity
/// file is cleared as well, without the no-endpoint announcement.
#[tokio::test]
async fn logout_with_a_stopped_service_clears_the_local_device_identity() {
    let (_tmp, state_dir) = endpoint_dir();
    let identity = state_dir.join("device-identity.json");
    std::fs::write(&identity, b"{}").expect("identity file");
    let logs = Arc::new(Mutex::new(Vec::new()));
    let logs_ref = Arc::clone(&logs);
    let log: LineSink = Arc::new(move |line: &str| lock(&logs_ref).push(line.to_owned()));

    forget_device_service::<FakeHandoffClient, _, _>(
        &state_dir,
        || {
            Box::pin(async {
                Err::<FakeHandoffClient, _>(LocalApiError::new(
                    "service_not_running",
                    "dead endpoint",
                ))
            })
        },
        Some(&log),
    )
    .await
    .expect("forget succeeds with a stopped service");

    assert!(
        !identity.exists(),
        "the stale local device identity is gone"
    );
    let lines = lock(&logs).clone();
    assert!(
        lines
            .iter()
            .all(|line| !line.contains("cleared the local device identity")),
        "the stopped-service clearing is silent: {lines:?}"
    );
}

/// omo#17814: a connect failure that does not prove the service stopped (here a generic `failed`)
/// keeps the local device identity: the service may still be running and holding the device.
#[tokio::test]
async fn logout_after_an_unconfirmed_connect_failure_keeps_the_local_device_identity() {
    let (_tmp, state_dir) = endpoint_dir();
    let identity = state_dir.join("device-identity.json");
    std::fs::write(&identity, b"{}").expect("identity file");
    let logs = Arc::new(Mutex::new(Vec::new()));
    let logs_ref = Arc::clone(&logs);
    let log: LineSink = Arc::new(move |line: &str| lock(&logs_ref).push(line.to_owned()));

    forget_device_service::<FakeHandoffClient, _, _>(
        &state_dir,
        || {
            Box::pin(async {
                Err::<FakeHandoffClient, _>(LocalApiError::new(
                    "failed",
                    "handshake did not complete",
                ))
            })
        },
        Some(&log),
    )
    .await
    .expect("forget succeeds even when the connect fails");

    assert!(
        identity.exists(),
        "an unconfirmed failure must leave the local device identity alone"
    );
    let lines = lock(&logs).clone();
    assert!(
        lines
            .iter()
            .any(|line| line.contains("failed") && line.contains("treated as not running")),
        "the connect failure is still reported: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .all(|line| !line.contains("cleared the local device identity")),
        "nothing was cleared: {lines:?}"
    );
}

/// omo#17814: an identity path that cannot be removed never fails the logout, but is reported with
/// its path so a stale identity is not left without a trace.
#[tokio::test]
async fn logout_reports_a_local_device_identity_it_could_not_clear() {
    let (_tmp, state_dir) = endpoint_dir();
    let identity = state_dir.join("device-identity.json");
    std::fs::create_dir(&identity).expect("identity path as a directory");
    let logs = Arc::new(Mutex::new(Vec::new()));
    let logs_ref = Arc::clone(&logs);
    let log: LineSink = Arc::new(move |line: &str| lock(&logs_ref).push(line.to_owned()));

    forget_device_service::<FakeHandoffClient, _, _>(
        &state_dir,
        || {
            Box::pin(async {
                Err::<FakeHandoffClient, _>(LocalApiError::new(
                    "service_not_running",
                    "dead endpoint",
                ))
            })
        },
        Some(&log),
    )
    .await
    .expect("forget succeeds even when the identity cannot be removed");

    let lines = lock(&logs).clone();
    assert!(
        lines.iter().any(
            |line| line.contains("could not clear the local device identity")
                && line.contains("device-identity.json")
        ),
        "the failed removal is reported with the path: {lines:?}"
    );
}
