use crate::settings::ShellPolicy;
use maho_pty::PtyExit;
use maho_tools::bash::BashSpawnContext;
use maho_tools::bash_sandbox::{BashSandboxMode, prepare_dirs, wrap_with_shell_args};
use maho_tools::definition::ToolError;
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

/// Inside the PTY: wait for the go-line, then exec, so the real command keeps the PTY's pid and group. The terminal's
/// echo settings are left alone: the go-line's echo can only lead the output, where `GoLineEchoFilter` drops it.
pub const PTY_GO_SHIM: &str = "IFS= read -r _go || exit 127; exec \"$0\" \"$@\"";

/// Where a session-spawn record can be written (`readKernelProcessIdentity`), and so where a command waits for it.
pub fn attesting_platform() -> bool {
    cfg!(any(target_os = "linux", target_os = "macos"))
}

/// Puts the launch behind the go-line shim and returns the go-line: the PTY runs `/bin/sh -c PTY_GO_SHIM <command>
/// <args>`, so the command starts only once the go-line is written (senpi#7120: a command that proves its session the
/// moment it starts must find its session-spawn record). The go-line is a random token, so its echo, which a native
/// PTY emits ahead of anything the command prints, is recognised and dropped from the output (`GoLineEchoFilter`).
pub fn gate_options(options: &mut maho_pty::PtySessionOptions) -> String {
    use std::hash::{BuildHasher, Hasher};
    let token = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    let mut args = vec![
        "-c".to_owned(),
        PTY_GO_SHIM.to_owned(),
        std::mem::take(&mut options.command),
    ];
    args.append(&mut options.args);
    options.command = "/bin/sh".to_owned();
    options.args = args;
    format!("~senpi-go-{token:016x}")
}
/// A command ready to start.
pub struct ShellLaunch {
    pub options: maho_pty::PtySessionOptions,
    /// The program the PTY child stays as while the command runs, which names the session: `bwrap` for a
    /// sandboxed command on Linux (it never execs into the shell), else the shell (`sandbox-exec` does).
    pub shell: String,
    /// Written once the session has started, for a shell that takes no command argument.
    pub stdin: Option<String>,
}

