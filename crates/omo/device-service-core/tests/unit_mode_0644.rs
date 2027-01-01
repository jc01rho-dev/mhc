#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use device_service_core::cold_wake::installed_unit::read_installed_session_host_unit;
use device_service_core::cold_wake::session_host_unit::{
    launchd_session_host_plist, systemd_quote, systemd_session_host_unit,
};
use device_service_core::cold_wake::{
    ColdWakeHost, ColdWakeOutcome, CommandOutput, CommandRunner, ManagedUnit, ServicePlatform,
    SessionHostLaunch, UnitLaunchOptions, install_unit, uninstall_unit, unit_path,
    write_if_changed,
};

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path)
        .expect("metadata")
        .permissions()
        .mode()
        & 0o777
}

/// Runs `body` under umask 077, the setting that used to leave units 0600 (omo#14247).
fn under_umask_077<T>(body: impl FnOnce() -> T) -> T {
    let previous = rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o077));
    let result = body();
    rustix::process::umask(previous);
    result
}

#[derive(Default)]
struct FakeSystemctl {
    calls: Mutex<Vec<String>>,
    active_state: Mutex<String>,
    unit_file_state: Mutex<String>,
}

impl FakeSystemctl {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().expect("calls").clone()
    }

    fn clear(&self) {
        self.calls.lock().expect("calls").clear();
    }
}

impl CommandRunner for FakeSystemctl {
    fn run(&self, argv: &[&str]) -> CommandOutput {
        let call = argv.join(" ");
        self.calls.lock().expect("calls").push(call.clone());
        let output = if argv.contains(&"show") {
            format!(
                "UnitFileState={}\nActiveState={}\n",
                self.unit_file_state.lock().expect("state"),
                self.active_state.lock().expect("state")
            )
        } else {
            if argv.contains(&"enable") {
                *self.unit_file_state.lock().expect("state") = "enabled".into();
            }
            String::new()
        };
        CommandOutput {
            exit_code: 0,
            output,
        }
    }
}

fn launch() -> SessionHostLaunch {
    SessionHostLaunch::session_host(&UnitLaunchOptions {
        mhc_bin: "/opt/mhc/bin/mhc".into(),
        agent_dir: "/home/me/.omo/agent".into(),
        path: Some("/usr/local/bin:/usr/bin".into()),
        ..UnitLaunchOptions::default()
    })
    .expect("checked launch")
}

fn host(home: &Path, runner: Arc<FakeSystemctl>) -> ColdWakeHost {
    ColdWakeHost {
        platform: ServicePlatform::Linux,
        home: home.to_path_buf(),
        uid: 1000,
        runner,
        pause: Arc::new(|_| {}),
    }
}

#[test]
fn a_new_unit_is_written_0644_under_umask_077() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("units").join("mhc-session-host.service");
    let written = under_umask_077(|| write_if_changed(&path, "[Unit]\n"));
    assert!(written.expect("write"));
    assert_eq!(mode(&path), 0o644);
    let leftovers: Vec<_> = std::fs::read_dir(path.parent().expect("dir"))
        .expect("read dir")
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "the temp file is renamed into place");
}

#[test]
fn an_unchanged_unit_left_0600_is_repaired_without_counting_as_a_change() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("unit.service");
    std::fs::write(&path, "same\n").expect("seed");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    assert!(!write_if_changed(&path, "same\n").expect("repair"));
    assert_eq!(mode(&path), 0o644);
    assert!(write_if_changed(&path, "changed\n").expect("rewrite"));
    assert_eq!(std::fs::read_to_string(&path).expect("read"), "changed\n");
    assert_eq!(mode(&path), 0o644);
}

#[test]
fn install_enables_and_starts_then_an_unchanged_reinstall_only_starts() {
    let home = tempfile::tempdir().expect("home");
    let runner = Arc::new(FakeSystemctl::default());
    *runner.active_state.lock().expect("state") = "inactive".into();
    let host = host(home.path(), Arc::clone(&runner));

    let first = under_umask_077(|| install_unit(&host, ManagedUnit::SessionHost, &launch()));
    assert_eq!(first, ColdWakeOutcome::Installed { unit_changed: true });
    assert_eq!(
        runner.calls(),
        vec![
            "systemctl --user daemon-reload",
            "systemctl --user show mhc-session-host.service -p UnitFileState -p ActiveState",
            "systemctl --user enable mhc-session-host.service",
            "systemctl --user restart mhc-session-host.service",
        ]
    );
    let unit = unit_path(&host, ManagedUnit::SessionHost);
    assert_eq!(mode(&unit), 0o644);

    runner.clear();
    let second = install_unit(&host, ManagedUnit::SessionHost, &launch());
    assert_eq!(
        second,
        ColdWakeOutcome::Installed {
            unit_changed: false
        }
    );
    assert_eq!(
        runner.calls(),
        vec![
            "systemctl --user show mhc-session-host.service -p UnitFileState -p ActiveState",
            "systemctl --user start mhc-session-host.service",
        ],
        "no reload and no restart for an unchanged unit"
    );
}

