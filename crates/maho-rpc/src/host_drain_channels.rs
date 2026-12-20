//! How a drain request reaches a socket host, and which requests it honours (senpi `host-drain-channels.ts`,
//! senpi#7044).
//!
//! - The supervisor's RELAY (`host-drain-request.json`, `host_stop_intent`) is honoured: the supervisor decided the
//!   drain (`host stop --drain`, a lost public entry, a handoff this host admitted). It lies in this generation's
//!   directory, or in the supervisor's own private directory when that one could not take it.
//! - SIGUSR1 is only that relay's immediate wake. One that no relayed request backs is ignored and logged: it used to
//!   BE the drain request, which let any process of the same user drain this host for a handoff it had refused.
//! - An ADMITTED handoff (`drain_for_handoff`, `host_handoff_admission`) goes through the supervisor too: the host
//!   writes its own generation's drain request, so the supervisor stops admitting before its host leaves, in the order
//!   a drain always had. A host with no supervisor drains itself.
//!
//! The drain request FILE carries no admission: any process of the same user can write one, and `host stop --drain`
//! does. So no successor starts from a drain this host did not admit. Every drain first marks the endpoint's owner
//! record as retiring (`retire_endpoint`), while this generation still owns the public name: from a drain no grant
//! backs, no successor adopts that name, and from an admitted one only a successor running the admitted engine, until
//! the grant expires. The grant is the one this host validated itself, in this process; nothing read from a file
//! stands for it. A generation whose name a successor already took (the ordinary handoff, which adopts before it asks
//! the drain) leaves the record alone.
use crate::host_endpoint_owner::{EndpointAdmission, EndpointEngine, EndpointRetirement};
use crate::host_handoff_admission::AdmittedDrain;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// The host's own drain; calling it again while draining only rescans.
pub type DrainCallback = Arc<dyn Fn() + Send + Sync>;
/// Starts the drain of a handoff this host admitted.
pub type AdmittedDrainCallback = Arc<dyn Fn(AdmittedDrain) + Send + Sync>;
/// Whether this host is already draining.
pub type DrainingCallback = Arc<dyn Fn() -> bool + Send + Sync>;
/// The host's own log line.
pub type HostLogCallback = Arc<dyn Fn(String) + Send + Sync>;
/// The public name this host serves and its own generation: the owner record it may mark.
pub type EndpointCallback = Arc<dyn Fn() -> (String, String) + Send + Sync>;

pub struct HostDrainChannelHooks {
    pub drain: DrainCallback,
    pub draining: DrainingCallback,
    pub log: HostLogCallback,
    pub endpoint: EndpointCallback,
}

/// The armed drain channels of one socket host: the watcher must stay alive with the host, and an admitted handoff
/// starts its drain through the callback it hands out.
pub struct HostDrainChannels {
    drain_for_admitted_handoff: AdmittedDrainCallback,
    retire_endpoint: DrainCallback,
    _watch: Option<crate::host_stop_intent::DrainRequestWatch>,
}

impl HostDrainChannels {
    /// Starts the drain of a handoff this host admitted.
    pub fn drain_for_admitted_handoff(&self, admitted: AdmittedDrain) {
        (self.drain_for_admitted_handoff)(admitted);
    }

    /// The same callback, for the admission hooks a host installs before it serves.
    pub fn admitted_drain(&self) -> AdmittedDrainCallback {
        self.drain_for_admitted_handoff.clone()
    }

    /// Run as every drain begins: marks what may start from it, unless an admitted drain already did.
    pub fn retire_endpoint(&self) {
        (self.retire_endpoint)();
    }
}

