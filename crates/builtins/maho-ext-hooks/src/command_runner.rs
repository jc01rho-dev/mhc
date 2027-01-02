use crate::output_bounds::*;
use crate::plugin_loader::select_hook_command_for_platform;
use crate::safety::{build_hook_environment, resolve_hook_timeout_seconds};
use crate::types::{ExecutableHookHandler, SupportedHookEvent};
use maho_tools::definition::AbortSignal;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

/// How long the pipes may stay silent after the hook ended before a process that still holds them open is no longer
/// waited for: this many steps in a row. One long step could pass while the whole runtime stood still, and output
/// already in the pipe, such as the decision to block, would be lost.
const EXIT_OUTPUT_QUIET_STEPS: u32 = 5;
const EXIT_OUTPUT_STEP: Duration = Duration::from_millis(50);

pub struct CommandHookRunOptions<'a> {
    pub cwd: &'a Path,
    pub env_passthrough: &'a [String],
    pub output_policy: Option<&'a HookOutputPolicy>,
    pub signal: Option<&'a AbortSignal>,
    pub source_env: Option<&'a BTreeMap<String, String>>,
}
pub struct CommandHookRunResult {
    pub command: String,
    pub cwd: String,
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
    pub timed_out: bool,
    pub aborted: bool,
    pub duration_ms: f64,
    pub output_safety: HookOutputSafetyMetadata,
    pub timeout_seconds: f64,
    /// A plain `command` ran in cmd.exe because this Windows machine has no usable bash.
    pub without_bash: bool,
}

pub async fn run_command_hook(
    handler: &ExecutableHookHandler,
    input: &serde_json::Value,
    options: CommandHookRunOptions<'_>,
) -> std::io::Result<CommandHookRunResult> {
    let platform = if cfg!(windows) { "win32" } else { "linux" };
    let command = select_hook_command_for_platform(handler, platform);
    let start = Instant::now();
    let timeout_seconds = resolve_hook_timeout_seconds(handler).map_err(std::io::Error::other)?;
    if options.signal.is_some_and(AbortSignal::is_aborted) {
        return build_result(
            command,
            &options,
            start,
            None,
            None,
            false,
            true,
            timeout_seconds,
            Captured::default(),
            Captured::default(),
        );
    }
    let event: SupportedHookEvent = serde_json::from_value(
        input
            .get("event")
            .cloned()
            .unwrap_or(serde_json::Value::Null),
    )
    .map_err(std::io::Error::other)?;
    // Hooks run agent-triggered commands: declared credentials are withheld as for the bash tool (senpi#6820).
    let inherited: BTreeMap<String, String> =
        maho_tools::credential_proxy_holds::with_credential_proxy(maho_support::env_vars());
    let mut env = build_hook_environment(
        handler,
        event,
        options.source_env.unwrap_or(&inherited),
        options.env_passthrough,
    );
    // An environment the caller gives is complete.
    let non_utf8_env = if options.source_env.is_none() {
        crate::safety::non_utf8_hook_environment(options.env_passthrough)
    } else {
        Vec::new()
    };
    let (mut process, without_bash) =
        shell_process(command, handler.config.command_windows.is_some(), &mut env);
    process
        .current_dir(options.cwd)
        .env_clear()
        .envs(non_utf8_env)
        .envs(env)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    process.process_group(0);
    // CREATE_NEW_PROCESS_GROUP (0x200) is needed for group kill; CREATE_NO_WINDOW (0x0800_0000) stops
    // a console window from flashing on screen for every hook run, since hook output is captured.
    #[cfg(windows)]
    process.creation_flags(0x0000_0200 | 0x0800_0000);
    let child = process.spawn()?;
    let pid = child.id();
    let tracked_pid = pid.and_then(|pid| i32::try_from(pid).ok());
    if let Some(pid) = tracked_pid {
        maho_tools::shell::track_detached_child_pid(pid);
    }
    let result =
        run_spawned_hook(command, input, &options, start, timeout_seconds, child, pid).await;
    if let Some(pid) = tracked_pid {
        maho_tools::shell::untrack_detached_child_pid(pid);
    }
    result.map(|result| CommandHookRunResult {
        without_bash,
        ..result
    })
}

