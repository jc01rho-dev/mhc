//! `mhc remote daemon` (mhc-relayd in the foreground) and `mhc remote bootstrap` (this device's key,
//! `relayd.json`, and the always-on units, port of `remote-bootstrap.ts` without the closed service's
//! download).

use std::sync::Arc;

use device_service_core::cold_wake::installed_unit::read_installed_session_host_unit;
use device_service_core::cold_wake::{
    ColdWakeHost, ColdWakeOutcome, ManagedUnit, ServicePlatform, SessionHostLaunch,
    UnitLaunchOptions, install_unit, served_omo_home, unit_path,
};
use mhc_relayd::config::CONFIG_FILE;
use mhc_relayd::daemon::service_answers;
use mhc_relayd::identity::IDENTITY_FILE;
use mhc_relayd::{DeviceIdentity, Relayd, RelaydConfig, RelaydOptions};
use serde_json::{Value, json};

use crate::context::RemoteContext;
use crate::exit::RemoteExit;
use crate::rpc_host::RpcSessionHost;

async fn wait_for_stop() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

pub async fn run_daemon(ctx: &RemoteContext) -> i32 {
    if service_answers(&ctx.state_dir) {
        ctx.err(&format!(
            "mhc remote daemon: a device service already answers on {}; mhc uses it.",
            ctx.state_dir.display()
        ));
        return RemoteExit::Unavailable.code();
    }
    let config = match RelaydConfig::load(&ctx.state_dir) {
        Ok(config) => config,
        Err(error) => {
            ctx.err(&format!("mhc remote daemon: {error}"));
            return RemoteExit::Failed.code();
        }
    };
    let identity = match DeviceIdentity::load_or_create(&ctx.state_dir, config.name.as_deref()) {
        Ok(identity) => identity,
        Err(error) => {
            ctx.err(&format!("mhc remote daemon: {}", error.reason));
            return RemoteExit::Failed.code();
        }
    };
    let relayd = match Relayd::start(RelaydOptions {
        state_dir: ctx.state_dir.clone(),
        config,
        identity: identity.clone(),
        host: Arc::new(RpcSessionHost::new(ctx.agent_dir.clone())),
        service_version: ctx.version.clone(),
    })
    .await
    {
        Ok(relayd) => relayd,
        Err(error) => {
            ctx.err(&format!("mhc remote daemon: {error}"));
            return RemoteExit::Unavailable.code();
        }
    };
    let agent_dir = ctx.agent_dir.to_string_lossy().into_owned();
    if let Err(error) = relayd.state().update_settings(|settings| {
        settings.endpoints.insert(agent_dir.clone());
    }) {
        ctx.err(&format!(
            "mhc remote daemon: could not register {agent_dir}: {error}"
        ));
    }
    ctx.out(&format!(
        "mhc-relayd {}: serving {} as {} ({})",
        ctx.version,
        ctx.state_dir.display(),
        identity.name(),
        identity.id()
    ));
    if let Some(address) = relayd.peer_address() {
        ctx.out(&format!("peer link listening on {address}"));
    }
    wait_for_stop().await;
    relayd.shutdown().await;
    RemoteExit::Ok.code()
}

fn outcome_json(outcome: &ColdWakeOutcome) -> Value {
    match outcome {
        ColdWakeOutcome::Installed { unit_changed } => {
            json!({ "kind": "installed", "unit_changed": unit_changed })
        }
        ColdWakeOutcome::Removed => json!({ "kind": "removed" }),
        ColdWakeOutcome::Unsupported => json!({ "kind": "unsupported" }),
        ColdWakeOutcome::OtherHome { unit, omo_home } => {
            json!({ "kind": "other_home", "unit": unit, "omo_home": omo_home })
        }
        ColdWakeOutcome::Failed { step, detail } => {
            json!({ "kind": "failed", "step": step, "detail": detail })
        }
    }
}

