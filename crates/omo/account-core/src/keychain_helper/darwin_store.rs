//! omo packages/account-core/src/keychain-helper/darwin-store.ts: the session-lock view of the store
//! (design 3.3, 3.4, 3.6).
//!
//! Every helper mutation is handed the lease; reads never prompt (an approval comes from the read
//! before the lock); recovery runs at the start of every section, migration only from the section
//! that read a value the helper does not own yet.

use super::client::{HelperCall, HelperError, HelperLease, HelperReply, HelperVerb};
use super::darwin_read::{
    ACL_DENIAL_MESSAGE, DarwinReadDeps, HelperReadError, ReadFailure, ReadResult,
    read_through_helper,
};
use super::dedicated_store::dedicated_store_refusal;
use super::migration::{MigrationOutcome, MigrationSource, migrate};
use super::recovery::{
    OLD_SLOT_COUNT, delete_old_slots, names_from_read, old_slots_of, run_recovery,
};

/// Why a write happens: a completed sign-in, or an update of a sign-in already stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteIntent {
    FreshSignIn,
    Update,
}

/// One write this process's own identity makes inside a locked section.
pub type OwnWrite = Box<dyn Fn(&str) -> Result<(), HelperReadError> + Send + Sync>;
/// One delete this process's own identity makes inside a locked section.
pub type OwnDelete = Box<dyn Fn(&str) -> Result<bool, HelperReadError> + Send + Sync>;

/// Everything a locked section needs: the read side plus the two writes this process's own identity
/// makes and the one notice a failed migration prints.
pub struct DarwinStoreDeps {
    pub read: DarwinReadDeps,
    /// Today's overwrite of an item another identity owns (silent, m5): keeps that item's access list.
    pub own_overwrite: OwnWrite,
    /// Today's delete of `<A>` by this process's identity (may prompt, v9 3.1); `<A>.old` silently.
    pub own_delete: OwnDelete,
    /// One notice per process for a failed migration (v9 3.3: it never fails the section).
    pub notice: Box<dyn Fn(&str) + Send + Sync>,
}

/// RULING-73: every retired slot holds a copy nothing here can remove; the user must delete them once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HelperOldSlotsFull;

impl std::fmt::Display for HelperOldSlotsFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(OLD_SLOTS_FULL_MESSAGE)
    }
}

impl std::error::Error for HelperOldSlotsFull {}

/// Neither the helper nor this process may delete `<A>`: another program owns the item's access list
/// (#13757).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperItemNotOwned(pub String);

impl std::fmt::Display for HelperItemNotOwned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HelperItemNotOwned {}

/// The helper's delete of `<A>` was refused while the keychain was not locked; `status` is the helper's
/// OSStatus (upstream `HelperDeleteRefused`). A locked keychain never reaches this: its reply is
/// `HelperError::Locked` and keeps the locked outcome.
#[derive(Debug, Clone, PartialEq)]
pub struct HelperDeleteRefused {
    pub status: Option<f64>,
}

impl std::fmt::Display for HelperDeleteRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.status {
            Some(status) => write!(
                f,
                "The keychain helper's delete of the sign-in was refused ({}).",
                status
            ),
            None => f.write_str("The keychain helper's delete of the sign-in was refused."),
        }
    }
}

impl std::error::Error for HelperDeleteRefused {}

const ALL_OLD_SLOTS: [u8; OLD_SLOT_COUNT as usize] = {
    let mut out = [0_u8; OLD_SLOT_COUNT as usize];
    let mut index = 0;
    while index < OLD_SLOT_COUNT as usize {
        out[index] = index as u8;
        index += 1;
    }
    out
};

pub const OLD_SLOTS_FULL_MESSAGE: &str = "The macOS keychain holds 8 earlier OmO sign-ins that cannot be removed automatically. Open Keychain Access, delete the items whose account name ends in \".old\" or \".old.1\" to \".old.7\" for OmO, then sign in again.";

pub const NOT_OWNED_MESSAGE: &str = "The OmO sign-in in the macOS keychain (item \"omo-cli\") is owned by a different program, and macOS does not let this one remove it. Open Keychain Access, delete the \"omo-cli\" item for OmO, then try again.";

pub const DEDICATED_NOT_OWNED_MESSAGE: &str = "The OmO sign-in in OmO's own keychain (item \"omo-cli\") is owned by a different program, so omo cannot remove it. Run \"omo account store disable --discard\", then sign in again.";

