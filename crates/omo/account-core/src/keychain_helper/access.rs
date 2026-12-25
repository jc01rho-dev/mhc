//! omo packages/account-core/src/keychain-helper/access.ts: the only way the store reaches a helper
//! process.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::client::{
    DetachedSpawner, HelperCall, HelperLease, HelperProtocolError, HelperReply, HelperSpawner,
    call_helper,
};
use super::location::{HelperLocation, locate_helper};
use super::pin::{PinResult, check_pinned_path, pin_verified_copy};
use super::signature::{SignatureVerdict, process_signature_checker};
use super::test_preload::{KeychainHelperUnderTestPreload, under_test_run};

/// The signature check one resolution and every spawn go through.
pub type VerifyFn = dyn Fn(&Path) -> SignatureVerdict + Send + Sync;
/// The copy step, injected in tests.
pub type PinFn = dyn Fn(&Path, &VerifyFn, Option<&Path>) -> PinResult + Send + Sync;

/// One helper call, with an optional session-lock lease for a mutating verb.
pub type HelperCallFn = dyn Fn(&HelperCall, Option<&dyn HelperLease>) -> Result<HelperReply, HelperProtocolError>
    + Send
    + Sync;

/// The resolution: a ready helper with its one entry point, none at all, the copies refused, or the
/// reason the search itself could not finish.
#[derive(Clone)]
pub enum HelperAccess {
    Ready {
        path: PathBuf,
        call: Arc<HelperCallFn>,
    },
    Missing,
    Invalid {
        rejected: Vec<PathBuf>,
    },
    Unavailable {
        reason: String,
    },
}

impl std::fmt::Debug for HelperAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ready { path, .. } => f.debug_struct("Ready").field("path", path).finish(),
            Self::Missing => f.write_str("Missing"),
            Self::Invalid { rejected } => f
                .debug_struct("Invalid")
                .field("rejected", rejected)
                .finish(),
            Self::Unavailable { reason } => f
                .debug_struct("Unavailable")
                .field("reason", reason)
                .finish(),
        }
    }
}

impl HelperAccess {
    #[must_use]
    pub fn ready_path(&self) -> Option<&Path> {
        match self {
            Self::Ready { path, .. } => Some(path),
            _ => None,
        }
    }

    /// The one entry point of a ready helper; every other answer names why there is none.
    pub fn call(
        &self,
        request: &HelperCall,
        lease: Option<&dyn HelperLease>,
    ) -> Result<HelperReply, HelperProtocolError> {
        match self {
            Self::Ready { call, .. } => call(request, lease),
            Self::Missing => Err(HelperProtocolError(
                "OmO's keychain helper is not installed; run the OmO desktop app's installer or update omo.".to_string(),
            )),
            Self::Invalid { .. } => Err(HelperProtocolError(
                "OmO's keychain helper on this Mac failed its signature check and was not run. Update omo and the OmO desktop app.".to_string(),
            )),
            Self::Unavailable { reason } => Err(HelperProtocolError(format!(
                "OmO's keychain helper could not be prepared: {reason}"
            ))),
        }
    }
}

fn default_verify() -> Arc<VerifyFn> {
    Arc::new(|path: &Path| process_signature_checker().check(&path.to_string_lossy()))
}

/// The only way the store reaches a helper process. The located copy is pinned (copied into the
/// user's private directory and verified there), and the pinned copy is checked again before
/// EVERY spawn through the process's one checker. So an unsigned, ad-hoc-signed or tampered file is
/// never executed: not at resolution, not after a later swap at the original path (never spawned),
/// and not after a change to the pinned copy (refused). Under the test preload a port that brings no
/// fake spawner is refused before anything is located, pinned, verified or spawned.
pub fn resolve_helper_access(
    candidates: &[PathBuf],
    port: &str,
    verify: Option<Arc<VerifyFn>>,
    spawn: Option<Arc<dyn HelperSpawner + Send + Sync>>,
    pin: Option<Arc<PinFn>>,
) -> Result<HelperAccess, KeychainHelperUnderTestPreload> {
    if under_test_run(None) && spawn.is_none() {
        return Err(KeychainHelperUnderTestPreload {
            port: port.to_string(),
        });
    }
    let verify = verify.unwrap_or_else(default_verify);
    let location = locate_helper(candidates, |path| verify(path));
    let source = match location {
        HelperLocation::Found { path } => path,
        HelperLocation::Missing => return Ok(HelperAccess::Missing),
        HelperLocation::Invalid { rejected } => return Ok(HelperAccess::Invalid { rejected }),
    };
    let pinned = match &pin {
        Some(pin) => pin(&source, verify.as_ref(), None),
        None => pin_verified_copy(&source, &|path| verify(path), None),
    };
    let pinned_path = match pinned {
        PinResult::Pinned { path } => path,
        PinResult::Invalid => {
            return Ok(HelperAccess::Invalid {
                rejected: vec![source],
            });
        }
        PinResult::Unavailable { reason } => return Ok(HelperAccess::Unavailable { reason }),
    };
    let spawn: Arc<dyn HelperSpawner + Send + Sync> =
        spawn.unwrap_or_else(|| Arc::new(DetachedSpawner));
    let checked = pinned_path.clone();
    // An injected pin step answers with its own paths, which are not held to the layout.
    let check_layout = pin.is_none();
    let call: Arc<HelperCallFn> = Arc::new(move |request, lease| {
        if check_layout {
            check_pinned_path(&checked).map_err(|error| {
                HelperProtocolError(format!(
                    "OmO's keychain helper could not be checked before it ran: {error}"
                ))
            })?;
        }
        if verify(&checked) != SignatureVerdict::Valid {
            return Err(HelperProtocolError(
                "OmO's keychain helper changed on disk and failed its signature check; it was not run."
                    .to_string(),
            ));
        }
        call_helper(&checked, request, lease, spawn.as_ref())
    });
    Ok(HelperAccess::Ready {
        path: pinned_path,
        call,
    })
}
