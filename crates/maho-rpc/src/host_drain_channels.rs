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
    drain_held_file: Option<PathBuf>,
    log: HostLogCallback,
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

    /// Run once the drain holds the open sessions: tells whoever asked for it (`drainHost`,
    /// senpi#9528/#9537) that a cut from here on is a planned cut.
    pub fn report_held(&self) {
        let Some(file) = &self.drain_held_file else {
            return;
        };
        if let Err(error) = crate::host_stop_intent::write_drain_held(file, std::process::id()) {
            (self.log)(format!("could not report the drain's holds: {error}"));
        }
    }

    /// Run as every drain begins: marks what may start from it, unless an admitted drain already did.
    pub fn retire_endpoint(&self) {
        (self.retire_endpoint)();
    }
}

pub fn arm_host_drain_channels(hooks: HostDrainChannelHooks) -> HostDrainChannels {
    let generation =
        crate::host_stop_intent::host_child_generation(&maho_support::env_vars().collect());
    let watch_file = generation
        .as_ref()
        .map(|generation| generation.child_drain_request_file.clone());
    let drain_held_file = generation
        .as_ref()
        .map(|generation| generation.drain_held_file.clone());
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
        drain_held_file,
        log: hooks.log,
        _watch: watch,
    }
}

/// The endpoint daemon directory a supervised host child was told at spawn; a host started bare has none.
fn endpoint_daemon_paths() -> Option<crate::host_daemon_paths::HostDaemonPaths> {
    let env: std::collections::HashMap<String, String> = maho_support::env_vars().collect();
    let daemon_dir = env
        .get(crate::host_daemon_paths::HOST_DAEMON_DIR_ENV)
        .filter(|value| !value.is_empty())?;
    Some(crate::host_daemon_paths::host_daemon_directory_paths(
        std::path::Path::new(daemon_dir),
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::host_daemon_paths::{HostDaemonPaths, HostGenerationPaths};
    use maho_core::engine_build_identity::engine_identity_of;
    use std::time::Duration;
    use tokio::sync::mpsc::UnboundedReceiver;

    const SUPERVISED_ENV: &str = "MAHO_RPC_DRAIN_CHANNELS_CHILD";

    #[derive(Debug, PartialEq, Eq)]
    enum Heard {
        Drained,
        Logged,
    }

    /// Runs `test` alone in a child process that is told, like a supervised host, its daemon directory and generation.
    /// The channels read that environment, and the signal a test sends itself reaches no other test.
    async fn run_supervised(test: &str) {
        let daemon = tempfile::tempdir().expect("tempdir");
        let child = tokio::process::Command::new(std::env::current_exe().expect("current exe"))
            .args([
                "--exact",
                &format!("host_drain_channels::tests::{test}"),
                "--test-threads=1",
            ])
            .env(SUPERVISED_ENV, daemon.path())
            .env(crate::host_daemon_paths::HOST_DAEMON_DIR_ENV, daemon.path())
            .env(crate::protocol_identity::HOST_INSTANCE_ID_ENV, "g1")
            .kill_on_drop(true)
            .output();
        let output = tokio::time::timeout(Duration::from_secs(60), child)
            .await
            .expect("the supervised run ends")
            .expect("child output");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{stdout}");
        assert!(stdout.contains("1 passed"), "{stdout}");
    }

    /// senpi#9528/#9537: reporting the holds writes this generation's `drain-held.json`.
    #[tokio::test]
    async fn reporting_held_writes_this_generations_drain_held_marker() {
        let Some((_paths, generation)) = supervised() else {
            run_supervised("reporting_held_writes_this_generations_drain_held_marker").await;
            return;
        };
        let (channels, _heard) = armed();
        channels.report_held();
        let text = std::fs::read_to_string(&generation.drain_held_file)
            .expect("drain-held marker is written");
        let value: serde_json::Value = serde_json::from_str(&text).expect("marker json");
        assert_eq!(value["pid"], std::process::id());
    }

    /// The daemon directory of a supervised run, or `None` in the process that starts one.
    fn supervised() -> Option<(HostDaemonPaths, HostGenerationPaths)> {
        let daemon = std::env::var_os(SUPERVISED_ENV)?;
        let paths =
            crate::host_daemon_paths::host_daemon_directory_paths(std::path::Path::new(&daemon));
        let generation = crate::host_daemon_paths::generation_paths(&paths, "g1");
        crate::host_daemon_paths::create_generation_directory(&generation).expect("generation dir");
        Some((paths, generation))
    }

    fn armed() -> (HostDrainChannels, UnboundedReceiver<Heard>) {
        let (heard_tx, heard) = tokio::sync::mpsc::unbounded_channel();
        let log_tx = heard_tx.clone();
        let channels = arm_host_drain_channels(HostDrainChannelHooks {
            drain: Arc::new(move || {
                let _ = heard_tx.send(Heard::Drained);
            }),
            draining: Arc::new(|| false),
            log: Arc::new(move |_| {
                let _ = log_tx.send(Heard::Logged);
            }),
            endpoint: Arc::new(|| ("/public.sock".to_owned(), "g1".to_owned())),
        });
        (channels, heard)
    }

    async fn next(heard: &mut UnboundedReceiver<Heard>) -> Heard {
        tokio::time::timeout(Duration::from_secs(30), heard.recv())
            .await
            .expect("the host reacts")
            .expect("the channels are armed")
    }

    // senpi#7044: any process of this user can send SIGUSR1, so it drains nothing unless the supervisor asked.
    #[tokio::test]
    async fn a_bare_sigusr1_is_ignored_and_the_supervisors_relay_drains() {
        let Some((_paths, generation)) = supervised() else {
            run_supervised("a_bare_sigusr1_is_ignored_and_the_supervisors_relay_drains").await;
            return;
        };
        let (_channels, mut heard) = armed();
        rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::USR1)
            .unwrap();
        assert_eq!(next(&mut heard).await, Heard::Logged);

        crate::host_stop_intent::write_drain_request(
            &generation.child_drain_request_file,
            &crate::host_stop_intent::HostStopSender {
                pid: std::process::id(),
                kind: "supervisor".into(),
                generation: None,
            },
            "supervisor_drain",
        )
        .unwrap();
        assert_eq!(next(&mut heard).await, Heard::Drained);
    }

    // senpi#7044: an admitted handoff asks the supervisor instead of draining this host behind its back, and only the
    // admitted engine may start from it, whatever drain begins afterwards.
    #[tokio::test]
    async fn an_admitted_drain_goes_through_the_supervisor_and_licenses_only_its_engine() {
        let Some((paths, generation)) = supervised() else {
            run_supervised(
                "an_admitted_drain_goes_through_the_supervisor_and_licenses_only_its_engine",
            )
            .await;
            return;
        };
        let admitted = engine_identity_of("2026.12.21", [2026.0, 12.0, 21.0, 0.0, 0.0]);
        let other = engine_identity_of("2026.12.22", [2026.0, 12.0, 22.0, 0.0, 0.0]);
        crate::host_endpoint_owner::claim_endpoint(&paths, "g1").unwrap();
        let (channels, mut heard) = armed();
        channels.drain_for_admitted_handoff(AdmittedDrain {
            id: "grant".into(),
            expires_at: 100,
            engine: Some(admitted.clone()),
        });
        channels.retire_endpoint();

        assert_eq!(
            crate::host_stop_intent::read_drain_request(&generation.drain_request_file)
                .expect("the supervisor is asked")
                .reason,
            "admitted_handoff"
        );
        let refusal =
            |engine| crate::host_endpoint_owner::retirement_refusal(&paths, engine, 50).unwrap();
        assert_eq!(refusal(&admitted), None);
        assert!(refusal(&other).is_some());
        while let Ok(event) = heard.try_recv() {
            assert_eq!(event, Heard::Logged, "this host did not drain itself");
        }
    }

    #[tokio::test]
    async fn a_drain_no_grant_backs_licenses_no_successor() {
        let Some((paths, _generation)) = supervised() else {
            run_supervised("a_drain_no_grant_backs_licenses_no_successor").await;
            return;
        };
        let engine = engine_identity_of("2026.12.21", [2026.0, 12.0, 21.0, 0.0, 0.0]);
        crate::host_endpoint_owner::claim_endpoint(&paths, "g1").unwrap();
        let (channels, _heard) = armed();
        channels.retire_endpoint();
        assert!(
            crate::host_endpoint_owner::retirement_refusal(&paths, &engine, 0)
                .unwrap()
                .is_some()
        );
    }
}