fn error_name(error: Option<HelperError>) -> &'static str {
    match error {
        None => "no answer",
        Some(HelperError::Locked) => "locked",
        Some(HelperError::Store) => "store",
        Some(HelperError::NotOwned) => "not-owned",
        Some(HelperError::Exists) => "exists",
        Some(HelperError::Missing) => "missing",
        Some(HelperError::Denied) => "denied",
        Some(HelperError::Refused) => "refused",
        Some(HelperError::Acl) => "acl",
        Some(HelperError::StoreRefused) => "store-refused",
    }
}

fn failed(reply: &HelperReply, verb: &str) -> HelperReadError {
    if let Some(dedicated) =
        dedicated_store_refusal(reply, &super::dedicated_store::account_home_directory())
    {
        return HelperReadError::new(ReadFailure::Dedicated, dedicated);
    }
    let failure = match reply.error {
        Some(HelperError::Locked) => ReadFailure::Locked,
        Some(HelperError::Acl) => ReadFailure::Acl,
        _ => ReadFailure::Store,
    };
    let message = if reply.error == Some(HelperError::Acl) {
        ACL_DENIAL_MESSAGE.to_string()
    } else {
        format!(
            "The keychain helper could not {verb} the sign-in ({}).",
            error_name(reply.error)
        )
    };
    HelperReadError::new(failure, message)
}

/// The locked section's five steps.
pub struct LockedDarwinStore {
    last_read: Option<ReadResult>,
}

impl LockedDarwinStore {
    /// The last value a read in this section saw, if any.
    #[must_use]
    pub fn last_read(&self) -> Option<&ReadResult> {
        self.last_read.as_ref()
    }
}

/// The section's helper call: every mutating verb carries the lease.
fn helper_call(
    deps: &DarwinStoreDeps,
    lease: &dyn HelperLease,
    call: HelperCall,
) -> Result<HelperReply, HelperReadError> {
    deps.read
        .access
        .call(&call, Some(lease))
        .map_err(|error| HelperReadError::new(ReadFailure::Store, error.to_string()))
}

/// The session-lock view of one store. `deps.read.access` must be `Ready`.
pub fn locked_darwin_store(_deps: &DarwinStoreDeps, _lease: &dyn HelperLease) -> LockedDarwinStore {
    LockedDarwinStore { last_read: None }
}

/// One locked section: every step inside it, from recovery through settle.
pub struct DarwinSection<'a> {
    deps: &'a DarwinStoreDeps,
    lease: &'a dyn HelperLease,
    last_read: Option<ReadResult>,
}

impl<'a> DarwinSection<'a> {
    #[must_use]
    pub fn new(deps: &'a DarwinStoreDeps, lease: &'a dyn HelperLease) -> Self {
        Self {
            deps,
            lease,
            last_read: None,
        }
    }

    fn call(&self, call: HelperCall) -> Result<HelperReply, HelperReadError> {
        helper_call(self.deps, self.lease, call)
    }

    /// 3.4: converge whatever an interrupted migration left. A reply that is not a plain read is left
    /// alone: the next section tries again.
    pub fn recover(&mut self) {
        let read = HelperCall::new(HelperVerb::Read, &self.deps.read.account);
        if let Ok(reply) = self.call(read)
            && reply.error.is_none()
        {
            let names = names_from_read(&reply);
            let delete_own = self.deps.own_delete.as_ref();
            let account = self.deps.read.account.clone();
            let call = |request: HelperCall| self.call(request).map_err(|error| error.message);
            let outcome = run_recovery(&account, &names, &call, &|name: &str| {
                delete_own(name).unwrap_or_default()
            });
            // The recovery path has no other reader of `uncleared`; without this notice a copy that survived both
            // identities would disappear into an "applied" outcome the session reports as success.
            for name in &outcome.uncleared {
                (self.deps.notice)(&format!(
                    "omo: the retired keychain item {name} could not be removed."
                ));
            }
        }
    }

    /// A read inside the section: it never prompts. Only a value a section read counts as "this process
    /// read it" (upstream keeps `lastRead` for `kind: "value"` alone); a `Missing` answer leaves it
    /// empty so row 8b still retires an unreadable item.
    pub fn read(&mut self) -> Result<Option<String>, HelperReadError> {
        let result = read_through_helper(&self.deps.read, false)?;
        let value = result.value().map(str::to_string);
        self.last_read = match &result {
            ReadResult::Value { .. } => Some(result),
            ReadResult::Missing { .. } => None,
        };
        Ok(value)
    }