#[test]
fn a_unit_an_older_build_left_0600_is_repaired_with_no_reload_or_restart() {
    let home = tempfile::tempdir().expect("home");
    let runner = Arc::new(FakeSystemctl::default());
    *runner.active_state.lock().expect("state") = "active".into();
    *runner.unit_file_state.lock().expect("state") = "enabled".into();
    let host = host(home.path(), Arc::clone(&runner));
    let unit = unit_path(&host, ManagedUnit::SessionHost);
    std::fs::create_dir_all(unit.parent().expect("dir")).expect("dir");
    std::fs::write(&unit, systemd_session_host_unit(&launch())).expect("seed");
    std::fs::set_permissions(&unit, std::fs::Permissions::from_mode(0o600)).expect("chmod");

    let outcome = install_unit(&host, ManagedUnit::SessionHost, &launch());
    assert_eq!(
        outcome,
        ColdWakeOutcome::Installed {
            unit_changed: false
        }
    );
    assert_eq!(mode(&unit), 0o644);
    assert_eq!(
        runner.calls(),
        vec!["systemctl --user show mhc-session-host.service -p UnitFileState -p ActiveState"]
    );
}

#[test]
fn uninstall_disables_then_removes_and_is_idempotent() {
    let home = tempfile::tempdir().expect("home");
    let runner = Arc::new(FakeSystemctl::default());
    let host = host(home.path(), Arc::clone(&runner));
    install_unit(&host, ManagedUnit::DeviceService, &launch());
    runner.clear();
    assert_eq!(
        uninstall_unit(&host, ManagedUnit::DeviceService, &launch()),
        ColdWakeOutcome::Removed
    );
    assert_eq!(
        runner.calls(),
        vec![
            "systemctl --user disable --now mhc-relayd.service",
            "systemctl --user daemon-reload",
        ]
    );
    assert!(!unit_path(&host, ManagedUnit::DeviceService).exists());
    runner.clear();
    assert_eq!(
        uninstall_unit(&host, ManagedUnit::DeviceService, &launch()),
        ColdWakeOutcome::Removed
    );
    assert!(runner.calls().is_empty());
}

#[test]
fn units_quote_specifiers_and_read_back() {
    let launch = SessionHostLaunch::session_host(&UnitLaunchOptions {
        mhc_bin: "/opt/my %h $HOME \"mhc\"/mhc".into(),
        agent_dir: "/home/me/agent 100%".into(),
        path: None,
        ..UnitLaunchOptions::default()
    })
    .expect("checked");
    let unit = systemd_session_host_unit(&launch);
    assert!(unit.contains("Type=oneshot"));
    assert!(unit.contains("TimeoutStartSec=300"));
    assert!(unit.contains("KillMode=process"));
    assert!(
        !unit.contains("Restart="),
        "no timer re-runs the ensure (#13668)"
    );
    assert!(unit.contains(&format!(
        "ExecStart={} \"host\" \"ensure\"",
        systemd_quote(launch.program(), true)
    )));
    let read = read_installed_session_host_unit(&unit, false).expect("systemd readback");
    assert_eq!(read.argv, launch.argv());
    assert_eq!(
        read.env.get("MAHO_CODING_AGENT_DIR").map(String::as_str),
        Some("/home/me/agent 100%")
    );

    let plist = launchd_session_host_plist(&launch);
    assert!(plist.contains("<key>AbandonProcessGroup</key>"));
    let read = read_installed_session_host_unit(&plist, true).expect("launchd readback");
    assert_eq!(read.argv, launch.argv());
    assert_eq!(
        read.env.get("MAHO_CODING_AGENT_DIR").map(String::as_str),
        Some("/home/me/agent 100%")
    );
}

#[test]
fn a_launch_refuses_control_characters_and_relative_paths() {
    for (mhc_bin, agent_dir) in [
        ("/opt/mhc\n[Service]", "/agent"),
        ("relative/mhc", "/agent"),
        ("/opt/mhc", "agent"),
        ("", "/agent"),
    ] {
        assert!(
            SessionHostLaunch::session_host(&UnitLaunchOptions {
                mhc_bin: mhc_bin.into(),
                agent_dir: agent_dir.into(),
                path: None,
                ..UnitLaunchOptions::default()
            })
            .is_err(),
            "{mhc_bin:?} {agent_dir:?}"
        );
    }
}

