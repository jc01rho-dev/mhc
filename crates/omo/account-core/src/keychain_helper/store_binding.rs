//! omo packages/account-core/src/keychain-helper/store-binding.ts: which store gets the signed helper,
//! and the session-lock view of the value type that store keeps.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use super::access::HelperAccess;
use super::creator_handoff::{
    CreatorHandOffOptions, HANDOFF_ENV, create_creator_hand_off, desktop_runtime_candidates,
};
use super::darwin_backend::{
    DarwinBackend, DarwinBackendOptions, KeychainError, KeychainHelperOptions, ROW_9B_DEFAULT,
    Row9bChoice, Secrets, create_darwin_backend, dedicated_helper_missing,
    dedicated_store_unreadable_error, helper_access, helperless_read_outcome, owner_marker_probe,
};
use super::darwin_read::Row8bChoice;
use super::darwin_store::{DarwinSection, WriteError, WriteIntent};
use super::dedicated_store::{DedicatedStoreState, dedicated_store_state};
use super::process_state::{HandOffState, keychain_process_state};
use super::secrets_gate::gated_secrets;
use crate::account_home::account_home;

/// The sentence a helper adapter answers when a store changes the item outside the session lock.
pub const REFUSE_UNDER_LOCK: &str =
    "OmO's keychain helper changes the sign-in only under the session lock.";

const PENDING_SUFFIX: &str = " Credentials are never saved to a file.";

const HANDOFF_NO_DIALOG: &str = "The keychain hand-off cannot show a dialog.";

/// The session-lock view of a store (#11262 design 3.3, 3.4, 3.6): every keychain change inside one
/// locked section.
pub trait LockedStore<T> {
    fn read(&mut self) -> Result<Option<T>, KeychainError>;
    fn write(
        &mut self,
        value: T,
        intent: WriteIntent,
        before_retire: Option<&dyn Fn()>,
    ) -> Result<(), KeychainError>;
    fn clear(&mut self) -> Result<(), KeychainError>;
    fn recover(&mut self) -> Result<(), KeychainError>;
    fn settle(&mut self) -> Result<(), KeychainError>;
}

/// Assigns the derived fields of one write from the item a read started now finds.
pub type FieldAmender<T> = Arc<dyn Fn(Option<&str>, &T) -> T + Send + Sync>;

/// One store's text codec: how a value becomes the item text and back, and the derived fields a write
/// assigns from the item as a read started now finds it.
pub struct LockedCodec<T> {
    pub parse: Arc<dyn Fn(&str) -> T + Send + Sync>,
    pub serialize: Arc<dyn Fn(&T) -> String + Send + Sync>,
    /// Assigns derived fields (the credential generation) from the item read before the write.
    pub amend: Option<FieldAmender<T>>,
}

/// The helper's locked section adapted to one store's value type: every error is mapped once and the
/// shared read is reset when the call settles.
pub struct LockedStoreView<'a, T> {
    section: DarwinSection<'a>,
    codec: LockedCodec<T>,
    map_error: Arc<dyn Fn(KeychainError) -> KeychainError + Send + Sync>,
    done: Arc<dyn Fn() + Send + Sync>,
}

impl<T> LockedStoreView<'_, T> {
    fn settled<R>(&self, answer: Result<R, KeychainError>) -> Result<R, KeychainError> {
        (self.done)();
        answer.map_err(|error| (self.map_error)(error))
    }
}

impl<T> LockedStore<T> for LockedStoreView<'_, T> {
    fn read(&mut self) -> Result<Option<T>, KeychainError> {
        let answer = self
            .section
            .read()
            .map_err(KeychainError::from)
            .map(|text| text.map(|text| (self.codec.parse)(&text)));
        self.settled(answer)
    }

    fn write(
        &mut self,
        value: T,
        intent: WriteIntent,
        before_retire: Option<&dyn Fn()>,
    ) -> Result<(), KeychainError> {
        let previous = self.section.read().map_err(KeychainError::from)?;
        let next = match &self.codec.amend {
            Some(amend) => amend(previous.as_deref(), &value),
            None => value,
        };
        let text = (self.codec.serialize)(&next);
        let answer = self.section.write(&text, intent, before_retire);
        self.settled(write_answer(answer))
    }

    fn clear(&mut self) -> Result<(), KeychainError> {
        let answer = self.section.clear();
        self.settled(write_answer(answer))
    }

    fn recover(&mut self) -> Result<(), KeychainError> {
        self.section.recover();
        self.settled(Ok(()))
    }

    fn settle(&mut self) -> Result<(), KeychainError> {
        self.section.settle();
        self.settled(Ok(()))
    }
}

