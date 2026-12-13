//! The sign-in one sync call is tied to (#12945, #13138): an immutable snapshot of the stored
//! credential taken when the call starts, and the check every effect it admits - the account it
//! records, a pin write, a request - runs against the credential re-read right before.
//!
//! A sign-in that replaced the stored one while keeping the device id (other keys, another
//! account, or a new credential generation) is another sign-in: nothing is recorded on it, no pin
//! is written under it, and its token is never sent beside the earlier sign-in's keys. A token
//! refresh is the same sign-in and is accepted, and so is a record saved by an older version that
//! has no generation yet: its generation is taken once, from the store's next write.
//!
//! Source: packages/omo-native/sync-context.ts (`sameIdentity`, `stillHeld`, `token`).

use std::sync::{Mutex, MutexGuard};

use memory_core::sync::crypto::signatures;

use crate::account_store::{AccountCredentialStore, BoxFuture, Credentials};

/// The stored-record key that carries the credential generation. The fork's [`Credentials`] has
/// no typed field for it, but keeps every field it does not model in `raw`, so a generation
/// written by `mhc login` is still on the record (and survives a write).
const GENERATION_KEY: &str = "credentialGeneration";

/// What a re-read of the stored sign-in says about the one a sync call started with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignInCheck {
    /// The stored record is this sign-in; its token may have been refreshed meanwhile.
    Held,
    /// Nothing was stored when the call started: no sign-in to tie its effects to.
    NotSignedIn,
    /// Another sign-in replaced the stored one (or it was signed out): refuse the effect.
    Replaced,
    /// The stored sign-in could not be read; the reason is the store's own.
    Unreadable(String),
}

impl SignInCheck {
    /// Whether an effect may run: the same sign-in, or no sign-in at all (local mode).
    pub fn may_proceed(&self) -> bool {
        matches!(self, Self::Held | Self::NotSignedIn)
    }

    /// Why the effect must not run under this sign-in, when it must not.
    pub fn refusal(&self) -> Option<&str> {
        match self {
            Self::Held | Self::NotSignedIn => None,
            Self::Replaced => Some("the signed-in device is no longer current"),
            Self::Unreadable(reason) => Some(reason),
        }
    }

    /// Runs `effect` only while this check lets it: a pin write, a request, a record.
    pub fn admit<T>(&self, effect: impl FnOnce() -> T) -> Result<T, Self> {
        if self.may_proceed() {
            Ok(effect())
        } else {
            Err(self.clone())
        }
    }
}

/// The account the service names for an access token, or `None` when it cannot be learned. Only
/// the service can tell a refreshed token from another sign-in's, so the account write asks it.
pub trait AccountNamer {
    fn account_of<'a>(&'a self, access_token: &'a str) -> BoxFuture<'a, Option<String>>;
}

/// One sign-in as it was when the call started, plus what has been learnt about it since.
#[derive(Debug)]
struct Held {
    device_id: String,
    /// A digest of both private keys, so this snapshot never holds key material itself.
    key_fingerprint: String,
    account: Option<String>,
    generation: Option<String>,
    /// Set when the stored record turned out to be another sign-in that keeps this device and
    /// these keys: from then on nothing is admitted, whatever is stored.
    replaced: bool,
}

/// The fence over one sign-in: every comparison is against the snapshot, never the stored record.
#[derive(Debug)]
struct SignInFence {
    held: Mutex<Held>,
}

fn key_fingerprint(credentials: &Credentials) -> String {
    let signing = signatures::sha256_b64(credentials.signing_private_key.as_bytes());
    let sealing = signatures::sha256_b64(credentials.sealing_private_key.as_bytes());
    format!("{signing}:{sealing}")
}

fn generation_of(credentials: &Credentials) -> Option<&str> {
    credentials
        .raw
        .get(GENERATION_KEY)
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
}

impl SignInFence {
    fn new(credentials: &Credentials) -> Self {
        Self {
            held: Mutex::new(Held {
                device_id: credentials.device.id.clone(),
                key_fingerprint: key_fingerprint(credentials),
                account: credentials.effective_account_id().map(str::to_owned),
                generation: generation_of(credentials).map(str::to_owned),
                replaced: false,
            }),
        }
    }

    fn held(&self) -> MutexGuard<'_, Held> {
        self.held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Whether `current` is still this sign-in: the same device, both keys, the generation and
    /// the account it names, where the snapshot has them. The token is deliberately not compared:
    /// a refresh keeps the sign-in.
    fn still_held(&self, current: Option<&Credentials>) -> bool {
        let mut held = self.held();
        if held.replaced {
            return false;
        }
        let Some(current) = current else {
            return false;
        };
        if current.device.id != held.device_id || key_fingerprint(current) != held.key_fingerprint {
            return false;
        }
        let generation = generation_of(current);
        if let Some(expected) = held.generation.as_deref()
            && generation != Some(expected)
        {
            return false;
        }
        if let (Some(expected), Some(seen)) =
            (held.account.as_deref(), current.effective_account_id())
            && expected != seen
        {
            return false;
        }
        // A record saved before generations existed has none until the store's next write (a
        // token refresh or the account write): the first one seen is taken, once, and nothing
        // else is. Only from a record that is this sign-in, so a refused one teaches nothing.
        if held.generation.is_none() {
            held.generation = generation.map(str::to_owned);
        }
        true
    }

