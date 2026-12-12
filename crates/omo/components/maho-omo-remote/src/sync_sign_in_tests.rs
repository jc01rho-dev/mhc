//! The sign-in fence (#12945, #13138) over deterministic in-memory fakes: a stored credential
//! another process rewrites between the moments one sync call reads it.
//!
//! Source: packages/omo-native/test/sync-context-fence.test.ts, one test per upstream case.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{Map, Value};

use super::{AccountNamer, SignInCheck, SyncSignIn};
use crate::account_store::{
    AccountCredentialStore, AccountStoreError, BoxFuture, CredentialDevice, Credentials,
};

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The generation the fake store mints on its next write of a record that has none.
const MINTED: &str = "generation-minted-by-the-store";

/// The stored sign-in, rewritten by the "other process" exactly where a test says: a write mints a
/// generation for a record that has none, as the real store does, and keeps the one it has.
#[derive(Debug, Default)]
struct FakeStore {
    value: Mutex<Option<Credentials>>,
    writes: Mutex<usize>,
}

impl FakeStore {
    fn holding(credentials: Credentials) -> Arc<Self> {
        Arc::new(Self {
            value: Mutex::new(Some(credentials)),
            writes: Mutex::new(0),
        })
    }

    fn stored(&self) -> Option<Credentials> {
        lock(&self.value).clone()
    }

    fn writes(&self) -> usize {
        *lock(&self.writes)
    }

    /// Rewrites the raw stored record, as a sign-in in another process would, and returns it.
    fn plant(&self, change: impl FnOnce(Credentials) -> Credentials) -> Credentials {
        let mut guard = lock(&self.value);
        let planted = change(guard.take().expect("a credential is stored"));
        *guard = Some(planted.clone());
        planted
    }
}

impl AccountCredentialStore for FakeStore {
    fn read(&self) -> BoxFuture<'_, Result<Option<Credentials>, AccountStoreError>> {
        let value = self.stored();
        Box::pin(async move { Ok(value) })
    }

    fn write(&self, value: &Credentials) -> BoxFuture<'_, Result<(), AccountStoreError>> {
        let mut next = value.clone();
        if !next.raw.contains_key("credentialGeneration") {
            next.raw.insert(
                "credentialGeneration".to_owned(),
                Value::String(MINTED.to_owned()),
            );
        }
        *lock(&self.value) = Some(next);
        *lock(&self.writes) += 1;
        Box::pin(async { Ok(()) })
    }

    fn clear(&self) -> BoxFuture<'_, Result<(), AccountStoreError>> {
        *lock(&self.value) = None;
        Box::pin(async { Ok(()) })
    }
}

/// The service's `/v1/me`: it names an account for a bearer token, or nothing for a token it does
/// not know.
#[derive(Debug)]
struct FakeService {
    accounts: BTreeMap<String, String>,
}

impl AccountNamer for FakeService {
    fn account_of<'a>(&'a self, access_token: &'a str) -> BoxFuture<'a, Option<String>> {
        let answer = self.accounts.get(access_token).cloned();
        Box::pin(async move { answer })
    }
}

fn namer(accounts: &[(&str, &str)]) -> FakeService {
    FakeService {
        accounts: accounts
            .iter()
            .map(|(token, account)| ((*token).to_owned(), (*account).to_owned()))
            .collect(),
    }
}

/// A fresh sign-in as the store keeps it: this device and both its keys, a generation, and the
/// account it was signed in to.
fn credentials() -> Credentials {
    let mut credentials = unrecorded();
    credentials.account_id = Some("acct-fence".into());
    credentials
}

/// The same sign-in before the account is recorded on it (the first credential of a login).
fn unrecorded() -> Credentials {
    let mut raw = Map::new();
    raw.insert(
        "credentialGeneration".to_owned(),
        Value::String("generation-1".to_owned()),
    );
    Credentials {
        access_token: "access-1".into(),
        access_token_expires_at: "2030-01-01T00:00:00.000Z".into(),
        refresh_token: "refresh-1".into(),
        device: CredentialDevice {
            id: "dev-1".into(),
            name: "CLI".into(),
        },
        signing_private_key: "c2lnbmluZy0x".into(),
        sealing_private_key: "c2VhbGluZy0x".into(),
        account_id: None,
        owner: None,
        refresh_state: None,
        refresh_attempt: None,
        raw,
    }
}

/// A credential saved by an older version: no generation until the store's next write.
fn before_generations(credentials: Credentials) -> Credentials {
    let mut legacy = credentials;
    legacy.raw.remove("credentialGeneration");
    legacy
}

/// Another process refreshing the tokens keeps the sign-in: no identity field moves.
fn rotated_tokens(mut credentials: Credentials) -> Credentials {
    credentials.access_token = "rotated-access".into();
    credentials.refresh_token = "rotated-refresh".into();
    credentials
}

