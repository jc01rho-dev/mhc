#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use device_service_core::cold_wake::installed_unit::read_installed_session_host_unit;
use device_service_core::cold_wake::session_host_unit::{
    launchd_session_host_plist, systemd_session_host_unit,
};
use device_service_core::cold_wake::{
    ColdWakeHost, ColdWakeOutcome, CommandOutput, CommandRunner, ManagedUnit, ServicePlatform,
    SessionHostLaunch, UnitLaunchOptions, install_unit, own_omo_home, served_omo_home,
    uninstall_unit, unit_path,
};

const BUNDLED: &str = "/srv/bundled";

#[derive(Default)]
struct FakeRunner {
    calls: Mutex<Vec<String>>,
}

impl FakeRunner {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().expect("calls").clone()
    }

    fn clear(&self) {
        self.calls.lock().expect("calls").clear();
    }
}

impl CommandRunner for FakeRunner {
    fn run(&self, argv: &[&str]) -> CommandOutput {
        self.calls.lock().expect("calls").push(argv.join(" "));
        CommandOutput {
            exit_code: 0,
            output: String::new(),
        }
    }
}

fn launch_of(omo_home: Option<&str>, agent_dir: &str) -> SessionHostLaunch {
    SessionHostLaunch::session_host(&UnitLaunchOptions {
        mhc_bin: "/opt/mhc/bin/mhc".into(),
        agent_dir: agent_dir.into(),
        omo_home: omo_home.map(str::to_owned),
        ..UnitLaunchOptions::default()
    })
    .expect("launch")
}

struct World {
    _home: tempfile::TempDir,
    runner: Arc<FakeRunner>,
    host: ColdWakeHost,
    unit: PathBuf,
    users: SessionHostLaunch,
}

fn world(platform: ServicePlatform) -> World {
    let home = tempfile::tempdir().expect("home");
    let runner = Arc::new(FakeRunner::default());
    let runner_for_host: Arc<dyn CommandRunner> = Arc::clone(&runner);
    let host = ColdWakeHost {
        platform,
        home: home.path().to_path_buf(),
        uid: 1000,
        runner: runner_for_host,
        pause: Arc::new(|_| {}),
    };
    let unit = unit_path(&host, ManagedUnit::SessionHost);
    let agent_dir = home.path().join(".omo").join("agent");
    let users = launch_of(None, &agent_dir.to_string_lossy());
    World {
        _home: home,
        runner,
        host,
        unit,
        users,
    }
}

#[test]
fn another_homes_unit_is_left_alone_on_install_and_uninstall() {
    for platform in [ServicePlatform::Linux, ServicePlatform::Darwin] {
        for first in ["users", "bundled"] {
            let w = world(platform);
            let users_home = w.host.home.join(".omo");
            let bundled_launch = launch_of(Some(BUNDLED), &format!("{BUNDLED}/agent"));
            let (owner, other, owner_home) = if first == "users" {
                (w.users.clone(), bundled_launch, users_home)
            } else {
                (bundled_launch, w.users.clone(), PathBuf::from(BUNDLED))
            };
            let installed = install_unit(&w.host, ManagedUnit::SessionHost, &owner);
            assert!(
                matches!(installed, ColdWakeOutcome::Installed { .. }),
                "{installed:?}"
            );
            let text = std::fs::read_to_string(&w.unit).expect("unit");
            w.runner.clear();
            let expected = ColdWakeOutcome::OtherHome {
                unit: w.unit.to_string_lossy().into_owned(),
                omo_home: owner_home.to_string_lossy().into_owned(),
            };
            assert_eq!(
                install_unit(&w.host, ManagedUnit::SessionHost, &other),
                expected
            );
            assert_eq!(
                uninstall_unit(&w.host, ManagedUnit::SessionHost, &other),
                expected
            );
            assert_eq!(std::fs::read_to_string(&w.unit).expect("unit"), text);
            assert!(w.runner.calls().is_empty());
            assert_eq!(
                uninstall_unit(&w.host, ManagedUnit::SessionHost, &owner),
                ColdWakeOutcome::Removed
            );
            assert!(!w.unit.exists());
        }
    }
}

