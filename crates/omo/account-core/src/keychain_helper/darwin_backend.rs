//! omo packages/account-core/src/keychain-helper/darwin-backend.ts: the helper-backed store of one
//! account, and the two product calls of the addendum (rows 8b and 9b).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::access::{HelperAccess, resolve_helper_access};
use super::client::HelperLease;
use super::darwin_read::{
    ACL_DENIAL_MESSAGE, DarwinReadDeps, HelperReadError, ReadFailure, read_through_helper,
};
use super::darwin_store::{DarwinSection, DarwinStoreDeps};
use super::dedicated_store::{DedicatedStoreState, dedicated_store_unreadable};
use super::location::store_candidates;
use super::owner_marker::{MarkerVerdict, probe_owner_marker};
use super::process_state::{keychain_process_state, process_approval_cache};
use super::prompt_lock::{PromptLockGuard, PromptLockHooks, prompt_lock_at};
use super::secrets_gate::{gated_secrets, silent_secrets};
use crate::account_home::{account_home, lock_directory_in};

/// Row 9b (addendum, ruled 2026-10-28): the item is helper-owned but no verified helper exists on this
/// machine. `ReinstallNotice` (default) fails with a one-line notice and no dialog; `Dialog` takes
/// today's read, which prompts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Row9bChoice {
    ReinstallNotice,
    Dialog,
}

pub const ROW_9B_DEFAULT: Row9bChoice = Row9bChoice::ReinstallNotice;

/// Entry points with their own layout (the compiled binary's exec directory, the desktop runtime)
/// register their copy first.
pub fn register_helper_candidates(paths: &[PathBuf]) {
    let state = keychain_process_state();
    let mut candidates = state
        .entry_candidates
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut front: Vec<String> = Vec::new();
    for path in paths {
        let path = path.to_string_lossy().into_owned();
        if !candidates.contains(&path) && !front.contains(&path) {
            front.push(path);
        }
    }
    front.extend(candidates.iter().cloned());
    *candidates = front;
}

/// This process's candidates, in order: what entry points registered, the bundle's own copies, the
/// helper beside the running executable, then the machine's.
#[must_use]
pub fn helper_candidates(module_file: &Path) -> Vec<PathBuf> {
    let registered: Vec<PathBuf> = keychain_process_state()
        .entry_candidates
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .into_iter()
        .map(PathBuf::from)
        .collect();
    let home = account_home();
    store_candidates(
        &registered,
        module_file,
        std::env::current_exe().ok().as_deref(),
        &home,
        std::env::consts::ARCH,
    )
}

/// One resolution per process, shared by every bundled copy. An `Unavailable` result (a transient pin
/// or copy failure) is not kept: the next resolve tries again, so a long-lived process does not stay on
/// the helper-less path.
pub fn helper_access(port: &str, module_file: &Path) -> HelperAccess {
    shared_helper_access(port, || helper_candidates(module_file), None, None)
}

/// The shared resolution, from the caller's own candidate list.
pub fn shared_helper_access(
    port: &str,
    candidates: impl FnOnce() -> Vec<PathBuf>,
    spawn: Option<Arc<dyn super::client::HelperSpawner + Send + Sync>>,
    pin: Option<Arc<super::access::PinFn>>,
) -> HelperAccess {
    let state = keychain_process_state();
    let known = state
        .helper_access
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(known) = known {
        return (*known).clone();
    }
    let candidates = candidates();
    let resolved = match resolve_helper_access(&candidates, port, None, spawn, pin) {
        Ok(access) => access,
        Err(refusal) => HelperAccess::Unavailable {
            reason: refusal.to_string(),
        },
    };
    if matches!(resolved, HelperAccess::Unavailable { .. }) {
        return resolved;
    }
    *state
        .helper_access
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::new(resolved.clone()));
    resolved
}

/// The item is helper-owned but no verified helper exists on this machine (row 9b).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperMissingForOwnedItem(pub String);

impl std::fmt::Display for HelperMissingForOwnedItem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HelperMissingForOwnedItem {}

/// The error shapes keystore.ts already maps: a locked keychain carries -25308; a pending approval is
/// its own kind.
#[derive(Debug, Clone, PartialEq)]
pub enum KeychainError {
    /// `-25308` upstream: the keychain is locked.
    Locked(String),
    /// A pending approval is its own kind.
    Pending(String),
    /// This program is not on the item's access list.
    Acl(String),
    /// OmO's own keychain refused the request.
    Dedicated(String),
    /// Any other helper answer.
    Store(String),
    /// The helper's delete of the sign-in was refused while the keychain was not locked, carrying the
    /// helper's OSStatus (upstream `KeychainDeleteRefusedError`).
    DeleteRefused(String, Option<f64>),
}