    /// Migrates the value this section read, when the helper does not own it yet.
    pub fn settle(&mut self) {
        let Some(ReadResult::Value { value, source, .. }) = self.last_read.clone() else {
            return;
        };
        let migration_source = match source {
            super::darwin_read::ReadSource::OwnIdentity => Some(MigrationSource::OwnIdentity),
            super::darwin_read::ReadSource::OwnedUnmarked => Some(MigrationSource::OwnedUnmarked),
            super::darwin_read::ReadSource::Approved => Some(MigrationSource::Approved),
            super::darwin_read::ReadSource::Owned => None,
        };
        let account = self.deps.read.account.clone();
        let delete_own = self.deps.own_delete.as_ref();
        let call = |request: HelperCall| self.call(request).map_err(|error| error.message);
        let outcome = migrate(&account, &value, migration_source, &call, &|name: &str| {
            delete_own(name).unwrap_or_else(|_| {
                (self.deps.notice)("omo: a retired keychain item could not be removed.");
                false
            })
        });
        match outcome {
            MigrationOutcome::Skipped {
                old_slots_full: true,
            } => {
                (self.deps.notice)(&format!("omo: {OLD_SLOTS_FULL_MESSAGE}"));
            }
            MigrationOutcome::Failed { step } => {
                let step = match step {
                    super::migration::MigrationStep::Stage => "stage",
                    super::migration::MigrationStep::Retire => "retire",
                    super::migration::MigrationStep::Promote => "promote",
                };
                (self.deps.notice)(&format!(
                    "omo: the macOS keychain item could not be moved to OmO's keychain helper ({step}); it keeps working as before."
                ));
            }
            _ => {}
        }
    }

    /// The write every locked section ends with. `before_retire` runs once, just before row 8b moves an
    /// unreadable item aside (the session reports that discard).
    pub fn write(
        &mut self,
        value: &str,
        intent: WriteIntent,
        before_retire: Option<&dyn Fn()>,
    ) -> Result<(), WriteError> {
        let account = self.deps.read.account.clone();
        let state = self
            .call(HelperCall::new(HelperVerb::Read, &account))
            .map_err(WriteError::Read)?;
        if state.error.is_some() {
            return Err(WriteError::Read(failed(&state, "check")));
        }
        if state.owned == Some(false) {
            // Row 8b applies only to an item nobody here can read: not one this process read, not one its
            // own identity reads silently, and not one a still-valid approval in this process covers.
            let approved = match (state.cdat, state.mdat) {
                (Some(cdat), Some(mdat)) => self
                    .deps
                    .read
                    .cache
                    .consume(
                        &account,
                        &super::approval_cache::ItemAttributes { cdat, mdat },
                    )
                    .is_some(),
                _ => false,
            };
            let own_readable = match (self.deps.read.own_silent_get)() {
                Err(error) if error.failure == ReadFailure::InteractionUnavailable => {
                    return Err(WriteError::Read(error));
                }
                // Upstream counts the item read only when the silent read answers a value; no value is
                // the same as no read, so row 8b still moves an unreadable item aside.
                Ok(Some(_)) => true,
                _ => false,
            };
            let readable = self.last_read.is_some() || approved || own_readable;
            if readable || intent != WriteIntent::FreshSignIn {
                (self.deps.own_overwrite)(value).map_err(WriteError::Read)?;
                if self.last_read.as_ref().is_some_and(|read| {
                    matches!(
                        read,
                        ReadResult::Value {
                            source: super::darwin_read::ReadSource::Approved,
                            ..
                        }
                    )
                }) {
                    let access = self.deps.read.access.clone();
                    let account = self.deps.read.account.clone();
                    self.deps.read.cache.after_own_write(&account, value, || {
                        let read = access
                            .call(&HelperCall::new(HelperVerb::Read, &account), None)
                            .ok()?;
                        Some(super::approval_cache::ItemAttributes {
                            cdat: read.cdat?,
                            mdat: read.mdat?,
                        })
                    });
                }
                return Ok(());
            }
            // A completed, user-initiated sign-in over an item nobody here can read (row 8b, ruled
            // 2026-10-28): move the old item aside by rename (no approval needed, m10) so the fresh
            // sign-in gets an item this machine can read.
            if let Some(before_retire) = before_retire {
                before_retire();
            }
            let retired = self
                .call(HelperCall::new(HelperVerb::Retire, &account))
                .map_err(WriteError::Read)?;
            if retired.reason.as_deref() == Some("old-slots-full")
                || (retired.ok == Some(true) && retired.skipped == Some(true))
            {
                return Err(WriteError::OldSlotsFull(HelperOldSlotsFull));
            }
            if retired.ok != Some(true) {
                return Err(WriteError::Read(failed(&retired, "replace")));
            }
        }
        let written = self
            .call(HelperCall::new(HelperVerb::Write, &account).with_value(value))
            .map_err(WriteError::Read)?;
        if written.ok != Some(true) {
            return Err(WriteError::Read(failed(&written, "save")));
        }
        self.last_read = Some(ReadResult::Value {
            value: value.to_string(),
            source: super::darwin_read::ReadSource::Owned,
            reply: written,
        });
        Ok(())
    }

