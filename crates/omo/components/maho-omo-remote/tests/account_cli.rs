use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use device_service_core::hand_device_keys::device_service_endpoint_path;
use device_service_core::local_api::LocalApiError;
use maho_omo_remote::account_cli::{
    AccountCommandDependencies, RefreshOutcome, account_store_failure, logout_account_session,
    run_account_verb,
};
use maho_omo_remote::account_devices::{AccountRequest, DEVICES_USAGE};
use maho_omo_remote::account_store::{
    AccountCredentialStore, AccountExit, AccountStoreError, BoxFuture, CredentialDevice,
    Credentials, FileAccountCredentialStore, clear_signed_out_marker, credential_id,
    retire_sync_pin_on_discard, signed_out_marker_path, write_signed_out_marker,
};
use maho_omo_remote::device_service_handoff::{
    CliDeviceServiceHandoff, DeviceServiceHandoff, HandOverRenew, HandoffClient,
    HeldDeviceCredential, MachineDeviceState,
};
use memory_core::sync::crypto::signatures::sha256_b64;
use serde_json::{Value, json};

/// Writes the trust pin `load_trust_anchor` reads, in the shape `parse_pin` accepts: a 32-byte digest
/// in base64url without padding, which 43 `A` characters are.
fn pin_join(pin_dir: &Path, account: &str) {
    const DIGEST: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    let dir = pin_dir
        .join("trust-anchor")
        .join(sha256_b64(account.as_bytes()));
    std::fs::create_dir_all(&dir).expect("pin dir");
    let pin = format!(
        "{{\"version\":1,\"account\":\"{account}\",\"genesis_digest\":\"{DIGEST}\",\"pinned_by\":\"pairing\",\"pinned_at\":{{\"seq\":2,\"keyring_link\":\"{DIGEST}\"}}}}\n"
    );
    std::fs::write(dir.join("pin.json"), pin).expect("pin file");
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

const NOW_MS: i64 = 1_795_745_000_000;

fn iso_at(offset_ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(NOW_MS + offset_ms)
        .expect("timestamp")
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn credential(device_id: &str, expires_offset_ms: i64, refresh_token: &str) -> Credentials {
    let value = json!({
        "accessToken": format!("at-{device_id}"),
        "accessTokenExpiresAt": iso_at(expires_offset_ms),
        "refreshToken": refresh_token,
        "device": { "id": device_id, "name": format!("device {device_id}") },
        "signingPrivateKey": "c2lnbmluZw==",
        "sealingPrivateKey": "c2VhbGluZw==",
    });
    Credentials::parse(&value).expect("valid credential")
}

fn credential_with_account(device_id: &str, account_id: &str) -> Credentials {
    let mut cred = credential(device_id, 3_600_000, "rt-1");
    cred.account_id = Some(account_id.to_owned());
    cred.raw
        .insert("accountId".into(), Value::String(account_id.to_owned()));
    cred
}

struct MemoryStore {
    value: Mutex<Option<Credentials>>,
    calls: Mutex<Vec<&'static str>>,
    read_err: Mutex<Option<AccountStoreError>>,
    write_err: Mutex<Option<AccountStoreError>>,
    clear_err: Mutex<Option<AccountStoreError>>,
    storage_kind: Option<&'static str>,
}

impl MemoryStore {
    fn new(initial: Option<Credentials>) -> Arc<Self> {
        Arc::new(Self {
            value: Mutex::new(initial),
            calls: Mutex::new(Vec::new()),
            read_err: Mutex::new(None),
            write_err: Mutex::new(None),
            clear_err: Mutex::new(None),
            storage_kind: None,
        })
    }

    fn current(&self) -> Option<Credentials> {
        lock(&self.value).clone()
    }

    fn calls(&self) -> Vec<&'static str> {
        lock(&self.calls).clone()
    }
}

impl AccountCredentialStore for MemoryStore {
    fn read(&self) -> BoxFuture<'_, Result<Option<Credentials>, AccountStoreError>> {
        lock(&self.calls).push("get");
        let err = lock(&self.read_err).clone();
        let val = lock(&self.value).clone();
        Box::pin(async move {
            if let Some(err) = err {
                return Err(err);
            }
            Ok(val)
        })
    }

    fn write(&self, value: &Credentials) -> BoxFuture<'_, Result<(), AccountStoreError>> {
        lock(&self.calls).push("set");
        let err = lock(&self.write_err).clone();
        let next = value.clone();
        Box::pin(async move {
            if let Some(err) = err {
                return Err(err);
            }
            *lock(&self.value) = Some(next);
            Ok(())
        })
    }

    fn clear(&self) -> BoxFuture<'_, Result<(), AccountStoreError>> {
        lock(&self.calls).push("delete");
        let err = lock(&self.clear_err).clone();
        Box::pin(async move {
            if let Some(err) = err {
                return Err(err);
            }
            *lock(&self.value) = None;
            Ok(())
        })
    }

    fn storage(&self) -> Option<&'static str> {
        self.storage_kind
    }
}

type Answer = Result<(u16, Value), String>;

struct Harness {
    deps: AccountCommandDependencies,
    out: Arc<Mutex<Vec<Value>>>,
    err: Arc<Mutex<Vec<String>>>,
    requests: Arc<Mutex<Vec<AccountRequest>>>,
    answers: Arc<Mutex<VecDeque<Answer>>>,
}

impl Harness {
    fn new(store: Arc<dyn AccountCredentialStore>, home: &Path, pin_dir: &Path) -> Self {
        let out = Arc::new(Mutex::new(Vec::new()));
        let err = Arc::new(Mutex::new(Vec::new()));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let answers: Arc<Mutex<VecDeque<Answer>>> = Arc::new(Mutex::new(VecDeque::new()));
        let out_sink = Arc::clone(&out);
        let err_sink = Arc::clone(&err);
        let log_sink = Arc::clone(&err);
        let seen = Arc::clone(&requests);
        let queued = Arc::clone(&answers);
        let deps = AccountCommandDependencies {
            api: "http://127.0.0.1:1".into(),
            store,
            home: home.to_path_buf(),
            pin_dir: pin_dir.to_path_buf(),
            before_keys_discarded: retire_sync_pin_on_discard(
                pin_dir.to_path_buf(),
                Arc::new(move |line: &str| {
                    lock(&log_sink).push(line.to_owned());
                }),
            ),
            device_service: None,
            refresh_token: Arc::new(|_, _| {
                Box::pin(async { RefreshOutcome::Failed("unexpected refresh".into()) })
            }),
            account_request: Arc::new(move |request| {
                lock(&seen).push(request);
                let answer = lock(&queued).pop_front();
                Box::pin(async move { answer.unwrap_or_else(|| Err("no scripted answer".into())) })
            }),
            read_stdin: Arc::new(String::new),
            now: Arc::new(|| NOW_MS),
            output: Arc::new(move |line: &str| {
                if let Ok(parsed) = serde_json::from_str::<Value>(line) {
                    lock(&out_sink).push(parsed);
                }
            }),
            error: Arc::new(move |line: &str| {
                lock(&err_sink).push(line.to_owned());
            }),
        };
        Self {
            deps,
            out,
            err,
            requests,
            answers,
        }
    }