fn write_answer(answer: Result<(), WriteError>) -> Result<(), KeychainError> {
    answer.map_err(|error| match error {
        WriteError::DeleteRefused(refused) => {
            KeychainError::DeleteRefused(refused.to_string(), refused.status)
        }
        other => KeychainError::Store(other.to_string()),
    })
}

/// Adapts the helper's locked view to the store's value type; every error is mapped once and the shared
/// read reset when a call settles.
pub fn locked_store_view<'a, T>(
    helper: &'a DarwinBackend,
    lease: &'a dyn super::client::HelperLease,
    codec: LockedCodec<T>,
    map_error: Arc<dyn Fn(KeychainError) -> KeychainError + Send + Sync>,
    done: Arc<dyn Fn() + Send + Sync>,
) -> LockedStoreView<'a, T> {
    LockedStoreView {
        section: helper.under_lock(lease),
        codec,
        map_error,
        done,
    }
}

/// The helper adapter of one store: a read through the helper, and the two mutations the helper refuses
/// outside the session lock.
pub struct HelperReader {
    backend: Arc<Mutex<DarwinBackend>>,
    pending: Arc<dyn Fn(&str) -> KeychainError + Send + Sync>,
}

impl Secrets for HelperReader {
    fn get(&self, _service: &str, _name: &str) -> Result<Option<String>, KeychainError> {
        let mut backend = self
            .backend
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        backend
            .read()
            .map_err(|error| (self.pending)(&error.to_string()))
    }

    fn set(&self, _service: &str, _name: &str, _value: &str) -> Result<(), KeychainError> {
        Err(KeychainError::Store(REFUSE_UNDER_LOCK.to_string()))
    }

    fn delete(&self, _service: &str, _name: &str) -> Result<bool, KeychainError> {
        Err(KeychainError::Store(REFUSE_UNDER_LOCK.to_string()))
    }
}

/// One helper-backed account's binding: the secrets every path uses, and the one backend per store
/// choice.
pub struct HelperBinding {
    secrets: Arc<dyn Secrets>,
    eligible: bool,
    key_service: String,
    key_name: String,
    background: bool,
    no_dialog: bool,
    row9b: Row9bChoice,
    owner_marker: Option<super::darwin_backend::MarkerProbe>,
    store_state: Arc<dyn Fn() -> DedicatedStoreState + Send + Sync>,
    access: Arc<dyn Fn() -> HelperAccess + Send + Sync>,
    /// The resolver's verdict cached at first use, shared by `backend()` and `guard_helperless()`
    /// so both read the same answer without re-running locate/codesign.
    access_verdict: Mutex<Option<HelperAccess>>,
    home: Option<String>,
    row8b: Option<Row8bChoice>,
    cache: Option<super::approval_cache::ApprovalCache>,
    hand_off: Arc<dyn Fn() -> bool + Send + Sync>,
    notice: Arc<dyn Fn(&str) + Send + Sync>,
    real_secrets: Arc<dyn Secrets>,
    backends: Mutex<HashMap<bool, Arc<Mutex<DarwinBackend>>>>,
    readers: Mutex<Vec<Arc<HelperReader>>>,
}

impl HelperBinding {
    /// The secrets every non-helper path of this store uses: gated when the store is helper-eligible,
    /// else as given.
    #[must_use]
    pub fn secrets(&self) -> Arc<dyn Secrets> {
        self.secrets.clone()
    }

    #[must_use]
    pub fn eligible(&self) -> bool {
        self.eligible
    }