    /// From here on nothing is admitted: the stored record is another sign-in.
    fn replace(&self) {
        self.held().replaced = true;
    }

    /// The sign-in is this account's from now on (it named none when the call started).
    fn name_account(&self, account: &str) {
        let mut held = self.held();
        if held.account.is_none() {
            held.account = Some(account.to_owned());
        }
    }
}

#[derive(Debug)]
enum FenceState {
    Unfenced,
    Fenced(SignInFence),
    Unreadable(String),
}

/// The sign-in a sync call started with, read once and then only compared. Cheap to share: the
/// token source and the pin write hold the same fence.
pub struct SyncSignIn {
    started_with: Option<Credentials>,
    fence: FenceState,
}

/// The record it started with is key material, so it is never printed: only that it was captured.
impl std::fmt::Debug for SyncSignIn {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SyncSignIn")
            .field(
                "started_with",
                &self.started_with.as_ref().map(|_| "<captured>"),
            )
            .field("fence", &self.fence)
            .finish()
    }
}

impl SyncSignIn {
    /// Reads the stored sign-in and snapshots it. An unreadable store is kept as the refusal it
    /// is, so every effect under it reports the store's reason instead of running unattributed.
    pub async fn capture(store: &dyn AccountCredentialStore) -> Self {
        match store.read().await {
            Ok(Some(credentials)) => Self {
                started_with: Some(credentials.clone()),
                fence: FenceState::Fenced(SignInFence::new(&credentials)),
            },
            Ok(None) => Self {
                started_with: None,
                fence: FenceState::Unfenced,
            },
            Err(error) => Self {
                started_with: None,
                fence: FenceState::Unreadable(error.message().to_owned()),
            },
        }
    }

    /// The record the call started with, for the token it asks with and the keys it holds.
    pub fn started_with(&self) -> Option<&Credentials> {
        self.started_with.as_ref()
    }

    /// Re-reads the stored sign-in and says whether an effect may still run under it.
    pub async fn check(&self, store: &dyn AccountCredentialStore) -> SignInCheck {
        let fence = match &self.fence {
            FenceState::Fenced(fence) => fence,
            FenceState::Unfenced => return SignInCheck::NotSignedIn,
            FenceState::Unreadable(reason) => return SignInCheck::Unreadable(reason.clone()),
        };
        match store.read().await {
            Ok(current) => {
                if fence.still_held(current.as_ref()) {
                    SignInCheck::Held
                } else {
                    SignInCheck::Replaced
                }
            }
            Err(error) => SignInCheck::Unreadable(error.message().to_owned()),
        }
    }

    /// Records `account` on the stored sign-in, but only on the sign-in this call started with:
    /// a record that another sign-in replaced meanwhile is left exactly as it is.
    ///
    /// `asked_with` is the access token the account was learnt with. A stored token that is not
    /// that one is either a refresh or another sign-in that keeps this device and these keys;
    /// only the service can tell them apart, so it is asked (`namer`) before the record is named.
    pub async fn record_account(
        &self,
        store: &dyn AccountCredentialStore,
        account: &str,
        asked_with: &str,
        namer: &dyn AccountNamer,
    ) -> SignInCheck {
        let fence = match &self.fence {
            FenceState::Fenced(fence) => fence,
            FenceState::Unfenced => return SignInCheck::NotSignedIn,
            FenceState::Unreadable(reason) => return SignInCheck::Unreadable(reason.clone()),
        };
        // From here the held sign-in is this account's, so a record that names another one is
        // another sign-in even when nothing else differs (#13138 review).
        fence.name_account(account);
        let current = match store.read().await {
            Ok(current) => current,
            Err(error) => return SignInCheck::Unreadable(error.message().to_owned()),
        };
        let Some(current) = current else {
            return SignInCheck::Replaced;
        };
        if !fence.still_held(Some(&current)) {
            return SignInCheck::Replaced;
        }
        // A credential that can earn a sync pin already names its account; nothing to record.
        if current.effective_account_id().is_some() {
            return SignInCheck::Held;
        }
        if current.access_token != asked_with
            && namer.account_of(&current.access_token).await.as_deref() != Some(account)
        {
            // Another account's sign-in, or no answer: the record is left alone and this call is
            // over for every effect it admits.
            fence.replace();
            return SignInCheck::Replaced;
        }
        let mut next = current;
        next.account_id = Some(account.to_owned());
        if let Err(error) = store.write(&next).await {
            return SignInCheck::Unreadable(error.message().to_owned());
        }
        // The write may have minted a generation for a record that had none: the re-read takes it,
        // so a later, different one is another sign-in.
        match store.read().await {
            Ok(Some(after)) => {
                if fence.still_held(Some(&after)) {
                    SignInCheck::Held
                } else {
                    SignInCheck::Replaced
                }
            }
            Ok(None) => SignInCheck::Replaced,
            Err(error) => SignInCheck::Unreadable(error.message().to_owned()),
        }
    }
}

#[cfg(test)]
#[path = "sync_sign_in_tests.rs"]
mod tests;