    fn answer(&self, status: u16, body: Value) {
        lock(&self.answers).push_back(Ok((status, body)));
    }

    fn answer_transport_failure(&self, message: &str) {
        lock(&self.answers).push_back(Err(message.to_owned()));
    }

    fn requests(&self) -> Vec<AccountRequest> {
        lock(&self.requests).clone()
    }

    async fn run(&mut self, args: &[&str], stdin: Option<&str>) -> (i32, Vec<Value>, Vec<String>) {
        lock(&self.out).clear();
        lock(&self.err).clear();
        let text = stdin.unwrap_or_default().to_owned();
        self.deps.read_stdin = Arc::new(move || text.clone());
        let argv: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let code = run_account_verb(&self.deps, &argv).await;
        let out = std::mem::take(&mut *lock(&self.out));
        let err = std::mem::take(&mut *lock(&self.err));
        (code, out, err)
    }
}

#[tokio::test]
async fn adopt_stores_credentials_refuses_different_device_and_keeps_newer_token() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new(None);
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );

    let incoming_a = credential("dev_a", 3_600_000, "rt-dev_a");
    let (code, out, _) = h
        .run(&["adopt"], Some(&incoming_a.to_value().to_string()))
        .await;
    assert_eq!(code, AccountExit::Ok.code());
    assert_eq!(
        out,
        vec![json!({ "adopted": true, "device": { "id": "dev_a", "name": "device dev_a" } })]
    );
    assert_eq!(
        store.current().map(|c| c.device.id),
        Some("dev_a".to_owned())
    );

    let (code, shown, _) = h.run(&["show"], None).await;
    assert_eq!(code, AccountExit::Ok.code());
    assert_eq!(
        shown,
        vec![json!({
            "signedIn": true,
            "device": { "id": "dev_a", "name": "device dev_a" },
            "refreshState": "ok",
        })]
    );
    assert!(!shown[0].to_string().contains("rt-dev_a"));

    let incoming_desk = credential("dev_desk", 3_600_000, "rt-desk");
    let (code, refused, _) = h
        .run(&["adopt"], Some(&incoming_desk.to_value().to_string()))
        .await;
    assert_eq!(code, AccountExit::Conflict.code());
    assert_eq!(
        refused,
        vec![json!({ "conflict": { "device": { "id": "dev_a", "name": "device dev_a" } } })]
    );
    assert_eq!(
        store.current().map(|c| c.device.id),
        Some("dev_a".to_owned())
    );

    let older_same = credential("dev_a", 60_000, "rt-older");
    for args in [&["adopt"][..], &["adopt", "--replace"][..]] {
        let (code, _, _) = h.run(args, Some(&older_same.to_value().to_string())).await;
        assert_eq!(code, AccountExit::Ok.code());
        assert_eq!(
            store.current().map(|c| c.refresh_token),
            Some("rt-dev_a".to_owned())
        );
    }

    let (code, _, _) = h
        .run(
            &["adopt", "--replace"],
            Some(&incoming_desk.to_value().to_string()),
        )
        .await;
    assert_eq!(code, AccountExit::Ok.code());
    assert_eq!(
        store.current().map(|c| c.device.id),
        Some("dev_desk".to_owned())
    );

    let (code, _, _) = h.run(&["adopt"], Some(r#"{"accessToken":"x"}"#)).await;
    assert_eq!(code, AccountExit::Invalid.code());
}

#[tokio::test]
async fn token_refreshes_expiring_credential_and_refused_refresh_ends_session() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new(Some(credential("dev_a", 1_000, "rt-first")));
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );
    let fresh_exp = iso_at(3_600_000);
    let exp_clone = fresh_exp.clone();
    h.deps.refresh_token = Arc::new(move |_api, refresh| {
        assert_eq!(refresh, "rt-first");
        let exp = exp_clone.clone();
        Box::pin(async move {
            RefreshOutcome::Refreshed {
                access_token: "at-fresh".into(),
                access_token_expires_at: exp,
                refresh_token: "rt-next".into(),
            }
        })
    });
    let (code, out, _) = h.run(&["token"], None).await;
    assert_eq!(code, AccountExit::Ok.code());
    assert_eq!(out[0]["accessToken"], "at-fresh");
    assert_eq!(
        store.current().map(|c| c.refresh_token),
        Some("rt-next".to_owned())
    );

    for refusal_code in [
        "reauth_required",
        "unauthorized",
        "invalid_grant",
        "account_deleted",
        "device_revoked",
    ] {
        *lock(&store.value) = Some(credential("dev_a", 1_000, "rt-first"));
        let code_str = refusal_code.to_owned();
        h.deps.refresh_token = Arc::new(move |_api, _refresh| {
            let c = code_str.clone();
            Box::pin(async move {
                RefreshOutcome::Refused {
                    status: if c == "account_deleted" { 410 } else { 401 },
                    code: c,
                }
            })
        });
        let (code, out, _) = h.run(&["token"], None).await;
        assert_eq!(code, AccountExit::Ended.code());
        assert_eq!(out, vec![json!({ "ended": { "code": refusal_code } })]);
        assert!(store.current().is_none());
        let (code, shown, _) = h.run(&["show"], None).await;
        assert_eq!(code, AccountExit::Ok.code());
        assert_eq!(
            shown,
            vec![json!({ "signedIn": false })],
            "{refusal_code}: the store was cleared, so show reads signed out"
        );
    }
}

#[tokio::test]
async fn a_refusal_outside_the_revoking_codes_keeps_the_credential_and_expires_the_refresh() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new(Some(credential("dev_a", 1_000, "rt-first")));
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );
    let refreshes = Arc::new(Mutex::new(0u32));
    let counted = Arc::clone(&refreshes);
    h.deps.refresh_token = Arc::new(move |_api, _refresh| {
        let counted = Arc::clone(&counted);
        Box::pin(async move {
            *lock(&counted) += 1;
            RefreshOutcome::Refused {
                status: 401,
                code: "unknown_refusal".into(),
            }
        })
    });

    let (code, out, _) = h.run(&["token"], None).await;
    // desktop#8613 (a971189908): a stored renewal journal without a recovery verdict is
    // uncertain, not ended; the next call that evaluates the journal gives the verdict.
    assert_eq!(code, AccountExit::Uncertain.code());
    assert_eq!(
        out,
        vec![json!({ "uncertain": {} })],
        "an unrecognised refusal is not a reason to discard the key"
    );
    let kept = store.current().expect("the credential was retained");
    assert_eq!(kept.refresh_state.as_deref(), Some("uncertain"));
    assert_eq!(kept.device.id, "dev_a");

    let (code, shown, _) = h.run(&["show"], None).await;
    assert_eq!(code, AccountExit::Ok.code());
    assert_eq!(shown[0]["signedIn"], true);
    assert_eq!(shown[0]["refreshState"], "expired");

    let (code, again, _) = h.run(&["token"], None).await;
    assert_eq!(code, AccountExit::Ended.code());
    assert_eq!(
        again,
        vec![json!({ "ended": { "code": "refresh_recovery_expired" } })],
        "a second token read ends without another refresh"
    );
    assert_eq!(*lock(&refreshes), 1, "the refresh ran exactly once");
}