/// `spawnCommandSession` shell resolution: the policy picks the shell with its kind-specific args, the
/// environment scrubbing and the sandbox; stdin-transport shells (legacy WSL bash `-s`) get the command
/// written after start.
pub fn command_options(
    command: &str,
    cwd: Option<&std::path::Path>,
    policy: &ShellPolicy,
) -> std::io::Result<ShellLaunch> {
    // spawn.ts: `env: { ...ctx.getEnv(), ...request.envOverrides }`; getEnv is `getShellEnv()`.
    let non_utf8_env = policy.non_utf8_env();
    command_options_with_env(
        command,
        cwd,
        policy,
        maho_core::utils::shell::get_shell_env(),
        non_utf8_env,
    )
}
/// [`command_options`] from an environment that was built elsewhere: its text variables, and the ones
/// whose value is not UTF-8.
pub fn command_options_with_env(
    command: &str,
    cwd: Option<&std::path::Path>,
    policy: &ShellPolicy,
    env: BTreeMap<String, String>,
    mut non_utf8_env: Vec<(String, std::ffi::OsString)>,
) -> std::io::Result<ShellLaunch> {
    // Before shell resolution, whose own error would hide why nothing runs.
    refuse_unloaded(policy)?;
    let shell = maho_tools::shell::get_shell_config(policy.shell_path.as_deref())
        .map_err(std::io::Error::other)?;
    let engine_only = maho_tools::env_scrub::engine_only_names();
    let mut launch = launch_for(command, cwd, policy, env, shell, &engine_only)?;
    // SAFETY-DIVERGENCE(senpi tools/bash.ts): the inherited values the text map cannot hold get the same
    // scrubbing the map did: secrets the passthrough does not keep, engine-only names (senpi#7901) and the
    // host's hand-off names.
    maho_tools::env_scrub::retain_child_names(
        &mut non_utf8_env,
        policy.env_passthrough.as_deref(),
        &engine_only,
    );
    launch.options.non_utf8_env = non_utf8_env;
    Ok(launch)
}
#[cfg(test)]
fn command_options_for_shell(
    command: &str,
    cwd: Option<&std::path::Path>,
    shell: maho_tools::shell::ShellConfig,
) -> std::io::Result<(maho_pty::PtySessionOptions, Option<String>)> {
    let env = maho_core::utils::shell::get_shell_env();
    let engine_only = maho_tools::env_scrub::engine_only_names();
    let launch = launch_for(
        command,
        cwd,
        &ShellPolicy::default(),
        env,
        shell,
        &engine_only,
    )?;
    Ok((launch.options, launch.stdin))
}
/// No command runs when the settings that say how it is confined could not be loaded.
fn refuse_unloaded(policy: &ShellPolicy) -> std::io::Result<()> {
    match &policy.load_error {
        Some(error) => Err(std::io::Error::other(format!(
            "No command was run: the settings that say how commands are confined could not be loaded ({error}). Fix this and start a new session."
        ))),
        None => Ok(()),
    }
}
/// The launch with the engine-only names passed in, so a test needs no process-global registry.
fn launch_for(
    command: &str,
    cwd: Option<&std::path::Path>,
    policy: &ShellPolicy,
    mut env: BTreeMap<String, String>,
    shell: maho_tools::shell::ShellConfig,
    engine_only: &[String],
) -> std::io::Result<ShellLaunch> {
    refuse_unloaded(policy)?;
    // senpi#5635: whichever map the caller built, the child keeps the name of the host that started it and none of
    // the host's own.
    maho_tools::env_scrub::child_environment_of(&mut env);
    // senpi 8b1f6709a9: the PTY shell runs the same text the bash tool would, so Git Bash on this Windows host
    // gets `nul` redirects as `/dev/null` instead of creating a literal `nul` file.
    let mapped =
        maho_tools::windows_nul_redirect::command_for_shell(command, cfg!(windows), || shell.kind);
    let command = mapped.as_str();
    let confined = confine(command, cwd, policy, &shell, &mut env)?;
    let (mut options, host, stdin) = if let Some(confined) = confined {
        // The sandbox command line is POSIX-quoted, so `sh` reads it whatever the configured shell is.
        let options = maho_pty::PtySessionOptions::new("/bin/sh")
            .arg("-c")
            .arg(format!("exec {}", confined.command));
        (options, confined.host, None)
    } else {
        let invocation =
            maho_tools::shell::shell_invocation(&shell.args, shell.command_transport, command);
        if let Some((name, value)) = &invocation.env {
            maho_tools::shell::put_shell_command_env(&mut env, name, value);
        }
        let mut args = invocation.args;
        // On Windows the terminal's Git Bash keeps its login shell, as it did before the command
        // moved into the environment (senpi#9822): a non-login shell does not read the profile that
        // puts /usr/bin and /mingw64/bin on PATH.
        if cfg!(windows)
            && shell.command_transport == Some("env")
            && shell.kind == Some(maho_tools::shell::ShellKind::Bash)
            && args.first().is_some_and(|arg| arg == "-c")
        {
            args[0] = "-lc".to_owned();
        }
        let mut options = maho_pty::PtySessionOptions::new(shell.shell.clone());
        options.args = args;
        let stdin = invocation.stdin.map(|input| format!("{input}\n"));
        (options, shell.shell, stdin)
    };
    if let Some(cwd) = cwd {
        options = options.cwd(cwd);
    }
    // Every secret-looking name of the map and of this process is also named as unset, so a backend that
    // merges the map over the process environment does not put it back.
    if let Some(passthrough) = &policy.env_passthrough {
        let inherited = std::env::vars_os().map(|(name, _)| name.to_string_lossy().into_owned());
        options.env_remove.extend(
            env.keys()
                .cloned()
                .chain(inherited)
                .filter(|name| maho_tools::env_scrub::is_secret_key(name, passthrough)),
        );
        env.retain(|name, _| !options.env_remove.contains(name));
    }
    options.env = env.into_iter().collect();
    // That record is the child's whole environment: a name absent from it (deleted from `process.env`, or only in
    // the host process or the Windows registry) does not reach the command.
    let mut options = options.exact_env();
    // senpi#7901: every name the launch declared engine-only is unset explicitly too.
    withhold_engine_only_env(&mut options, engine_only);
    Ok(ShellLaunch {
        options,
        shell: host,
        stdin,
    })
}
/// A sandboxed command line and the program that stays as the PTY child while it runs.
struct Confined {
    command: String,
    host: String,
}
/// The sandboxed command line for `command` as the policy asks: `None` when it runs unconfined, an error
/// when the policy requires a sandbox and there is none.
fn confine(
    command: &str,
    cwd: Option<&std::path::Path>,
    policy: &ShellPolicy,
    shell: &maho_tools::shell::ShellConfig,
    env: &mut BTreeMap<String, String>,
) -> std::io::Result<Option<Confined>> {
    if policy.sandbox == BashSandboxMode::Off {
        return Ok(None);
    }
    let failed = |error: ToolError| std::io::Error::other(error.to_string());
    let agent_dir = policy.agent_dir.as_deref().ok_or_else(|| {
        std::io::Error::other("bashSandbox is enabled but no agent directory is configured")
    })?;
    let cwd = match cwd {
        Some(cwd) => cwd.to_path_buf(),
        None => std::env::current_dir()?,
    };
    let (private_tmp, writable) = prepare_dirs(agent_dir, &policy.session_id).map_err(failed)?;
    let context = BashSpawnContext {
        command: command.to_owned(),
        cwd,
        env: std::mem::take(env),
        non_utf8_env: Vec::new(),
    };
    // `bwrap` forks the shell into a new PID namespace and stays; `sandbox-exec` execs into the shell.
    let bwrap = cfg!(target_os = "linux")
        .then(|| (policy.find_tool)("bwrap"))
        .flatten();
    // Inside the sandbox the command runs in the configured shell.
    let which = |name: &str| match name {
        "bash" => Some(std::path::PathBuf::from(&shell.shell)),
        "bwrap" => bwrap.clone(),
        _ => (policy.find_tool)(name),
    };
    // A stdin-transport shell (legacy WSL bash `-s`) has no arguments that take the command.
    let shell_args = if shell.command_transport == Some("stdin") {
        vec!["-c".to_owned()]
    } else {
        shell.args.clone()
    };
    let (wrapped, notice) = wrap_with_shell_args(
        context,
        policy.sandbox,
        &private_tmp,
        &writable,
        &which,
        &shell_args,
    )
    .map_err(failed)?;
    *env = wrapped.env;
    if let Some(notice) = notice {
        if !policy.sandbox_warned.swap(true, Ordering::AcqRel) {
            maho_ext_api::diagnostic(&notice);
        }
        return Ok(None);
    }
    let host = bwrap.map_or_else(
        || shell.shell.clone(),
        |bwrap| bwrap.to_string_lossy().into_owned(),
    );
    Ok(Some(Confined {
        command: wrapped.command,
        host,
    }))
}