/// A token refresh of a legacy record: the store mints the generation it never had.
fn refresh_mints_generation(credentials: Credentials) -> Credentials {
    let mut refreshed = rotated_tokens(credentials);
    refreshed.raw.insert(
        "credentialGeneration".to_owned(),
        Value::String("generation-minted-by-refresh".to_owned()),
    );
    refreshed
}

fn with_generation(mut credentials: Credentials, generation: &str) -> Credentials {
    credentials.raw.insert(
        "credentialGeneration".to_owned(),
        Value::String(generation.to_owned()),
    );
    credentials
}

/// One rewrite of the stored record.
type Change = fn(Credentials) -> Credentials;

/// A sign-in that differs from the captured one in exactly one identity field, planted in the raw
/// stored record (the store mints a new generation whenever the device or a key changes).
const ONE_IDENTITY_FIELD: &[(&str, Change)] = &[
    ("device id", |mut credentials| {
        credentials.device.id = "dev-other".into();
        credentials
    }),
    ("signing private key", |mut credentials| {
        credentials.signing_private_key = "c2lnbmluZy0y".into();
        credentials
    }),
    ("sealing private key", |mut credentials| {
        credentials.sealing_private_key = "c2VhbGluZy0y".into();
        credentials
    }),
    ("credential generation", |credentials| {
        with_generation(credentials, "generation-other")
    }),
    ("account", |mut credentials| {
        credentials.account_id = Some("acct-other".into());
        credentials
    }),
];

async fn captured(credentials: Credentials) -> (Arc<FakeStore>, SyncSignIn) {
    let store = FakeStore::holding(credentials);
    let sign_in = SyncSignIn::capture(store.as_ref()).await;
    (store, sign_in)
}

/// One admission of a pin write, as the operation authority runs it.
async fn pin_write(store: &FakeStore, sign_in: &SyncSignIn) -> Result<&'static str, SignInCheck> {
    sign_in.check(store).await.admit(|| "published")
}

#[tokio::test]
async fn given_a_sync_call_when_its_sign_in_is_still_stored_then_a_pin_write_is_admitted() {
    let (store, sign_in) = captured(credentials()).await;
    assert_eq!(pin_write(store.as_ref(), &sign_in).await, Ok("published"));
}

#[tokio::test]
async fn given_a_sync_call_when_another_process_logged_out_meanwhile_then_no_pin_write_is_admitted()
{
    let (store, sign_in) = captured(credentials()).await;
    lock(&store.value).take();
    let mut published = false;
    let refused = sign_in
        .check(store.as_ref())
        .await
        .admit(|| published = true);
    assert_eq!(refused, Err(SignInCheck::Replaced));
    assert!(!published);
    // The refusal is typed, and it stays for every later effect of this call.
    assert_eq!(sign_in.check(store.as_ref()).await, SignInCheck::Replaced);
}

#[tokio::test]
async fn given_a_sync_call_when_a_different_device_signed_in_meanwhile_then_no_pin_write_is_admitted()
 {
    let (store, sign_in) = captured(credentials()).await;
    store.plant(|mut credentials| {
        credentials.device.id = "dev-other".into();
        credentials
    });
    assert_eq!(
        pin_write(store.as_ref(), &sign_in).await,
        Err(SignInCheck::Replaced)
    );
}

#[tokio::test]
async fn given_a_sync_call_when_the_stored_sign_in_differs_only_in_one_identity_field_then_no_pin_write_is_admitted()
 {
    for (field, change) in ONE_IDENTITY_FIELD {
        let (store, sign_in) = captured(credentials()).await;
        store.plant(*change);
        assert_eq!(
            pin_write(store.as_ref(), &sign_in).await,
            Err(SignInCheck::Replaced),
            "{field}"
        );
    }
}

#[tokio::test]
async fn given_a_replacement_that_differs_only_in_one_identity_field_when_the_call_records_the_fetched_account_then_it_is_not_recorded_on_it()
 {
    for (field, change) in ONE_IDENTITY_FIELD {
        let (store, sign_in) = captured(unrecorded()).await;
        let replacement = store.plant(*change);
        let service = namer(&[("access-1", "acct-fence")]);
        let outcome = sign_in
            .record_account(store.as_ref(), "acct-fence", "access-1", &service)
            .await;
        assert_eq!(outcome, SignInCheck::Replaced, "{field}");
        // Nothing was written over the replacement.
        assert_eq!(store.stored(), Some(replacement), "{field}");
        assert_eq!(store.writes(), 0, "{field}");
    }
}

