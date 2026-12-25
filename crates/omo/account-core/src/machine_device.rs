//! omo `packages/account-core/src/machine-device.ts`: attach before mint (#6503). The machine's
//! one device service holds its account device, and the desktop app and the CLI use it instead
//! of registering devices of their own.

use std::error::Error;
use std::fmt;

use crate::machine_sign_in_decision::{
    BlockedReason, CredentialReadState, MachineSignInDecision, decide_machine_sign_in,
};
use crate::protocol::{DeviceRef, SignInError};
use crate::session::{
    AccessSnapshot, DeviceServiceHandoff, MachineDeviceState, REFRESH_RECOVERY_EXPIRED,
    SessionError,
};
use crate::terminal_text::terminal_text;

/// Sign-in refused because this machine already has, or may have, its one account device (#6503).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineAlreadySignedIn {
    pub message: String,
}

/// Sign-in refused because the credential store could not be read, so this machine's device
/// cannot be ruled out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineCredentialUnreadable {
    pub message: String,
}

/// A start-over refused because this computer's device service holds the device (#13858):
/// forgetting would sign it, and the OmO desktop app sharing it, out. The desktop app's share is
/// the way forward there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineHeldByDeviceService {
    pub message: String,
}

/// What the caller asks of a stored sign-in omo can no longer use.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MachineDeviceOptions {
    /// The owner confirmed starting over a held uncertain refresh (#13858): forget the local item
    /// and sign in again, only when no device service holds the device. A usable or unreadable
    /// item is never started over.
    pub start_over: bool,
}

macro_rules! sign_in_refusal {
    ($name:ident) => {
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.message)
            }
        }

        impl Error for $name {}

        impl From<$name> for SignInError {
            fn from(refusal: $name) -> Self {
                SignInError::new(refusal.message, false)
            }
        }
    };
}

sign_in_refusal!(MachineAlreadySignedIn);
sign_in_refusal!(MachineCredentialUnreadable);
sign_in_refusal!(MachineHeldByDeviceService);

/// Why `refuse_second_machine_device` refused, or the read error it passes through unchanged.
#[derive(Debug)]
pub enum MachineRefusal {
    HeldByDeviceService(MachineHeldByDeviceService),
    AlreadySignedIn(MachineAlreadySignedIn),
    CredentialUnreadable(MachineCredentialUnreadable),
    Session(SessionError),
}

impl fmt::Display for MachineRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HeldByDeviceService(refusal) => fmt::Display::fmt(refusal, f),
            Self::AlreadySignedIn(refusal) => fmt::Display::fmt(refusal, f),
            Self::CredentialUnreadable(refusal) => fmt::Display::fmt(refusal, f),
            Self::Session(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl Error for MachineRefusal {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::HeldByDeviceService(refusal) => Some(refusal),
            Self::AlreadySignedIn(refusal) => Some(refusal),
            Self::CredentialUnreadable(refusal) => Some(refusal),
            Self::Session(error) => Some(error),
        }
    }
}

impl From<MachineHeldByDeviceService> for MachineRefusal {
    fn from(refusal: MachineHeldByDeviceService) -> Self {
        Self::HeldByDeviceService(refusal)
    }
}

impl From<MachineAlreadySignedIn> for MachineRefusal {
    fn from(refusal: MachineAlreadySignedIn) -> Self {
        Self::AlreadySignedIn(refusal)
    }
}

impl From<MachineCredentialUnreadable> for MachineRefusal {
    fn from(refusal: MachineCredentialUnreadable) -> Self {
        Self::CredentialUnreadable(refusal)
    }
}

/// A stored sign-in omo can no longer use: its recovery depends on what the device service
/// holds (#13265 design gate).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Damage {
    Unreadable,
    Uncertain,
}

const START_OVER: &str = "To start over, remove this computer's device on the Devices page if it is still listed, then run omo account forget, then sign in again. omo account forget ends this computer's local sign-in and has its device service forget the device, without signing the device out on the OmO service.";

/// Only static text reaches a machine-readable refusal, never a service-supplied name or error.
pub const HELD_RECOVERY: &str = "Restore access to the existing sign-in or share it from the signed-in OmO desktop app. To start over instead, remove this device on the Devices page, run omo account forget, then sign in again. This signs out the local service and desktop app and creates a new device; its relay address may change.";

const UNCERTAIN_REFRESH: &str = "This computer's OmO sign-in has a refresh whose outcome is unknown. omo kept its credential and keys and did not register another device.";

/// What the start-over steps also end when the device service holds the device: forget has it
/// forget the device too.
fn held_cost(name: &str) -> String {
    format!(
        " This computer's OmO device service holds that device, {}, so these steps also sign out the device service, and the OmO desktop app if it is installed, on this computer.",
        terminal_text(name)
    )
}

/// The refusal for an unreadable stored sign-in (#13265 design gate, A2 corrected). It states
/// the reason in its own words: the store's own sentence orders a different recovery, so
/// printing it would give two disagreeing orders.
fn unreadable_refusal() -> MachineCredentialUnreadable {
    MachineCredentialUnreadable {
        message: format!(
            "omo could not read this computer's stored OmO sign-in, so it did not register another device. {START_OVER}"
        ),
    }
}

/// The service cannot bind a fresh grant to the held identity.
fn held_refusal(device: &DeviceRef) -> MachineHeldByDeviceService {
    MachineHeldByDeviceService {
        message: format!(
            "The device service holds {}, but omo has no usable sign-in. {HELD_RECOVERY}",
            terminal_text(&device.name)
        ),
    }
}