fn outcome_line(name: &str, outcome: &ColdWakeOutcome) -> String {
    match outcome {
        ColdWakeOutcome::Installed { unit_changed: true } => {
            format!("{name}: installed and started.")
        }
        ColdWakeOutcome::Installed {
            unit_changed: false,
        } => format!("{name}: already installed; started."),
        ColdWakeOutcome::Removed => format!("{name}: removed."),
        ColdWakeOutcome::Unsupported => format!("{name}: not supported on this platform."),
        ColdWakeOutcome::OtherHome { unit, omo_home } => {
            format!("{name}: left alone; {unit} belongs to the omo home {omo_home}.")
        }
        ColdWakeOutcome::Failed { step, detail } => format!("{name}: failed at {step}: {detail}"),
    }
}

/// The launch both bootstrap units get: this agent dir, the PATH an installed session host unit
/// already names, and the omo home only when that agent dir lies in it (omo#12978: a unit for the
/// default agent dir must never name another home).
fn bootstrap_options(
    ctx: &RemoteContext,
    host: &ColdWakeHost,
    mhc_bin: &str,
    installed_path: Option<String>,
    env_get: &dyn Fn(&str) -> Option<String>,
) -> UnitLaunchOptions {
    UnitLaunchOptions {
        mhc_bin: mhc_bin.to_owned(),
        agent_dir: ctx.agent_dir.to_string_lossy().into_owned(),
        path: installed_path.or_else(|| env_get("PATH")),
        omo_home: served_omo_home(&ctx.agent_dir, env_get, &host.home),
        ..UnitLaunchOptions::default()
    }
}

