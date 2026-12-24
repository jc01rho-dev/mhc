use maho_pty::PtyExit;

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
/// `spawnCommandSession` shell resolution: `getShellConfig(ctx.shellPath)` picks the shell and its
/// kind-specific args; stdin-transport shells (legacy WSL bash `-s`) get the command written after start.
pub fn command_options(
    command: &str,
    cwd: Option<&std::path::Path>,
    shell_path: Option<&str>,
) -> std::io::Result<(maho_pty::PtySessionOptions, Option<String>)> {
    let shell = maho_tools::shell::get_shell_config(shell_path).map_err(std::io::Error::other)?;
    command_options_for_shell(command, cwd, shell)
}
fn command_options_for_shell(
    command: &str,
    cwd: Option<&std::path::Path>,
    shell: maho_tools::shell::ShellConfig,
) -> std::io::Result<(maho_pty::PtySessionOptions, Option<String>)> {
    command_options_withholding(
        command,
        cwd,
        shell,
        &maho_tools::env_scrub::engine_only_names(),
    )
}
/// [`command_options_for_shell`] with the launch's engine-only names passed in, so a test needs no process-global
/// registry.
fn command_options_withholding(
    command: &str,
    cwd: Option<&std::path::Path>,
    shell: maho_tools::shell::ShellConfig,
    engine_only: &[String],
) -> std::io::Result<(maho_pty::PtySessionOptions, Option<String>)> {
    // senpi 8b1f6709a9: the PTY shell runs the same text the bash tool would, so Git Bash on this Windows host
    // gets `nul` redirects as `/dev/null` instead of creating a literal `nul` file.
    let mapped =
        maho_tools::windows_nul_redirect::command_for_shell(command, cfg!(windows), || shell.kind);
    let command = mapped.as_str();
    let use_stdin = shell.command_transport == Some("stdin");
    let is_windows_git_bash = cfg!(windows)
        && shell.kind == Some(maho_tools::shell::ShellKind::Bash)
        && shell.command_transport.is_none();
    let mut options = maho_pty::PtySessionOptions::new(shell.shell);
    options.args = if is_windows_git_bash {
        vec!["-lc".to_owned()]
    } else {
        shell.args
    };
    if !use_stdin {
        options = options.arg(command);
    }
    if let Some(cwd) = cwd {
        options = options.cwd(cwd);
    }
    // spawn.ts: `env: { ...ctx.getEnv(), ...request.envOverrides }`; getEnv is `getShellEnv()`. Later `.env()` pushes override.
    options.env = maho_core::utils::shell::get_shell_env()
        .into_iter()
        .collect();
    // senpi#5635: host hand-off names never reach a session's terminal. Because a native PTY
    // inherits the process environment, they must also be named for explicit removal.
    withhold_host_handoff_env(&mut options);
    // senpi#7901: a native PTY backend starts its child from the real process environment, so an absent env
    // entry is not enough - every name the launch declared engine-only is unset explicitly.
    withhold_engine_only_env(&mut options, engine_only);
    Ok((options, use_stdin.then(|| format!("{command}\n"))))
}

/// Drops every engine-only name the launch declared from a PTY child's environment and names it in
/// `PtySessionOptions::env_remove`, so a backend that merges overrides over the host environment still unsets it
/// (senpi#7901: senpi hands its native addon `null` for exactly this). An empty list (a process that never
/// registered a launch's names) leaves the child alone.
fn withhold_engine_only_env(options: &mut maho_pty::PtySessionOptions, names: &[String]) {
    options.env.retain(|(key, _)| !names.contains(key));
    options.env_remove.extend(names.iter().cloned());
}