/// The process for a hook command, and whether it is a plain `command` that found no usable bash.
///
/// DIVERGENCE(hooks/command-runner.ts): upstream runs every command in cmd.exe on Windows. Here only
/// `commandWindows` does; a plain `command` is POSIX text for most hooks, so it runs in bash when
/// there is one and in cmd.exe otherwise.
#[cfg(windows)]
fn shell_process(
    command: &str,
    is_windows_command: bool,
    env: &mut std::collections::BTreeMap<String, String>,
) -> (tokio::process::Command, bool) {
    use maho_tools::shell::{find_system_windows_bash, get_shell_config};
    if !is_windows_command
        && let Some(bash) = bash_for_hook(get_shell_config(None), || {
            find_system_windows_bash().found.map(|(bash, _)| bash)
        })
    {
        let invocation =
            maho_tools::shell::shell_invocation(&bash.args, bash.command_transport, command);
        // `bash_for_hook` refuses stdin-transport shells (WSL), so the command is in argv or the environment.
        let mut process = tokio::process::Command::new(bash.shell);
        process.args(invocation.args);
        if let Some((name, value)) = invocation.env {
            // The caller clears the process environment and lays `env` over it, so the command variable goes there.
            maho_tools::shell::put_shell_command_env(env, name, &value);
        }
        return (process, false);
    }
    let cmd = std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
    let mut process = tokio::process::Command::new(cmd);
    // cmd.exe does not understand the `\"` escaping of `arg`, so the text is passed as written.
    process.raw_arg(format!("/d /s /c \"{command}\""));
    (process, !is_windows_command)
}

#[cfg(not(windows))]
fn shell_process(
    command: &str,
    _is_windows_command: bool,
    _env: &mut std::collections::BTreeMap<String, String>,
) -> (tokio::process::Command, bool) {
    let mut process = tokio::process::Command::new("/bin/sh");
    process.args(["-c", command]);
    (process, false)
}

/// The bash a plain `command` runs in on Windows: the default shell, else an installed Git Bash.
///
/// The default shell can be one the user configured, so it can be missing, WSL or no POSIX shell. WSL
/// bash is never used: it takes its script from standard input, where a hook gets its JSON, so the
/// command would not run and a blocking hook would pass.
#[cfg(any(windows, test))]
fn bash_for_hook(
    default_shell: Result<maho_tools::shell::ShellConfig, String>,
    installed_bash: impl FnOnce() -> Option<String>,
) -> Option<maho_tools::shell::ShellConfig> {
    use maho_tools::shell::{ShellConfig, ShellKind, is_wsl_launcher, shell_config_for_path};
    let is_usable = |config: &ShellConfig| {
        matches!(config.kind, Some(ShellKind::Bash | ShellKind::Sh))
            && !is_wsl_launcher(&config.shell)
            && config.command_transport != Some("stdin")
    };
    default_shell.ok().filter(is_usable).or_else(|| {
        installed_bash()
            .map(|path| shell_config_for_path(&path))
            .filter(is_usable)
    })
}

