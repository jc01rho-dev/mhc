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

/// A unit an older build or another writer left: only the agent dir and, when given, the omo home.
fn unit_text(platform: ServicePlatform, agent_dir: &str, omo_home: &str) -> String {
    match platform {
        ServicePlatform::Linux => format!(
            "[Unit]\nDescription=mhc session host\n\n[Service]\nType=oneshot\nExecStart=\"/opt/mhc/bin/mhc\" \"host\" \"ensure\"\nEnvironment=\"MAHO_CODING_AGENT_DIR={agent_dir}\"\nEnvironment=\"OMO_HOME={omo_home}\"\n"
        ),
        ServicePlatform::Darwin => format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\">\n<dict>\n  <key>Label</key>\n  <string>ai.mhc.session-host</string>\n  <key>ProgramArguments</key>\n  <array>\n    <string>/opt/mhc/bin/mhc</string>\n    <string>host</string>\n    <string>ensure</string>\n  </array>\n  <key>EnvironmentVariables</key>\n  <dict>\n    <key>MAHO_CODING_AGENT_DIR</key>\n    <string>{agent_dir}</string>\n    <key>OMO_HOME</key>\n    <string>{omo_home}</string>\n  </dict>\n</dict>\n</plist>\n"
        ),
    }
}

/// Writes the unit where the host keeps it, making its directory first.
fn write_unit(unit: &Path, text: &str) {
    if let Some(parent) = unit.parent() {
        std::fs::create_dir_all(parent).expect("unit dir");
    }
    std::fs::write(unit, text).expect("unit");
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
    let runner_for_host: Arc<dyn CommandRunner> = runner.clone();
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
        let text = std::fs::read_to_string(&w.unit).expect("unit");
        let read = read_installed_session_host_unit(&text, platform == ServicePlatform::Darwin)
            .expect("installed unit");
        assert_eq!(read.env.get("OMO_HOME").map(String::as_str), Some(BUNDLED));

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

#[test]
fn a_unit_that_cannot_be_read_belongs_to_the_default_home() {
    for platform in [ServicePlatform::Linux, ServicePlatform::Darwin] {
        let w = world(platform);
        let text = "a unit this build cannot read\n";
        write_unit(&w.unit, text);
        let bundled = launch_of(Some(BUNDLED), &format!("{BUNDLED}/agent"));
        assert_eq!(
            install_unit(&w.host, ManagedUnit::SessionHost, &bundled),
            ColdWakeOutcome::OtherHome {
                unit: w.unit.to_string_lossy().into_owned(),
                omo_home: w.host.home.join(".omo").to_string_lossy().into_owned(),
            }
        );
        assert_eq!(std::fs::read_to_string(&w.unit).expect("unit"), text);
        assert!(matches!(
            install_unit(&w.host, ManagedUnit::SessionHost, &w.users),
            ColdWakeOutcome::Installed { .. }
        ));
    }
}

#[test]
fn the_device_service_unit_is_not_another_homes_session_host() {
    for platform in [ServicePlatform::Linux, ServicePlatform::Darwin] {
        let w = world(platform);
        let bundled = launch_of(Some(BUNDLED), &format!("{BUNDLED}/agent"));
        assert!(matches!(
            install_unit(&w.host, ManagedUnit::SessionHost, &bundled),
            ColdWakeOutcome::Installed { .. }
        ));
        assert!(matches!(
            install_unit(&w.host, ManagedUnit::DeviceService, &w.users),
            ColdWakeOutcome::Installed { .. }
        ));
        assert!(unit_path(&w.host, ManagedUnit::DeviceService).exists());
        assert_eq!(
            uninstall_unit(&w.host, ManagedUnit::DeviceService, &w.users),
            ColdWakeOutcome::Removed
        );
        assert!(matches!(
            install_unit(&w.host, ManagedUnit::SessionHost, &w.users),
            ColdWakeOutcome::OtherHome { .. }
        ));
        assert!(matches!(
            uninstall_unit(&w.host, ManagedUnit::SessionHost, &w.users),
            ColdWakeOutcome::OtherHome { .. }
        ));
    }
}

#[test]
fn a_unit_with_a_blank_omo_home_belongs_to_its_agent_dirs_home() {
    for platform in [ServicePlatform::Linux, ServicePlatform::Darwin] {
        let w = world(platform);
        let agent_dir = w.host.home.join(".omo").join("agent");
        let text = unit_text(platform, &agent_dir.to_string_lossy(), "");
        write_unit(&w.unit, &text);
        let bundled = launch_of(Some(BUNDLED), &format!("{BUNDLED}/agent"));
        assert!(matches!(
            install_unit(&w.host, ManagedUnit::SessionHost, &bundled),
            ColdWakeOutcome::OtherHome { .. }
        ));
        assert_eq!(std::fs::read_to_string(&w.unit).expect("unit"), text);
        assert!(matches!(
            install_unit(&w.host, ManagedUnit::SessionHost, &w.users),
            ColdWakeOutcome::Installed { .. }
        ));
    }
}

#[test]
fn a_symlinked_ancestor_names_one_home_before_the_tail_exists() {
    let real = tempfile::tempdir().expect("real home");
    let links = tempfile::tempdir().expect("links");
    let link = links.path().join("home");
    std::os::unix::fs::symlink(real.path(), &link).expect("symlink");

    let none = |_: &str| None::<String>;
    assert_eq!(own_omo_home(&none, &link), None);

    // The default home spelled through the link is the default home, though neither .omo exists.
    let through_link = link.join(".omo");
    let through_link_text = through_link.to_string_lossy().into_owned();
    let env_link = |key: &str| (key == "OMO_HOME").then(|| through_link_text.clone());
    assert_eq!(own_omo_home(&env_link, real.path()), None);

    // A home named through its real path serves an agent dir spelled through the link, though
    // neither profile-b nor its agent dir exists yet.
    let real_omo = real.path().join("profile-b");
    let real_text = real_omo.to_string_lossy().into_owned();
    let env = |key: &str| (key == "OMO_HOME").then(|| real_text.clone());
    assert_eq!(own_omo_home(&env, &link), Some(real_text.clone()));
    assert_eq!(
        served_omo_home(&link.join("profile-b").join("agent"), &env, &link),
        Some(real_text.clone())
    );

    // A unit whose agent dir is spelled through the link is that home's unit, not another's.
    let w = world(ServicePlatform::Linux);
    let agent_dir = link.join("profile-b").join("agent");
    write_unit(
        &w.unit,
        &unit_text(ServicePlatform::Linux, &agent_dir.to_string_lossy(), ""),
    );
    let bundled = launch_of(Some(BUNDLED), &format!("{BUNDLED}/agent"));
    assert!(matches!(
        install_unit(&w.host, ManagedUnit::SessionHost, &bundled),
        ColdWakeOutcome::OtherHome { .. }
    ));
    let own = launch_of(Some(real_text.as_str()), &format!("{real_text}/agent"));
    assert_eq!(
        uninstall_unit(&w.host, ManagedUnit::SessionHost, &own),
        ColdWakeOutcome::Removed
    );
}

#[test]
fn own_omo_home_is_absolute_and_normalized() {
    let dir = tempfile::tempdir().expect("home");
    let relative = |key: &str| (key == "OMO_HOME").then(|| "alt-omo/../alt-omo".to_owned());
    let omo_home = own_omo_home(&relative, dir.path()).expect("a non-default home");
    assert!(Path::new(&omo_home).is_absolute(), "{omo_home}");
    assert!(omo_home.ends_with("alt-omo"), "{omo_home}");
    assert!(!omo_home.contains(".."), "{omo_home}");
    let launch = launch_of(Some(omo_home.as_str()), &format!("{omo_home}/agent"));
    assert!(
        launch
            .env()
            .iter()
            .any(|(key, value)| key.as_str() == "OMO_HOME" && value == &omo_home)
    );
}