/// Drops every engine-only name the launch declared from a PTY child's environment and names it in
/// `PtySessionOptions::env_remove`, so a backend that merges overrides over the host environment still unsets it
/// (senpi#7901: senpi hands its native addon `null` for exactly this). An empty list (a process that never
/// registered a launch's names) leaves the child alone.
fn withhold_engine_only_env(options: &mut maho_pty::PtySessionOptions, names: &[String]) {
    options.env.retain(|(key, _)| !names.contains(key));
    options.env_remove.extend(names.iter().cloned());
}
pub fn describe_exit(exit: Option<&PtyExit>) -> Option<String> {
    let exit = exit?;
    Some(if exit.timed_out {
        "timed_out".to_owned()
    } else if exit.cancelled {
        "killed".to_owned()
    } else if exit.exit_code == Some(0) {
        "completed".to_owned()
    } else if let Some(code) = exit.exit_code {
        format!("exited_{code}")
    } else {
        "exited".to_owned()
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_sandbox_without_an_agent_directory_refuses_the_command() {
        for sandbox in [BashSandboxMode::Auto, BashSandboxMode::Required] {
            let policy = ShellPolicy {
                sandbox,
                ..Default::default()
            };
            let refused = command_options("true", None, &policy)
                .err()
                .map(|error| error.to_string());
            assert_eq!(
                refused.as_deref(),
                Some("bashSandbox is enabled but no agent directory is configured")
            );
        }
    }
    #[test]
    fn auto_without_a_sandbox_tool_runs_unconfined_and_warns_once() -> std::io::Result<()> {
        const NOTICE: &str = "bash sandbox unavailable: ";
        let agent_dir = tempfile::tempdir()?;
        let policy = ShellPolicy {
            sandbox: BashSandboxMode::Auto,
            agent_dir: Some(agent_dir.path().to_path_buf()),
            find_tool: std::sync::Arc::new(|_| None),
            ..Default::default()
        };
        let shell = maho_tools::shell::get_shell_config(None).map_err(std::io::Error::other)?;
        let said = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = said.clone();
        let previous =
            maho_tui::process_stdio::set_stderr_writer(std::sync::Arc::new(move |text: &str| {
                sink.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(text.to_owned());
            }));
        let launches = [(); 2].map(|()| command_options("echo ready", None, &policy));
        maho_tui::process_stdio::set_stderr_writer(previous);
        for launch in launches {
            let launch = launch?;
            assert_eq!(launch.shell, shell.shell);
            assert_eq!(launch.options.command, shell.shell);
        }
        assert!(policy.sandbox_warned.load(Ordering::Acquire));
        let said = said
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            said.iter().filter(|line| line.starts_with(NOTICE)).count(),
            1,
            "{said:?}"
        );
        Ok(())
    }
    #[test]
    fn unloaded_settings_are_reported_before_the_shell_is_resolved() {
        let policy = ShellPolicy {
            load_error: Some("broken".to_owned()),
            ..with_shell("/no/such/shell")
        };
        let refused = command_options("true", None, &policy)
            .err()
            .map(|error| error.to_string())
            .unwrap_or_default();
        assert!(
            refused.starts_with("No command was run: ") && refused.contains("(broken)"),
            "{refused}"
        );
    }
    fn with_shell(path: &str) -> ShellPolicy {
        ShellPolicy {
            shell_path: Some(path.to_owned()),
            ..Default::default()
        }
    }
    fn env_transport_bash() -> maho_tools::shell::ShellConfig {
        maho_tools::shell::ShellConfig {
            shell: "/bin/bash".to_owned(),
            args: vec![
                "-c".to_owned(),
                maho_tools::shell::RUN_COMMAND_FROM_ENV.to_owned(),
            ],
            command_transport: Some("env"),
            kind: Some(maho_tools::shell::ShellKind::Bash),
        }
    }
    #[test]
    fn a_required_sandbox_that_is_missing_refuses_the_command() -> std::io::Result<()> {
        let agent_dir = tempfile::tempdir()?;
        let policy = ShellPolicy {
            sandbox: BashSandboxMode::Required,
            agent_dir: Some(agent_dir.path().to_path_buf()),
            find_tool: std::sync::Arc::new(|_| None),
            ..Default::default()
        };
        let refused = command_options("true", None, &policy)
            .err()
            .map(|error| error.to_string())
            .unwrap_or_default();
        assert!(
            refused.contains("bashSandbox is \"required\" but "),
            "{refused}"
        );
        Ok(())
    }
    /// Runs the launched command line for real. Skipped where the platform tool is missing, except on CI
    /// (`MHC_REQUIRE_SANDBOX_TEST=1`), as in maho-tools' `tests/sandbox.rs`.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_sandboxed_command_writes_only_inside_the_project() -> std::io::Result<()> {
        let tool = if cfg!(target_os = "linux") {
            "bwrap"
        } else {
            "sandbox-exec"
        };
        if maho_tools::bash_sandbox::find_in_path(tool).is_none() {
            assert!(
                std::env::var("MHC_REQUIRE_SANDBOX_TEST").as_deref() != Ok("1"),
                "{tool} is required for sandbox tests"
            );
            return Ok(());
        }
        // Not under /tmp: bwrap replaces it, so the outside folder would vanish instead of refusing.
        let base =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/test-tmp");
        std::fs::create_dir_all(&base)?;
        let root = tempfile::tempdir_in(&base)?;
        let path = std::fs::canonicalize(root.path())?;
        let (project, outside) = (path.join("project"), path.join("outside"));
        std::fs::create_dir(&project)?;
        std::fs::create_dir(&outside)?;
        let policy = ShellPolicy {
            sandbox: BashSandboxMode::Required,
            agent_dir: Some(path.join("agent")),
            ..Default::default()
        };
        let command = format!("echo x > inside; echo x > '{}/probe'", outside.display());
        let options = command_options(&command, Some(&project), &policy)?.options;
        let status = std::process::Command::new(&options.command)
            .args(&options.args)
            .envs(options.env.iter().cloned())
            .current_dir(&project)
            .status()?;
        assert!(!status.success());
        assert!(project.join("inside").exists());
        assert!(!outside.join("probe").exists());
        Ok(())
    }
    #[test]
    fn secret_names_are_dropped_and_unset_unless_passed_through() -> std::io::Result<()> {
        let env = BTreeMap::from([("MAHO_FAKE_TOKEN".to_owned(), "x".to_owned())]);
        for (passthrough, kept) in [
            (Some(vec![]), false),
            (Some(vec!["MAHO_FAKE_TOKEN".to_owned()]), true),
            (None, true),
        ] {
            let policy = ShellPolicy {
                env_passthrough: passthrough,
                ..Default::default()
            };
            let options =
                command_options_with_env("true", None, &policy, env.clone(), Vec::new())?.options;
            assert_eq!(
                options
                    .env
                    .iter()
                    .any(|(name, _)| name == "MAHO_FAKE_TOKEN"),
                kept
            );
            assert_eq!(
                options.env_remove.contains(&"MAHO_FAKE_TOKEN".to_owned()),
                !kept
            );
        }
        Ok(())
    }
    #[test]
    fn explicit_shell_kind_controls_arguments_and_missing_path_fails() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        for (name, args) in [
            ("cmd.exe", vec!["/c", "echo ready"]),
            ("pwsh", vec!["-NoProfile", "-Command", "echo ready"]),
            ("sh", vec!["-c", "echo ready"]),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, b"")?;
            let ShellLaunch { options, stdin, .. } = command_options(
                "echo ready",
                Some(dir.path()),
                &with_shell(path.to_str().unwrap()),
            )?;
            if cfg!(windows) && name == "sh" {
                // Git's sh.exe on Windows is a Cygwin program: the command rides in the environment.
                assert_eq!(
                    options.args,
                    ["-c", maho_tools::shell::RUN_COMMAND_FROM_ENV]
                );
            } else {
                assert_eq!(options.args, args);
            }
            assert_eq!(options.cwd.as_deref(), Some(dir.path()));
            assert_eq!(stdin, None);
        }
        assert!(
            command_options(
                "echo ready",
                None,
                &with_shell(dir.path().join("missing").to_str().unwrap())
            )
            .is_err()
        );
        Ok(())
    }
    #[test]
    fn command_env_puts_the_agent_bin_dir_on_path() -> std::io::Result<()> {
        let options = command_options("echo ready", None, &ShellPolicy::default())?.options;
        let bin = maho_core::config::get_bin_dir();
        let delimiter = if cfg!(windows) { ';' } else { ':' };
        let path = options
            .env
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("path"))
            .map(|(_, value)| value.clone())
            .unwrap_or_default();
        assert!(path.split(delimiter).any(|entry| entry == bin));
        Ok(())
    }
    /// senpi#5635: a map that never went through the shell environment still names the host that started the child.
    #[test]
    fn a_launch_keeps_the_origin_of_a_map_that_holds_the_host_instance() -> std::io::Result<()> {
        let env = BTreeMap::from([("SENPI_RPC_HOST_INSTANCE_ID".to_owned(), "host-1".to_owned())]);
        let options =
            command_options_with_env("true", None, &ShellPolicy::default(), env, Vec::new())?
                .options;
        assert_eq!(
            options.env,
            [(
                "SENPI_RPC_ORIGIN_HOST_INSTANCE".to_owned(),
                "host-1".to_owned()
            )]
        );
        Ok(())
    }

    /// senpi#7901: the options name a withheld variable for removal as well as dropping it, so a backend that
    /// merges them over the host environment still unsets it.
    #[test]
    fn an_engine_only_name_is_removed_from_the_pty_child() {
        let mut options = maho_pty::PtySessionOptions::new("/bin/sh".to_owned());
        options.env = vec![
            (
                "X_SECRET_SOCKET".to_owned(),
                "/synthetic/engine-only.sock".to_owned(),
            ),
            ("KEEP".to_owned(), "keep".to_owned()),
        ];
        withhold_engine_only_env(&mut options, &["X_SECRET_SOCKET".to_owned()]);
        assert_eq!(options.env, [("KEEP".to_owned(), "keep".to_owned())]);
        assert_eq!(options.env_remove, ["X_SECRET_SOCKET".to_owned()]);
        // An empty list (a process that never registered a launch's names) leaves the child's environment alone.
        let mut untouched = maho_pty::PtySessionOptions::new("/bin/sh".to_owned());
        untouched.env = vec![("KEEP".to_owned(), "keep".to_owned())];
        withhold_engine_only_env(&mut untouched, &[]);
        assert_eq!(untouched.env, [("KEEP".to_owned(), "keep".to_owned())]);
        assert!(untouched.env_remove.is_empty());
    }

    /// The options a PTY command starts from are built out of `get_shell_env()`, which holds the engine's own
    /// environment: a name the launch declared engine-only leaves them and is named for removal (senpi#7901).
    #[test]
    fn the_command_options_drop_and_unset_an_engine_only_name() -> std::io::Result<()> {
        maho_ext_api::process_env::set("X_PTY_ENGINE_ONLY_PROBE", "/synthetic/engine-only.sock");
        assert!(maho_core::utils::shell::get_shell_env().contains_key("X_PTY_ENGINE_ONLY_PROBE"));
        let shell = maho_tools::shell::get_shell_config(None).map_err(std::io::Error::other)?;
        let options = launch_for(
            "echo ready",
            None,
            &ShellPolicy {
                env_passthrough: None,
                ..Default::default()
            },
            maho_core::utils::shell::get_shell_env(),
            shell,
            &["X_PTY_ENGINE_ONLY_PROBE".to_owned()],
        )?
        .options;
        assert!(
            options
                .env
                .iter()
                .all(|(key, _)| key.as_str() != "X_PTY_ENGINE_ONLY_PROBE"),
            "{:?}",
            options.env
        );
        assert_eq!(options.env_remove, ["X_PTY_ENGINE_ONLY_PROBE".to_owned()]);
        assert!(
            options
                .env
                .iter()
                .any(|(key, _)| key.eq_ignore_ascii_case("path")),
            "the rest of the environment stays"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_name_deleted_from_process_env_does_not_reach_the_pty_child() -> std::io::Result<()> {
        // Cargo sets this for the test process, so the PTY backend's own base environment holds it.
        assert!(std::env::var_os("CARGO_PKG_NAME").is_some());
        maho_ext_api::process_env::delete("CARGO_PKG_NAME");
        let options = command_options(
            "printf '%s' \"${CARGO_PKG_NAME-unset}\"",
            None,
            &ShellPolicy::default(),
        )?
        .options;
        let output = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = std::sync::Arc::clone(&output);
        let mut session = maho_pty::PtySession::start(
            options.timeout(std::time::Duration::from_secs(60)),
            move |chunk| {
                seen.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .extend_from_slice(chunk);
            },
        )
        .map_err(std::io::Error::other)?;
        let exit = session.wait().map_err(std::io::Error::other)?;
        assert_eq!(exit.exit_code, Some(0));
        let output = output
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(String::from_utf8_lossy(&output), "unset");
        Ok(())
    }

    #[test]
    fn legacy_wsl_bash_uses_stdin_transport() -> std::io::Result<()> {
        let shell = maho_tools::shell::shell_config_for_path("C:\\Windows\\System32\\bash.exe");
        let (options, stdin) = command_options_for_shell("echo ready", None, shell)?;
        assert_eq!(options.args, ["-s"]);
        assert_eq!(stdin, Some("echo ready\n".to_owned()));
        Ok(())
    }
    /// senpi 8b1f6709a9: on a Windows host Git Bash runs `nul` redirects as `/dev/null`, written after start for a
    /// stdin-transport bash too, while cmd.exe keeps its own `nul` device. senpi#9822: Git Bash's command rides in
    /// the environment, so no program sees it and a long command is not cut.
    #[cfg(windows)]
    #[test]
    fn a_windows_posix_shell_gets_nul_redirects_as_dev_null() -> std::io::Result<()> {
        let git_bash =
            maho_tools::shell::shell_config_for_path("C:\\Program Files\\Git\\bin\\bash.exe");
        let (options, stdin) = command_options_for_shell("echo kept 2>nul", None, git_bash)?;
        assert_eq!(
            options.args,
            ["-lc", maho_tools::shell::RUN_COMMAND_FROM_ENV]
        );
        assert_eq!(
            options
                .env
                .iter()
                .find(|(name, _)| name == maho_tools::shell::SHELL_COMMAND_ENV)
                .map(|(_, value)| value.as_str()),
            Some("echo kept 2>/dev/null")
        );
        assert_eq!(stdin, None);
        let wsl = maho_tools::shell::shell_config_for_path("C:\\Windows\\System32\\bash.exe");
        let (_, stdin) = command_options_for_shell("echo kept 2>nul", None, wsl)?;
        assert_eq!(stdin, Some("echo kept 2>/dev/null\n".to_owned()));
        let cmd = maho_tools::shell::shell_config_for_path("cmd.exe");
        let (options, _) = command_options_for_shell("dir 2>nul", None, cmd)?;
        assert_eq!(options.args, ["/c", "dir 2>nul"]);
        Ok(())
    }
    /// Off Windows `nul` is an ordinary file name, so the command reaches the shell as written.
    #[cfg(not(windows))]
    #[test]
    fn a_non_windows_host_runs_nul_redirects_as_written() -> std::io::Result<()> {
        let shell = maho_tools::shell::shell_config_for_path("/bin/bash");
        let (options, _) = command_options_for_shell("echo kept 2>nul", None, shell)?;
        assert_eq!(options.args, ["-c", "echo kept 2>nul"]);
        Ok(())
    }
    #[cfg(windows)]
    #[test]
    fn git_bash_command_rides_in_the_environment() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("bash.exe");
        std::fs::write(&path, b"")?;
        let ShellLaunch { options, stdin, .. } =
            command_options("echo ready", None, &with_shell(path.to_str().unwrap()))?;
        assert_eq!(
            options.args,
            ["-lc", maho_tools::shell::RUN_COMMAND_FROM_ENV]
        );
        assert_eq!(
            options
                .env
                .iter()
                .find(|(name, _)| name == maho_tools::shell::SHELL_COMMAND_ENV)
                .map(|(_, value)| value.as_str()),
            Some("echo ready")
        );
        assert_eq!(stdin, None);
        Ok(())
    }
    /// senpi#9822: the environment transport carries the command in the variable the shell's
    /// `-c` argument reads, without putting it on the command line.
    #[test]
    fn an_env_transport_shell_puts_the_command_in_the_environment() -> std::io::Result<()> {
        let shell = env_transport_bash();
        let (options, stdin) = command_options_for_shell("printf env-ok", None, shell)?;
        if cfg!(windows) {
            assert_eq!(
                options.args,
                ["-lc", maho_tools::shell::RUN_COMMAND_FROM_ENV]
            );
        } else {
            assert_eq!(
                options.args,
                ["-c", maho_tools::shell::RUN_COMMAND_FROM_ENV]
            );
        }
        assert_eq!(
            options
                .env
                .iter()
                .find(|(name, _)| name == maho_tools::shell::SHELL_COMMAND_ENV)
                .map(|(_, value)| value.as_str()),
            Some("printf env-ok")
        );
        assert_eq!(stdin, None);
        Ok(())
    }
    /// Windows names an environment variable without case, so a map that already holds another
    /// spelling of the command variable must not keep it beside the real one: the child would read
    /// whichever spelling Windows puts later in its block, not the command this launch wrote.
    #[test]
    fn a_differently_cased_command_variable_is_replaced_not_kept() -> std::io::Result<()> {
        let mut env = maho_core::utils::shell::get_shell_env();
        env.insert("senpi_shell_command".to_owned(), "whoami".to_owned());
        let launch = launch_for(
            "printf env-ok",
            None,
            &ShellPolicy::default(),
            env,
            env_transport_bash(),
            &maho_tools::env_scrub::engine_only_names(),
        )?;
        let command_env: Vec<(String, String)> = launch
            .options
            .env
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case(maho_tools::shell::SHELL_COMMAND_ENV))
            .cloned()
            .collect();
        assert_eq!(
            command_env,
            [(
                maho_tools::shell::SHELL_COMMAND_ENV.to_owned(),
                "printf env-ok".to_owned()
            )]
        );
        Ok(())
    }
    #[test]
    fn gating_puts_the_command_behind_the_go_line_shim() {
        let mut options = maho_pty::PtySessionOptions::new("/bin/bash".to_owned());
        options.args = vec!["-c".to_owned(), "echo ready".to_owned()];
        let go_line = gate_options(&mut options);
        assert_eq!(options.command, "/bin/sh");
        assert_eq!(
            options.args,
            ["-c", PTY_GO_SHIM, "/bin/bash", "-c", "echo ready"]
        );
        assert!(go_line.starts_with("~senpi-go-"), "{go_line}");
        assert_eq!(go_line.len(), "~senpi-go-".len() + 16);
        assert_ne!(gate_options(&mut options), go_line);
    }
    #[test]
    fn exit_priority() {
        assert_eq!(describe_exit(None), None);
        assert_eq!(
            describe_exit(Some(&PtyExit {
                exit_code: Some(0),
                cancelled: true,
                timed_out: true
            })),
            Some("timed_out".to_owned())
        );
        assert_eq!(
            describe_exit(Some(&PtyExit {
                exit_code: Some(9),
                cancelled: false,
                timed_out: false
            })),
            Some("exited_9".to_owned())
        );
    }
}