fn lowercase_first(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Attach before mint (#6503 final contract section 5). Runs before `omo login` asks for a code
/// or generates keys. Only confirmed absence starts a registration: a usable stored sign-in, an
/// uncertain refresh, a locked or unreadable store, a device the service holds (parked
/// included) or a service that cannot be read all refuse, keeping every held identity
/// untouched. A stored sign-in the service ended and the store cleared no longer counts.
pub async fn refuse_second_machine_device(
    session: &dyn AccessSnapshot,
    device_service: Option<&dyn DeviceServiceHandoff>,
    options: MachineDeviceOptions,
) -> Result<(), MachineRefusal> {
    let mut damaged = None;
    match session.access_snapshot().await {
        Ok(Some(stored)) => {
            return Err(MachineAlreadySignedIn {
                message: format!(
                    "This computer is already signed in to OmO as {}, and omo uses that device. Run omo logout first to sign in again.",
                    terminal_text(&stored.grant.device.name)
                ),
            }
            .into());
        }
        Ok(None) => {}
        // A locked or unreadable store is not "nothing stored": its item may be this machine's
        // device, and the service keeps one device per machine (a second registration over it is
        // refused, or leaves two live devices for a row enrolled before machine binding), so
        // neither case registers another device.
        Err(SessionError::Store { message }) => {
            return Err(MachineCredentialUnreadable {
                message: format!(
                    "omo could not read this computer's OmO sign-in ({}), so it did not register another device. Unlock the credential store, then sign in again.",
                    terminal_text(&message)
                ),
            }
            .into());
        }
        // An unreadable item's recovery depends on whether the device service holds the device
        // (#13265 design gate A2).
        Err(SessionError::InvalidState { .. }) => damaged = Some(Damage::Unreadable),
        // An uncertain refresh keeps its credential and keys: held, not absent (#12948
        // recovery). Its recovery waits for the device-service state, because forget would also
        // end a device the device service holds.
        Err(SessionError::Ended(ended)) if ended.code == REFRESH_RECOVERY_EXPIRED => {
            damaged = Some(Damage::Uncertain);
        }
        Err(SessionError::Ended(_)) => {}
        Err(other @ SessionError::Other(_)) => return Err(MachineRefusal::Session(other)),
    }
    let held = match device_service {
        Some(service) => service.machine_device().await,
        None => MachineDeviceState::Absent,
    };
    if damaged != Some(Damage::Uncertain) {
        let credential = if damaged == Some(Damage::Unreadable) {
            CredentialReadState::Unreadable
        } else {
            CredentialReadState::Missing
        };
        match decide_machine_sign_in(credential, None, &held) {
            // Refused before a code is requested.
            MachineSignInDecision::HeldByDeviceService { device } => {
                return Err(held_refusal(&device).into());
            }
            MachineSignInDecision::SignedOut => return Ok(()),
            MachineSignInDecision::Blocked {
                reason: BlockedReason::CredentialUnreadable,
            } => return Err(unreadable_refusal().into()),
            MachineSignInDecision::Blocked {
                reason: BlockedReason::DeviceServiceUnknown,
            }
            | MachineSignInDecision::SignedIn { .. } => {}
        }
    }
    // The share from the desktop app comes first: forget would also end the device the device
    // service holds. The share replaces an uncertain item of the same device only; for another
    // device the desktop keeps the stored item (#13265 design gate), so the start-over steps
    // follow as the fallback, with their cost.
    if damaged == Some(Damage::Uncertain) && options.start_over {
        match &held {
            MachineDeviceState::Held { device } => {
                return Err(MachineHeldByDeviceService {
                    message: format!(
                        "{UNCERTAIN_REFRESH} This computer's OmO device service holds its device, {}, so omo did not start over: that would also sign out the device service and the OmO desktop app. Sign in from the OmO desktop app on this computer to share it with omo.",
                        terminal_text(&device.name)
                    ),
                }
                .into());
            }
            MachineDeviceState::Absent => {
                session.forget().await.map_err(MachineRefusal::Session)?;
                return Ok(());
            }
            MachineDeviceState::Unknown { .. } => {}
        }
    }
    if damaged == Some(Damage::Uncertain) {
        match &held {
            MachineDeviceState::Held { device } => {
                return Err(MachineAlreadySignedIn {
                    message: format!(
                        "{UNCERTAIN_REFRESH} This computer's OmO device service holds its device, {}: sign in from the OmO desktop app to share it with omo. If this refusal still appears afterwards, {}{}",
                        terminal_text(&device.name),
                        lowercase_first(START_OVER),
                        held_cost(&device.name)
                    ),
                }
                .into());
            }
            MachineDeviceState::Absent => {
                return Err(MachineAlreadySignedIn {
                    message: format!("{UNCERTAIN_REFRESH} {START_OVER}"),
                }
                .into());
            }
            MachineDeviceState::Unknown { .. } => {}
        }
    }
    match held {
        MachineDeviceState::Unknown { reason, endpoint } => {
            let leftover = endpoint.map_or_else(String::new, |endpoint| {
                format!(
                    " If the device service was removed, delete its leftover file {} first.",
                    terminal_text(&endpoint)
                )
            });
            Err(MachineAlreadySignedIn {
                message: format!(
                    "This computer's OmO device service is installed but did not answer ({}), so omo did not register another device. Start the device service (opening the OmO desktop app starts it), then sign in again.{leftover}",
                    terminal_text(&reason)
                ),
            }
            .into())
        }
        MachineDeviceState::Held { device } => Err(held_refusal(&device).into()),
        MachineDeviceState::Absent => Ok(()),
    }
}
