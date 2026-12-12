//! Source: packages/memory-core/src/sync/account/recover-sync.ts.

use super::{
    RecoveryError,
    recover::{RecoverInput, RecoverOutcome, recover_on_fresh_device},
};
use crate::sync::{
    account::{device_switch::turn_device_sync_on, pairing_http::PairingHttp},
    engine::error::{EngineError, EngineResult},
};
use std::path::Path;

/// Whether the account's and this device's switches are on for the recovered device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoverSync {
    On,
    Off,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RecoverSyncOutcome {
    pub outcome: RecoverOutcome,
    /// `Some` only when recovery completed: whether both switches were turned on afterwards.
    pub sync: Option<RecoverSync>,
}

pub struct RecoverSyncInput<'a> {
    pub recover: RecoverInput<'a>,
    pub service_device_id: &'a str,
    pub pairing: &'a PairingHttp,
    /// Sees the error when recovery succeeded but a switch could not be turned on.
    pub on_switch_failed: Option<&'a dyn Fn(&EngineError)>,
}

/// Recovery on a fresh device, then sync turned on for it (D12 section 1, the staging finding on
/// #14122): the service gates every sync read on the device's own switch, which a freshly signed-in
/// device holds off. The switches change only after recovery completed, in enable's order and
/// through the same pairing port; a refusal, a cancel or a read-only join (its write hold is still
/// on, #15423) leaves both untouched. A recovery whose switch call fails is still complete and
/// answers [`RecoverSync::Off`].
pub async fn recover_and_turn_on_sync(
    input: RecoverSyncInput<'_>,
) -> Result<RecoverSyncOutcome, RecoveryError> {
    let RecoverSyncInput {
        recover,
        service_device_id,
        pairing,
        on_switch_failed,
    } = input;
    let account = recover.account;
    let pin_dir = recover.state_dir;
    let (epoch, credential_id) = match recover_on_fresh_device(recover).await? {
        RecoverOutcome::Recovered {
            epoch,
            credential_id,
        } => (epoch, credential_id),
        other => {
            return Ok(RecoverSyncOutcome {
                outcome: other,
                sync: None,
            });
        }
    };
    let sync = match turn_switches_on(pairing, service_device_id, pin_dir, account).await {
        Ok(()) => RecoverSync::On,
        Err(error) => {
            if let Some(report) = on_switch_failed {
                report(&error);
            }
            RecoverSync::Off
        }
    };
    Ok(RecoverSyncOutcome {
        outcome: RecoverOutcome::Recovered {
            epoch,
            credential_id,
        },
        sync: Some(sync),
    })
}

/// enable's order: the account's switch, then this device's (which also clears its off mark).
async fn turn_switches_on(
    pairing: &PairingHttp,
    service_device_id: &str,
    pin_dir: &Path,
    account: &str,
) -> EngineResult<()> {
    pairing.set_account_sync(true).await?;
    turn_device_sync_on(pairing, service_device_id, pin_dir, account).await
}
