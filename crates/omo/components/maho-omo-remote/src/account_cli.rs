//! Port of `packages/omo-native/account-cli.ts`, `account-show.ts`, `account-session-outcome.ts`,
//! `account-store.ts`, and `#14711` (`logout` single store call on storage failure): `mhc account`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use memory_core::sync::crypto::trust_pin::{PinLoad, forget_trust_anchor, load_trust_anchor};
use serde_json::{Value, json};

use crate::account_devices::{AccountRequestFn, reqwest_account_request, run_devices_verb};
use crate::account_store::{
    AccountCredentialStore, AccountExit, AccountStoreError, BeforeKeysDiscarded, BoxFuture,
    Credentials, DiscardCause, DiscardedCredential, FileAccountCredentialStore,
    clear_signed_out_marker, credential_id, parse_expiry_ms, read_signed_out_marker,
    retire_sync_pin_on_discard, signed_out_marker_path, write_signed_out_marker,
};
use crate::context::{LineSink, RemoteContext};
use crate::device_service_handoff::{
    CliDeviceServiceHandoff, DeviceServiceHandoff, HandOverRenew, HandOverRenewError,
};
use crate::sync_status::sync_marks_dir;

pub const ACCOUNT_USAGE: &str = "usage: omo account show [--account <id>]|adopt [--replace]|token|export|forget [--device <id>]|devices [revoke <id>]|sign-in [--stdin|--check]|retire-sync --account <id>|store status|enable|disable [--discard]";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RefreshOutcome {
    Refreshed {
        access_token: String,
        access_token_expires_at: String,
        refresh_token: String,
    },
    Refused {
        status: u16,
        code: String,
    },
    Pending {
        deadline_iso: String,
    },
    RateLimited,
    NotSent,
    Failed(String),
}

pub type RefreshTokenFn =
    Arc<dyn Fn(&str, &str) -> BoxFuture<'static, RefreshOutcome> + Send + Sync>;

pub struct AccountCommandDependencies {
    pub api: String,
    pub store: Arc<dyn AccountCredentialStore>,
    pub home: PathBuf,
    pub pin_dir: PathBuf,
    pub before_keys_discarded: BeforeKeysDiscarded,
    pub device_service: Option<Arc<dyn DeviceServiceHandoff>>,
    pub refresh_token: RefreshTokenFn,
    pub account_request: AccountRequestFn,
    pub read_stdin: Arc<dyn Fn() -> String + Send + Sync>,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    pub output: LineSink,
    pub error: LineSink,
}

impl AccountCommandDependencies {
    pub(crate) fn reply(&self, value: &Value, code: AccountExit) -> i32 {
        (self.output)(&value.to_string());
        code.code()
    }

    fn marker_path(&self) -> PathBuf {
        signed_out_marker_path(&self.home, &credential_id(&self.api))
    }

    fn discard(&self, current: &Credentials, cause: DiscardCause) {
        (self.before_keys_discarded)(DiscardedCredential::Credential {
            device_id: current.device.id.clone(),
            account_id: current.effective_account_id().map(str::to_owned),
            cause,
        });
    }

    fn signed_out(&self) -> i32 {
        match read_signed_out_marker(&self.marker_path()) {
            None => self.reply(&json!({ "signedIn": false }), AccountExit::SignedOut),
            Some(marker) => self.reply(
                &json!({ "signedIn": false, "signedOut": marker.to_value() }),
                AccountExit::LoggedOut,
            ),
        }
    }
}

pub fn account_store_failure(deps: &AccountCommandDependencies, error: &AccountStoreError) -> i32 {
    (deps.error)(error.message());
    match error {
        AccountStoreError::KeychainLocked(_) => deps.reply(
            &json!({ "keychain": "locked" }),
            AccountExit::KeychainLocked,
        ),
        AccountStoreError::DeleteRefused(_, os_status) => {
            let mut body = json!({ "keychain": "delete-refused" });
            if let Some(status) = os_status {
                body["osStatus"] = json!(status);
            }
            deps.reply(&body, AccountExit::DeleteRefused)
        }
        AccountStoreError::KeychainUnavailable(_) => deps.reply(
            &json!({ "keychain": "unavailable" }),
            AccountExit::KeychainUnavailable,
        ),
        AccountStoreError::StoreUnavailable(_) => deps.reply(
            &json!({ "error": "store-unavailable" }),
            AccountExit::StoreUnavailable,
        ),
        AccountStoreError::InvalidState(_) | AccountStoreError::Other(_) => {
            AccountExit::Failed.code()
        }
    }
}