#[tokio::test]
async fn storage_failures_report_exact_exit_codes_without_second_read_including_logout() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new(None);
    *lock(&store.read_err) = Some(AccountStoreError::KeychainLocked(
        "macOS Keychain is locked.".into(),
    ));
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );

    for args in [
        &["show"][..],
        &["token"][..],
        &["export"][..],
        &["forget"][..],
        &["adopt"][..],
    ] {
        lock(&store.calls).clear();
        let stdin =
            (args[0] == "adopt").then(|| credential("dev_x", 60_000, "rt").to_value().to_string());
        let (code, out, err) = h.run(args, stdin.as_deref()).await;
        assert_eq!(code, AccountExit::KeychainLocked.code(), "{args:?}");
        assert_eq!(out, vec![json!({ "keychain": "locked" })]);
        assert_eq!(store.calls(), vec!["get"]);
        assert!(err.join("\n").contains("macOS Keychain is locked"));
    }

    *lock(&store.read_err) = Some(AccountStoreError::StoreUnavailable(
        "native read timed out".into(),
    ));
    lock(&store.calls).clear();
    let logout_code = logout_account_session(&h.deps).await;
    assert_eq!(logout_code, AccountExit::StoreUnavailable.code());
    assert_eq!(
        store.calls(),
        vec!["get"],
        "#14711: logout makes one store call and clears nothing on store-unavailable"
    );
}

#[tokio::test]
async fn a_refused_keychain_delete_projects_to_exit_eleven_with_the_osstatus() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new(None);
    *lock(&store.read_err) = Some(AccountStoreError::DeleteRefused(
        "refused".into(),
        Some(-25293),
    ));
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );

    let (code, out, err) = h.run(&["show"], None).await;
    assert_eq!(code, AccountExit::DeleteRefused.code(), "exit 11");
    assert_eq!(
        out,
        vec![json!({ "keychain": "delete-refused", "osStatus": -25293 })]
    );
    assert!(err.join("\n").contains("refused"));

    // A refusal with no OSStatus still projects to exit 11, without the osStatus key.
    let code = account_store_failure(
        &h.deps,
        &AccountStoreError::DeleteRefused("refused".into(), None),
    );
    assert_eq!(code, AccountExit::DeleteRefused.code());

    // Logout keeps the store-unavailable exit (9), never 11, for a read-path refusal.
    *lock(&store.read_err) = Some(AccountStoreError::DeleteRefused(
        "refused".into(),
        Some(-25293),
    ));
    lock(&store.calls).clear();
    let logout_code = logout_account_session(&h.deps).await;
    assert_eq!(logout_code, AccountExit::StoreUnavailable.code());
}

#[tokio::test]
async fn discarding_keys_retires_sync_pin_and_file_store_round_trips() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pin_dir = dir.path().join("pins");
    for account in ["acct-1", "acct-other"] {
        pin_join(&pin_dir, account);
    }

    let file_store: Arc<dyn AccountCredentialStore> = Arc::new(FileAccountCredentialStore::new(
        dir.path(),
        "http://127.0.0.1:1",
    ));
    let mut h = Harness::new(file_store, dir.path(), &pin_dir);

    let cred1 = credential_with_account("dev-1", "acct-1");
    let (code, out, _) = h.run(&["adopt"], Some(&cred1.to_value().to_string())).await;
    assert_eq!(code, AccountExit::Ok.code());
    assert_eq!(out[0]["storage"], "file");

    let (_, shown, _) = h.run(&["show", "--account", "acct-1"], None).await;
    assert_eq!(shown[0]["sync"], "joined");

    let (code, _, _) = h.run(&["forget", "--device", "dev-1"], None).await;
    assert_eq!(code, AccountExit::Ok.code());

    let (_, shown_1, _) = h.run(&["show", "--account", "acct-1"], None).await;
    assert_eq!(shown_1[0]["sync"], "not_joined");
    let (_, shown_other, _) = h.run(&["show", "--account", "acct-other"], None).await;
    assert_eq!(shown_other[0]["sync"], "joined");

    let (code, retired, _) = h
        .run(&["retire-sync", "--account", "acct-other"], None)
        .await;
    assert_eq!(code, AccountExit::Ok.code());
    assert_eq!(retired, vec![json!({ "retired": true })]);
    let (_, shown_other_after, _) = h.run(&["show", "--account", "acct-other"], None).await;
    assert_eq!(shown_other_after[0]["sync"], "not_joined");
}

struct FakeHandoffClient {
    version: String,
    status: Value,
    adopted: Arc<Mutex<Vec<HeldDeviceCredential>>>,
    forgotten: Arc<Mutex<u32>>,
}

impl HandoffClient for FakeHandoffClient {
    fn service_version(&self) -> &str {
        &self.version
    }

    fn status(&self) -> BoxFuture<'_, Result<Value, LocalApiError>> {
        let status = self.status.clone();
        Box::pin(async move { Ok(status) })
    }

    fn adopt(
        &self,
        credential: &HeldDeviceCredential,
    ) -> BoxFuture<'_, Result<Value, LocalApiError>> {
        lock(&self.adopted).push(credential.clone());
        let dev =
            json!({ "device": { "id": credential.device.id, "name": credential.device.name } });
        Box::pin(async move { Ok(dev) })
    }

    fn forget(&self) -> BoxFuture<'_, Result<(), LocalApiError>> {
        *lock(&self.forgotten) += 1;
        Box::pin(async { Ok(()) })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

