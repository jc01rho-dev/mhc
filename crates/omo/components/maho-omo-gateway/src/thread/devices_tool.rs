//! The FAP `devices` tool: the devices a thread can be created on, by name (#15871).
//!
//! Upstream counterpart: `thread/tools/devices.ts` and `thread/contracts/devices.ts`. omo reaches every device of
//! the account through its account relay, so each device is one relay device of its own name. The answer names each
//! device by its account name and carries no device id, address or host name.

use serde::{Deserialize, Serialize};

use super::remote::ports::RemoteThreadSurface;
use super::remote::remote_ops::remote_ready;

// The name this device carries when the account does not name it: never the host name, which the answer must not carry.
const UNNAMED_HERE: &str = "local";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceRelayEntry {
    pub name: String,
    pub online: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
}

/// No device id, address or host name: a name, its state, whether it is this machine, and its relay entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceEntry {
    pub name: String,
    pub state: String,
    pub local: bool,
    pub relay: Vec<DeviceRelayEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevicesOk {
    pub kind: String,
    pub transport: String,
    pub devices: Vec<DeviceEntry>,
    /// Why the account's other devices could not be listed: the relay's refusal code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_error: Option<String>,
}

fn entry(name: &str, online: bool, local: bool, platform: Option<&str>) -> DeviceEntry {
    DeviceEntry {
        name: name.to_owned(),
        state: if online { "online" } else { "offline" }.to_owned(),
        local,
        relay: vec![DeviceRelayEntry {
            name: name.to_owned(),
            online,
            platform: platform.map(str::to_owned),
        }],
    }
}

fn here_only(relay_error: &str) -> DevicesOk {
    DevicesOk {
        kind: "ok".to_owned(),
        transport: "relay".to_owned(),
        devices: vec![DeviceEntry {
            name: UNNAMED_HERE.to_owned(),
            state: "online".to_owned(),
            local: true,
            relay: Vec::new(),
        }],
        relay_error: Some(relay_error.to_owned()),
    }
}