fn sync_state_of(pin_dir: &Path, account: &str) -> &'static str {
    match load_trust_anchor(pin_dir, account) {
        Ok(PinLoad::Loaded { .. }) => "joined",
        Ok(PinLoad::Refused {
            reason: "corrupt_pin",
            ..
        }) => "corrupt_pin",
        _ => "not_joined",
    }
}

fn reported_refresh_state(current: &Credentials) -> &'static str {
    if current.refresh_state.as_deref() != Some("uncertain") {
        return "ok";
    }
    let Some(attempt) = &current.refresh_attempt else {
        return "expired";
    };
    if attempt.get("state").and_then(Value::as_str) == Some("exhausted") || current.owner.is_none()
    {
        return "expired";
    }
    "uncertain"
}

pub async fn show_account(
    deps: &AccountCommandDependencies,
    flags: &[String],
) -> Result<i32, AccountStoreError> {
    // Validate flags before reading the store: an invalid `show` invocation must not touch
    // credentials (#17043). `--account` is accepted only as the first flag with a non-empty id
    // that is not itself an option; anything else is the usage error.
    let account = if flags.is_empty() {
        None
    } else if flags.len() <= 2 && flags[0] == "--account" {
        match flags.get(1) {
            Some(id) if !id.is_empty() && !id.starts_with("--") => Some(id.as_str()),
            _ => {
                (deps.error)("omo account show: --account needs an account id");
                return Ok(AccountExit::Invalid.code());
            }
        }
    } else {
        (deps.error)("omo account show: use show or show --account <id>");
        return Ok(AccountExit::Invalid.code());
    };
    let current = deps.store.read().await?;
    let mut body = match &current {
        None => {
            let mut obj = json!({ "signedIn": false });
            if let Some(marker) = read_signed_out_marker(&deps.marker_path()) {
                obj["signedOut"] = marker.to_value();
            }
            obj
        }
        Some(cred) => json!({
            "signedIn": true,
            "device": { "id": cred.device.id, "name": cred.device.name },
            "refreshState": reported_refresh_state(cred),
        }),
    };
    if let Some(account) = account {
        body["sync"] = Value::String(sync_state_of(&deps.pin_dir, account).into());
    }
    if let Some(storage) = deps.store.storage() {
        body["storage"] = Value::String(storage.into());
    }
    Ok(deps.reply(&body, AccountExit::Ok))
}