#[tokio::test]
async fn device_service_handoff_adopts_after_clearing_marker_and_handles_dead_endpoint() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_dir = dir.path().join("ds");
    std::fs::create_dir_all(&state_dir).expect("state dir");
    let endpoint = device_service_endpoint_path(&state_dir);

    let adopted = Arc::new(Mutex::new(Vec::new()));
    let forgotten = Arc::new(Mutex::new(0u32));
    let logs = Arc::new(Mutex::new(Vec::new()));

    let adopted_ref = Arc::clone(&adopted);
    let forgotten_ref = Arc::clone(&forgotten);
    let logs_ref = Arc::clone(&logs);
    let handoff = Arc::new(CliDeviceServiceHandoff {
        api: "http://127.0.0.1:9".into(),
        state_dir: state_dir.clone(),
        log: Arc::new(move |line: &str| lock(&logs_ref).push(line.to_owned())),
        connect: Arc::new(move || {
            let adopted = Arc::clone(&adopted_ref);
            let forgotten = Arc::clone(&forgotten_ref);
            Box::pin(async move {
                Ok(Box::new(FakeHandoffClient {
                    version: "0.1.3".into(),
                    status: json!({
                        "state": "connected",
                        "device": { "id": "dev-self", "name": "This Mac" },
                    }),
                    adopted,
                    forgotten,
                }) as Box<dyn HandoffClient>)
            })
        }),
        fetch_account: Arc::new(|_api, _token| Box::pin(async { Ok("acct_from_me".to_owned()) })),
    });

    handoff
        .adopt(&credential("dev-self", 3_600_000, "rt"), None)
        .await;
    assert!(lock(&adopted).is_empty());
    assert_eq!(handoff.machine_device().await, MachineDeviceState::Absent);

    std::fs::write(&endpoint, b"").expect("endpoint file");
    let store = MemoryStore::new(None);
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );
    let marker_path = signed_out_marker_path(dir.path(), &credential_id(&h.deps.api));
    write_signed_out_marker(&marker_path, Some("dev-old")).expect("write marker");
    assert!(marker_path.exists());

    h.deps.device_service = Some(Arc::clone(&handoff) as Arc<dyn DeviceServiceHandoff>);
    let incoming = credential("dev-self", 3_600_000, "rt");
    let (code, _, _) = h
        .run(&["adopt"], Some(&incoming.to_value().to_string()))
        .await;
    assert_eq!(code, AccountExit::Ok.code());
    assert!(!marker_path.exists(), "adopt deletes the signed-out marker");
    assert_eq!(lock(&adopted).len(), 1);
    assert_eq!(lock(&adopted)[0].account, "acct_from_me");
    assert_eq!(
        handoff.machine_device().await,
        MachineDeviceState::Held {
            device: CredentialDevice {
                id: "dev-self".into(),
                name: "This Mac".into(),
            }
        }
    );

    let (code, _, _) = h.run(&["forget", "--device", "dev-other"], None).await;
    let _ = code;
    let (code, _, _) = h.run(&["forget"], None).await;
    assert_eq!(code, AccountExit::Ok.code());
    assert_eq!(*lock(&forgotten), 1);

    let dead_logs = Arc::new(Mutex::new(Vec::new()));
    let dead_logs_ref = Arc::clone(&dead_logs);
    let dead_handoff = CliDeviceServiceHandoff {
        api: "http://127.0.0.1:9".into(),
        state_dir: state_dir.clone(),
        log: Arc::new(move |line: &str| lock(&dead_logs_ref).push(line.to_owned())),
        connect: Arc::new(|| {
            Box::pin(async { Err(LocalApiError::new("service_not_running", "ECONNREFUSED")) })
        }),
        fetch_account: Arc::new(|_, _| Box::pin(async { Ok("acct".into()) })),
    };
    let state = dead_handoff.machine_device().await;
    assert!(
        matches!(
            &state,
            MachineDeviceState::Unknown {
                reason,
                endpoint: Some(ep),
            } if reason.contains("dead_endpoint") && ep == &endpoint
        ),
        "unexpected state: {state:?}"
    );
    assert!(
        lock(&dead_logs).is_empty(),
        "machine_device must not log treated as not running to stderr"
    );
    clear_signed_out_marker(&marker_path);
}
fn device_row(id: &str, extra: Value) -> Value {
    let mut row = json!({
        "id": id,
        "name": format!("device {id}"),
        "revokedAt": Value::Null,
    });
    if let (Some(object), Some(extra)) = (row.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            object.insert(key.clone(), value.clone());
        }
    }
    row
}

#[tokio::test]
async fn devices_lists_live_rows_and_drops_revoked_ones() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new(Some(credential("dev_this", 3_600_000, "rt")));
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );
    h.answer(
        200,
        json!({
            "devices": [
                device_row("dev_this", json!({ "kind": "cli", "platform": "linux", "current": true })),
                device_row("dev_dead", json!({ "revokedAt": "2026-01-02T03:04:05Z" })),
                device_row("dev_other", json!({ "machineBound": true, "lastSeenAt": "2026-01-02T03:04:05Z" })),
            ]
        }),
    );

    let (code, out, err) = h.run(&["devices"], None).await;
    assert_eq!(code, AccountExit::Ok.code());
    assert_eq!(
        out,
        vec![json!({
            "devices": [
                { "id": "dev_this", "name": "device dev_this", "kind": "cli", "platform": "linux", "current": true },
                { "id": "dev_other", "name": "device dev_other", "lastSeenAt": "2026-01-02T03:04:05Z", "machineBound": true, "current": false },
            ]
        })]
    );
    assert!(err.is_empty(), "a listed device is not an error: {err:?}");
    let requests = h.requests();
    assert_eq!(requests.len(), 1, "the list is one request");
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path, "/v1/devices");
    assert_eq!(requests[0].access_token, "at-dev_this");
}

#[tokio::test]
async fn devices_revoke_refuses_unknown_and_this_device_without_a_request() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new(Some(credential("dev_this", 3_600_000, "rt")));
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );
    h.answer(
        200,
        json!({ "devices": [device_row("dev_other", json!({}))] }),
    );
    let (code, out, err) = h.run(&["devices", "revoke", "dev_gone"], None).await;
    assert_eq!(code, AccountExit::Failed.code());
    assert_eq!(out, vec![json!({ "revoked": false, "error": "not_found" })]);
    assert!(
        err.join("\n")
            .contains("no live device dev_gone on this account"),
        "{err:?}"
    );

    h.answer(
        200,
        json!({ "devices": [device_row("dev_this", json!({ "current": true }))] }),
    );
    let (code, out, err) = h.run(&["devices", "revoke", "dev_this"], None).await;
    assert_eq!(code, AccountExit::Invalid.code());
    assert_eq!(
        out,
        vec![json!({
            "revoked": false,
            "error": "this_device",
            "device": { "id": "dev_this", "name": "device dev_this", "current": true },
        })]
    );
    assert!(err.join("\n").contains("that is this device"));
    assert_eq!(
        h.requests().len(),
        2,
        "neither refusal reaches the delete: only the two lists"
    );
}

#[tokio::test]
async fn devices_revoke_trusts_the_stored_credential_over_a_missing_current_flag() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new(Some(credential("dev_this", 3_600_000, "rt")));
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );
    h.answer(
        200,
        json!({ "devices": [device_row("dev_this", json!({}))] }),
    );
    let (code, out, _) = h.run(&["devices", "revoke", "dev_this"], None).await;
    assert_eq!(code, AccountExit::Invalid.code());
    assert_eq!(out[0]["error"], "this_device");
    assert_eq!(h.requests().len(), 1);
}

#[tokio::test]
async fn devices_revoke_ignores_a_404_and_counts_only_a_clean_read_back() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new(Some(credential("dev_this", 3_600_000, "rt")));
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );
    h.answer(
        200,
        json!({ "devices": [device_row("dev_other", json!({}))] }),
    );
    h.answer(
        404,
        json!({ "error": { "code": "unknown_device", "message": "gone", "retryable": false, "requestId": "r" } }),
    );
    h.answer(200, json!({ "devices": [] }));
    let (code, out, err) = h.run(&["devices", "revoke", "dev_other"], None).await;
    assert_eq!(
        code,
        AccountExit::Ok.code(),
        "a 404 is another caller's revoke"
    );
    assert_eq!(
        out,
        vec![json!({
            "revoked": true,
            "device": { "id": "dev_other", "name": "device dev_other", "current": false },
        })]
    );
    assert!(err.is_empty(), "{err:?}");
    let requests = h.requests();
    assert_eq!(
        requests
            .iter()
            .map(|request| (request.method, request.path.as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("GET", "/v1/devices"),
            ("DELETE", "/v1/devices/dev_other"),
            ("GET", "/v1/devices")
        ]
    );
}

