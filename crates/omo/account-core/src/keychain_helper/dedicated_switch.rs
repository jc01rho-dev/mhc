//! omo packages/account-core/src/keychain-helper/dedicated-switch.ts: turning OmO's own keychain on
//! and off (#13116 design r2, finding 2).
//!
//! Both run inside the credential lock that every refresh write takes, and the `active` marker is
//! written last on enable and removed first on disable, so at every step exactly one store is
//! authoritative: a crash leaves either the old store selected with the sign-in still in it, or the
//! new one selected with the sign-in already copied and read back.

use super::access::HelperAccess;
use super::client::{HelperCall, HelperError, HelperLease, HelperReply, HelperStore, HelperVerb};
use super::dedicated_store::{
    DedicatedStoreState, account_home_directory, dedicated_store_refusal,
    dedicated_store_unreadable,
};

/// What a switch needs: the ready helper, the account, the session lock and the current store state.
pub struct StoreSwitchDeps {
    pub access: HelperAccess,
    pub account: String,
    pub lease: Box<dyn HelperLease>,
    pub state: Box<dyn Fn() -> DedicatedStoreState>,
}

/// How the login keychain's sign-in was handled: moved, absent, or left there because it could not
/// be read silently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnableMove {
    Copied,
    None,
    KeptActive,
    LeftLocked,
    LeftUnreadable,
}

/// What an enable did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnableOutcome {
    pub created: bool,
    pub moved: EnableMove,
    pub login_leftover: bool,
}

/// What a disable did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisableOutcome {
    pub moved: DisableMoved,
    pub erased: bool,
    /// The folder was damaged and `--discard` left it for the user to delete (review L1).
    pub damaged_left_in_place: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisableMoved {
    Copied,
    None,
}

/// The one error of a store switch: the sentence the user acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreSwitchError(pub String);

impl std::fmt::Display for StoreSwitchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StoreSwitchError {}

/// A user who never signed in at the screen may have no login keychain at all. Both failures leave
/// OmO's store active (#17315).
fn login_copy_failure(locked: bool) -> StoreSwitchError {
    let problem = if locked {
        "locked"
    } else {
        "missing or unwritable"
    };
    StoreSwitchError(format!(
        "The login keychain is {problem}, so nothing was changed. OmO's own keychain stays active. Sign in at this Mac's screen to set up or unlock the login keychain and retry omo account store disable, or run omo logout then omo account store disable --discard."
    ))
}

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

fn refused(reply: &HelperReply, step: &str) -> StoreSwitchError {
    StoreSwitchError(
        dedicated_store_refusal(reply, &account_home_directory()).unwrap_or_else(|| {
            format!(
                "OmO's keychain helper could not {step} ({}).",
                error_name(reply.error)
            )
        }),
    )
}

/// The enable and disable of OmO's own keychain.
pub struct StoreSwitch<'a> {
    deps: &'a StoreSwitchDeps,
}

impl<'a> StoreSwitch<'a> {
    #[must_use]
    pub fn new(deps: &'a StoreSwitchDeps) -> Self {
        Self { deps }
    }

    fn call(&self, call: HelperCall) -> Result<HelperReply, StoreSwitchError> {
        self.deps
            .access
            .call(&call, Some(self.deps.lease.as_ref()))
            .map_err(|error| StoreSwitchError(error.to_string()))
    }

    fn ok(&self, call: HelperCall, step: &str) -> Result<HelperReply, StoreSwitchError> {
        let reply = self.call(call)?;
        if reply.ok != Some(true) {
            return Err(refused(&reply, step));
        }
        Ok(reply)
    }

    fn remove_login(&self) -> bool {
        self.call(
            HelperCall::new(HelperVerb::Remove, &self.deps.account).with_store(HelperStore::Login),
        )
        .is_ok_and(|reply| reply.is_ok())
    }

    fn copy(&self, value: &str, to: HelperStore, step: &str) -> Result<(), StoreSwitchError> {
        let written = self.call(
            HelperCall::new(HelperVerb::Write, &self.deps.account)
                .with_value(value)
                .with_store(to),
        )?;
        if written.ok != Some(true) {
            if to == HelperStore::Login
                && dedicated_store_refusal(&written, &account_home_directory()).is_none()
            {
                return Err(login_copy_failure(
                    written.error == Some(HelperError::Locked),
                ));
            }
            return Err(refused(&written, step));
        }
        let back =
            self.call(HelperCall::new(HelperVerb::Read, &self.deps.account).with_store(to))?;
        if back.value.as_deref() != Some(value) {
            return Err(StoreSwitchError(format!(
                "The sign-in did not read back after it was copied ({step})."
            )));
        }
        Ok(())
    }

    /// A store this user cannot read is never created over, copied from or erased (#17315).
    fn readable(&self) -> Result<DedicatedStoreState, StoreSwitchError> {
        match (self.deps.state)() {
            DedicatedStoreState::Unreadable => Err(StoreSwitchError(dedicated_store_unreadable(
                &account_home_directory(),
            ))),
            state => Ok(state),
        }
    }