impl std::fmt::Display for KeychainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Locked(message)
            | Self::Pending(message)
            | Self::Acl(message)
            | Self::Dedicated(message)
            | Self::Store(message)
            | Self::DeleteRefused(message, _) => f.write_str(message),
        }
    }
}

impl std::error::Error for KeychainError {}

impl From<KeychainError> for HelperReadError {
    fn from(error: KeychainError) -> Self {
        let failure = match &error {
            KeychainError::Locked(_) => ReadFailure::Locked,
            KeychainError::Pending(_) => ReadFailure::Pending,
            KeychainError::Acl(_) => ReadFailure::Acl,
            KeychainError::Dedicated(_) => ReadFailure::Dedicated,
            KeychainError::Store(_) => ReadFailure::Store,
            KeychainError::DeleteRefused(_, _) => ReadFailure::Store,
        };
        Self::new(failure, error.to_string())
    }
}

impl From<HelperReadError> for KeychainError {
    fn from(error: HelperReadError) -> Self {
        as_keystore_error(&error)
    }
}

/// The keystore's own error kind of one read failure.
#[must_use]
pub fn as_keystore_error(error: &HelperReadError) -> KeychainError {
    match error.failure {
        ReadFailure::Pending => KeychainError::Pending(error.message.clone()),
        ReadFailure::Locked => KeychainError::Locked(error.message.clone()),
        ReadFailure::Acl => KeychainError::Acl(ACL_DENIAL_MESSAGE.to_string()),
        ReadFailure::Dedicated => KeychainError::Dedicated(error.message.clone()),
        ReadFailure::Store | ReadFailure::Denied | ReadFailure::InteractionUnavailable => {
            KeychainError::Store(error.message.clone())
        }
    }
}

/// The owner-marker probe a test replaces.
pub type MarkerProbe = Arc<dyn Fn(&str, &str) -> MarkerVerdict + Send + Sync>;

/// What a test (or an entry point) may substitute; production uses the defaults.
#[derive(Clone, Default)]
pub struct KeychainHelperOptions {
    pub access: Option<Arc<dyn Fn() -> HelperAccess + Send + Sync>>,
    pub owner_marker: Option<MarkerProbe>,
    pub home: Option<String>,
    pub row8b: Option<super::darwin_read::Row8bChoice>,
    pub row9b: Option<Row9bChoice>,
    pub cache: Option<super::approval_cache::ApprovalCache>,
    pub hand_off: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    pub no_dialog: bool,
    /// Where OmO's own keychain stands (#13116); defaults to the folder and marker under this user's home.
    pub dedicated_store: Option<Arc<dyn Fn() -> DedicatedStoreState + Send + Sync>>,
}

/// The secrets every non-helper path of this store uses; a test hands in a fake. Each call may fail
/// the way upstream's promise may reject: the own-identity step of a dedicated store always does, and a
/// helper adapter refuses the two mutations.
pub trait Secrets: Send + Sync {
    fn get(&self, service: &str, name: &str) -> Result<Option<String>, KeychainError>;
    fn set(&self, service: &str, name: &str, value: &str) -> Result<(), KeychainError>;
    fn delete(&self, service: &str, name: &str) -> Result<bool, KeychainError>;
}

/// A store whose secrets are always empty, which is what a test starts from.
#[derive(Default)]
pub struct EmptySecrets;

impl Secrets for EmptySecrets {
    fn get(&self, _service: &str, _name: &str) -> Result<Option<String>, KeychainError> {
        Ok(None)
    }

    fn set(&self, _service: &str, _name: &str, _value: &str) -> Result<(), KeychainError> {
        Ok(())
    }

    fn delete(&self, _service: &str, _name: &str) -> Result<bool, KeychainError> {
        Ok(true)
    }
}

/// A helper-backed store of one account. The read every caller outside the session lock shares may show
/// the one plain approval dialog; `under_lock` answers the locked section.
pub struct DarwinBackend {
    deps: DarwinStoreDeps,
    migration_pending: bool,
}

impl DarwinBackend {
    /// The read every caller outside the session lock shares.
    pub fn read(&mut self) -> Result<Option<String>, KeychainError> {
        let result = read_through_helper(&self.deps.read, true)?;
        self.migration_pending = matches!(
            &result,
            super::darwin_read::ReadResult::Value { source, .. }
                if *source != super::darwin_read::ReadSource::Owned
        );
        Ok(result.value().map(str::to_string))
    }

    /// The locked section: every keychain change inside it.
    #[must_use]
    pub fn under_lock<'a>(&'a self, lease: &'a dyn HelperLease) -> DarwinSection<'a> {
        DarwinSection::new(&self.deps, lease)
    }