#[tokio::test]
async fn devices_revoke_reports_still_live_and_other_refusals() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new(Some(credential("dev_this", 3_600_000, "rt")));
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );
    h.answer(
        200,
        json!({ "devices": [device_row("dev_other", json!({}))] }),
    );
    h.answer(204, Value::Null);
    h.answer(
        200,
        json!({ "devices": [device_row("dev_other", json!({}))] }),
    );
    let (code, out, err) = h.run(&["devices", "revoke", "dev_other"], None).await;
    assert_eq!(code, AccountExit::Failed.code());
    assert_eq!(out[0]["error"], "still_live");
    assert_eq!(out[0]["revoked"], false);
    assert!(
        err.join("\n")
            .contains("still listed as live after the revoke")
    );

    h.answer(
        200,
        json!({ "devices": [device_row("dev_other", json!({}))] }),
    );
    h.answer(
        403,
        json!({ "error": { "code": "forbidden", "message": "no", "retryable": false, "requestId": "r" } }),
    );
    let (code, out, err) = h.run(&["devices", "revoke", "dev_other"], None).await;
    assert_eq!(
        code,
        AccountExit::Failed.code(),
        "a refusal is not a revoke"
    );
    assert!(out.is_empty(), "a refused revoke answers no JSON line");
    assert!(
        err.join("\n").contains("refused (forbidden, 403)"),
        "{err:?}"
    );
}

#[tokio::test]
async fn devices_rejects_every_flag_shape_upstream_rejects() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new(Some(credential("dev_this", 3_600_000, "rt")));
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );
    for args in [
        &["devices", "revoke"][..],
        &["devices", "revoke", ""][..],
        &["devices", "revoke", "--all"][..],
        &["devices", "revoke", "dev_other", "extra"][..],
        &["devices", "list"][..],
    ] {
        let (code, out, err) = h.run(args, None).await;
        assert_eq!(code, AccountExit::Invalid.code(), "{args:?}");
        assert!(out.is_empty(), "{args:?}");
        assert_eq!(err, vec![DEVICES_USAGE.to_owned()], "{args:?}");
    }
    assert!(
        h.requests().is_empty(),
        "no invalid shape reaches the service"
    );
}

#[tokio::test]
async fn devices_answers_signed_out_when_the_list_needs_a_token_nobody_stored() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new(None);
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );
    let (code, out, _) = h.run(&["devices"], None).await;
    assert_eq!(code, AccountExit::SignedOut.code());
    assert_eq!(out, vec![json!({ "signedIn": false })]);
    assert!(h.requests().is_empty());
}

#[tokio::test]
async fn devices_escapes_the_device_id_in_the_revoke_path() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new(Some(credential("dev_this", 3_600_000, "rt")));
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );
    h.answer(200, json!({ "devices": [device_row("a/b?c", json!({}))] }));
    h.answer(204, Value::Null);
    h.answer(200, json!({ "devices": [] }));
    let (code, _, _) = h.run(&["devices", "revoke", "a/b?c"], None).await;
    assert_eq!(code, AccountExit::Ok.code());
    assert_eq!(h.requests()[1].path, "/v1/devices/a%2Fb%3Fc");
}
#[tokio::test]
async fn devices_reports_a_transport_failure_and_a_refused_list_through_the_session_outcome() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new(Some(credential("dev_this", 3_600_000, "rt")));
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );
    h.answer_transport_failure("connection refused");
    let (code, out, err) = h.run(&["devices"], None).await;
    assert_eq!(code, 1, "an unreachable service is the plain failed exit");
    assert!(out.is_empty(), "no answer means no JSON line: {out:?}");
    assert!(err.join("\n").contains("connection refused"), "{err:?}");
    assert_eq!(h.requests().len(), 1, "one attempt, no retry");

    h.answer(
        500,
        json!({ "error": { "code": "unavailable", "message": "down", "retryable": true, "requestId": "r" } }),
    );
    let (code, out, err) = h.run(&["devices"], None).await;
    assert_eq!(code, 1);
    assert!(out.is_empty());
    assert!(
        err.join("\n")
            .contains("the device list was refused (unavailable, 500)"),
        "{err:?}"
    );
}

#[tokio::test]
async fn devices_answers_the_refresh_outcome_when_the_stored_token_is_expired() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new(Some(credential("dev_this", 1_000, "rt-stale")));
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );
    let (code, out, _) = h.run(&["devices"], None).await;
    assert_eq!(code, AccountExit::Uncertain.code());
    assert_eq!(
        out,
        vec![json!({ "uncertain": {} })],
        "a refresh that cannot be had journals uncertain and answers uncertain (desktop#8613)"
    );
    assert!(h.requests().is_empty(), "no token means no request");
    assert_eq!(
        store.current().and_then(|c| c.refresh_state),
        Some("uncertain".to_owned())
    );

    let pending_store = MemoryStore::new(Some(credential("dev_this", 1_000, "rt-stale")));
    let mut pending = Harness::new(
        Arc::clone(&pending_store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );
    pending.deps.refresh_token = Arc::new(|_, _| {
        Box::pin(async {
            RefreshOutcome::Pending {
                deadline_iso: "2026-11-30T00:00:00.000Z".into(),
            }
        })
    });
    let (code, out, _) = pending.run(&["devices", "revoke", "dev_other"], None).await;
    assert_eq!(code, AccountExit::Uncertain.code());
    assert_eq!(
        out,
        vec![json!({ "uncertain": { "deadline": "2026-11-30T00:00:00.000Z" } })]
    );
    assert!(pending.requests().is_empty());
}

#[tokio::test]
async fn devices_exit_codes_are_the_integers_the_desktop_reads() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new(Some(credential("dev_this", 3_600_000, "rt")));
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );
    let listing = || json!({ "devices": [device_row("dev_this", json!({ "current": true }))] });
    h.answer(200, listing());
    assert_eq!(
        h.run(&["devices", "revoke", "dev_missing"], None).await.0,
        1
    );
    h.answer(200, listing());
    assert_eq!(h.run(&["devices", "revoke", "dev_this"], None).await.0, 2);
    assert_eq!(
        h.run(&["devices", "revoke"], None).await.0,
        2,
        "an invalid shape answers without a request"
    );
}
#[tokio::test]
async fn devices_answers_a_rate_limited_refresh_without_sending_a_request() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new(Some(credential("dev_this", 1_000, "rt-stale")));
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );
    h.deps.refresh_token = Arc::new(|_, _| Box::pin(async { RefreshOutcome::RateLimited }));
    let (code, out, err) = h.run(&["devices"], None).await;
    assert_eq!(
        code, 1,
        "a rate-limited refresh leaves the sign-in in place"
    );
    assert!(out.is_empty());
    assert!(!err.is_empty(), "the failure is reported: {err:?}");
    assert!(h.requests().is_empty(), "no token means no request");
    assert_eq!(
        store.current().and_then(|c| c.refresh_state),
        None,
        "a rate-limited refresh restores the credential it journaled"
    );
}