#[tokio::test]
async fn given_another_process_refreshed_the_tokens_while_the_account_was_fetched_when_the_call_records_it_then_the_account_is_recorded_and_a_pin_write_is_admitted()
 {
    let (store, sign_in) = captured(unrecorded()).await;
    store.plant(rotated_tokens);
    let service = namer(&[("rotated-access", "acct-fence")]);
    let outcome = sign_in
        .record_account(store.as_ref(), "acct-fence", "access-1", &service)
        .await;
    assert_eq!(outcome, SignInCheck::Held);
    let recorded = store.stored().expect("a credential is stored");
    assert_eq!(recorded.access_token, "rotated-access");
    assert_eq!(recorded.account_id.as_deref(), Some("acct-fence"));
    assert_eq!(pin_write(store.as_ref(), &sign_in).await, Ok("published"));
}

#[tokio::test]
async fn given_a_sync_call_when_another_process_refreshed_the_tokens_meanwhile_then_a_pin_write_is_admitted()
 {
    let (store, sign_in) = captured(credentials()).await;
    store.plant(rotated_tokens);
    assert_eq!(pin_write(store.as_ref(), &sign_in).await, Ok("published"));
}

#[tokio::test]
async fn given_a_credential_stored_before_generations_existed_when_the_call_records_its_account_then_the_generation_that_write_mints_does_not_retire_it()
 {
    let (store, sign_in) = captured(before_generations(unrecorded())).await;
    let service = namer(&[("access-1", "acct-fence")]);
    assert_eq!(
        sign_in
            .record_account(store.as_ref(), "acct-fence", "access-1", &service)
            .await,
        SignInCheck::Held
    );
    let recorded = store.stored().expect("a credential is stored");
    assert_eq!(recorded.account_id.as_deref(), Some("acct-fence"));
    assert_eq!(
        recorded
            .raw
            .get("credentialGeneration")
            .and_then(Value::as_str),
        Some(MINTED)
    );
    assert_eq!(pin_write(store.as_ref(), &sign_in).await, Ok("published"));
}

#[tokio::test]
async fn given_a_credential_stored_before_generations_existed_when_a_token_refresh_mints_its_generation_while_the_account_is_fetched_then_the_account_is_recorded_and_a_pin_write_is_admitted()
 {
    let (store, sign_in) = captured(before_generations(unrecorded())).await;
    store.plant(refresh_mints_generation);
    let service = namer(&[("rotated-access", "acct-fence")]);
    assert_eq!(
        sign_in
            .record_account(store.as_ref(), "acct-fence", "access-1", &service)
            .await,
        SignInCheck::Held
    );
    let recorded = store.stored().expect("a credential is stored");
    assert_eq!(recorded.access_token, "rotated-access");
    assert_eq!(recorded.account_id.as_deref(), Some("acct-fence"));
    assert_eq!(pin_write(store.as_ref(), &sign_in).await, Ok("published"));
}

#[tokio::test]
async fn given_a_call_that_took_the_generation_a_token_refresh_minted_when_the_stored_sign_in_later_carries_another_generation_then_no_pin_write_is_admitted()
 {
    let (store, sign_in) = captured(before_generations(unrecorded())).await;
    store.plant(refresh_mints_generation);
    // The generation is taken from any read of the stored record, not only the account write.
    assert_eq!(sign_in.check(store.as_ref()).await, SignInCheck::Held);
    store.plant(|credentials| with_generation(credentials, "generation-other"));
    assert_eq!(
        pin_write(store.as_ref(), &sign_in).await,
        Err(SignInCheck::Replaced)
    );
}

#[tokio::test]
async fn given_a_sync_call_when_another_sign_in_replaced_the_stored_one_then_its_account_request_is_refused_before_it_is_sent()
 {
    let (store, sign_in) = captured(credentials()).await;
    let sent = Mutex::new(Vec::new());
    let request = |path: &'static str| lock(&sent).push(path);
    assert!(
        sign_in
            .check(store.as_ref())
            .await
            .admit(|| request("/v1/me"))
            .is_ok()
    );
    store.plant(|mut credentials| {
        credentials.device.id = "dev-other".into();
        credentials.access_token = "replacement-access".into();
        credentials
    });
    assert_eq!(
        sign_in
            .check(store.as_ref())
            .await
            .admit(|| request("/v1/me")),
        Err(SignInCheck::Replaced)
    );
    assert_eq!(*lock(&sent), vec!["/v1/me"]);
}

#[tokio::test]
async fn given_a_sync_call_when_another_sign_in_replaced_the_stored_one_then_its_device_listing_is_refused_before_it_is_sent()
 {
    let (store, sign_in) = captured(credentials()).await;
    let sent = Mutex::new(Vec::new());
    let request = |path: &'static str| lock(&sent).push(path);
    assert!(
        sign_in
            .check(store.as_ref())
            .await
            .admit(|| request("/v1/me"))
            .is_ok()
    );
    store.plant(|mut credentials| {
        credentials.device.id = "dev-other".into();
        credentials.access_token = "replacement-access".into();
        credentials
    });
    assert_eq!(
        sign_in
            .check(store.as_ref())
            .await
            .admit(|| request("/v1/devices")),
        Err(SignInCheck::Replaced)
    );
    assert_eq!(*lock(&sent), vec!["/v1/me"]);
}