    /// The last read outside the lock found a value the helper does not own yet; only a locked section
    /// migrates it.
    #[must_use]
    pub fn migration_pending(&self) -> bool {
        self.migration_pending
    }
}

/// What one backend needs beyond the read side.
pub struct DarwinBackendOptions {
    pub access: HelperAccess,
    pub secrets: Arc<dyn Secrets>,
    pub service: String,
    pub account: String,
    pub background: bool,
    pub notice: Arc<dyn Fn(&str) + Send + Sync>,
    pub home: Option<String>,
    pub row8b: Option<super::darwin_read::Row8bChoice>,
    pub cache: Option<super::approval_cache::ApprovalCache>,
    pub hand_off: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    pub no_dialog: bool,
    /// OmO's own keychain (#13116 r2 finding 1): every call names it, and nothing here reaches the login
    /// keychain.
    pub dedicated: bool,
}

const NO_LOGIN_KEYCHAIN: &str =
    "OmO's own keychain is active; omo does not touch the login keychain.";

fn prompt_lock_path(home: &str, account: &str) -> PathBuf {
    lock_directory_in(home).join(format!("{account}.keychain-prompt"))
}

/// The one `createDarwinBackend`. With OmO's own keychain active every call names that store, the
/// own-identity steps are not wired, the creator hand-off is off and no dialog is ever shown.
pub fn create_darwin_backend(options: &DarwinBackendOptions) -> DarwinBackend {
    if options.dedicated {
        return create_darwin_backend(&dedicated_options(options));
    }
    let home = options.home.clone().unwrap_or_else(account_home);
    let service = options.service.clone();
    let account = options.account.clone();
    let secrets = options.secrets.clone();
    let own_secrets = secrets.clone();
    let own_service = service.clone();
    let own_account = account.clone();
    let delete_service = service.clone();
    let delete_account = account.clone();
    let delete_secrets = secrets.clone();
    let prompt_account = account.clone();
    let notice = options.notice.clone();
    let deps = DarwinStoreDeps {
        read: DarwinReadDeps {
            account: account.clone(),
            access: options.access.clone(),
            own_silent_get: Box::new(move || {
                silent_secrets(|| own_secrets.get(&own_service, &own_account))
                    .map_err(|error| {
                        HelperReadError::new(ReadFailure::InteractionUnavailable, error.to_string())
                    })?
                    .map_err(HelperReadError::from)
            }),
            cache: options
                .cache
                .clone()
                .unwrap_or_else(|| process_approval_cache().clone()),
            take_prompt_lock: Box::new(move || {
                prompt_lock_at(
                    &prompt_lock_path(&home, &prompt_account),
                    &PromptLockHooks::none(),
                )
            }),
            hand_off: options.hand_off.as_ref().map(|hand_off| {
                let hand_off = hand_off.clone();
                Box::new(move || hand_off()) as Box<dyn Fn() -> bool + Send + Sync>
            }),
            no_dialog: options.no_dialog,
            background: options.background,
            row8b: options.row8b,
        },
        own_overwrite: Box::new(move |value: &str| {
            silent_secrets(|| secrets.set(&service, &account, value))
                .map_err(|error| HelperReadError::new(ReadFailure::Store, error.to_string()))?
                .map_err(HelperReadError::from)
        }),
        own_delete: Box::new(move |name: &str| {
            if name == delete_account {
                // Upstream's own delete of the item itself takes the queue with interaction left on
                // (v9 3.1: it may prompt), and a false answer is the item not being there.
                gated_secrets(|| delete_secrets.delete(&delete_service, name))
                    .map_err(HelperReadError::from)
            } else {
                silent_secrets(|| delete_secrets.delete(&delete_service, name))
                    .map_err(|error| HelperReadError::new(ReadFailure::Store, error.to_string()))?
                    .map_err(HelperReadError::from)
            }
        }),
        notice: Box::new(move |message| notice(message)),
    };
    DarwinBackend {
        deps,
        migration_pending: false,
    }
}

/// Why a failed read reached no value: the two answers a caller waits on.
#[must_use]
pub fn pending_error(message: &str) -> KeychainError {
    KeychainError::Pending(message.to_string())
}

/// The dedicated store's own backend options: every call names OmO's keychain, the own-identity steps
/// throw, the hand-off is off and no dialog is ever shown.
fn dedicated_options(options: &DarwinBackendOptions) -> DarwinBackendOptions {
    let base = options.access.clone();
    let call_access = HelperAccess::Ready {
        path: base.ready_path().unwrap_or(Path::new("")).to_path_buf(),
        call: Arc::new(move |call, lease| {
            let mut call = call.clone();
            call.store = Some(super::client::HelperStore::Omo);
            base.call(&call, lease)
        }),
    };
    DarwinBackendOptions {
        access: call_access,
        secrets: Arc::new(DedicatedSecrets),
        service: options.service.clone(),
        account: options.account.clone(),
        background: options.background,
        notice: options.notice.clone(),
        home: options.home.clone(),
        row8b: options.row8b,
        cache: options.cache.clone(),
        hand_off: Some(Arc::new(|| false)),
        no_dialog: true,
        dedicated: false,
    }
}