#[tokio::test]
async fn session_failure_with_a_journal_deadline_reports_uncertain_with_the_deadline() {
    // LOW 5 (PR #264 merge-gate 2차): the valid-deadline branch of pending_deadline formats the
    // journal deadline into the uncertain payload; previously only the {} branch was covered.
    let dir = tempfile::tempdir().expect("tempdir");
    let deadline_ms = NOW_MS + 42_000;
    // An expired credential with no journal yet: `token` journals it uncertain and refreshes.
    let store = MemoryStore::new(Some(credential("dev_a", -60_000, "rt-first")));
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );
    // The refresh fails after another process recorded its renewal journal (with a deadline);
    // session_failure re-reads the store and reports that pending deadline as uncertain.
    let journal_store = Arc::clone(&store);
    h.deps.refresh_token = Arc::new(move |_, _| {
        let journal_store = Arc::clone(&journal_store);
        Box::pin(async move {
            // Drop the guard before re-locking: an if-let scrutinee temporary lives through the
            // then block (Rust 2024), and std Mutex is not reentrant.
            let current = lock(&journal_store.value).clone();
            if let Some(mut current) = current {
                current.refresh_attempt = Some(json!({ "deadline": deadline_ms }));
                *lock(&journal_store.value) = Some(current);
            }
            RefreshOutcome::Refused {
                status: 401,
                code: "unknown_refusal".into(),
            }
        })
    });
    let (code, out, _) = h.run(&["token"], None).await;
    assert_eq!(code, AccountExit::Uncertain.code());
    assert_eq!(
        out,
        vec![json!({ "uncertain": { "deadline": iso_at(42_000) } })],
        "the journal deadline is formatted into the uncertain payload"
    );
}

// --- upstream account-cli-help.test.ts port (#17043, upstream 1e730e7287) ---

/// Credential material the seeded store holds; no help or invalid-flag answer may echo it.
const HELP_SECRETS: &[&str] = &[
    "at-dev_seeded_17043",
    "rt-seeded",
    "c2lnbmluZw==",
    "c2VhbGluZw==",
];

/// The default `Harness` stdout sink parses each line as JSON and silently drops plain-text help
/// lines. This installs a raw sink that keeps every output line so help answers are asserted.
fn capture_raw_output(h: &mut Harness) -> Arc<Mutex<Vec<String>>> {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&lines);
    h.deps.output = Arc::new(move |line: &str| {
        lock(&sink).push(line.to_owned());
    });
    lines
}

#[tokio::test]
async fn account_help_prints_before_any_store_stdin_or_network_side_effect() {
    // Upstream `helpMatrix` (33 cases) minus the four `sign-in` cases: the fork has no sign-in
    // verb, so `mhc account sign-in --help` stays on the unknown-verb invalid arm (see the module
    // docs in account_usage.rs). Every supported verb answers help with exit 0, no stderr, one
    // stdout call, and zero store/request side effects.
    let matrix: &[(&[&str], &str)] = &[
        (&["--help"][..], "usage: omo account"),
        (&["-h"][..], "usage: omo account"),
        (&["show", "--help"][..], "show"),
        (&["show", "-h"][..], "show"),
        (&["show", "--account", "acct-1", "--help"][..], "show"),
        (&["adopt", "--help"][..], "adopt"),
        (&["adopt", "-h"][..], "adopt"),
        (&["adopt", "--replace", "--help"][..], "adopt"),
        (&["token", "--help"][..], "token"),
        (&["token", "-h"][..], "token"),
        (&["export", "--help"][..], "export"),
        (&["export", "-h"][..], "export"),
        (&["forget", "--help"][..], "forget"),
        (&["forget", "-h"][..], "forget"),
        (
            &["forget", "--device", "dev_seeded_17043", "--help"][..],
            "forget",
        ),
        (&["devices", "--help"][..], "devices"),
        (&["devices", "-h"][..], "devices"),
        (&["devices", "revoke", "--help"][..], "devices revoke"),
        (&["devices", "revoke", "-h"][..], "devices revoke"),
        (
            &["devices", "revoke", "dev_other", "--help"][..],
            "devices revoke",
        ),
        (&["retire-sync", "--help"][..], "retire-sync"),
        (&["retire-sync", "-h"][..], "retire-sync"),
        (
            &["retire-sync", "--account", "acct-1", "--help"][..],
            "retire-sync",
        ),
        (&["store", "--help"][..], "store"),
        (&["store", "-h"][..], "store"),
        (&["store", "status", "--help"][..], "store"),
        (&["store", "enable", "-h"][..], "store"),
        (&["store", "disable", "--help"][..], "store"),
        (&["store", "disable", "--discard", "-h"][..], "store"),
    ];

    for &(args, token) in matrix {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = MemoryStore::new(Some(credential("dev_seeded_17043", 3_600_000, "rt-seeded")));
        let mut h = Harness::new(
            Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
            dir.path(),
            &dir.path().join("pins"),
        );
        let raw = capture_raw_output(&mut h);
        let (code, out, err) = h.run(args, None).await;

        assert_eq!(code, AccountExit::Ok.code(), "help exit 0 for {args:?}");
        let lines = lock(&raw).clone();
        assert_eq!(
            lines.len(),
            1,
            "help makes exactly one output call for {args:?}: {lines:?}"
        );
        assert!(
            lines[0].contains("usage: omo account"),
            "{args:?}: {}",
            lines[0]
        );
        assert!(
            lines[0].contains(token),
            "{args:?} expected token {token:?}: {}",
            lines[0]
        );
        assert!(
            err.is_empty(),
            "help writes no stderr for {args:?}: {err:?}"
        );
        assert!(
            out.is_empty(),
            "help is plain text, not a JSON line, for {args:?}: {out:?}"
        );
        assert!(
            store.calls().is_empty(),
            "help touches no store for {args:?}: {:?}",
            store.calls()
        );
        assert!(
            h.requests().is_empty(),
            "help sends no request for {args:?}"
        );
        let current = store.current().expect("the seeded credential stays stored");
        assert_eq!(current.device.id, "dev_seeded_17043");
        assert_eq!(current.refresh_token, "rt-seeded");
        let combined = format!("{}\n{}", lines.join("\n"), err.join("\n"));
        for &secret in HELP_SECRETS {
            assert!(
                !combined.contains(secret),
                "help output leaks {secret} for {args:?}"
            );
        }
    }
}