    /// The store's backend, created on the first call and kept for the process. The store is chosen on
    /// every call, before the helper-less branch, so a long-lived process follows an enable or disable made
    /// by another process.
    pub fn backend(&self) -> Result<Option<Arc<Mutex<DarwinBackend>>>, KeychainError> {
        if !self.eligible {
            return Ok(None);
        }
        let state = (self.store_state)();
        if state == DedicatedStoreState::Unreadable {
            let home = self.home.clone().unwrap_or_else(account_home);
            return Err(dedicated_store_unreadable_error(&home));
        }
        let dedicated = state == DedicatedStoreState::Active;
        let known = self
            .backends
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&dedicated)
            .cloned();
        if let Some(known) = known {
            return Ok(Some(known));
        }
        // Resolve fresh at backend creation. The cache only ever holds Ready (the invariant
        // `cached_access` relies on): a fresh Ready is stored, anything else clears the cache so
        // a stale Ready is dropped and the next `cached_access` re-resolves instead of trusting
        // a helper since replaced on disk. `create_darwin_backend` still re-checks the signature
        // before every spawn regardless.
        let access = (self.access)();
        *self
            .access_verdict
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            matches!(access, HelperAccess::Ready { .. }).then(|| access.clone());
        if !matches!(access, HelperAccess::Ready { .. }) {
            if dedicated {
                return Err(dedicated_helper_missing());
            }
            return Ok(None);
        }
        let backend = Arc::new(Mutex::new(create_darwin_backend(&DarwinBackendOptions {
            access,
            secrets: self.real_secrets.clone(),
            service: self.key_service.clone(),
            account: self.key_name.clone(),
            background: self.background,
            notice: self.notice.clone(),
            home: self.home.clone(),
            row8b: self.row8b,
            cache: self.cache.clone(),
            hand_off: Some(self.hand_off.clone()),
            no_dialog: self.no_dialog,
            dedicated,
        })));
        self.backends
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(dedicated, backend.clone());
        Ok(Some(backend))
    }

    fn cached_access(&self) -> HelperAccess {
        if let Some(known) = self
            .access_verdict
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            return known;
        }
        let resolved = (self.access)();
        // Only a Ready verdict is cached for the binding's life: a helper installed or replaced
        // after a Missing/Invalid resolution is picked up on the next call instead of staying
        // invisible until the process ends. `backend()` resolves fresh too: a Ready replaces
        // this cache and anything else clears it, so a replaced helper cannot hide behind it.
        if matches!(resolved, HelperAccess::Ready { .. }) {
            *self
                .access_verdict
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(resolved.clone());
        }
        resolved
    }

    /// The helper's read as a store adapter; the two mutations are refused (only a locked section may
    /// change the item).
    pub fn reader(&self, backend: &Arc<Mutex<DarwinBackend>>) -> Arc<dyn Secrets> {
        let reader = Arc::new(HelperReader {
            backend: backend.clone(),
            pending: Arc::new(|message: &str| {
                KeychainError::Pending(format!("{message}{PENDING_SUFFIX}"))
            }),
        });
        self.readers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(reader.clone());
        reader
    }

    /// Whether the given secrets are a helper reader of this binding.
    #[must_use]
    pub fn is_helper_reader(&self, api: &Arc<dyn Secrets>) -> bool {
        let readers = self
            .readers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        readers.iter().any(|known| {
            let known: Arc<dyn Secrets> = known.clone();
            Arc::ptr_eq(&known, api)
        })
    }

    /// Without a verified helper, the read is today's, except for an item the helper owns (row 9b).
    pub fn guard_helperless(&self) -> Result<(), KeychainError> {
        if !self.eligible {
            return Ok(());
        }
        // A hand-off child never shows a dialog, not even on today's helper-less read (#11613 review).
        if self.no_dialog {
            return Err(KeychainError::Pending(format!(
                "{HANDOFF_NO_DIALOG}{PENDING_SUFFIX}"
            )));
        }
        if self.row9b == Row9bChoice::Dialog {
            return Ok(());
        }
        let probe = self.owner_marker.clone().unwrap_or_else(owner_marker_probe);
        // One probe, one resolution: only a helper-owned item needs the found-kind distinction,
        // so resolve lazily after the probe confirms ownership, and decide from that verdict.
        let verdict = probe(&self.key_service, &self.key_name);
        if verdict != super::owner_marker::MarkerVerdict::HelperOwned {
            return Ok(());
        }
        let found_invalid = matches!(self.cached_access(), HelperAccess::Invalid { .. });
        helperless_read_outcome(verdict, found_invalid, self.row9b)
            .map_err(|refusal| KeychainError::Store(refusal.to_string()))
    }
}

/// The gated wrapper a helper-eligible store's secrets get: every call goes through the one queue.
struct GatedSecrets {
    inner: Arc<dyn Secrets>,
}

impl Secrets for GatedSecrets {
    fn get(&self, service: &str, name: &str) -> Result<Option<String>, KeychainError> {
        gated_secrets(|| self.inner.get(service, name))
    }

    fn set(&self, service: &str, name: &str, value: &str) -> Result<(), KeychainError> {
        gated_secrets(|| self.inner.set(service, name, value))
    }

    fn delete(&self, service: &str, name: &str) -> Result<bool, KeychainError> {
        gated_secrets(|| self.inner.delete(service, name))
    }
}