async fn adopt(deps: &AccountCommandDependencies, replace: bool) -> Result<i32, AccountStoreError> {
    let Some(incoming) = Credentials::parse_adopt_input(&(deps.read_stdin)()) else {
        (deps.error)("omo account adopt: stdin is not a valid credential");
        return Ok(AccountExit::Invalid.code());
    };
    let current = match deps.store.read().await {
        Ok(current) => current,
        Err(AccountStoreError::InvalidState(_)) if replace => None,
        Err(error) => return Err(error),
    };
    if let Some(curr) = &current
        && curr.device.id != incoming.device.id
        && !replace
    {
        return Ok(deps.reply(
            &json!({
                "conflict": {
                    "device": { "id": curr.device.id, "name": curr.device.name }
                }
            }),
            AccountExit::Conflict,
        ));
    }
    let keep_current = current.as_ref().is_some_and(|curr| {
        curr.device.id == incoming.device.id
            && curr.refresh_state.as_deref() != Some("uncertain")
            && parse_expiry_ms(&curr.access_token_expires_at)
                > parse_expiry_ms(&incoming.access_token_expires_at)
    });
    if let Some(curr) = &current
        && curr.device.id != incoming.device.id
    {
        deps.discard(curr, DiscardCause::Replaced);
    }
    if !keep_current {
        deps.store.write(&incoming).await?;
    }
    clear_signed_out_marker(&deps.marker_path());
    let adopted = match (&current, keep_current) {
        (Some(curr), true) => curr.clone(),
        _ => incoming.clone(),
    };
    let mut reply = json!({
        "adopted": true,
        "device": { "id": incoming.device.id, "name": incoming.device.name },
    });
    if let Some(storage) = deps.store.storage() {
        reply["storage"] = Value::String(storage.into());
    }
    // The marker is gone, so the keys go to the device service. The reply waits for it: a renewal can
    // end the sign-in.
    if let Some(ds) = &deps.device_service {
        match hand_over_sign_in(deps, ds.as_ref(), &adopted).await {
            HandOverOutcome::SignedIn => {}
            HandOverOutcome::Ended(code) => {
                return Ok(deps.reply(&json!({ "ended": { "code": code } }), AccountExit::Ended));
            }
            HandOverOutcome::SignedOut => return Ok(deps.signed_out()),
            HandOverOutcome::Failed(message) => {
                return session_failure(
                    deps,
                    &format!("omo account adopt: the hand-over failed: {message}"),
                )
                .await;
            }
        }
    }
    Ok(deps.reply(&reply, AccountExit::Ok))
}

/// What the renewal during a hand-off left behind. `lost` is a failure after which the stored sign-in
/// cannot be relied on any more (another process holds the refresh, or the store failed), so the
/// caller must not report success.
#[derive(Default)]
struct RenewState {
    ended: Option<String>,
    signed_out: bool,
    lost: Option<String>,
}

enum HandOverOutcome {
    SignedIn,
    SignedOut,
    Ended(String),
    Failed(String),
}

/// The renewal of a stored sign-in for the hand-off: only a sign-in that names no account needs its
/// token. `None` once signed out; a session the account service ended is recorded in `ended` and
/// returned as [`HandOverRenewError::Ended`].
fn renew_for_hand_over<'a>(
    deps: &'a AccountCommandDependencies,
    state: Arc<Mutex<RenewState>>,
) -> HandOverRenew<'a> {
    Box::new(
        move || -> BoxFuture<'a, Result<Option<Credentials>, HandOverRenewError>> {
            Box::pin(async move {
                match access_token(deps).await {
                    Ok(AccessToken::Token(current)) => Ok(Some(*current)),
                    Ok(AccessToken::SignedOut) => {
                        state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .signed_out = true;
                        Ok(None)
                    }
                    Ok(AccessToken::Ended(code)) => {
                        state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .ended = Some(code.clone());
                        Err(HandOverRenewError::Ended(format!(
                            "the account service ended this sign-in ({code})"
                        )))
                    }
                    Ok(AccessToken::Uncertain(_)) => {
                        let message = "the sign-in could not be renewed now".to_owned();
                        state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .lost = Some(message.clone());
                        Err(HandOverRenewError::Other(message))
                    }
                    Ok(AccessToken::Failure) => Err(HandOverRenewError::Other(
                        "the sign-in could not be renewed now".into(),
                    )),
                    Ok(AccessToken::TermsNotAccepted) => {
                        Err(HandOverRenewError::Other(TERMS_NOT_ACCEPTED_MESSAGE.into()))
                    }
                    Err(error) => {
                        let message = error.message().to_owned();
                        state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .lost = Some(message.clone());
                        Err(HandOverRenewError::Other(message))
                    }
                }
            })
        },
    )
}