async fn run_spawned_hook(
    command: &str,
    input: &serde_json::Value,
    options: &CommandHookRunOptions<'_>,
    start: Instant,
    timeout_seconds: f64,
    mut child: tokio::process::Child,
    pid: Option<u32>,
) -> std::io::Result<CommandHookRunResult> {
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("hook stdout unavailable"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| std::io::Error::other("hook stderr unavailable"))?;
    let stdout_limit = options
        .output_policy
        .and_then(|p| p.max_stdout_bytes)
        .unwrap_or(DEFAULT_STDOUT_LIMIT_BYTES);
    let stderr_limit = options
        .output_policy
        .and_then(|p| p.max_stderr_bytes)
        .unwrap_or(DEFAULT_STDERR_LIMIT_BYTES);
    let stdout_capture = SharedCapture::default();
    let stderr_capture = SharedCapture::default();
    let out = tokio::spawn(capture_stream(
        stdout,
        stdout_limit,
        Arc::clone(&stdout_capture),
    ));
    let err = tokio::spawn(capture_stream(
        stderr,
        stderr_limit,
        Arc::clone(&stderr_capture),
    ));
    let payload = serde_json::to_vec(input).map_err(std::io::Error::other)?;
    let mut stdin = child.stdin.take();
    let write = async move {
        if let Some(stdin) = stdin.as_mut() {
            stdin.write_all(&payload).await?;
            stdin.shutdown().await?;
        }
        Ok::<(), std::io::Error>(())
    };
    tokio::pin!(write);
    let mut written = false;
    let timeout = tokio::time::sleep(
        Duration::try_from_secs_f64(timeout_seconds).map_err(std::io::Error::other)?,
    );
    tokio::pin!(timeout);
    let cancel = async {
        match options.signal {
            Some(signal) => signal.cancelled().await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(cancel);
    let (status, timed_out, mut aborted) = loop {
        tokio::select! {
            result=&mut write,if !written=>{written=true;if let Err(error)=result&&error.kind()!=std::io::ErrorKind::BrokenPipe {kill_child_tree(&mut child,pid).await?;child.wait().await?;return Err(error);}}
            status=child.wait()=>break (Some(status?),false,false),
            _=&mut timeout=>{
                #[cfg(windows)]
                if let Some(pid) = pid {
                    // Upstream #14727: a timed-out hook returns its timeout result without waiting
                    // for the tree cleanup, which owns the child until its tree is gone.
                    drop(detach_windows_tree_cleanup(child, pid));
                    break (None, true, false);
                }
                kill_child_tree(&mut child,pid).await?;break (Some(child.wait().await?),true,false)
            }
            _=&mut cancel=>{
                #[cfg(windows)]
                if let Some(pid) = pid {
                    drop(detach_windows_tree_cleanup(child, pid));
                    break (None, false, true);
                }
                kill_child_tree(&mut child,pid).await?;break (Some(child.wait().await?),false,true)
            }
        }
    };
    let readers = [out.abort_handle(), err.abort_handle()];
    let killed = timed_out || aborted;
    // Without a status the tree cleanup was detached: a descendant still holding an inherited output handle
    // would keep the pipes open, so the result carries what was read so far (upstream #14727).
    if status.is_some() {
        let rest = async {
            tokio::try_join!(async { out.await.map_err(std::io::Error::other)? }, async {
                err.await.map_err(std::io::Error::other)?
            },)
        };
        tokio::pin!(rest);
        let bytes_read = || read_bytes(&stdout_capture) + read_bytes(&stderr_capture);
        // A process the hook left behind can hold the pipes open for as long as it lives.
        let mut quiet_steps = 0;
        while quiet_steps < EXIT_OUTPUT_QUIET_STEPS {
            let before = bytes_read();
            tokio::select! {
                result = &mut rest => {
                    result?;
                    break;
                }
                // After a kill only a process that left the tree can still write: do not follow it.
                () = tokio::time::sleep(EXIT_OUTPUT_STEP) => {
                    let quiet = killed || bytes_read() == before;
                    quiet_steps = if quiet { quiet_steps + 1 } else { 0 };
                }
                // The hook ended by itself, so its exit code stands even when the timeout ends this wait.
                () = &mut timeout, if !killed => break,
                () = &mut cancel, if !killed => {
                    aborted = true;
                    break;
                }
            }
        }
    }
    // After a hook that ended by itself the readers go on: a process it left behind would die writing to a closed pipe.
    if killed {
        for reader in readers {
            reader.abort();
        }
    }
    let stdout = take_capture(&stdout_capture);
    let stderr = take_capture(&stderr_capture);
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        status.and_then(|status| status.signal()).map(|signal| {
            nix::sys::signal::Signal::try_from(signal).map_or_else(
                |_| format!("SIG{signal}"),
                |signal| signal.as_str().to_owned(),
            )
        })
    };
    #[cfg(not(unix))]
    let signal = None;
    build_result(
        command,
        options,
        start,
        if timed_out || aborted {
            None
        } else {
            status.and_then(|status| status.code())
        },
        signal,
        timed_out,
        aborted,
        timeout_seconds,
        stdout,
        stderr,
    )
}

/// Upstream #14727: the cleanup of a timed-out hook's process tree runs after the caller already
/// has its result. The task owns the child until it is reaped: the open handle keeps its pid from
/// being recycled while the explicit-PID `taskkill` runs. Callers drop the handle; tests await it.
#[cfg(windows)]
fn detach_windows_tree_cleanup(
    mut child: tokio::process::Child,
    pid: u32,
) -> tokio::task::JoinHandle<std::io::Result<()>> {
    tokio::spawn(async move {
        kill_windows_tree(&mut child, pid).await?;
        child.wait().await?;
        Ok(())
    })
}

/// Ends `pid` and its creation-time-checked descendants by explicit `/PID` (upstream #14727).
/// `taskkill /T` also ends an older unrelated process whose recorded parent pid was recycled, so
/// it is never used. The process list is read while the owned process is still alive, since the
/// root's creation time is what proves a descendant is its own.
#[cfg(windows)]
async fn kill_windows_tree(child: &mut tokio::process::Child, pid: u32) -> std::io::Result<()> {
    // The listing is a synchronous Win32 snapshot, so it runs on the blocking pool.
    let args = tokio::task::spawn_blocking(move || {
        maho_tools::shell::windows_tree_kill_taskkill_args(pid)
    })
    .await
    .map_err(std::io::Error::other)?;
    if !args.is_empty() {
        let env = maho_support::env_vars().collect();
        for taskkill in maho_tools::shell::windows_taskkill_candidates(&env) {
            let status = tokio::process::Command::new(taskkill)
                .args(&args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .await;
            if matches!(status, Ok(status) if status.success() || status.code()==Some(128)) {
                return Ok(());
            }
        }
    }
    // Without a checked plan no descendant is signalled; the owned process is still ended through
    // its own handle, which cannot name a recycled pid.
    child.start_kill()
}

async fn kill_child_tree(
    child: &mut tokio::process::Child,
    pid: Option<u32>,
) -> std::io::Result<()> {
    #[cfg(unix)]
    if let Some(pid) = pid {
        let pid = i32::try_from(pid).map_err(std::io::Error::other)?;
        match nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGKILL,
        ) {
            Ok(()) => {}
            Err(nix::errno::Errno::ESRCH) => {}
            Err(error) => return Err(std::io::Error::other(error)),
        }
        return Ok(());
    }
    #[cfg(windows)]
    if let Some(pid) = pid {
        return kill_windows_tree(child, pid).await;
    }
    child.start_kill()
}

#[derive(Default)]
struct Captured {
    text: String,
    total_bytes: usize,
    kept_bytes: usize,
}
/// Shared with the reader task so a result can carry the output read so far without its EOF.
type SharedCapture = Arc<Mutex<Captured>>;
fn take_capture(captured: &SharedCapture) -> Captured {
    std::mem::take(&mut *captured.lock().unwrap_or_else(PoisonError::into_inner))
}
fn read_bytes(captured: &SharedCapture) -> usize {
    captured
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .total_bytes
}
async fn capture_stream(
    mut stream: impl AsyncRead + Unpin,
    limit: usize,
    captured: SharedCapture,
) -> std::io::Result<()> {
    let mut buffer = [0; 8192];
    loop {
        let bytes = stream.read(&mut buffer).await?;
        if bytes == 0 {
            return Ok(());
        }
        let mut kept = captured.lock().unwrap_or_else(PoisonError::into_inner);
        kept.total_bytes += bytes;
        let keep = bytes.min(limit.saturating_sub(kept.kept_bytes));
        kept.text
            .push_str(&String::from_utf8_lossy(&buffer[..keep]));
        kept.kept_bytes += keep;
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "mirrors upstream result builder's complete exit and capture record"
)]
fn build_result(
    command: &str,
    options: &CommandHookRunOptions<'_>,
    start: Instant,
    exit_code: Option<i32>,
    signal: Option<String>,
    timed_out: bool,
    aborted: bool,
    timeout_seconds: f64,
    stdout: Captured,
    stderr: Captured,
) -> std::io::Result<CommandHookRunResult> {
    let stdout = apply_hook_output_safety(
        HookStream::Stdout,
        &stdout.text,
        options.output_policy,
        Some(CaptureMetadata {
            original_bytes: stdout.total_bytes,
            truncated: stdout.total_bytes > stdout.kept_bytes,
        }),
    )?;
    let stderr = apply_hook_output_safety(
        HookStream::Stderr,
        &stderr.text,
        options.output_policy,
        Some(CaptureMetadata {
            original_bytes: stderr.total_bytes,
            truncated: stderr.total_bytes > stderr.kept_bytes,
        }),
    )?;
    Ok(CommandHookRunResult {
        command: command.to_owned(),
        cwd: options.cwd.to_string_lossy().into_owned(),
        stdout: stdout.text,
        stderr: stderr.text,
        exit_code,
        signal,
        timed_out,
        aborted,
        duration_ms: start.elapsed().as_secs_f64() * 1000.0,
        output_safety: HookOutputSafetyMetadata {
            stdout: stdout.safety,
            stderr: stderr.safety,
        },
        timeout_seconds,
        without_bash: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::parse_hook_config;
    use crate::types::{HookDiscoveryTiming, HookSourceMetadata, HookSourceScope};
    use serde_json::json;
    fn handler(command: &str) -> ExecutableHookHandler {
        parse_hook_config(
            &json!({"hooks":{"PreToolUse":[{"hooks":[{"type":"command","command":command}]}]}}),
            &HookSourceMetadata {
                scope: HookSourceScope::Project,
                source_path: "/repo/hooks.json".to_owned(),
                display_order: 1,
                discovered_at: HookDiscoveryTiming::PreSession,
                plugin_root: None,
                manifest_path: None,
                plugin_env: None,
            },
        )
        .executable_handlers
        .remove(0)
    }
    fn options(path: &Path) -> CommandHookRunOptions<'_> {
        CommandHookRunOptions {
            cwd: path,
            env_passthrough: &[],
            output_policy: None,
            signal: None,
            source_env: None,
        }
    }
    #[tokio::test]
    async fn stdin_stdout_stderr_exit_metadata() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let result = run_command_hook(
            &handler("cat; printf stderr-marker >&2; exit 7"),
            &json!({"event":"PreToolUse","toolName":"Bash"}),
            options(dir.path()),
        )
        .await?;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&result.stdout)
                .map_err(std::io::Error::other)?,
            json!({"event":"PreToolUse","toolName":"Bash"})
        );
        assert_eq!(result.stderr, "stderr-marker");
        assert_eq!(result.exit_code, Some(7));
        assert!(!result.aborted && !result.timed_out);
        Ok(())
    }
    /// A process the hook left behind holds the pipes for longer than the test may take.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_process_left_behind_does_not_hold_the_result_back() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let result = tokio::time::timeout(
            Duration::from_secs(60),
            run_command_hook(
                &handler("sleep 300 & echo $!; exit 3"),
                &json!({"event":"PreToolUse"}),
                options(dir.path()),
            ),
        )
        .await
        .expect("the hook ended long ago")?;
        // Still there to be killed.
        kill_left_behind(&result)?;
        assert_eq!(result.exit_code, Some(3));
        assert!(!result.aborted && !result.timed_out);
        Ok(())
    }
    /// Ends the process whose pid is the only number on the hook's stdout.
    #[cfg(unix)]
    fn kill_left_behind(result: &CommandHookRunResult) -> std::io::Result<()> {
        let mut words = result.stdout.split_whitespace();
        let pid = words.find_map(|word| word.parse().ok()).expect("a pid");
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGKILL,
        )
        .map_err(std::io::Error::other)
    }
    /// The hook's own exit code stands when only a chatty process it left behind meets the timeout.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_timeout_ends_the_wait_for_a_process_that_keeps_writing() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut hook = handler("(while :; do sleep 0.02; echo x; done) & echo $!; exit 3");
        hook.config.timeout = Some(2.0);
        let result = tokio::time::timeout(
            Duration::from_secs(60),
            run_command_hook(&hook, &json!({"event":"PreToolUse"}), options(dir.path())),
        )
        .await
        .expect("the timeout ends the wait")?;
        kill_left_behind(&result)?;
        assert_eq!(result.exit_code, Some(3));
        assert!(!result.aborted && !result.timed_out);
        Ok(())
    }
    #[cfg(windows)]
    #[tokio::test]
    async fn command_windows_runs_in_cmd_with_its_quotes() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut hook = handler("exit 1");
        hook.config.command_windows = Some(r#"echo "%ComSpec%" & exit 4"#.to_owned());
        let result =
            run_command_hook(&hook, &json!({"event":"PreToolUse"}), options(dir.path())).await?;
        assert_eq!(result.exit_code, Some(4));
        assert!(result.stdout.starts_with('"'), "{}", result.stdout);
        assert!(!result.stdout.contains("%ComSpec%"), "{}", result.stdout);
        assert!(!result.without_bash);
        Ok(())
    }
    const GIT_BASH: &str = r"C:\Program Files\Git\bin\bash.exe";
    /// Default shells a hook must not run in, and the error for a configured shell that is missing.
    fn unusable_default_shells() -> Vec<Result<maho_tools::shell::ShellConfig, String>> {
        let mut shells: Vec<_> = [
            r"C:\Windows\System32\bash.exe",
            r"C:\Windows\Sysnative\bash.exe",
            r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\bash.exe",
            r"C:\Windows\System32\cmd.exe",
        ]
        .map(|path| Ok(maho_tools::shell::shell_config_for_path(path)))
        .into();
        shells.push(Err("the configured shell is missing".to_owned()));
        shells
    }
    #[test]
    fn hooks_use_installed_git_bash_when_the_configured_shell_is_unusable() {
        for shell in unusable_default_shells() {
            let label = format!("{shell:?}");
            let bash = bash_for_hook(shell, || Some(GIT_BASH.to_owned())).expect("Git Bash");
            assert_eq!(bash.shell, GIT_BASH, "{label}");
            if cfg!(windows) {
                assert_eq!(
                    bash.args,
                    ["-c", maho_tools::shell::RUN_COMMAND_FROM_ENV],
                    "{label}"
                );
                assert_eq!(bash.command_transport, Some("env"), "{label}");
            } else {
                assert_eq!(bash.args, ["-c"], "{label}");
                assert_eq!(bash.command_transport, None, "{label}");
            }
        }
    }
    #[test]
    fn hooks_never_run_in_wsl_bash() {
        for shell in unusable_default_shells() {
            let label = format!("{shell:?}");
            assert_eq!(bash_for_hook(shell, || None), None, "{label}");
        }
        let wsl = r"C:\Windows\System32\bash.exe";
        assert_eq!(
            bash_for_hook(Err("none".to_owned()), || Some(wsl.to_owned())),
            None
        );
    }
    #[test]
    fn hooks_use_a_usable_default_shell_without_another_lookup() {
        let msys = maho_tools::shell::shell_config_for_path(r"D:\msys64\usr\bin\bash.exe");
        let chosen = bash_for_hook(Ok(msys.clone()), || panic!("looked for another bash"));
        assert_eq!(chosen, Some(msys));
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn a_value_that_is_not_utf8_reaches_a_hook_only_by_an_allowed_name() -> std::io::Result<()>
    {
        use maho_support::test_env::{has_not_utf8_variables, report_command};
        if !has_not_utf8_variables(concat!(
            module_path!(),
            "::a_value_that_is_not_utf8_reaches_a_hook_only_by_an_allowed_name"
        )) {
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let hook = handler(&report_command("DATA", "DB_PASSWORD"));
        let event = json!({"event":"PreToolUse"});
        let allowed = ["DATA".to_owned()];
        let given = BTreeMap::new();
        for (env_passthrough, source_env, expected) in [
            (&[][..], None, "none|none"),
            (&allowed[..], None, "data|none"),
            (&allowed[..], Some(&given), "none|none"),
        ] {
            let options = CommandHookRunOptions {
                env_passthrough,
                source_env,
                ..options(dir.path())
            };
            let result = run_command_hook(&hook, &event, options).await?;
            assert_eq!(result.stdout, expected);
        }
        Ok(())
    }
    #[tokio::test]
    async fn invalid_timeout_prevents_spawn() {
        let mut hook = handler("exit 0");
        hook.config.timeout = Some(0.0);
        assert!(
            run_command_hook(
                &hook,
                &json!({"event":"SessionStart"}),
                options(Path::new("/tmp"))
            )
            .await
            .is_err()
        );
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_kills_process_group() -> std::io::Result<()> {
        let mut hook = handler("while :; do :; done");
        hook.config.timeout = Some(0.02);
        let dir = tempfile::tempdir()?;
        let result =
            run_command_hook(&hook, &json!({"event":"SessionStart"}), options(dir.path())).await?;
        assert!(result.timed_out);
        assert_eq!(result.exit_code, None);
        Ok(())
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_interrupts_a_child_that_never_reads_large_stdin() -> std::io::Result<()> {
        let mut hook = handler("while :; do :; done");
        hook.config.timeout = Some(0.02);
        let dir = tempfile::tempdir()?;
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            run_command_hook(
                &hook,
                &json!({"event":"UserPromptSubmit","prompt":"x".repeat(1_000_000)}),
                options(dir.path()),
            ),
        )
        .await
        .map_err(std::io::Error::other)??;
        assert!(result.timed_out);
        assert_eq!(result.exit_code, None);
        Ok(())
    }
    #[tokio::test]
    async fn already_aborted_never_spawns() -> std::io::Result<()> {
        let signal = AbortSignal::default();
        signal.abort();
        let mut opts = options(Path::new("/tmp"));
        opts.signal = Some(&signal);
        let result =
            run_command_hook(&handler("exit 9"), &json!({"event":"SessionStart"}), opts).await?;
        assert!(result.aborted);
        assert_eq!(result.exit_code, None);
        Ok(())
    }
    #[tokio::test]
    async fn capture_caps_before_concatenation() -> std::io::Result<()> {
        let shared = SharedCapture::default();
        capture_stream(&vec![b'x'; 4096][..], 128, Arc::clone(&shared)).await?;
        let captured = take_capture(&shared);
        assert_eq!(captured.total_bytes, 4096);
        assert_eq!(captured.kept_bytes, 128);
        assert_eq!(captured.text.len(), 128);
        Ok(())
    }
    #[test]
    fn windows_command_selection() {
        let mut hook = handler("posix");
        hook.config.command_windows = Some("windows".to_owned());
        assert_eq!(select_hook_command_for_platform(&hook, "win32"), "windows");
        assert_eq!(select_hook_command_for_platform(&hook, "darwin"), "posix");
    }

    /// Upstream #14727 on Windows: a hook tree is ended by explicit, creation-time-checked pids.
    /// Every process of the tree inherits the shell's stdout, so that pipe reaching end of file
    /// proves no descendant survived.
    #[cfg(windows)]
    mod windows_tree {
        use super::*;

        const BOUND: Duration = Duration::from_secs(60);

        /// A shell whose background descendant inherits its stdout, returned once that
        /// descendant was started, with the stdout pipe the caller watches for end of file.
        async fn shell_with_descendant()
        -> std::io::Result<(tokio::process::Child, u32, tokio::process::ChildStdout)> {
            let shell = maho_tools::shell::get_shell_config(None).map_err(std::io::Error::other)?;
            let invocation = maho_tools::shell::shell_invocation(
                &shell.args,
                shell.command_transport,
                "sleep 120 & echo ready; wait",
            );
            let mut child = tokio::process::Command::new(shell.shell);
            child
                .args(invocation.args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true);
            if let Some((name, value)) = invocation.env {
                child.env(name, value);
            }
            let mut child = child.spawn()?;
            let pid = child
                .id()
                .ok_or_else(|| std::io::Error::other("shell pid unavailable"))?;
            let mut stdout = child
                .stdout
                .take()
                .ok_or_else(|| std::io::Error::other("shell stdout unavailable"))?;
            let mut ready = [0; 5];
            tokio::time::timeout(BOUND, stdout.read_exact(&mut ready))
                .await
                .map_err(std::io::Error::other)??;
            assert_eq!(&ready, b"ready");
            Ok((child, pid, stdout))
        }

        async fn assert_pipe_closes(
            mut stdout: tokio::process::ChildStdout,
        ) -> std::io::Result<()> {
            let mut rest = Vec::new();
            tokio::time::timeout(BOUND, stdout.read_to_end(&mut rest))
                .await
                .map_err(std::io::Error::other)??;
            Ok(())
        }

        #[tokio::test]
        async fn detached_cleanup_ends_the_root_and_its_descendants() -> std::io::Result<()> {
            // Given: a live tree whose descendant holds the inherited stdout.
            let (child, pid, stdout) = shell_with_descendant().await?;
            // When: the detached cleanup that a timed-out hook leaves behind runs to its end.
            tokio::time::timeout(BOUND, detach_windows_tree_cleanup(child, pid))
                .await
                .map_err(std::io::Error::other)?
                .map_err(std::io::Error::other)??;
            // Then: the root was listed before it ended, so its descendant was ended too.
            assert_pipe_closes(stdout).await
        }

        #[tokio::test]
        async fn kill_child_tree_ends_descendants_by_explicit_pid() -> std::io::Result<()> {
            // Given: a live tree whose descendant holds the inherited stdout.
            let (mut child, pid, stdout) = shell_with_descendant().await?;
            // When: the tree is ended in line, as after a failed stdin write.
            kill_child_tree(&mut child, Some(pid)).await?;
            tokio::time::timeout(BOUND, child.wait())
                .await
                .map_err(std::io::Error::other)??;
            // Then: no process of the tree keeps the pipe open.
            assert_pipe_closes(stdout).await
        }

        #[tokio::test]
        async fn an_unlisted_root_still_ends_the_owned_process() -> std::io::Result<()> {
            // Given: an owned process and a root pid absent from the process list, so the plan
            // names nothing.
            let mut child = tokio::process::Command::new("ping")
                .args(["-n", "120", "127.0.0.1"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .spawn()?;
            // When: the tree kill runs with that empty plan.
            kill_windows_tree(&mut child, u32::MAX).await?;
            // Then: no pid was signalled, but the owned process ended through its own handle.
            let status = tokio::time::timeout(BOUND, child.wait())
                .await
                .map_err(std::io::Error::other)??;
            assert!(!status.success());
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn timed_out_hook_returns_while_a_descendant_holds_its_output() -> std::io::Result<()>
        {
            // Given: a hook whose background descendant outlives the hook timeout and holds the
            // inherited stdout and stderr.
            let mut hook = handler("sleep 120 & wait");
            hook.config.timeout = Some(1.0);
            let dir = tempfile::tempdir()?;
            // When: the hook times out.
            let result = tokio::time::timeout(
                BOUND,
                run_command_hook(&hook, &json!({"event":"SessionStart"}), options(dir.path())),
            )
            .await
            .map_err(std::io::Error::other)??;
            // Then: the timeout result arrives without waiting for the pipes to close.
            assert!(result.timed_out);
            assert_eq!(result.exit_code, None);
            Ok(())
        }
    }
}