// omo#14258: a unit naming its launcher script behind the runtime that runs it reads back whole.
#[test]
fn an_installed_unit_reads_back_every_argument() {
    let systemd = "[Service]\nExecStart=\"/h/.bun/bin/bun\" \"/h/.omo/omo-versions/5.1.76/omo-ai/bin/omo.js\" \"daemon\" \"run\" \"--pinned\"\nEnvironment=\"PATH=/opt/tools/bin:/usr/bin\"\n";
    let read = read_installed_session_host_unit(systemd, false).expect("systemd readback");
    assert_eq!(
        read.argv,
        [
            "/h/.bun/bin/bun",
            "/h/.omo/omo-versions/5.1.76/omo-ai/bin/omo.js",
            "daemon",
            "run",
            "--pinned",
        ]
    );
    assert_eq!(
        read.argv.first().map(String::as_str),
        Some("/h/.bun/bin/bun")
    );
    assert_eq!(
        read.env.get("PATH").map(String::as_str),
        Some("/opt/tools/bin:/usr/bin")
    );

    let launchd = "<key>ProgramArguments</key>\n  <array>\n    <string>/h/.bun/bin/bun</string>\n    <string>/h/.omo/omo-versions/5.1.76/omo-ai/bin/omo.js</string>\n    <string>a &amp; b</string>\n  </array>\n";
    let read = read_installed_session_host_unit(launchd, true).expect("launchd readback");
    assert_eq!(
        read.argv,
        [
            "/h/.bun/bin/bun",
            "/h/.omo/omo-versions/5.1.76/omo-ai/bin/omo.js",
            "a & b",
        ]
    );

    assert_eq!(
        read_installed_session_host_unit("[Service]\nExecStart=\n", false),
        None
    );
    assert_eq!(
        read_installed_session_host_unit("<key>ProgramArguments</key><array></array>", true),
        None
    );
}

// omo#13781 (baa5012f4a, c9598c6c5d): a compiled caller writing the unit for an npm launcher must not
// pair its own executable with omo.js; the launcher runs under a JS runtime instead.
#[test]
fn an_npm_launcher_runs_under_a_js_runtime_from_a_compiled_caller() {
    let base = UnitLaunchOptions {
        mhc_bin: "/npm/bin/omo.js".into(),
        agent_dir: "/home/me/.omo/agent".into(),
        exec_path: "/bin/omo".into(),
        find_runtime: Some(Arc::new(|name: &str| Some(format!("/runtime/{name}")))),
        ..UnitLaunchOptions::default()
    };
    let launch = SessionHostLaunch::session_host(&base).expect("launch");
    assert_eq!(
        launch.argv(),
        ["/runtime/bun", "/npm/bin/omo.js", "host", "ensure"]
    );
    let preferred_node = UnitLaunchOptions {
        preferred_runtime: Some("node".into()),
        ..base.clone()
    };
    let launch = SessionHostLaunch::session_host(&preferred_node).expect("launch");
    assert_eq!(launch.argv()[0], "/runtime/node");
    let node_only = UnitLaunchOptions {
        find_runtime: Some(Arc::new(|name: &str| {
            if name == "node" {
                Some("/usr/bin/node".to_owned())
            } else {
                None
            }
        })),
        ..base
    };
    let launch = SessionHostLaunch::session_host(&node_only).expect("launch");
    assert_eq!(launch.argv()[0], "/usr/bin/node");
}

#[test]
fn a_relative_finder_result_falls_through_to_the_next_candidate() {
    let options = UnitLaunchOptions {
        mhc_bin: "/npm/bin/omo.js".into(),
        agent_dir: "/home/me/.omo/agent".into(),
        exec_path: "/bin/omo".into(),
        find_runtime: Some(Arc::new(|name: &str| {
            if name == "bun" {
                Some("relative/bun".to_owned())
            } else {
                Some("/usr/bin/node".to_owned())
            }
        })),
        ..UnitLaunchOptions::default()
    };
    let launch = SessionHostLaunch::session_host(&options).expect("launch via node fallback");
    assert_eq!(launch.argv()[0], "/usr/bin/node");
}