/// Hands a stored sign-in to the device service, which renews it only when it needs its token. A
/// renewal that finds the session ended, removed, or no longer reliable is returned as an outcome
/// the caller answers instead of reporting success.
async fn hand_over_sign_in(
    deps: &AccountCommandDependencies,
    device_service: &dyn DeviceServiceHandoff,
    credentials: &Credentials,
) -> HandOverOutcome {
    let state = Arc::new(Mutex::new(RenewState::default()));
    device_service
        .adopt(
            credentials,
            Some(renew_for_hand_over(deps, Arc::clone(&state))),
        )
        .await;
    let state = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(code) = &state.ended {
        return HandOverOutcome::Ended(code.clone());
    }
    if state.signed_out {
        return HandOverOutcome::SignedOut;
    }
    if let Some(message) = &state.lost {
        return HandOverOutcome::Failed(message.clone());
    }
    HandOverOutcome::SignedIn
}

const REVOKING_CODES: [&str; 5] = [
    "unauthorized",
    "account_deleted",
    "reauth_required",
    "invalid_grant",
    "device_revoked",
];

/// What one access-token read produced, before a verb turns it into its own reply: upstream's
/// `session.accessToken()`, whose failures every account verb answers through `sessionFailure`.
pub enum AccessToken {
    /// The credential to send, already refreshed when it sat within the 30 s skew. Boxed because a
    /// whole credential is far larger than the outcome labels beside it.
    Token(Box<Credentials>),
    /// Nothing is stored: the verb answers as signed out.
    SignedOut,
    /// The service ended this sign-in, and `code` says why.
    Ended(String),
    /// Another process holds the refresh; `deadline` is when that attempt is decided.
    Uncertain(String),
    /// The refresh failed in a way `sessionFailure` answers from the store's own state.
    Failure,
    /// The account has not accepted the current Terms; restored pre-send record.
    TermsNotAccepted,
}

pub async fn access_token(
    deps: &AccountCommandDependencies,
) -> Result<AccessToken, AccountStoreError> {
    let Some(current) = deps.store.read().await? else {
        return Ok(AccessToken::SignedOut);
    };
    if current.refresh_state.as_deref() == Some("uncertain") || current.refresh_attempt.is_some() {
        return Ok(AccessToken::Ended("refresh_recovery_expired".into()));
    }
    let now_ms = (deps.now)();
    if parse_expiry_ms(&current.access_token_expires_at).unwrap_or(0) > now_ms + 30_000 {
        return Ok(AccessToken::Token(Box::new(current)));
    }
    let journaled = current.with_refresh_state(Some("uncertain"));
    deps.store.write(&journaled).await?;
    match (deps.refresh_token)(&deps.api, &current.refresh_token).await {
        RefreshOutcome::Refreshed {
            access_token,
            access_token_expires_at,
            refresh_token,
        } => {
            let mut next = current.with_refresh_state(None);
            next.access_token = access_token;
            next.access_token_expires_at = access_token_expires_at;
            next.refresh_token = refresh_token;
            deps.store.write(&next).await?;
            Ok(AccessToken::Token(Box::new(next)))
        }
        RefreshOutcome::Refused { status, code }
            if status < 500 && REVOKING_CODES.contains(&code.as_str()) =>
        {
            deps.discard(&current, DiscardCause::Refused);
            deps.store.clear().await?;
            if let Some(ds) = &deps.device_service {
                ds.forget().await;
            }
            Ok(AccessToken::Ended(code))
        }
        RefreshOutcome::Pending { deadline_iso } => Ok(AccessToken::Uncertain(deadline_iso)),
        RefreshOutcome::RateLimited | RefreshOutcome::NotSent => {
            deps.store.write(&current).await?;
            Ok(AccessToken::Failure)
        }
        RefreshOutcome::Refused { status: 403, code } if code == "terms_not_accepted" => {
            deps.store.write(&current).await?;
            Ok(AccessToken::TermsNotAccepted)
        }
        RefreshOutcome::Refused { .. } | RefreshOutcome::Failed(_) => Ok(AccessToken::Failure),
    }
}

fn token_reply(deps: &AccountCommandDependencies, current: &Credentials) -> i32 {
    let mut reply = json!({
        "accessToken": current.access_token,
        "accessTokenExpiresAt": current.access_token_expires_at,
        "device": { "id": current.device.id, "name": current.device.name },
    });
    if let Some(owner) = &current.owner {
        reply["owner"] = owner.clone();
    }
    deps.reply(&reply, AccountExit::Ok)
}