#[tokio::test]
async fn account_unknown_flags_fail_closed_without_store_or_network_side_effects() {
    // Upstream `unknownFlagsMatrix` (42 cases) minus the three `sign-in` cases (the fork has no
    // sign-in verb). Every case exits 2, writes no stdout JSON, reports a stderr error, and leaves
    // the seeded store and the request log untouched.
    let matrix: &[&[&str]] = &[
        &["export", "--dry-run"][..],
        &["export", "--check"][..],
        &["export", "--json"][..],
        &["export", "--no-print"][..],
        &["export", "-v"][..],
        &["export", "unexpected-arg"][..],
        &["export", "--", "--help"][..],
        &["token", "--dry-run"][..],
        &["token", "--check"][..],
        &["token", "--json"][..],
        &["token", "--bogus"][..],
        &["token", "-v"][..],
        &["token", "unexpected-arg"][..],
        &["show", "--bogus"][..],
        &["show", "--json"][..],
        &["show", "--account"][..],
        &["show", "--account", ""][..],
        &["show", "--account", "--other"][..],
        &["show", "--account", "acct-1", "--extra"][..],
        &["adopt", "--bogus"][..],
        &["adopt", "--dry-run"][..],
        &["adopt", "--replace", "--bogus"][..],
        &["forget", "--bogus"][..],
        &["forget", "--device"][..],
        &["forget", "--device", "--other"][..],
        &["forget", "--device", "dev-1", "--extra"][..],
        &["devices", "--bogus"][..],
        &["devices", "revoke"][..],
        &["devices", "revoke", "--bogus"][..],
        &["devices", "revoke", "dev-1", "--extra"][..],
        &["retire-sync", "--bogus"][..],
        &["retire-sync", "--account"][..],
        &["retire-sync", "--account", "--other"][..],
        &["store", "--bogus"][..],
        &["store", "status", "--extra"][..],
        &["store", "enable", "--extra"][..],
        &["store", "disable", "--bogus"][..],
        &["unknown-verb", "--help"][..],
        &["unknown-verb", "-h"][..],
    ];

    for &args in matrix {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = MemoryStore::new(Some(credential("dev_seeded_17043", 3_600_000, "rt-seeded")));
        let mut h = Harness::new(
            Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
            dir.path(),
            &dir.path().join("pins"),
        );
        let (code, out, err) = h.run(args, None).await;

        assert_eq!(
            code,
            AccountExit::Invalid.code(),
            "unknown flags exit 2 for {args:?}"
        );
        assert!(
            out.is_empty(),
            "invalid flags write no stdout JSON for {args:?}: {out:?}"
        );
        assert!(
            !err.is_empty(),
            "invalid flags report a stderr error for {args:?}"
        );
        assert!(
            store.calls().is_empty(),
            "invalid flags touch no store for {args:?}: {:?}",
            store.calls()
        );
        assert!(
            h.requests().is_empty(),
            "invalid flags send no request for {args:?}"
        );
        let current = store.current().expect("the store is left intact");
        assert_eq!(current.device.id, "dev_seeded_17043");
        assert_eq!(current.refresh_token, "rt-seeded");
        let stdout = out
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let combined = format!("{stdout}\n{}", err.join("\n"));
        for &secret in HELP_SECRETS {
            assert!(
                !combined.contains(secret),
                "error output leaks {secret} for {args:?}"
            );
        }
    }
}

#[tokio::test]
async fn token_answers_terms_not_accepted_and_restores_credential() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new(Some(credential("dev_this", 1_000, "rt-stale")));
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );
    h.deps.refresh_token = Arc::new(|_, _| {
        Box::pin(async {
            RefreshOutcome::Refused {
                status: 403,
                code: "terms_not_accepted".into(),
            }
        })
    });
    let (code, out, err) = h.run(&["token"], None).await;
    assert_eq!(code, AccountExit::TermsNotAccepted.code(), "exit 12");
    assert_eq!(code, 12);
    assert_eq!(out, vec![json!({ "terms": "not_accepted" })]);
    assert!(!err.is_empty(), "message reported: {err:?}");
    assert!(h.requests().is_empty(), "no request on refusal");
    assert_eq!(
        store.current().and_then(|c| c.refresh_state),
        None,
        "pre-send credential is restored"
    );
    assert!(store.current().is_some(), "credential not cleared");
}

#[tokio::test]
async fn devices_answers_terms_not_accepted_and_restores_credential() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new(Some(credential("dev_this", 1_000, "rt-stale")));
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );
    h.deps.refresh_token = Arc::new(|_, _| {
        Box::pin(async {
            RefreshOutcome::Refused {
                status: 403,
                code: "terms_not_accepted".into(),
            }
        })
    });
    let (code, out, err) = h.run(&["devices"], None).await;
    assert_eq!(code, AccountExit::TermsNotAccepted.code(), "exit 12");
    assert_eq!(code, 12);
    assert_eq!(out, vec![json!({ "terms": "not_accepted" })]);
    assert!(!err.is_empty(), "message reported: {err:?}");
    assert!(h.requests().is_empty(), "no request on refusal");
    assert_eq!(
        store.current().and_then(|c| c.refresh_state),
        None,
        "pre-send credential is restored"
    );
    assert!(store.current().is_some(), "credential not cleared");
}

/// The device service side of a hand-over, following the real hand-off's rule: only a sign-in that
/// names no account is renewed, and nothing is handed over when the renewal answers nothing.
struct RecordingHandoff {
    handed: Mutex<Vec<String>>,
    renews: Mutex<u32>,
}

impl DeviceServiceHandoff for RecordingHandoff {
    fn adopt<'a>(
        &'a self,
        credentials: &'a Credentials,
        renew: Option<HandOverRenew<'a>>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if credentials.effective_account_id().is_none()
                && let Some(renew) = renew
            {
                *lock(&self.renews) += 1;
                match renew().await {
                    Ok(Some(renewed)) => {
                        lock(&self.handed).push(renewed.access_token);
                        return;
                    }
                    Ok(None) | Err(_) => return,
                }
            }
            lock(&self.handed).push(credentials.access_token.clone());
        })
    }

    fn forget(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn machine_device(&self) -> BoxFuture<'_, MachineDeviceState> {
        Box::pin(async { MachineDeviceState::Absent })
    }
}

#[tokio::test]
async fn adopt_renews_an_expired_sign_in_without_an_account_before_handing_it_over() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new(None);
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );
    h.deps.refresh_token = Arc::new(|_, _| {
        Box::pin(async {
            RefreshOutcome::Refreshed {
                access_token: "renewed".into(),
                access_token_expires_at: iso_at(3_600_000),
                refresh_token: "rt-2".into(),
            }
        })
    });
    let handoff = Arc::new(RecordingHandoff {
        handed: Mutex::new(Vec::new()),
        renews: Mutex::new(0),
    });
    h.deps.device_service = Some(Arc::clone(&handoff) as Arc<dyn DeviceServiceHandoff>);
    let incoming = credential("dev_a", -60_000, "rt");
    let (code, out, _) = h
        .run(&["adopt"], Some(&incoming.to_value().to_string()))
        .await;
    assert_eq!(code, AccountExit::Ok.code());
    assert_eq!(out[0]["adopted"], true);
    assert_eq!(lock(&handoff.handed).clone(), vec!["renewed".to_owned()]);
    assert_eq!(*lock(&handoff.renews), 1);
    assert_eq!(
        store.current().map(|c| c.access_token),
        Some("renewed".to_owned())
    );
}