    /// Enables OmO's own keychain: create, copy the login sign-in in, then activate.
    pub fn enable(&self) -> Result<EnableOutcome, StoreSwitchError> {
        let was_active = self.readable()? == DedicatedStoreState::Active;
        let created = self
            .ok(
                HelperCall::new(HelperVerb::StoreCreate, &self.deps.account)
                    .with_store(HelperStore::Omo),
                "create OmO's keychain",
            )?
            .created
            == Some(true);
        let login = self.call(
            HelperCall::new(HelperVerb::Read, &self.deps.account).with_store(HelperStore::Login),
        )?;
        if was_active {
            // A rerun after a crash between activation and cleanup: OmO's keychain is authoritative; only
            // a leftover login copy is removed, and only when OmO's keychain holds the sign-in.
            let current = self.call(
                HelperCall::new(HelperVerb::Read, &self.deps.account).with_store(HelperStore::Omo),
            )?;
            let login_present = login.error.is_none() && login.missing != Some(true);
            let removed = login_present
                && login.owned == Some(true)
                && current.value.is_some()
                && self.remove_login();
            return Ok(EnableOutcome {
                created,
                moved: EnableMove::KeptActive,
                login_leftover: login_present && !removed,
            });
        }
        // An inactive store is never authoritative (the same rule disable follows): whatever an earlier,
        // interrupted enable left in it is dropped before activation, so it can never come back as the
        // live sign-in (review M1).
        self.ok(
            HelperCall::new(HelperVerb::Remove, &self.deps.account)
                .with_store(HelperStore::OmoMigrate),
            "clear OmO's keychain before enabling it",
        )?;
        let staging = format!("{}.staging", self.deps.account);
        let _ = self
            .call(HelperCall::new(HelperVerb::Remove, staging).with_store(HelperStore::OmoMigrate));
        let moved = match (
            &login.error,
            login.owned,
            login.value.as_deref(),
            login.missing,
        ) {
            (Some(HelperError::Locked), ..) => EnableMove::LeftLocked,
            (Some(_), ..) => return Err(refused(&login, "read the login keychain")),
            (None, Some(true), Some(value), _) => {
                self.copy(value, HelperStore::OmoMigrate, "copy into OmO's keychain")?;
                EnableMove::Copied
            }
            (None, _, _, Some(true)) => EnableMove::None,
            _ => EnableMove::LeftUnreadable,
        };
        self.ok(
            HelperCall::new(HelperVerb::StoreActivate, &self.deps.account)
                .with_store(HelperStore::Omo),
            "activate OmO's keychain",
        )?;
        let login_leftover = if moved == EnableMove::Copied {
            !self.remove_login()
        } else {
            moved != EnableMove::None
        };
        Ok(EnableOutcome {
            created,
            moved,
            login_leftover,
        })
    }

    /// Disables OmO's own keychain: copy the sign-in back, deactivate, remove, erase.
    pub fn disable(&self, discard: bool) -> Result<DisableOutcome, StoreSwitchError> {
        let state = self.readable()?;
        if state == DedicatedStoreState::Absent {
            return Ok(DisableOutcome {
                moved: DisableMoved::None,
                erased: false,
                damaged_left_in_place: false,
            });
        }
        let mut moved = DisableMoved::None;
        // An inactive store is never authoritative: whatever it holds is a leftover from an enable or
        // disable that stopped early, older than the login keychain's sign-in, so it is dropped and never
        // copied over it.
        let current = if state == DedicatedStoreState::Active {
            self.call(
                HelperCall::new(HelperVerb::Read, &self.deps.account)
                    .with_store(HelperStore::OmoMigrate),
            )?
        } else {
            HelperReply::default()
        };
        // A damaged store (wrong mode, bad key) refuses every read; --discard still turns it off, so
        // store-less requests work again, and leaves the folder for the user to delete (review L1).
        let damaged = current.error == Some(HelperError::StoreRefused);
        if current.error.is_some() && !(damaged && discard) {
            let hint = if damaged {
                " To turn it off anyway, run omo account store disable --discard."
            } else {
                ""
            };
            return Err(StoreSwitchError(format!(
                "{} {hint}",
                refused(&current, "read OmO's keychain").0
            )));
        }
        if damaged {
            self.ok(
                HelperCall::new(HelperVerb::StoreDeactivate, &self.deps.account)
                    .with_store(HelperStore::Omo),
                "deactivate OmO's keychain",
            )?;
            return Ok(DisableOutcome {
                moved: DisableMoved::None,
                erased: false,
                damaged_left_in_place: true,
            });
        }
        if let Some(value) = current.value.as_deref() {
            if discard {
                return Err(StoreSwitchError(
                    "OmO's own keychain still holds a sign-in. Run omo logout first, then run --discard again."
                        .to_string(),
                ));
            }
            self.copy(
                value,
                HelperStore::Login,
                "copy back into the login keychain",
            )?;
            moved = DisableMoved::Copied;
        }
        if state == DedicatedStoreState::Active {
            self.ok(
                HelperCall::new(HelperVerb::StoreDeactivate, &self.deps.account)
                    .with_store(HelperStore::Omo),
                "deactivate OmO's keychain",
            )?;
        }
        // A store whose keychain file is already gone (a crash inside an earlier erase) answers "missing"
        // here; the erase below finishes it (code review r2).
        let removed = self.call(
            HelperCall::new(HelperVerb::Remove, &self.deps.account)
                .with_store(HelperStore::OmoMigrate),
        )?;
        let gone = removed.error == Some(HelperError::StoreRefused)
            && removed.reason.as_deref() == Some("missing");
        if removed.ok != Some(true) && !gone {
            return Err(refused(&removed, "remove the sign-in from OmO's keychain"));
        }
        if !gone {
            let staging = format!("{}.staging", self.deps.account);
            let _ = self.call(
                HelperCall::new(HelperVerb::Remove, staging).with_store(HelperStore::OmoMigrate),
            );
        }
        self.ok(
            HelperCall::new(HelperVerb::StoreErase, &self.deps.account)
                .with_store(HelperStore::Omo),
            "erase OmO's keychain",
        )?;
        Ok(DisableOutcome {
            moved,
            erased: true,
            damaged_left_in_place: false,
        })
    }
}