/// senpi#5635/#7034: removes every host hand-off variable from a PTY child's environment and names for
/// explicit removal every one the options, this process or its recorded environment writes hold.
pub(super) fn withhold_host_handoff_env(options: &mut maho_pty::PtySessionOptions) {
    let windows = cfg!(windows);
    let inherited = std::env::vars_os().map(|(key, _)| key.to_string_lossy().into_owned());
    let present = inherited
        .chain(maho_ext_api::process_env::vars().into_keys())
        .chain(options.env.iter().map(|(key, _)| key.clone()));
    let names = maho_tools::env_scrub::present_host_handoff_env_names(present, windows);
    options
        .env
        .retain(|(key, _)| !maho_tools::env_scrub::is_host_handoff_env_name(key, windows));
    for name in names {
        if !options.env_remove.contains(&name) {
            options.env_remove.push(name);
        }
    }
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
    fn explicit_shell_kind_controls_arguments_and_missing_path_fails() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        for (name, args) in [
            ("cmd.exe", vec!["/c", "echo ready"]),
            ("pwsh", vec!["-NoProfile", "-Command", "echo ready"]),
            ("sh", vec!["-c", "echo ready"]),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, b"")?;
            let (options, stdin) =
                command_options("echo ready", Some(dir.path()), Some(path.to_str().unwrap()))?;
            assert_eq!(options.args, args);
            assert_eq!(options.cwd.as_deref(), Some(dir.path()));
            assert_eq!(stdin, None);
        }
        assert!(
            command_options(
                "echo ready",
                None,
                Some(dir.path().join("missing").to_str().unwrap())
            )
            .is_err()
        );
        Ok(())
    }
    #[test]
    fn command_env_puts_the_agent_bin_dir_on_path() -> std::io::Result<()> {
        let (options, _) = command_options("echo ready", None, None)?;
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
    /// senpi#5635/#7034: a PTY session never sees a host hand-off variable, including the
    /// internal-key namespace and the `MAHO_` brand aliases.
    #[test]
    fn host_handoff_names_are_removed_and_unset_from_the_pty_child() {
        let mut options = maho_pty::PtySessionOptions::new("/bin/sh".to_owned());
        options.env = vec![
            ("SENPI_RPC_HOST_GENERATION".to_owned(), "7".to_owned()),
            ("SENPI_RPC_HOST_INSTANCE_ID".to_owned(), "host-1".to_owned()),
            ("SENPI_RPC_INTERNAL_KEY_EXTRA".to_owned(), "9".to_owned()),
            ("MAHO_RPC_HOST_DAEMON_DIR".to_owned(), "/daemon".to_owned()),
            ("KEEP".to_owned(), "keep".to_owned()),
        ];
        withhold_host_handoff_env(&mut options);
        assert_eq!(options.env, [("KEEP".to_owned(), "keep".to_owned())]);
        for removed in [
            "SENPI_RPC_HOST_GENERATION",
            "SENPI_RPC_HOST_INSTANCE_ID",
            "SENPI_RPC_INTERNAL_KEY_EXTRA",
            "MAHO_RPC_HOST_DAEMON_DIR",
        ] {
            assert!(
                options.env_remove.iter().any(|name| name == removed),
                "{removed} must be unset explicitly: {:?}",
                options.env_remove
            );
        }
    }

    /// senpi#7901: a native PTY backend builds its child from the real process environment, so withholding a
    /// name from the options' env map cannot unset it; the options must also name it for removal.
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
        let (options, _) = command_options_withholding(
            "echo ready",
            None,
            shell,
            &["X_PTY_ENGINE_ONLY_PROBE".to_owned()],
        )?;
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

    #[test]
    fn legacy_wsl_bash_uses_stdin_transport() -> std::io::Result<()> {
        let shell = maho_tools::shell::shell_config_for_path("C:\\Windows\\System32\\bash.exe");
        let (options, stdin) = command_options_for_shell("echo ready", None, shell)?;
        assert_eq!(options.args, ["-s"]);
        assert_eq!(stdin, Some("echo ready\n".to_owned()));
        Ok(())
    }
    /// senpi 8b1f6709a9: on a Windows host Git Bash runs `nul` redirects as `/dev/null`, written after start for a
    /// stdin-transport bash too, while cmd.exe keeps its own `nul` device.
    #[cfg(windows)]
    #[test]
    fn a_windows_posix_shell_gets_nul_redirects_as_dev_null() -> std::io::Result<()> {
        let git_bash =
            maho_tools::shell::shell_config_for_path("C:\\Program Files\\Git\\bin\\bash.exe");
        let (options, _) = command_options_for_shell("echo kept 2>nul", None, git_bash)?;
        assert_eq!(options.args, ["-lc", "echo kept 2>/dev/null"]);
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
    fn git_bash_uses_login_command_mode() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("bash.exe");
        std::fs::write(&path, b"")?;
        let (options, stdin) = command_options("echo ready", None, Some(path.to_str().unwrap()))?;
        if cfg!(windows) {
            assert_eq!(options.args, ["-lc", "echo ready"]);
        } else {
            assert_eq!(options.args, ["-c", "echo ready"]);
        }
        assert_eq!(stdin, None);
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