pub fn arm_host_drain_channels(hooks: HostDrainChannelHooks) -> HostDrainChannels {
    let generation = crate::host_stop_intent::host_child_generation(&std::env::vars().collect());
    let watch_file = generation
        .as_ref()
        .map(|generation| generation.child_drain_request_file.clone());
    let supervisor_dir = crate::host_internal_transport::host_watchdog_binding()
        .and_then(|binding| binding.scratch_dir);
    let relays: Vec<PathBuf> = match &generation {
        None => Vec::new(),
        Some(generation) => [
            Some(generation.child_drain_request_file.clone()),
            supervisor_dir
                .as_deref()
                .map(crate::host_stop_intent::supervisor_drain_relay_file),
        ]
        .into_iter()
        .flatten()
        .collect(),
    };
    let watch = watch_file.map(|file| {
        let drain = hooks.drain.clone();
        crate::host_stop_intent::watch_drain_request(
            file,
            move |_request| {
                (drain)();
            },
            None,
        )
    });
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut user1) = signal(SignalKind::user_defined1()) {
            let drain = hooks.drain.clone();
            let draining = hooks.draining.clone();
            let log = hooks.log.clone();
            tokio::spawn(async move {
                while user1.recv().await.is_some() {
                    if draining() {
                        (drain)();
                        continue;
                    }
                    let relayed = relays
                        .iter()
                        .any(|file| crate::host_stop_intent::read_drain_request(file).is_some());
                    if relayed {
                        (drain)();
                    } else {
                        log("ignored SIGUSR1: no drain request backs it (a handoff is admitted, not signalled); still serving".to_owned());
                    }
                }
            });
        }
    }
    #[cfg(not(unix))]
    let _ = (&hooks.draining, &relays);
    let retired: Arc<Mutex<Option<&'static str>>> = Arc::new(Mutex::new(None));
    let retire: Arc<dyn Fn(&'static str, EndpointRetirement) + Send + Sync> = {
        let endpoint = hooks.endpoint.clone();
        let log = hooks.log.clone();
        let retired = retired.clone();
        Arc::new(move |kind: &'static str, retiring: EndpointRetirement| {
            let (socket, instance_id) = endpoint();
            let admission = retiring
                .admission
                .as_ref()
                .map(|admission| admission.id.clone());
            let Some(paths) = endpoint_daemon_paths() else {
                return;
            };
            match crate::host_endpoint_owner::retire_endpoint(&paths, &instance_id, retiring) {
                Ok(true) => {
                    *retired
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(kind);
                    log(match admission {
                        Some(id) => format!(
                            "retiring for admission {id}: only its admitted successor may take {socket}"
                        ),
                        None => format!(
                            "retiring with no admission: no successor may start from this drain; {socket} stays this generation's until it exits"
                        ),
                    });
                }
                Ok(false) => {}
                Err(cause) => {
                    log(format!("could not mark the endpoint as retiring: {cause}"));
                }
            }
        })
    };
    let start_drain: DrainCallback = {
        let drain = hooks.drain.clone();
        let log = hooks.log.clone();
        let drain_request_file = generation.map(|generation| generation.drain_request_file);
        Arc::new(move || {
            let Some(file) = &drain_request_file else {
                (drain)();
                return;
            };
            if let Err(error) = crate::host_stop_intent::write_drain_request(
                file,
                &crate::host_stop_intent::HostStopSender {
                    pid: std::process::id(),
                    kind: "handoff".into(),
                    generation: None,
                },
                "admitted_handoff",
            ) {
                log(format!(
                    "could not ask the supervisor to drain ({error}); draining this host alone"
                ));
                (drain)();
            }
        })
    };
    let drain_for_admitted_handoff: AdmittedDrainCallback = {
        let retire = retire.clone();
        Arc::new(move |admitted: AdmittedDrain| {
            let retirement = EndpointRetirement {
                admission: Some(EndpointAdmission {
                    id: admitted.id,
                    until: admitted.expires_at,
                    engine: admitted.engine.as_ref().map(EndpointEngine::of),
                }),
            };
            // Marked before the supervisor hears of the drain, so the relay that follows finds it admitted.
            retire("admitted", retirement);
            (start_drain)();
        })
    };
    let retire_endpoint: DrainCallback = {
        let retired = retired.clone();
        Arc::new(move || {
            if retired
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
            {
                return;
            }
            retire("unadmitted", EndpointRetirement::default());
        })
    };
    HostDrainChannels {
        drain_for_admitted_handoff,
        retire_endpoint,
        _watch: watch,
    }
}

/// The endpoint daemon directory a supervised host child was told at spawn; a host started bare has none.
fn endpoint_daemon_paths() -> Option<crate::host_daemon_paths::HostDaemonPaths> {
    let env: std::collections::HashMap<String, String> = std::env::vars().collect();
    let daemon_dir = env
        .get(crate::host_daemon_paths::HOST_DAEMON_DIR_ENV)
        .filter(|value| !value.is_empty())?;
    Some(crate::host_daemon_paths::host_daemon_directory_paths(
        std::path::Path::new(daemon_dir),
    ))
}