#[tokio::test]
async fn given_a_credential_with_neither_a_generation_nor_an_account_when_a_record_for_the_same_device_and_keys_under_another_account_replaces_it_then_that_record_is_left_alone_and_no_pin_write_is_admitted()
 {
    let (store, sign_in) = captured(before_generations(unrecorded())).await;
    let replacement = store.plant(|credentials| {
        with_generation(
            Credentials {
                account_id: Some("acct-other".into()),
                ..credentials
            },
            "generation-of-the-other-account",
        )
    });
    let service = namer(&[("access-1", "acct-fence")]);
    assert_eq!(
        sign_in
            .record_account(store.as_ref(), "acct-fence", "access-1", &service)
            .await,
        SignInCheck::Replaced
    );
    assert_eq!(store.stored(), Some(replacement));
    assert_eq!(store.writes(), 0);
    assert_eq!(
        pin_write(store.as_ref(), &sign_in).await,
        Err(SignInCheck::Replaced)
    );
}

#[tokio::test]
async fn given_a_credential_with_neither_a_generation_nor_an_account_when_a_sign_in_to_another_account_on_the_same_device_and_keys_replaces_it_while_the_account_is_fetched_then_that_account_is_not_overwritten()
 {
    let (store, sign_in) = captured(before_generations(unrecorded())).await;
    store.plant(|credentials| Credentials {
        access_token: "other-account-access".into(),
        refresh_token: "other-account-refresh".into(),
        ..with_generation(credentials, "generation-of-the-other-sign-in")
    });
    let service = namer(&[
        ("access-1", "acct-fence"),
        ("other-account-access", "acct-other"),
    ]);
    let replacement = store.stored();
    assert_eq!(
        sign_in
            .record_account(store.as_ref(), "acct-fence", "access-1", &service)
            .await,
        SignInCheck::Replaced
    );
    assert_eq!(store.stored(), replacement);
    assert_eq!(store.writes(), 0);
    // Once refused as another sign-in, this call stays retired even if the old record returns.
    store.plant(|_| credentials());
    assert_eq!(
        pin_write(store.as_ref(), &sign_in).await,
        Err(SignInCheck::Replaced)
    );
}

#[tokio::test]
async fn given_nothing_stored_when_a_call_captures_it_then_its_effects_run_unfenced() {
    let store = Arc::new(FakeStore::default());
    let sign_in = SyncSignIn::capture(store.as_ref()).await;
    assert!(sign_in.started_with().is_none());
    assert_eq!(
        sign_in.check(store.as_ref()).await,
        SignInCheck::NotSignedIn
    );
    assert_eq!(pin_write(store.as_ref(), &sign_in).await, Ok("published"));
}

#[tokio::test]
async fn given_an_unreadable_store_when_a_call_captures_it_then_every_effect_reports_the_reason() {
    struct Unreadable;
    impl AccountCredentialStore for Unreadable {
        fn read(&self) -> BoxFuture<'_, Result<Option<Credentials>, AccountStoreError>> {
            Box::pin(async { Err(AccountStoreError::StoreUnavailable("locked".into())) })
        }
        fn write(&self, _value: &Credentials) -> BoxFuture<'_, Result<(), AccountStoreError>> {
            Box::pin(async { Ok(()) })
        }
        fn clear(&self) -> BoxFuture<'_, Result<(), AccountStoreError>> {
            Box::pin(async { Ok(()) })
        }
    }
    let store = Unreadable;
    let sign_in = SyncSignIn::capture(&store).await;
    assert_eq!(
        sign_in.check(store.as_ref()).await.admit(|| "published"),
        Err(SignInCheck::Unreadable("locked".into()))
    );
}

#[tokio::test]
async fn the_snapshot_never_holds_key_material_but_keeps_the_record_it_started_with() {
    let (_store, sign_in) = captured(credentials()).await;
    let debug = format!("{sign_in:?}");
    assert!(!debug.contains("c2lnbmluZy0x"), "{debug}");
    assert!(!debug.contains("c2VhbGluZy0x"), "{debug}");
    // The record the call started with is kept whole, for its token and its keys.
    let started_with = sign_in.started_with().expect("a sign-in was captured");
    assert_eq!(started_with.device.id, "dev-1");
    assert_eq!(started_with.access_token, "access-1");
    assert_eq!(started_with.signing_private_key, "c2lnbmluZy0x");
}