/// Everything `bindKeychainHelper` reads from its caller.
pub struct BindInput {
    pub platform: String,
    pub namespace: String,
    pub secrets: Arc<dyn Secrets>,
    pub service: String,
    pub name: String,
    pub background: bool,
    pub origin: String,
    pub notice: Arc<dyn Fn(&str) + Send + Sync>,
    /// A launcher-child preload that stands in for the OS store replaces the OS store with a fake and
    /// marks it, so the fake never counts as the real macOS store (#11262).
    pub injected_secrets: bool,
    pub options: Option<KeychainHelperOptions>,
    /// The file this store was built into: the helper copies next to it are tried first.
    pub module_file: PathBuf,
}

/// Addendum change 1: at most one hand-off attempt per process (shared by every bundled copy), to the
/// installed and verified desktop app, for the origin this store serves.
fn process_hand_off(origin: &str) -> Arc<dyn Fn() -> bool + Send + Sync> {
    let state = keychain_process_state();
    let known = state
        .hand_off
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(known) = known {
        return Arc::new(move || known.ran);
    }
    let home = account_home();
    let attempt = create_creator_hand_off(CreatorHandOffOptions {
        candidates: desktop_runtime_candidates(&home, std::env::consts::ARCH),
        origin: Some(origin.to_string()),
        home: Some(home),
        handoff_mark: std::env::var(HANDOFF_ENV).ok(),
        self_path: std::env::current_exe()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default(),
        check_runtime: None,
        check_bundle: None,
        declares_hand_off: None,
        run: None,
    });
    let ran = attempt();
    *state
        .hand_off
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::new(HandOffState {
        attempted: true,
        ran,
    }));
    Arc::new(move || ran)
}

/// Only the real macOS store of the sign-in item gets the signed helper (or a store a test hands helper
/// options to); Windows, Linux, the other namespaces and injected stores keep exactly today's path.
pub fn bind_keychain_helper(input: BindInput) -> HelperBinding {
    let eligible = input.platform == "darwin"
        && input.namespace == "omo-cli"
        && (input.options.is_some() || !input.injected_secrets);
    let real = input.secrets.clone();
    let secrets: Arc<dyn Secrets> = if eligible {
        Arc::new(GatedSecrets {
            inner: real.clone(),
        })
    } else {
        real.clone()
    };
    let options = input.options.clone();
    // A store given helper options (a test) never reads the real marker unless it hands one in.
    let store_state: Arc<dyn Fn() -> DedicatedStoreState + Send + Sync> = match &options {
        Some(given) => match &given.dedicated_store {
            Some(state) => state.clone(),
            None => Arc::new(|| DedicatedStoreState::Absent),
        },
        None => Arc::new(|| dedicated_store_state(&account_home())),
    };
    let no_dialog = match &options {
        Some(given) => given.no_dialog || std::env::var(HANDOFF_ENV).as_deref() == Ok("1"),
        None => std::env::var(HANDOFF_ENV).as_deref() == Ok("1"),
    };
    let module_file = input.module_file.clone();
    let access: Arc<dyn Fn() -> HelperAccess + Send + Sync> = match &options {
        Some(given) => match &given.access {
            Some(access) => access.clone(),
            None => {
                let module_file = module_file.clone();
                Arc::new(move || helper_access("the credential store", &module_file))
            }
        },
        None => Arc::new(move || helper_access("the credential store", &module_file)),
    };
    let hand_off = match &options {
        Some(given) => given.hand_off.clone().unwrap_or_else(|| Arc::new(|| false)),
        None => process_hand_off(&input.origin),
    };
    let row9b = options
        .as_ref()
        .and_then(|given| given.row9b)
        .unwrap_or(ROW_9B_DEFAULT);
    HelperBinding {
        secrets,
        eligible,
        key_service: input.service,
        key_name: input.name,
        background: input.background,
        no_dialog,
        row9b,
        owner_marker: options
            .as_ref()
            .and_then(|given| given.owner_marker.clone()),
        store_state,
        access,
        access_verdict: Mutex::new(None),
        home: options.as_ref().and_then(|given| given.home.clone()),
        row8b: options.as_ref().and_then(|given| given.row8b),
        cache: options.as_ref().and_then(|given| given.cache.clone()),
        hand_off,
        notice: input.notice,
        real_secrets: real,
        backends: Mutex::new(HashMap::new()),
        readers: Mutex::new(Vec::new()),
    }
}

/// The file a bundle was built from, for the caller that binds: the executable's own location stands in
/// for upstream's `import.meta.url`.
#[must_use]
pub fn module_file() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("."))
}