#[tokio::test]
async fn adopt_reports_an_ended_sign_in_and_hands_nothing_to_the_device_service() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new(None);
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );
    h.deps.refresh_token = Arc::new(|_, _| {
        Box::pin(async {
            RefreshOutcome::Refused {
                status: 401,
                code: "invalid_grant".into(),
            }
        })
    });
    let handoff = Arc::new(RecordingHandoff {
        handed: Mutex::new(Vec::new()),
        renews: Mutex::new(0),
    });
    h.deps.device_service = Some(Arc::clone(&handoff) as Arc<dyn DeviceServiceHandoff>);
    let incoming = credential("dev_a", -60_000, "rt");
    let (code, out, _) = h
        .run(&["adopt"], Some(&incoming.to_value().to_string()))
        .await;
    assert_eq!(code, AccountExit::Ended.code());
    assert_eq!(out, vec![json!({ "ended": { "code": "invalid_grant" } })]);
    assert!(lock(&handoff.handed).is_empty());
    assert_eq!(*lock(&handoff.renews), 1);
    assert!(store.current().is_none(), "the ended sign-in is gone");
}

#[tokio::test]
async fn adopt_does_not_renew_a_sign_in_that_names_its_account() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new(None);
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );
    let handoff = Arc::new(RecordingHandoff {
        handed: Mutex::new(Vec::new()),
        renews: Mutex::new(0),
    });
    h.deps.device_service = Some(Arc::clone(&handoff) as Arc<dyn DeviceServiceHandoff>);
    let mut incoming = credential("dev_a", -60_000, "rt");
    incoming.account_id = Some("acct_1".into());
    let (code, out, _) = h
        .run(&["adopt"], Some(&incoming.to_value().to_string()))
        .await;
    assert_eq!(code, AccountExit::Ok.code());
    assert_eq!(out[0]["adopted"], true);
    assert_eq!(*lock(&handoff.renews), 0, "a named sign-in needs no token");
    assert_eq!(lock(&handoff.handed).clone(), vec!["at-dev_a".to_owned()]);
}

#[tokio::test]
async fn adopt_keeps_the_adopted_reply_when_the_renewal_cannot_run_now() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new(None);
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );
    h.deps.refresh_token = Arc::new(|_, _| Box::pin(async { RefreshOutcome::RateLimited }));
    let handoff = Arc::new(RecordingHandoff {
        handed: Mutex::new(Vec::new()),
        renews: Mutex::new(0),
    });
    h.deps.device_service = Some(Arc::clone(&handoff) as Arc<dyn DeviceServiceHandoff>);
    let incoming = credential("dev_a", -60_000, "rt");
    let (code, out, _) = h
        .run(&["adopt"], Some(&incoming.to_value().to_string()))
        .await;
    assert_eq!(code, AccountExit::Ok.code());
    assert_eq!(out[0]["adopted"], true);
    assert!(lock(&handoff.handed).is_empty());
    assert_eq!(
        store.current().map(|c| c.access_token),
        Some("at-dev_a".to_owned()),
        "a rate-limited refresh keeps the stored sign-in"
    );
}

struct SigningOutHandoff {
    store: Arc<MemoryStore>,
}

impl DeviceServiceHandoff for SigningOutHandoff {
    fn adopt<'a>(
        &'a self,
        _credentials: &'a Credentials,
        renew: Option<HandOverRenew<'a>>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Some(renew) = renew {
                self.store.clear().await.expect("another process signs out");
                let _ = renew().await;
            }
        })
    }

    fn forget(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn machine_device(&self) -> BoxFuture<'_, MachineDeviceState> {
        Box::pin(async { MachineDeviceState::Absent })
    }
}

struct StoreFailingHandoff {
    store: Arc<MemoryStore>,
}

impl DeviceServiceHandoff for StoreFailingHandoff {
    fn adopt<'a>(
        &'a self,
        _credentials: &'a Credentials,
        renew: Option<HandOverRenew<'a>>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Some(renew) = renew {
                *lock(&self.store.read_err) =
                    Some(AccountStoreError::StoreUnavailable("locked".into()));
                let _ = renew().await;
            }
        })
    }

    fn forget(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn machine_device(&self) -> BoxFuture<'_, MachineDeviceState> {
        Box::pin(async { MachineDeviceState::Absent })
    }
}

#[tokio::test]
async fn adopt_answers_signed_out_when_another_process_removed_the_sign_in_during_the_hand_over() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new(None);
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );
    let handoff = Arc::new(SigningOutHandoff {
        store: Arc::clone(&store),
    });
    h.deps.device_service = Some(Arc::clone(&handoff) as Arc<dyn DeviceServiceHandoff>);
    let incoming = credential("dev_a", -60_000, "rt");
    let (code, out, _) = h
        .run(&["adopt"], Some(&incoming.to_value().to_string()))
        .await;
    assert_eq!(code, AccountExit::SignedOut.code());
    assert_eq!(out, vec![json!({ "signedIn": false })]);
}

#[tokio::test]
async fn adopt_answers_uncertain_when_the_hand_over_renewal_cannot_be_confirmed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new(None);
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );
    h.deps.refresh_token = Arc::new(|_, _| {
        Box::pin(async {
            RefreshOutcome::Pending {
                deadline_iso: "2099-01-01T00:00:00.000Z".into(),
            }
        })
    });
    let handoff = Arc::new(RecordingHandoff {
        handed: Mutex::new(Vec::new()),
        renews: Mutex::new(0),
    });
    h.deps.device_service = Some(Arc::clone(&handoff) as Arc<dyn DeviceServiceHandoff>);
    let incoming = credential("dev_a", -60_000, "rt");
    let (code, out, _) = h
        .run(&["adopt"], Some(&incoming.to_value().to_string()))
        .await;
    assert_eq!(code, AccountExit::Uncertain.code());
    assert!(out[0]["uncertain"].is_object(), "{out:?}");
    assert!(lock(&handoff.handed).is_empty());
    assert_eq!(
        store.current().and_then(|c| c.refresh_state),
        Some("uncertain".to_owned()),
        "the renewal journal is kept for the next call"
    );
}

#[tokio::test]
async fn adopt_reports_a_store_failure_during_the_hand_over_renewal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new(None);
    let mut h = Harness::new(
        Arc::clone(&store) as Arc<dyn AccountCredentialStore>,
        dir.path(),
        &dir.path().join("pins"),
    );
    let handoff = Arc::new(StoreFailingHandoff {
        store: Arc::clone(&store),
    });
    h.deps.device_service = Some(Arc::clone(&handoff) as Arc<dyn DeviceServiceHandoff>);
    let incoming = credential("dev_a", -60_000, "rt");
    let (code, out, _) = h
        .run(&["adopt"], Some(&incoming.to_value().to_string()))
        .await;
    assert_eq!(code, AccountExit::StoreUnavailable.code());
    assert_eq!(out, vec![json!({ "error": "store-unavailable" })]);
}