const TERMS_NOT_ACCEPTED_MESSAGE: &str = "Your OmO account has not accepted the current Terms. Accept them on your OmO account page, then try again.";

pub(crate) fn terms_not_accepted_reply(deps: &AccountCommandDependencies) -> i32 {
    (deps.error)(TERMS_NOT_ACCEPTED_MESSAGE);
    deps.reply(
        &json!({ "terms": "not_accepted" }),
        AccountExit::TermsNotAccepted,
    )
}

async fn token(deps: &AccountCommandDependencies) -> Result<i32, AccountStoreError> {
    match access_token(deps).await? {
        AccessToken::Token(current) => Ok(token_reply(deps, current.as_ref())),
        AccessToken::SignedOut => Ok(deps.signed_out()),
        AccessToken::Ended(code) => {
            Ok(deps.reply(&json!({ "ended": { "code": code } }), AccountExit::Ended))
        }
        AccessToken::Uncertain(deadline_iso) => Ok(deps.reply(
            &json!({ "uncertain": { "deadline": deadline_iso } }),
            AccountExit::Uncertain,
        )),
        AccessToken::Failure => {
            session_failure(deps, "omo account token: the refresh failed").await
        }
        AccessToken::TermsNotAccepted => Ok(terms_not_accepted_reply(deps)),
    }
}

fn pending_deadline(after: &Credentials) -> serde_json::Value {
    let deadline = after
        .refresh_attempt
        .as_ref()
        .and_then(|attempt| attempt.get("deadline"))
        .and_then(serde_json::Value::as_i64);
    match deadline {
        Some(deadline) => chrono::DateTime::from_timestamp_millis(deadline).map_or_else(
            || json!({}),
            |at| json!({ "deadline": at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true) }),
        ),
        None => json!({}),
    }
}

pub(crate) async fn session_failure(
    deps: &AccountCommandDependencies,
    fallback_message: &str,
) -> Result<i32, AccountStoreError> {
    let after = deps.store.read().await?;
    (deps.error)(fallback_message);
    let Some(after) = after else {
        return Ok(deps.signed_out());
    };
    // A stored renewal journal is not a verdict (desktop#8613): this call may only have waited for
    // the lock while another process is still inside that renewal. Report it uncertain; only a
    // recovery verdict above reports `ended`.
    if after.refresh_state.as_deref() == Some("uncertain") {
        let deadline = pending_deadline(&after);
        return Ok(deps.reply(&json!({ "uncertain": deadline }), AccountExit::Uncertain));
    }
    Ok(AccountExit::Failed.code())
}

async fn forget(
    deps: &AccountCommandDependencies,
    flags: &[String],
) -> Result<i32, AccountStoreError> {
    if !flags.is_empty() {
        let device = flags.get(1).map(String::as_str).unwrap_or_default();
        if flags.len() != 2
            || flags[0] != "--device"
            || device.is_empty()
            || device.starts_with("--")
        {
            (deps.error)("omo account forget: use forget or forget --device <id>");
            return Ok(AccountExit::Invalid.code());
        }
        let current = match deps.store.read().await {
            Ok(current) => current,
            Err(AccountStoreError::InvalidState(message)) => {
                (deps.error)(&message);
                return Ok(deps.reply(
                    &json!({ "forgotten": false, "error": "unreadable-credential" }),
                    AccountExit::Failed,
                ));
            }
            Err(error) => return Err(error),
        };
        if let Some(curr) = &current
            && curr.device.id != device
        {
            (deps.error)(&format!(
                "omo account forget --device acts on this device only; sign out device {device} with omo account devices revoke {device}"
            ));
            return Ok(deps.reply(
                &json!({
                    "forgotten": false,
                    "device": { "id": curr.device.id, "name": curr.device.name }
                }),
                AccountExit::Conflict,
            ));
        }
        if let Some(curr) = &current {
            deps.discard(curr, DiscardCause::Forget);
        }
        deps.store.clear().await?;
        let code = deps.reply(&json!({ "forgotten": true }), AccountExit::Ok);
        if let Some(ds) = &deps.device_service {
            ds.forget().await;
        }
        return Ok(code);
    }
    match deps.store.read().await {
        Ok(Some(curr)) => {
            deps.discard(&curr, DiscardCause::Forget);
            deps.store.clear().await?;
        }
        Ok(None) => {
            deps.store.clear().await?;
        }
        Err(AccountStoreError::InvalidState(_)) => {
            deps.store.clear().await?;
            (deps.before_keys_discarded)(DiscardedCredential::Unreadable);
        }
        Err(error) => return Err(error),
    }
    if let Some(ds) = &deps.device_service {
        ds.forget().await;
    }
    Ok(deps.reply(&json!({ "forgotten": true }), AccountExit::Ok))
}