#[test]
fn an_empty_exec_path_skips_the_current_candidate_and_uses_path() {
    let options = UnitLaunchOptions {
        mhc_bin: "/npm/bin/omo.js".into(),
        agent_dir: "/home/me/.omo/agent".into(),
        exec_path: String::new(),
        find_runtime: Some(Arc::new(|name: &str| Some(format!("/runtime/{name}")))),
        ..UnitLaunchOptions::default()
    };
    let launch = SessionHostLaunch::session_host(&options).expect("launch");
    assert_eq!(launch.argv()[0], "/runtime/bun");
}

#[test]
fn a_directory_named_like_a_runtime_on_path_is_not_returned() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(dir.path().join("bun")).expect("bun directory");
    let node = dir.path().join("node");
    std::fs::write(&node, "").expect("node stub");
    std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o755)).expect("mode");
    let options = UnitLaunchOptions {
        mhc_bin: "/npm/bin/omo.js".into(),
        agent_dir: "/home/me/.omo/agent".into(),
        exec_path: "/bin/omo".into(),
        path: Some(dir.path().to_string_lossy().into_owned()),
        ..UnitLaunchOptions::default()
    };
    let launch = SessionHostLaunch::session_host(&options).expect("launch via node file");
    assert_eq!(launch.argv()[0], node.to_string_lossy());
}

#[test]
fn an_npm_launcher_refuses_without_any_js_runtime() {
    let options = UnitLaunchOptions {
        mhc_bin: "/npm/bin/omo.js".into(),
        agent_dir: "/home/me/.omo/agent".into(),
        exec_path: "/bin/omo".into(),
        find_runtime: Some(Arc::new(|_: &str| None)),
        ..UnitLaunchOptions::default()
    };
    assert!(SessionHostLaunch::session_host(&options).is_err());
}

#[test]
fn an_npm_launcher_finds_its_runtime_on_the_unit_path() {
    let dir = tempfile::tempdir().expect("tempdir");
    for (name, mode) in [("bun", 0o644), ("node", 0o755)] {
        let path = dir.path().join(name);
        std::fs::write(&path, "").expect("runtime stub");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).expect("mode");
    }
    let options = UnitLaunchOptions {
        mhc_bin: "/npm/bin/omo.js".into(),
        agent_dir: "/home/me/.omo/agent".into(),
        exec_path: "/bin/omo".into(),
        path: Some(format!("/missing:{}", dir.path().display())),
        ..UnitLaunchOptions::default()
    };
    let launch = SessionHostLaunch::session_host(&options).expect("launch");
    assert_eq!(launch.argv()[0], dir.path().join("node").to_string_lossy());
}

#[test]
fn a_relative_path_entry_is_skipped_for_an_absolute_runtime() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(dir.path().join("bin")).expect("bin dir");
    let node = dir.path().join("bin").join("node");
    std::fs::write(&node, "").expect("node stub");
    std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o755)).expect("mode");
    // A real decoy under a RELATIVE PATH entry: if cwd-relative resolution were used, this bun
    // would win over the absolute node (cwd-hijack regression guard). The decoy directory is an
    // RAII temp dir inside the cwd, so it is removed even when the test panics.
    let relative = tempfile::tempdir_in(".").expect("relative decoy dir");
    let relative_entry = relative
        .path()
        .file_name()
        .expect("temp dir name")
        .to_string_lossy()
        .into_owned();
    let decoy = relative.path().join("bun");
    std::fs::write(&decoy, "").expect("decoy bun");
    std::fs::set_permissions(&decoy, std::fs::Permissions::from_mode(0o755)).expect("decoy mode");
    let options = UnitLaunchOptions {
        mhc_bin: "/npm/bin/omo.js".into(),
        agent_dir: "/home/me/.omo/agent".into(),
        exec_path: "/bin/omo".into(),
        path: Some(format!(
            "{relative_entry}:{}",
            dir.path().join("bin").display()
        )),
        ..UnitLaunchOptions::default()
    };
    let launch = SessionHostLaunch::session_host(&options).expect("launch via absolute PATH entry");
    assert_eq!(launch.argv()[0], node.to_string_lossy());
}

#[test]
fn an_uppercase_exe_exec_path_matches_case_insensitively() {
    for exec_path in ["/opt/BUN.EXE", "/opt/Bun.Exe", "/opt/NODE.EXE"] {
        let options = UnitLaunchOptions {
            mhc_bin: "/npm/bin/omo.js".into(),
            agent_dir: "/home/me/.omo/agent".into(),
            exec_path: exec_path.into(),
            ..UnitLaunchOptions::default()
        };
        let launch = SessionHostLaunch::session_host(&options)
            .unwrap_or_else(|error| panic!("{exec_path} must be accepted: {error}"));
        assert_eq!(launch.argv()[0], exec_path);
    }
}
