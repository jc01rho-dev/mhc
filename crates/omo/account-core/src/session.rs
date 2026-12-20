//! omo `packages/account-core/src/session.ts`: the sign-in session's public surface (#12280,
//! #6503). This module holds the types a session's callers and collaborators are written
//! against: the error that ends a session, the principal handed to the discard hook, this
//! machine's device service, and the read the login prelude uses.
//!
//! `BeforeKeysDiscarded` is a synchronous hook. Its only implementation (`sync_pin_retire`)
//! renames a directory, and the hook never fails, so nothing in it waits on a service. The
//! device service is asynchronous because its calls leave the process.
//!
//! Store and request failures reach the callers through [`SessionError`]. The session maps its
//! own collaborators' errors (`CredentialStoreError`, `InvalidCredentialState`) onto the
//! variants here, which keeps this surface independent of the credential store's own types.

use std::error::Error;
use std::fmt;

use futures::FutureExt;
use futures::future::BoxFuture;

use crate::credential_owner::CredentialOwner;
use crate::protocol::{Credentials, DeviceRef, SignInError};

/// The code of a session whose refresh outcome is unknown: its credential and keys were kept.
pub const REFRESH_RECOVERY_EXPIRED: &str = "refresh_recovery_expired";

/// `SessionEnded`: the session can no longer be used. `device_revoked` says the service ended
/// the device itself, so signing in again registers a new one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEnded {
    pub message: String,
    pub device_revoked: bool,
    pub code: String,
}

impl SessionEnded {
    pub fn new(message: impl Into<String>, device_revoked: bool, code: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            device_revoked,
            code: code.into(),
        }
    }
}

impl fmt::Display for SessionEnded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for SessionEnded {}

/// `SessionEnded extends SignInError`: a caller that only knows sign-in failures still reads it.
impl From<SessionEnded> for SignInError {
    fn from(ended: SessionEnded) -> Self {
        SignInError::new(ended.message, false)
    }
}

/// What a session read can fail with: the TS classes the callers branch on with `instanceof`.
#[derive(Debug)]
pub enum SessionError {
    /// `SessionEnded`.
    Ended(SessionEnded),
    /// `CredentialStoreError`: the store could not be read or written (a locked keychain, a
    /// stalled keyring). Its item may still exist.
    Store { message: String },
    /// `InvalidCredentialState`: the store answered with an item that cannot be used.
    InvalidState { message: String },
    /// Anything else a read threw, passed on untouched.
    Other(Box<dyn Error + Send + Sync>),
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ended(ended) => fmt::Display::fmt(ended, f),
            Self::Store { message } | Self::InvalidState { message } => f.write_str(message),
            Self::Other(error) => fmt::Display::fmt(&**error, f),
        }
    }
}

impl Error for SessionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Ended(ended) => Some(ended),
            Self::Store { .. } | Self::InvalidState { .. } => None,
            Self::Other(error) => Some(error.as_ref()),
        }
    }
}

/// Why a stored principal's keys are being discarded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscardCause {
    Refused,
    Forget,
    Logout,
    Replaced,
}

impl DiscardCause {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Refused => "refused",
            Self::Forget => "forget",
            Self::Logout => "logout",
            Self::Replaced => "replaced",
        }
    }
}

/// `DiscardedCredential`: a stored principal whose private keys are about to be discarded
/// (#12280), or a stored item that could not be read when a save replaced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscardedCredential {
    Credential {
        device_id: String,
        account_id: Option<String>,
        owner: Option<CredentialOwner>,
        cause: DiscardCause,
    },
    Unreadable,
}

impl DiscardedCredential {
    /// `discardedOf`: the principal `credentials` names, for the discard `cause`.
    pub fn of(credentials: &Credentials, cause: DiscardCause) -> Self {
        Self::Credential {
            device_id: credentials.grant.device.id.clone(),
            account_id: credentials.account_id.clone(),
            owner: credentials.grant.owner.clone(),
            cause,
        }
    }
}

/// `BeforeKeysDiscarded`: runs inside the credential lock immediately before a stored
/// principal's keys are discarded. It retires that principal's memory-sync pin and never
/// fails: a failure to retire never blocks the discard.
pub trait BeforeKeysDiscarded: Send + Sync {
    fn discarded(&self, discarded: &DiscardedCredential);

    /// `wantsAccount`: whether a sign-in that names no account should have it read from the
    /// service before its keys are discarded. A hook that does not say wants none.
    fn wants_account(&self) -> bool {
        false
    }
}

/// `MachineDeviceState`: what this machine's device service holds (#6503).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MachineDeviceState {
    /// No service runs, or it holds no device.
    Absent,
    /// The service holds a device; a parked one (`sign_in_required`) counts.
    Held { device: DeviceRef },
    /// A service exists but could not be read.
    Unknown {
        reason: String,
        endpoint: Option<String>,
    },
}

/// `DeviceServiceHandoff`: this machine's device service, told about the sign-in from memory.
/// `adopt` gets a fresh sign-in's credential after the signed-out marker is gone, `forget`
/// runs at every local end of a sign-in. Neither reads the credential store and neither fails:
/// a device service that is down or refuses never fails a sign-in or a sign-out.
pub trait DeviceServiceHandoff: Send + Sync {
    fn adopt<'a>(&'a self, credentials: &'a Credentials) -> BoxFuture<'a, ()>;

    fn forget(&self) -> BoxFuture<'_, ()>;

    /// `machineDevice` (#6503), optional upstream: a handoff that does not say holds nothing.
    fn machine_device(&self) -> BoxFuture<'_, MachineDeviceState> {
        async { MachineDeviceState::Absent }.boxed()
    }

    /// `notHanded` (omo#14471): why the last `adopt` did not reach the installed device service, as
    /// the line naming the cause and the step that clears it; `None` when it reached one or none is
    /// installed. Optional upstream (`notHanded?`); this default says a handoff keeps no such line.
    ///
    /// The hosted `omo login` guard that exits 1 when this is set is not ported: the fork has no
    /// hosted `omo login`, and the inbound `mhc account adopt` verb is deliberately not failed on a
    /// hand-off error (the sign-in itself already succeeded).
    fn not_handed(&self) -> Option<String> {
        None
    }
}

/// `Pick<Session, "accessSnapshot">`: the stored sign-in as the next token call would see it,
/// refreshed when it is due. `None` when nothing is stored.
pub trait AccessSnapshot {
    fn access_snapshot(&self) -> BoxFuture<'_, Result<Option<Credentials>, SessionError>>;
}