/// Never a value and never the login keychain: an item the helper cannot read takes row 8b (reads as
/// signed out, a fresh sign-in moves it aside), as it does in the login keychain.
struct DedicatedSecrets;

impl Secrets for DedicatedSecrets {
    fn get(&self, _service: &str, _name: &str) -> Result<Option<String>, KeychainError> {
        Err(KeychainError::Dedicated(NO_LOGIN_KEYCHAIN.to_string()))
    }

    fn set(&self, _service: &str, _name: &str, _value: &str) -> Result<(), KeychainError> {
        Err(KeychainError::Dedicated(NO_LOGIN_KEYCHAIN.to_string()))
    }

    fn delete(&self, _service: &str, _name: &str) -> Result<bool, KeychainError> {
        Err(KeychainError::Dedicated(NO_LOGIN_KEYCHAIN.to_string()))
    }
}

/// An active store this user cannot read is refused before any helper call, never read as signed
/// out (#17315).
#[must_use]
pub fn dedicated_store_unreadable_error(home: &str) -> KeychainError {
    KeychainError::Dedicated(dedicated_store_unreadable(home))
}

/// The sentence a dedicated store answers when its own identity is asked for a value.
#[must_use]
pub fn dedicated_identity_refusal() -> HelperReadError {
    HelperReadError::new(ReadFailure::Dedicated, NO_LOGIN_KEYCHAIN)
}

/// r2 finding 1: with OmO's own keychain active there is no helper-less path, so a missing helper is a
/// hard error.
#[must_use]
pub fn dedicated_helper_missing() -> KeychainError {
    KeychainError::Dedicated(
        "OmO's own keychain is active on this Mac, but OmO's keychain helper is missing or failed its signature check. Reinstall omo, then try again. omo never falls back to the login keychain."
            .to_string(),
    )
}

/// The notice for a helper-owned item when only an unsigned copy exists (omo#13749).
#[must_use]
pub fn guard_unsigned_notice() -> String {
    "This omo's keychain helper is not signed by OmO (a dev build carries an unsigned one), and no signed copy was found on this Mac. Install omo or the OmO app on this Mac, then try again.".to_string()
}

/// Without a verified helper, the read is today's, except for an item the helper owns (row 9b): today's
/// read could only reach it through a dialog, so by default this answers with a notice instead.
/// `found_invalid` is why no helper was verified: a copy that failed the signature check (a dev build
/// carries an unsigned one, omo#13749) is not fixed by a reinstall of a healthy omo, so it gets its
/// own notice.
pub fn guard_helperless_read(
    service: &str,
    account: &str,
    choice: Row9bChoice,
    probe: &MarkerProbe,
) -> Result<(), HelperMissingForOwnedItem> {
    guard_helperless_read_with_found(service, account, choice, probe, false)
}

/// The single row-9b decision, shared by the free guard and the helper binding so the notice
/// text and the Dialog short-circuit exist in exactly one place.
pub fn helperless_read_outcome(
    verdict: MarkerVerdict,
    found_invalid: bool,
    choice: Row9bChoice,
) -> Result<(), HelperMissingForOwnedItem> {
    if choice == Row9bChoice::Dialog {
        return Ok(());
    }
    if verdict == MarkerVerdict::HelperOwned {
        let notice = if found_invalid {
            guard_unsigned_notice()
        } else {
            "OmO's keychain helper is missing or damaged on this Mac. Reinstall omo, then try again."
                .to_string()
        };
        return Err(HelperMissingForOwnedItem(notice));
    }
    Ok(())
}

pub fn guard_helperless_read_with_found(
    service: &str,
    account: &str,
    choice: Row9bChoice,
    probe: &MarkerProbe,
    found_invalid: bool,
) -> Result<(), HelperMissingForOwnedItem> {
    if choice == Row9bChoice::Dialog {
        return Ok(());
    }
    helperless_read_outcome(probe(service, account), found_invalid, choice)
}

/// The owner-marker probe this process uses.
#[must_use]
pub fn owner_marker_probe() -> MarkerProbe {
    Arc::new(|service: &str, account: &str| probe_owner_marker(service, account, None))
}

/// One held prompt lock, for a caller that shows the dialog itself.
#[must_use]
pub fn take_prompt_lock(path: &Path) -> Option<PromptLockGuard> {
    prompt_lock_at(path, &PromptLockHooks::none())
}
