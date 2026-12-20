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
use std::path::PathBuf;
use std::sync::Arc;

/// The host's own drain; calling it again while draining only rescans.
pub type DrainCallback = Arc<dyn Fn() + Send + Sync>;
/// Whether this host is already draining.
pub type DrainingCallback = Arc<dyn Fn() -> bool + Send + Sync>;
/// The host's own log line.
pub type HostLogCallback = Arc<dyn Fn(String) + Send + Sync>;

pub struct HostDrainChannelHooks {
    pub drain: DrainCallback,
    pub draining: DrainingCallback,
    pub log: HostLogCallback,
}

/// The armed drain channels of one socket host: the watcher must stay alive with the host, and an admitted handoff
/// starts its drain through the callback it hands out.
pub struct HostDrainChannels {
    drain_for_admitted_handoff: DrainCallback,
    _watch: Option<crate::host_stop_intent::DrainRequestWatch>,
}

impl HostDrainChannels {
    /// Starts the drain of a handoff this host admitted.
    pub fn drain_for_admitted_handoff(&self) {
        (self.drain_for_admitted_handoff)();
    }

    /// The same callback, for the admission hooks a host installs before it serves.
    pub fn admitted_drain(&self) -> DrainCallback {
        self.drain_for_admitted_handoff.clone()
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
            generation.child_drain_request_file.clone(),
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
    let _ = (&hooks.draining, &hooks.log, &relays);
    let drain_for_handoff = hooks.drain.clone();
    let log = hooks.log.clone();
    let drain_request_file = generation.map(|generation| generation.drain_request_file);
    HostDrainChannels {
        drain_for_admitted_handoff: Arc::new(move || {
            let Some(file) = &drain_request_file else {
                (drain_for_handoff)();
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
                (drain_for_handoff)();
            }
        }),
        _watch: watch,
    }
}