    /// Deletes the sign-in and every retired copy the helper or this process can delete.
    pub fn clear(&mut self) -> Result<(), WriteError> {
        let account = self.deps.read.account.clone();
        let removed = self
            .call(HelperCall::new(HelperVerb::Remove, &account))
            .map_err(WriteError::Read)?;
        if removed.error == Some(HelperError::NotOwned) {
            if !(self.deps.own_delete)(&account).map_err(WriteError::Read)? {
                return Err(WriteError::NotOwned(HelperItemNotOwned(
                    NOT_OWNED_MESSAGE.to_string(),
                )));
            }
        } else if removed.error == Some(HelperError::Store)
            && dedicated_store_refusal(&removed, &super::dedicated_store::account_home_directory())
                .is_none()
        {
            // An unlocked store refused the delete (errSecAuthFailed, user canceled, access denied, or
            // the helper's "store" reply): its own failure carrying the OSStatus, not the generic store
            // read failure. A dedicated-store refusal and a locked keychain skip this branch and fall
            // through to `failed()`, which maps them to Dedicated and Locked.
            return Err(WriteError::DeleteRefused(HelperDeleteRefused {
                status: removed.status,
            }));
        } else if removed.ok != Some(true) {
            return Err(WriteError::Read(failed(&removed, "remove")));
        }
        let staging = format!("{account}.staging");
        let _ = self.call(HelperCall::new(HelperVerb::Remove, staging));
        // The slots a read reports; when that read fails (a staging item another identity owns, a locked
        // keychain), every slot is attempted, so a failed read never leaves retired copies behind silently.
        let present = self
            .call(HelperCall::new(HelperVerb::Read, &account))
            .map_err(WriteError::Read)?;
        let slots = if present.error.is_none() {
            old_slots_of(&present)
        } else {
            ALL_OLD_SLOTS.to_vec()
        };
        let delete_own = self.deps.own_delete.as_ref();
        let call = |request: HelperCall| self.call(request).map_err(|error| error.message);
        let uncleared = delete_old_slots(&account, &slots, &call, &|name: &str| {
            delete_own(name).unwrap_or_default()
        });
        // A copy that survives holds a single-use token and occupies a rotation slot; the session reports it once, since
        // a silent success would tell the user every retired credential is gone.
        for name in &uncleared {
            (self.deps.notice)(&format!(
                "omo: the retired keychain item {name} could not be removed."
            ));
        }
        self.last_read = None;
        Ok(())
    }
}

/// Why a write or a clear failed.
#[derive(Debug)]
pub enum WriteError {
    Read(HelperReadError),
    OldSlotsFull(HelperOldSlotsFull),
    NotOwned(HelperItemNotOwned),
    DeleteRefused(HelperDeleteRefused),
}

impl From<HelperReadError> for WriteError {
    fn from(error: HelperReadError) -> Self {
        Self::Read(error)
    }
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read(error) => f.write_str(&error.message),
            Self::OldSlotsFull(_) => f.write_str(OLD_SLOTS_FULL_MESSAGE),
            Self::NotOwned(error) => f.write_str(&error.0),
            Self::DeleteRefused(error) => f.write_str(&error.to_string()),
        }
    }
}

impl std::error::Error for WriteError {}