/// Sets this device up: its key, `relayd.json`, and (where a user service manager exists) the
/// always-on `mhc-relayd` and session host units, then registers this agent dir with the service
/// when it already answers. An installed unit's PATH is carried over (omo#14191).
pub async fn run_bootstrap(ctx: &RemoteContext, json_output: bool) -> i32 {
    if !ctx.state_dir.join(IDENTITY_FILE).exists() && service_answers(&ctx.state_dir) {
        let registered = match ctx.connect().await {
            Ok(client) => {
                let registered = client.register_endpoint(&ctx.agent_dir).await.is_ok();
                client.close().await;
                registered
            }
            Err(_) => false,
        };
        ctx.out(
            "Another device service (omo's) runs on this device: mhc uses it and installs nothing.",
        );
        return if registered {
            RemoteExit::Ok.code()
        } else {
            RemoteExit::Unavailable.code()
        };
    }
    let config = match RelaydConfig::load(&ctx.state_dir) {
        Ok(config) => config,
        Err(error) => {
            ctx.err(&format!("mhc remote bootstrap: {error}"));
            return RemoteExit::Failed.code();
        }
    };
    let identity = match DeviceIdentity::load_or_create(&ctx.state_dir, config.name.as_deref()) {
        Ok(identity) => identity,
        Err(error) => {
            ctx.err(&format!("mhc remote bootstrap: {}", error.reason));
            return RemoteExit::Failed.code();
        }
    };
    if !ctx.state_dir.join(CONFIG_FILE).exists()
        && let Err(error) = config.save(&ctx.state_dir)
    {
        ctx.err(&format!("mhc remote bootstrap: {error}"));
        return RemoteExit::Failed.code();
    }
    let mut units = serde_json::Map::new();
    let mut lines = vec![
        format!("This device: {} ({})", identity.name(), identity.id()),
        format!("Public key: {}", identity.public_key()),
        format!("Account: {}", config.account),
    ];
    let mut failed = false;
    match (&ctx.cold_wake, &ctx.mhc_bin) {
        (Some(host), Some(mhc_bin)) => {
            let darwin = host.platform == ServicePlatform::Darwin;
            let installed_path = std::fs::read_to_string(unit_path(host, ManagedUnit::SessionHost))
                .ok()
                .and_then(|text| read_installed_session_host_unit(&text, darwin))
                .and_then(|unit| unit.env.get("PATH").cloned());
            let options = bootstrap_options(ctx, host, mhc_bin, installed_path, &|key| {
                std::env::var(key).ok()
            });
            for (unit, name, launch) in [
                (
                    ManagedUnit::DeviceService,
                    "device service",
                    SessionHostLaunch::device_service(&options),
                ),
                (
                    ManagedUnit::SessionHost,
                    "session host",
                    SessionHostLaunch::session_host(&options),
                ),
            ] {
                let outcome = match launch {
                    Ok(launch) => install_unit(host, unit, &launch),
                    Err(error) => ColdWakeOutcome::Failed {
                        step: "unit_launch".into(),
                        detail: error.to_string(),
                    },
                };
                failed |= outcome.is_failure();
                lines.push(outcome_line(name, &outcome));
                units.insert(name.replace(' ', "_"), outcome_json(&outcome));
            }
        }
        _ => {
            lines.push("This platform has no user service manager mhc installs into; run `mhc remote daemon` yourself.".into());
        }
    }
    let registered = match ctx.connect().await {
        Ok(client) => {
            let registered = client.register_endpoint(&ctx.agent_dir).await.is_ok();
            client.close().await;
            registered
        }
        Err(_) => false,
    };
    lines.push(if registered {
        format!(
            "Registered {} with the device service.",
            ctx.agent_dir.display()
        )
    } else {
        "The device service does not answer yet; it registers this agent dir when it starts.".into()
    });
    if json_output {
        ctx.out(
            &json!({
                "device": { "id": identity.id(), "name": identity.name(), "public_key": identity.public_key() },
                "account": config.account,
                "units": units,
                "registered": registered,
            })
            .to_string(),
        );
    } else {
        for line in &lines {
            ctx.out(line);
        }
    }
    if failed {
        RemoteExit::Failed.code()
    } else {
        RemoteExit::Ok.code()
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, PoisonError};
    use std::time::Duration;

    use device_service_core::cold_wake::{CommandOutput, CommandRunner};

    use super::*;

    struct RecordingRunner {
        calls: Mutex<Vec<String>>,
    }

    impl CommandRunner for RecordingRunner {
        fn run(&self, argv: &[&str]) -> CommandOutput {
            self.calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(argv.join(" "));
            CommandOutput {
                exit_code: 0,
                output: String::new(),
            }
        }
    }

    fn host_at(platform: ServicePlatform, home: &Path) -> ColdWakeHost {
        ColdWakeHost {
            platform,
            home: home.to_path_buf(),
            uid: 1000,
            runner: Arc::new(RecordingRunner {
                calls: Mutex::new(Vec::new()),
            }),
            pause: Arc::new(|_| {}),
        }
    }

    fn context_at(
        dir: &Path,
        agent_dir: PathBuf,
        host: ColdWakeHost,
        printed: &Arc<Mutex<Vec<String>>>,
    ) -> RemoteContext {
        let sink = Arc::clone(printed);
        RemoteContext {
            state_dir: dir.join("ds"),
            agent_dir,
            version: "1.0.0".into(),
            mhc_bin: Some("/opt/mhc/bin/mhc".into()),
            output: Arc::new(move |line: &str| {
                sink.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(line.to_owned());
            }),
            error: Arc::new(|_: &str| {}),
            now: Arc::new(|| 0),
            cold_wake: Some(host),
            request_timeout: Duration::from_millis(1),
        }
    }

    fn printed_lines(printed: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
        printed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn bundled_launch() -> SessionHostLaunch {
        SessionHostLaunch::session_host(&UnitLaunchOptions {
            mhc_bin: "/opt/mhc/bin/mhc".into(),
            agent_dir: format!("{BUNDLED}/agent"),
            omo_home: Some(BUNDLED.into()),
            ..UnitLaunchOptions::default()
        })
        .expect("bundled launch")
    }

    const BUNDLED: &str = "/srv/bundled";

    #[test]
    fn another_homes_unit_is_reported_with_its_home() {
        let outcome = ColdWakeOutcome::OtherHome {
            unit: "/home/me/.config/systemd/user/mhc-session-host.service".into(),
            omo_home: BUNDLED.into(),
        };
        assert_eq!(
            outcome_json(&outcome),
            json!({
                "kind": "other_home",
                "unit": "/home/me/.config/systemd/user/mhc-session-host.service",
                "omo_home": BUNDLED,
            })
        );
        assert_eq!(
            outcome_line("session host", &outcome),
            "session host: left alone; /home/me/.config/systemd/user/mhc-session-host.service belongs to the omo home /srv/bundled."
        );
    }

    #[test]
    fn bootstrap_names_the_omo_home_only_when_the_agent_dir_lies_in_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        let home = dir.path();
        let bundled = home.join("profile-b");
        let bundled_text = bundled.to_string_lossy().into_owned();
        let host = host_at(ServicePlatform::Linux, home);
        let env = |key: &str| match key {
            "OMO_HOME" => Some(bundled_text.clone()),
            "PATH" => Some("/usr/local/bin:/usr/bin".to_owned()),
            _ => None,
        };
        let printed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

        let agent_dir = bundled.join("agent");
        let served = context_at(dir.path(), agent_dir.clone(), host.clone(), &printed);
        let options = bootstrap_options(&served, &host, "/opt/mhc/bin/mhc", None, &env);
        assert_eq!(options.mhc_bin, "/opt/mhc/bin/mhc");
        assert_eq!(options.agent_dir, agent_dir.to_string_lossy().into_owned());
        assert_eq!(options.omo_home.as_deref(), Some(bundled_text.as_str()));
        assert_eq!(options.path.as_deref(), Some("/usr/local/bin:/usr/bin"));

        let elsewhere = context_at(
            dir.path(),
            home.join(".omo").join("agent"),
            host.clone(),
            &printed,
        );
        let options = bootstrap_options(&elsewhere, &host, "/opt/mhc/bin/mhc", None, &env);
        assert_eq!(options.omo_home, None);
        let carried = bootstrap_options(
            &elsewhere,
            &host,
            "/opt/mhc/bin/mhc",
            Some("/opt/bin".into()),
            &env,
        );
        assert_eq!(carried.path.as_deref(), Some("/opt/bin"));
    }

    #[tokio::test]
    async fn bootstrap_leaves_another_homes_session_host_alone() {
        for platform in [ServicePlatform::Linux, ServicePlatform::Darwin] {
            let dir = tempfile::tempdir().expect("temp dir");
            let home = dir.path().join("home");
            std::fs::create_dir_all(&home).expect("home");
            let host = host_at(platform, &home);
            assert!(matches!(
                install_unit(&host, ManagedUnit::SessionHost, &bundled_launch()),
                ColdWakeOutcome::Installed { .. }
            ));
            let session_host = unit_path(&host, ManagedUnit::SessionHost);
            let before = std::fs::read_to_string(&session_host).expect("session host unit");
            let printed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let ctx = context_at(
                dir.path(),
                home.join(".omo").join("agent"),
                host.clone(),
                &printed,
            );
            assert_eq!(run_bootstrap(&ctx, false).await, RemoteExit::Ok.code());
            let lines = printed_lines(&printed);
            assert!(
                lines.contains(&format!(
                    "session host: left alone; {} belongs to the omo home {BUNDLED}.",
                    session_host.to_string_lossy()
                )),
                "{lines:?}"
            );
            assert!(
                lines.contains(&"device service: installed and started.".to_owned()),
                "{lines:?}"
            );
            assert_eq!(
                std::fs::read_to_string(&session_host).expect("session host unit"),
                before
            );
            assert!(unit_path(&host, ManagedUnit::DeviceService).exists());
        }
    }

    #[tokio::test]
    async fn bootstrap_reports_the_refusal_as_json() {
        let dir = tempfile::tempdir().expect("temp dir");
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).expect("home");
        let host = host_at(ServicePlatform::Linux, &home);
        assert!(matches!(
            install_unit(&host, ManagedUnit::SessionHost, &bundled_launch()),
            ColdWakeOutcome::Installed { .. }
        ));
        let session_host = unit_path(&host, ManagedUnit::SessionHost);
        let printed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let ctx = context_at(
            dir.path(),
            home.join(".omo").join("agent"),
            host.clone(),
            &printed,
        );
        assert_eq!(run_bootstrap(&ctx, true).await, RemoteExit::Ok.code());
        let lines = printed_lines(&printed);
        assert_eq!(lines.len(), 1, "{lines:?}");
        let report: Value = serde_json::from_str(&lines[0]).expect("bootstrap json");
        let unit = session_host.to_string_lossy().into_owned();
        assert_eq!(
            report["units"]["session_host"],
            json!({
                "kind": "other_home",
                "unit": unit,
                "omo_home": BUNDLED,
            })
        );
        assert_eq!(report["units"]["device_service"]["kind"], "installed");
    }
}