#[test]
fn an_older_unit_without_a_home_belongs_to_the_home_its_agent_dir_lies_in() {
    for platform in [ServicePlatform::Linux, ServicePlatform::Darwin] {
        let w = world(platform);
        install_unit(
            &w.host,
            ManagedUnit::SessionHost,
            &launch_of(None, &format!("{BUNDLED}/agent")),
        );
        let bundled = launch_of(Some(BUNDLED), &format!("{BUNDLED}/agent"));
        assert!(matches!(
            install_unit(&w.host, ManagedUnit::SessionHost, &bundled),
            ColdWakeOutcome::Installed { .. }
        ));
        assert!(
            std::fs::read_to_string(&w.unit)
                .expect("unit")
                .contains(BUNDLED)
        );

        let second = world(platform);
        install_unit(
            &second.host,
            ManagedUnit::SessionHost,
            &launch_of(None, "/srv/profile-b/agent"),
        );
        assert!(matches!(
            install_unit(&second.host, ManagedUnit::SessionHost, &bundled),
            ColdWakeOutcome::OtherHome { .. }
        ));
        assert!(matches!(
            install_unit(&second.host, ManagedUnit::SessionHost, &second.users),
            ColdWakeOutcome::Installed { .. }
        ));
        assert!(matches!(
            install_unit(&w.host, ManagedUnit::SessionHost, &w.users),
            ColdWakeOutcome::OtherHome { .. }
        ));
    }
}

#[test]
fn a_homes_own_unit_stays_its_own_when_its_agent_dir_moves() {
    for platform in [ServicePlatform::Linux, ServicePlatform::Darwin] {
        for omo_home in [None, Some(BUNDLED)] {
            let w = world(platform);
            install_unit(
                &w.host,
                ManagedUnit::SessionHost,
                &launch_of(omo_home, "/srv/one/agent"),
            );
            let moved = launch_of(omo_home, "/srv/two/agent");
            assert!(matches!(
                install_unit(&w.host, ManagedUnit::SessionHost, &moved),
                ColdWakeOutcome::Installed { .. }
            ));
            assert!(
                std::fs::read_to_string(&w.unit)
                    .expect("unit")
                    .contains("/srv/two/agent")
            );
            assert_eq!(
                uninstall_unit(&w.host, ManagedUnit::SessionHost, &moved),
                ColdWakeOutcome::Removed
            );
        }
    }
}

#[test]
fn a_non_default_omo_home_is_named_in_the_unit() {
    let launch = launch_of(Some(BUNDLED), &format!("{BUNDLED}/agent"));
    assert_eq!(
        launch
            .env()
            .iter()
            .find(|(key, _)| key.as_str() == "OMO_HOME")
            .map(|(_, value)| value.as_str()),
        Some(BUNDLED)
    );
    let systemd = systemd_session_host_unit(&launch);
    assert!(systemd.contains(&format!("Environment=\"OMO_HOME={BUNDLED}\"")));
    let read = read_installed_session_host_unit(&systemd, false).expect("systemd readback");
    assert_eq!(read.env.get("OMO_HOME").map(String::as_str), Some(BUNDLED));
    let plist = launchd_session_host_plist(&launch);
    let read = read_installed_session_host_unit(&plist, true).expect("launchd readback");
    assert_eq!(read.env.get("OMO_HOME").map(String::as_str), Some(BUNDLED));
    let default = launch_of(None, "/home/me/.omo/agent");
    assert!(
        default
            .env()
            .iter()
            .all(|(key, _)| key.as_str() != "OMO_HOME")
    );
    assert!(
        SessionHostLaunch::session_host(&UnitLaunchOptions {
            mhc_bin: "/opt/mhc/bin/mhc".into(),
            agent_dir: "/agent".into(),
            omo_home: Some("relative/omo".into()),
            ..UnitLaunchOptions::default()
        })
        .is_err()
    );
}

#[test]
fn own_and_served_omo_home_follow_the_agent_dir() {
    let dir = tempfile::tempdir().expect("home");
    let home: &Path = dir.path();
    let default = home.join(".omo");
    let none = |_: &str| None::<String>;
    assert_eq!(own_omo_home(&none, home), None);
    let default_text = default.to_string_lossy().into_owned();
    let default_env = |key: &str| (key == "OMO_HOME").then(|| default_text.clone());
    assert_eq!(own_omo_home(&default_env, home), None);
    let bundled = home.join("profile-b");
    let bundled_text = bundled.to_string_lossy().into_owned();
    let env = |key: &str| (key == "OMO_HOME").then(|| bundled_text.clone());
    assert_eq!(own_omo_home(&env, home), Some(bundled_text.clone()));
    let agent = bundled.join("agent");
    assert_eq!(
        served_omo_home(&agent, &env, home),
        Some(bundled_text.clone())
    );
    assert_eq!(served_omo_home(&home.join("other-agent"), &env, home), None);
}