/// FAP `devices` over the account relay: this device first, then the account's other devices by name. A device
/// service that is not set up or a roster that fails still answers this device, with `relay_error` naming why the
/// rest are missing.
pub async fn omo_devices(remote: Option<&RemoteThreadSurface>) -> DevicesOk {
    let Some(remote) = remote else {
        return here_only("no_remote");
    };
    let ready = match remote_ready(remote).await {
        Ok(ready) => ready,
        Err(refusal) => return here_only(&refusal.code.to_string()),
    };
    let here_name = remote.sessions.this_device_name().await;
    let roster = remote.sessions.devices().await;
    let Ok(roster) = roster else {
        return here_only("device_unavailable");
    };
    let here_id = ready.here.as_deref();
    // With no account id for this device, its roster entry is the one named as this device; either way it is the
    // local entry, never also a remote one.
    // The name fallback dedupes only when exactly one roster entry carries this device's name: two devices
    // sharing a label must not let the first of them be mistaken for this one and drop out of the list.
    let own = roster
        .iter()
        .find(|device| Some(device.device.as_str()) == here_id)
        .or_else(|| {
            let name = here_name.as_deref()?;
            let mut named = roster.iter().filter(|device| device.label == name);
            match (named.next(), named.next()) {
                (Some(only), None) => Some(only),
                _ => None,
            }
        });
    let own_id = own.map(|device| device.device.as_str());
    let here_label = own
        .map(|device| device.label.clone())
        .or(here_name)
        .unwrap_or_else(|| UNNAMED_HERE.to_owned());
    let mut devices = vec![entry(
        &here_label,
        true,
        true,
        own.and_then(|device| device.platform.as_deref()),
    )];
    for device in roster.iter().filter(|device| {
        Some(device.device.as_str()) != here_id && Some(device.device.as_str()) != own_id
    }) {
        devices.push(entry(
            &device.label,
            device.online,
            false,
            device.platform.as_deref(),
        ));
    }
    DevicesOk {
        kind: "ok".to_owned(),
        transport: "relay".to_owned(),
        devices,
        relay_error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn here_only_names_the_relay_reason_and_no_ids() {
        let answer = here_only("relay_requires_paid_plan");
        assert_eq!(answer.kind, "ok");
        assert_eq!(answer.transport, "relay");
        assert_eq!(answer.devices.len(), 1);
        assert_eq!(answer.devices[0].name, "local");
        assert!(answer.devices[0].local);
        assert!(answer.devices[0].relay.is_empty());
        assert_eq!(
            answer.relay_error.as_deref(),
            Some("relay_requires_paid_plan")
        );
    }

    #[test]
    fn entry_carries_name_state_and_relay_without_ids() {
        let device = super::super::remote::ports::RemoteDevice {
            device: "dev-secret-id".to_owned(),
            label: "studio".to_owned(),
            online: false,
            platform: Some("darwin".to_owned()),
            kind: None,
            last_seen_ms: Some(0),
        };
        let listed = entry(
            &device.label,
            device.online,
            false,
            device.platform.as_deref(),
        );
        assert_eq!(listed.name, "studio");
        assert_eq!(listed.state, "offline");
        assert!(!listed.local);
        assert_eq!(listed.relay[0].platform.as_deref(), Some("darwin"));
    }
}

#[cfg(test)]
mod body_tests {
    use super::*;
    use crate::thread::adapter::BoxFuture;
    use crate::thread::remote::ports::{
        ClientDeviceRow, RemoteClient, RemoteDevice, RemoteFailure, RemoteListing,
        RemoteLocateOutcome, RemoteSessionsPort, RemoteThreadSurface, ServiceStatus,
    };
    use std::sync::Arc;

    struct FakeClient {
        state: String,
        device_id: Option<String>,
    }

    impl RemoteClient for FakeClient {
        fn devices_list(&self) -> BoxFuture<Result<Vec<ClientDeviceRow>, String>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn service_status(&self) -> BoxFuture<Result<ServiceStatus, RemoteFailure>> {
            let status = ServiceStatus {
                state: self.state.clone(),
                device_id: self.device_id.clone(),
            };
            Box::pin(async move { Ok(status) })
        }
    }

    struct FakeSessions {
        here_name: Option<String>,
        roster: Vec<RemoteDevice>,
    }

    impl RemoteSessionsPort for FakeSessions {
        fn this_device_name(&self) -> BoxFuture<Option<String>> {
            let name = self.here_name.clone();
            Box::pin(async move { name })
        }
        fn devices(&self) -> BoxFuture<Result<Vec<RemoteDevice>, String>> {
            let roster = self.roster.clone();
            Box::pin(async move { Ok(roster) })
        }
        fn sessions(
            &self,
            _device: Option<String>,
        ) -> BoxFuture<Result<Vec<crate::thread::remote::ports::RemoteSessionRow>, String>>
        {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn listing(&self, _device: Option<String>) -> BoxFuture<Result<RemoteListing, String>> {
            Box::pin(async { Ok(RemoteListing::default()) })
        }
        fn locate(&self, _device: String, _engine_id: String) -> BoxFuture<RemoteLocateOutcome> {
            Box::pin(async {
                RemoteLocateOutcome::Refused {
                    reason: "unsupported".to_owned(),
                }
            })
        }
    }

    fn surface(
        state: &str,
        device_id: Option<&str>,
        here_name: Option<&str>,
        roster: Vec<RemoteDevice>,
    ) -> RemoteThreadSurface {
        RemoteThreadSurface::new(
            Arc::new(FakeSessions {
                here_name: here_name.map(str::to_owned),
                roster,
            }),
            Arc::new(FakeClient {
                state: state.to_owned(),
                device_id: device_id.map(str::to_owned),
            }),
            None,
        )
    }

    fn device(id: &str, label: &str, online: bool) -> RemoteDevice {
        RemoteDevice {
            device: id.to_owned(),
            label: label.to_owned(),
            online,
            platform: None,
            kind: None,
            last_seen_ms: Some(0),
        }
    }

    #[test]
    fn omo_devices_lists_this_device_first_by_name_without_ids() {
        let surface = surface(
            "connected",
            Some("dev-here"),
            Some("this mac"),
            vec![
                device("dev-here", "this mac", true),
                device("dev-studio", "studio", false),
            ],
        );
        let answer = futures::executor::block_on(omo_devices(Some(&surface)));
        assert_eq!(answer.kind, "ok");
        assert_eq!(answer.transport, "relay");
        assert_eq!(answer.devices.len(), 2);
        assert_eq!(answer.devices[0].name, "this mac");
        assert!(answer.devices[0].local);
        assert_eq!(answer.devices[1].name, "studio");
        assert_eq!(answer.devices[1].state, "offline");
        assert!(answer.relay_error.is_none());
        let text = serde_json::to_string(&answer).expect("serialize");
        assert!(!text.contains("dev-here"), "no device id leaks: {text}");
        assert!(!text.contains("dev-studio"), "no device id leaks: {text}");
    }

    #[test]
    fn omo_devices_without_a_here_id_never_duplicates_this_device() {
        let surface = surface(
            "connected",
            None,
            Some("this mac"),
            vec![
                device("dev-here", "this mac", true),
                device("dev-studio", "studio", true),
            ],
        );
        let answer = futures::executor::block_on(omo_devices(Some(&surface)));
        assert_eq!(
            answer.devices.len(),
            2,
            "local entry once, studio once: {:?}",
            answer.devices
        );
        assert_eq!(answer.devices[0].name, "this mac");
        assert!(answer.devices[0].local);
        assert_eq!(answer.devices[1].name, "studio");
    }

    #[test]
    fn omo_devices_without_a_here_id_keeps_both_devices_when_a_label_is_shared() {
        // Two roster entries share this device's name and no id says which is ours: neither may be dropped as
        // "this device"; the local entry stands alone and both named devices stay listed.
        let surface = surface(
            "connected",
            None,
            Some("this mac"),
            vec![
                device("dev-a", "this mac", true),
                device("dev-b", "this mac", false),
                device("dev-studio", "studio", true),
            ],
        );
        let answer = futures::executor::block_on(omo_devices(Some(&surface)));
        assert_eq!(answer.devices.len(), 4, "{:?}", answer.devices);
        assert!(answer.devices[0].local);
        assert_eq!(answer.devices[0].name, "this mac");
        assert_eq!(answer.devices[1].name, "this mac");
        assert_eq!(answer.devices[2].name, "this mac");
        assert_eq!(answer.devices[3].name, "studio");
        assert!(!answer.devices[1].local && !answer.devices[2].local);
    }

    #[test]
    fn omo_devices_on_an_unpaid_plan_lists_only_this_device_with_the_reason() {
        let surface = surface("plan_required", None, None, Vec::new());
        let answer = futures::executor::block_on(omo_devices(Some(&surface)));
        assert_eq!(answer.devices.len(), 1);
        assert_eq!(answer.devices[0].name, "local");
        assert_eq!(
            answer.relay_error.as_deref(),
            Some("relay_requires_paid_plan")
        );
    }
}