fn run_account_store(deps: &AccountCommandDependencies, flags: &[String]) -> i32 {
    let verb = flags.first().map(String::as_str).unwrap_or_default();
    let rest = flags.get(1..).unwrap_or_default();
    let discard = rest.len() == 1 && rest[0] == "--discard";
    let valid = (verb == "status" && rest.is_empty())
        || (verb == "enable" && rest.is_empty())
        || (verb == "disable" && (rest.is_empty() || discard));
    if !valid {
        (deps.error)("usage: omo account store status|enable|disable [--discard]");
        return AccountExit::Invalid.code();
    }
    if verb == "status" {
        let path = crate::account_store::omo_home_dir(&deps.home).join("keychain");
        return deps.reply(
            &json!({ "store": "login", "state": "absent", "path": path }),
            AccountExit::Ok,
        );
    }
    (deps.error)("omo account store: OmO's own keychain exists on macOS only.");
    AccountExit::Invalid.code()
}

pub async fn logout_account_session(deps: &AccountCommandDependencies) -> i32 {
    let current = match deps.store.read().await {
        Ok(current) => Ok(current),
        Err(AccountStoreError::InvalidState(_)) => Err(()),
        Err(
            AccountStoreError::StoreUnavailable(_)
            | AccountStoreError::KeychainLocked(_)
            | AccountStoreError::KeychainUnavailable(_)
            | AccountStoreError::DeleteRefused(..),
        ) => {
            if let Some(ds) = &deps.device_service {
                ds.forget().await;
            }
            (deps.error)(
                "OmO could not read the credential store. Stored credentials and device keys were left untouched; run omo logout again when the keyring answers.",
            );
            return AccountExit::StoreUnavailable.code();
        }
        Err(AccountStoreError::Other(message)) => {
            if let Some(ds) = &deps.device_service {
                ds.forget().await;
            }
            (deps.error)(&message);
            return AccountExit::Failed.code();
        }
    };
    let device_id = match &current {
        Ok(Some(cred)) => Some(cred.device.id.as_str()),
        Ok(None) | Err(()) => None,
    };
    if let Err(error) = write_signed_out_marker(&deps.marker_path(), device_id) {
        if let Some(ds) = &deps.device_service {
            ds.forget().await;
        }
        (deps.error)(&error);
        return AccountExit::Failed.code();
    }
    match &current {
        Ok(Some(cred)) => deps.discard(cred, DiscardCause::Logout),
        Ok(None) => {}
        Err(()) => (deps.before_keys_discarded)(DiscardedCredential::Unreadable),
    }
    let cleared = deps.store.clear().await;
    if let Some(ds) = &deps.device_service {
        ds.forget().await;
    }
    if let Err(error) = cleared {
        (deps.error)(error.message());
        return AccountExit::Failed.code();
    }
    AccountExit::Ok.code()
}

pub async fn run_account_verb(deps: &AccountCommandDependencies, args: &[String]) -> i32 {
    // Help is answered before any credential store, stdin, sync-pin, device-service or network
    // access (#17043, upstream 1e730e7287). `account_help` is pure and returns `None` when `args`
    // is not a help request; an unknown verb's `--help` stays on the invalid default arm.
    if let Some(help) = crate::account_usage::account_help(args) {
        (deps.output)(&help);
        return AccountExit::Ok.code();
    }
    let verb = args.first().map(String::as_str).unwrap_or_default();
    let flags = args.get(1..).unwrap_or_default();
    let outcome = match verb {
        "show" => show_account(deps, flags).await,
        "adopt" => {
            if flags.len() > 1 || (flags.len() == 1 && flags[0] != "--replace") {
                (deps.error)("omo account adopt: use adopt or adopt --replace");
                Ok(AccountExit::Invalid.code())
            } else {
                adopt(deps, flags.len() == 1).await
            }
        }
        "token" => {
            if !flags.is_empty() {
                (deps.error)("omo account token: takes no flags");
                Ok(AccountExit::Invalid.code())
            } else {
                token(deps).await
            }
        }
        "export" => {
            if !flags.is_empty() {
                (deps.error)("omo account export: takes no flags");
                Ok(AccountExit::Invalid.code())
            } else {
                match deps.store.read().await {
                    Ok(None) => Ok(deps.signed_out()),
                    Ok(Some(cred)) => Ok(deps.reply(&cred.to_value(), AccountExit::Ok)),
                    Err(error) => Err(error),
                }
            }
        }
        "forget" => forget(deps, flags).await,
        "devices" => run_devices_verb(deps, flags).await,
        "store" => Ok(run_account_store(deps, flags)),
        "retire-sync" => {
            let account = if flags.len() == 2 && flags[0] == "--account" {
                Some(flags[1].as_str()).filter(|id| !id.is_empty() && !id.starts_with("--"))
            } else {
                None
            };
            let Some(account) = account else {
                (deps.error)("omo account retire-sync: use retire-sync --account <id>");
                return AccountExit::Invalid.code();
            };
            if let Err(error) = forget_trust_anchor(&deps.pin_dir, account) {
                (deps.error)(&error.to_string());
                return AccountExit::Failed.code();
            }
            Ok(deps.reply(&json!({ "retired": true }), AccountExit::Ok))
        }
        _ => {
            (deps.error)(ACCOUNT_USAGE);
            Ok(AccountExit::Invalid.code())
        }
    };
    match outcome {
        Ok(code) => code,
        Err(error) => account_store_failure(deps, &error),
    }
}

pub async fn run_account_cli(ctx: &RemoteContext, args: &[String]) -> i32 {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| ctx.state_dir.clone());
    let env: BTreeMap<String, String> = maho_core::config::current_env().into_iter().collect();
    let cwd = std::env::current_dir().unwrap_or_else(|_| home.clone());
    let pin_dir = sync_marks_dir(&env, &cwd);
    let api = env
        .get("OMO_SERVICE_API_URL")
        .cloned()
        .unwrap_or_else(|| "https://api.omo.dev".into());
    let store: Arc<dyn AccountCredentialStore> =
        Arc::new(FileAccountCredentialStore::new(&home, &api));
    let handoff: Arc<dyn DeviceServiceHandoff> = Arc::new(CliDeviceServiceHandoff::for_state_dir(
        api.clone(),
        ctx.state_dir.clone(),
        &ctx.version,
        Arc::clone(&ctx.error),
    ));
    let ctx_for_stdin = ctx.clone();
    let account_request = reqwest_account_request(api.clone());
    let deps = AccountCommandDependencies {
        api,
        store,
        home,
        pin_dir: pin_dir.clone(),
        before_keys_discarded: retire_sync_pin_on_discard(pin_dir, Arc::clone(&ctx.error)),
        device_service: Some(handoff),
        refresh_token: Arc::new(|_api, _refresh| {
            Box::pin(async {
                RefreshOutcome::Failed(
                    "mhc has no hosted account refresh service in local mode".into(),
                )
            })
        }),
        account_request,
        read_stdin: Arc::new(move || ctx_for_stdin.read_stdin()),
        now: Arc::clone(&ctx.now),
        output: Arc::clone(&ctx.output),
        error: Arc::clone(&ctx.error),
    };
    run_account_verb(&deps, args).await
}
