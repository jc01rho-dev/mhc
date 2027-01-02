use crate::{
    definition::*,
    model_only_text::{empty_output_placeholder, model_only_text},
    output_accumulator::{OutputAccumulator, OutputAccumulatorOptions, OutputSnapshot},
    truncate::*,
};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// Which pipe a chunk came from (senpi `onData(data, stream)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BashStream {
    Stdout,
    Stderr,
}
pub type BashDataCallback = Arc<dyn Fn(&[u8], BashStream) -> Result<(), ToolError> + Send + Sync>;
pub struct BashExecOptions {
    pub on_data: BashDataCallback,
    /// Ask the operations to redact credential-shaped output (honoured by the tool, forwarded to child runtimes).
    pub redact_secrets_in_output: bool,
    pub signal: AbortSignal,
    pub timeout: Option<f64>,
    pub env: BTreeMap<String, String>,
    /// The inherited variables that `env` cannot hold (`env_scrub::non_utf8_env`). Only a command that
    /// starts on this machine with exactly `env` gets them.
    pub non_utf8_env: Vec<(String, std::ffi::OsString)>,
    /// The session the command runs for; a local host attests the spawned shell to it (senpi#6972).
    pub session_id: Option<String>,
}
pub struct BashExit {
    pub exit_code: Option<i32>,
}
pub trait BashOperations: Send + Sync {
    fn exec<'a>(
        &'a self,
        command: &'a str,
        cwd: &'a Path,
        options: BashExecOptions,
    ) -> ToolFuture<'a, BashExit>;
}
pub type ShellConfigResolver =
    Arc<dyn Fn() -> Result<crate::shell::ShellConfig, ToolError> + Send + Sync>;
pub struct LocalShellOperations {
    pub shell_name: String,
    pub resolve_shell_config: ShellConfigResolver,
}
pub fn resolve_timeout_ms(timeout: Option<f64>) -> Result<Option<Duration>, ToolError> {
    match timeout {
        None => Ok(None),
        Some(seconds) if !seconds.is_finite() || seconds <= 0.0 => Err(ToolError::Message(
            "Invalid timeout: must be a finite number of seconds".into(),
        )),
        Some(seconds) if seconds * 1000.0 > 2_147_483_647.0 => Err(ToolError::Message(
            "Invalid timeout: maximum is 2147483.647 seconds".into(),
        )),
        Some(seconds) => Ok(Some(Duration::from_secs_f64(seconds))),
    }
}
const EXIT_STDIO_GRACE: Duration = Duration::from_millis(250);
const ABORT_EXIT_GRACE: Duration = Duration::from_millis(5000);
async fn read_pipe(
    pipe: &mut Option<impl tokio::io::AsyncRead + Unpin>,
    buffer: &mut [u8],
) -> std::io::Result<usize> {
    use tokio::io::AsyncReadExt;
    match pipe.as_mut() {
        Some(pipe) => pipe.read(buffer).await,
        None => std::future::pending().await,
    }
}
async fn sleep_until_some(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}
impl BashOperations for LocalShellOperations {
    fn exec<'a>(
        &'a self,
        command: &'a str,
        cwd: &'a Path,
        options: BashExecOptions,
    ) -> ToolFuture<'a, BashExit> {
        Box::pin(async move {
            use crate::shell::{
                kill_process_tree, note_detached_child_exited, prune_tracked_detached_children,
                track_detached_child_pid,
            };
            let timeout = resolve_timeout_ms(options.timeout)?;
            if options.signal.is_aborted() {
                return Err(ToolError::Message("aborted".into()));
            }
            let shell_config = (self.resolve_shell_config)()?;
            if tokio::fs::metadata(cwd).await.is_err() {
                return Err(ToolError::Message(format!(
                    "Working directory does not exist: {}\nCannot execute {} commands.",
                    cwd.display(),
                    self.shell_name
                )));
            }
            let invocation = crate::shell::shell_invocation(
                &shell_config.args,
                shell_config.command_transport,
                command,
            );
            let command_from_stdin = invocation.stdin.is_some();
            let mut env = options.env;
            if let Some((name, value)) = &invocation.env {
                crate::shell::put_shell_command_env(&mut env, name, value);
            }
            let mut process = tokio::process::Command::new(&shell_config.shell);
            process.args(&invocation.args);
            process
                .current_dir(cwd)
                .env_clear()
                .envs(options.non_utf8_env)
                .envs(&env)
                .stdin(if command_from_stdin {
                    std::process::Stdio::piped()
                } else {
                    std::process::Stdio::null()
                })
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            #[cfg(unix)]
            process.process_group(0);
            #[cfg(windows)]
            process.creation_flags(crate::shell::CREATE_NO_WINDOW);
            let mut child = process
                .spawn()
                .map_err(|e| ToolError::Message(e.to_string()))?;
            if let Some(input) = invocation.stdin
                && let Some(mut stdin) = child.stdin.take()
            {
                tokio::spawn(async move {
                    use tokio::io::AsyncWriteExt;
                    let _ignored_stdin_error = async {
                        stdin.write_all(input.as_bytes()).await?;
                        stdin.shutdown().await
                    }
                    .await;
                });
            }
            let attestation = match (child.id(), options.session_id.as_deref()) {
                (Some(pid), Some(session_id)) => {
                    crate::session_spawn_attestation::attest_session_spawn_in_store(session_id, pid)
                }
                _ => None,
            };
            let pid = child.id().and_then(|pid| i32::try_from(pid).ok());
            if let Some(pid) = pid {
                track_detached_child_pid(pid);
            }
            let (mut stdout, mut stderr) = (child.stdout.take(), child.stderr.take());
            let (mut out, mut err) = ([0u8; 8192], [0u8; 8192]);
            let timeout_deadline = timeout.map(|timeout| tokio::time::Instant::now() + timeout);
            let mut timed_out = false;
            let mut killed = false;
            let mut callback_error = None;
            let mut exit: Option<Option<i32>> = None;
            let mut idle = None;
            let mut abort_deadline = None;
            let wait_result: Result<Option<i32>, ToolError> = loop {
                if stdout.is_none()
                    && stderr.is_none()
                    && let Some(code) = exit
                {
                    break Ok(code);
                }
                let mut abort = false;
                tokio::select! {
                    status = child.wait(), if exit.is_none() => match status {
                        Ok(status) => {
                            #[cfg(unix)]
                            let code = { use std::os::unix::process::ExitStatusExt; status.code().or_else(|| status.signal().map(|signal| 128 + signal)) };
                            #[cfg(not(unix))]
                            let code = status.code();
                            exit = Some(Some(code.unwrap_or(1))); idle = Some(tokio::time::Instant::now() + EXIT_STDIO_GRACE);
                        },
                        Err(error) => break Err(ToolError::Message(error.to_string())),
                    },
                    read = read_pipe(&mut stdout, &mut out), if stdout.is_some() => match read {
                        Ok(0) | Err(_) => stdout = None,
                        Ok(count) => {
                            if exit.is_some() { idle = Some(tokio::time::Instant::now() + EXIT_STDIO_GRACE); }
                            if callback_error.is_none() && let Err(error) = (options.on_data)(&out[..count], BashStream::Stdout) { callback_error = Some(error); abort = true; }
                        },
                    },
                    read = read_pipe(&mut stderr, &mut err), if stderr.is_some() => match read {
                        Ok(0) | Err(_) => stderr = None,
                        Ok(count) => {
                            if exit.is_some() { idle = Some(tokio::time::Instant::now() + EXIT_STDIO_GRACE); }
                            if callback_error.is_none() && let Err(error) = (options.on_data)(&err[..count], BashStream::Stderr) { callback_error = Some(error); abort = true; }
                        },
                    },
                    () = sleep_until_some(timeout_deadline), if timeout_deadline.is_some() && !killed => { timed_out = true; abort = true; },
                    () = options.signal.cancelled(), if !killed => abort = true,
                    () = sleep_until_some(idle), if idle.is_some() => break Ok(exit.flatten()),
                    () = sleep_until_some(abort_deadline), if abort_deadline.is_some() => break Ok(exit.flatten()),
                }
                if abort && !killed {
                    if let Some(pid) = pid {
                        kill_process_tree(pid);
                    }
                    killed = true;
                    stdout = None;
                    stderr = None;
                    if let Some(code) = exit {
                        break Ok(code);
                    }
                    abort_deadline = Some(tokio::time::Instant::now() + ABORT_EXIT_GRACE);
                }
            };
            if let Some(pid) = pid {
                if exit.is_some() || matches!(child.try_wait(), Ok(Some(_))) {
                    note_detached_child_exited(pid);
                    if let Some(attestation) = attestation {
                        attestation.release();
                    }
                } else {
                    tokio::spawn(async move {
                        let _exit_status = child.wait().await;
                        note_detached_child_exited(pid);
                        if let Some(attestation) = attestation {
                            attestation.release();
                        }
                    });
                }
            }
            prune_tracked_detached_children();
            let exit_code = wait_result?;
            if let Some(error) = callback_error {
                return Err(error);
            }
            if options.signal.is_aborted() {
                return Err(ToolError::Message("aborted".into()));
            }
            if timed_out {
                return Err(ToolError::Message(format!(
                    "timeout:{}",
                    options.timeout.unwrap_or_default()
                )));
            }
            Ok(BashExit { exit_code })
        })
    }
}
/// Shared process execution used by the built-in shell tools.
pub fn create_local_shell_operations(
    shell_name: &str,
    resolve_shell_config: ShellConfigResolver,
) -> LocalShellOperations {
    LocalShellOperations {
        shell_name: shell_name.into(),
        resolve_shell_config,
    }
}
/// Git Bash turns a cmd.exe-style `>nul` into a literal `nul` file; this routes such redirects to
/// `/dev/null` before the command reaches the shell (senpi#3765). The shell kind decides (senpi
/// 8b1f6709a9 `commandForShell`): cmd.exe and PowerShell keep their own `nul` device, a command with
/// no `nul` runs as written without resolving the shell, and a shell that cannot be resolved maps
/// nothing (the inner operations report that failure themselves).
pub struct WindowsNulBashOperations<T: BashOperations> {
    inner: T,
    resolve_shell_config: ShellConfigResolver,
}
impl<T: BashOperations> BashOperations for WindowsNulBashOperations<T> {
    fn exec<'a>(
        &'a self,
        command: &'a str,
        cwd: &'a Path,
        options: BashExecOptions,
    ) -> ToolFuture<'a, BashExit> {
        Box::pin(async move {
            // This wrapper is installed only on a Windows host, the machine the shell runs on.
            let mapped = crate::windows_nul_redirect::command_for_shell(command, true, || {
                (self.resolve_shell_config)()
                    .ok()
                    .and_then(|shell| shell.kind)
            });
            self.inner.exec(&mapped, cwd, options).await
        })
    }
}
/// The core bash tool's parameter schema; a session whose `bash` tool carries exactly this is on core bash, not a
/// terminal-owned one (senpi#5345).
pub fn core_bash_parameters() -> serde_json::Value {
    json!({"type":"object","properties":{"command":{"type":"string","description":"Shell command to execute"},"timeout":{"type":"number","description":"Timeout in seconds (optional)"}},"required":["command"]})
}
pub fn create_local_bash_operations(shell: Option<&str>) -> Arc<dyn BashOperations> {
    let shell_path = shell.map(str::to_owned);
    let resolve_shell_config: ShellConfigResolver = Arc::new(move || {
        crate::shell::get_shell_config(shell_path.as_deref()).map_err(ToolError::Message)
    });
    let operations = create_local_shell_operations("bash", Arc::clone(&resolve_shell_config));
    if cfg!(windows) {
        return Arc::new(WindowsNulBashOperations {
            inner: operations,
            resolve_shell_config,
        });
    }
    Arc::new(operations)
}
#[derive(Clone)]
pub struct BashSpawnContext {
    pub command: String,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    /// The inherited variables whose value is not UTF-8. While a spawn hook runs, `env` shows them as
    /// text; one that the hook removes or changes there is dropped here.
    pub non_utf8_env: Vec<(String, std::ffi::OsString)>,
}
pub type BashSpawnHook =
    Arc<dyn Fn(BashSpawnContext) -> Result<BashSpawnContext, ToolError> + Send + Sync>;
/// `getShellEnv()` supplier; maho-core injects the agent-bin-on-PATH env (it owns `getBinDir`).
pub type ShellEnvProvider = Arc<dyn Fn() -> BTreeMap<String, String> + Send + Sync>;
/// The inherited environment as text. A variable that is not UTF-8 is left out, as
/// [`maho_support::env_vars`] leaves it: the child gets the value itself beside this map
/// (`env_scrub::non_utf8_env`).
pub(crate) fn ambient_env() -> BTreeMap<String, String> {
    maho_support::env_vars().collect()
}

/// Applies optional secret-scrubbing passthrough and always withholds the given engine-only names.
fn scrub_bash_env(
    env: &mut BTreeMap<String, String>,
    passthrough: Option<&[String]>,
    engine_only: &[String],
) {
    // senpi#5635: the last gate before the child keeps every host hand-off name out, including
    // names an explicit environment or a spawn hook added after the shell environment was built.
    crate::env_scrub::child_environment_of(env);
    if let Some(passthrough) = passthrough {
        crate::env_scrub::scrub_secrets(env, passthrough);
    }
    crate::env_scrub::withhold_names(env, engine_only);
}

#[derive(Default, Clone)]
pub struct BashToolOptions {
    /// Redact credential-shaped output before streaming or spilling. Default: false.
    pub redact_secrets_in_output: bool,
    pub operations: Option<Arc<dyn BashOperations>>,
    pub command_prefix: Option<String>,
    pub shell_path: Option<String>,
    pub expose_session_environment: Option<bool>,
    pub spawn_hook: Option<BashSpawnHook>,
    pub shell_env: Option<ShellEnvProvider>,
    /// SAFETY-DIVERGENCE(senpi tools/bash.ts): `Some(passthrough)` scrubs secret-looking variables from
    /// the final spawn environment, keeping the listed names; `None` leaves the environment untouched.
    pub env_passthrough: Option<Vec<String>>,
    /// Opt-in OS write-confinement (`bashSandbox`); `None` is the same as `Off`.
    pub sandbox: Option<crate::bash_sandbox::BashSandboxMode>,
    /// Agent dir that holds the sandbox's writable `sessions`/`cache` and private `tmp/bash-<session>` dirs.
    pub sandbox_agent_dir: Option<PathBuf>,
}
#[derive(Deserialize)]
pub struct BashToolInput {
    pub command: String,
    pub timeout: Option<f64>,
}
#[derive(Clone)]
pub struct ShellToolConfig {
    pub name: String,
    pub shell_name: String,
    pub prompt_snippet: String,
    pub temp_file_prefix: String,
}
pub fn resolve_spawn_context(
    command: String,
    cwd: PathBuf,
    hook: Option<&BashSpawnHook>,
    expose: bool,
    context: Option<&dyn ToolContext>,
    shell_env: Option<&ShellEnvProvider>,
) -> Result<BashSpawnContext, ToolError> {
    let mut env: BTreeMap<_, _> = shell_env.map_or_else(
        || crate::bash_executor::with_kill_guard_env(ambient_env()),
        |shell_env| shell_env(),
    );
    for key in crate::env_scrub::SESSION_ENV {
        env.remove(key);
    }
    if expose && let Some(context) = context {
        env.insert(
            "PI_SESSION_ID".into(),
            context.session_manager().session_id().into(),
        );
        env.insert(
            "PI_SESSION_CWD".into(),
            context.cwd().to_string_lossy().into_owned(),
        );
        for (key, path) in [
            ("PI_SESSION_FILE", context.session_manager().session_file()),
            ("PI_GOAL_STORE_FILE", context.goal_store_file()),
        ] {
            if let Some(path) = path {
                env.insert(key.into(), path.to_string_lossy().into_owned());
            }
        }
        if let Some(model) = context.model() {
            let provider = serde_json::to_value(&model.provider)?;
            env.insert(
                "PI_PROVIDER".into(),
                provider.as_str().unwrap_or_default().into(),
            );
            env.insert("PI_MODEL".into(), model.id.clone());
        }
        if let Some(level) = context.thinking_level() {
            env.insert(
                "PI_REASONING_LEVEL".into(),
                serde_json::to_value(level)?
                    .as_str()
                    .unwrap_or_default()
                    .into(),
            );
        }
        if let Some(engine) = context.browser_engine() {
            env.insert("OMO_BROWSER_ENGINE".into(), engine.into());
        }
        if let Some(session_env) = context.session_env() {
            env.extend(session_env);
        }
    }
    let mut context = BashSpawnContext {
        command,
        cwd,
        env,
        non_utf8_env: crate::env_scrub::non_utf8_env(None),
    };
    let Some(hook) = hook else {
        return Ok(context);
    };
    let mut shown = Vec::new();
    // `env` is the whole environment the command starts from, so a hook sees every variable by name.
    for (name, value) in &context.non_utf8_env {
        if !context.env.contains_key(name) {
            let text = value.to_string_lossy().into_owned();
            context.env.insert(name.clone(), text.clone());
            shown.push((name.clone(), text));
        }
    }
    let mut context = hook(context)?;
    let env = &mut context.env;
    context
        .non_utf8_env
        .retain(|(name, _)| env.contains_key(name));
    for (name, text) in shown {
        if env.get(&name) == Some(&text) {
            env.remove(&name);
        } else {
            context.non_utf8_env.retain(|(kept, _)| *kept != name);
        }
    }
    Ok(context)
}
fn format_output(
    snapshot: &OutputSnapshot,
    last_line_bytes: usize,
    empty: &str,
) -> (ToolResult, String) {
    let truncation = &snapshot.truncation;
    let text = if snapshot.content.is_empty() {
        empty
    } else {
        &snapshot.content
    };
    let notice = if truncation.truncated {
        let path = snapshot
            .full_output_path
            .as_ref()
            .map_or("undefined".into(), |p| p.display().to_string());
        let start = truncation.total_lines - truncation.output_lines + 1;
        let end = truncation.total_lines;
        Some(if truncation.last_line_partial {
            format!(
                "[Showing last {} of line {end} (line is {}). Full output: {path}]",
                format_size(truncation.output_bytes),
                format_size(last_line_bytes)
            )
        } else if truncation.truncated_by.as_deref() == Some("lines") {
            format!("[Showing lines {start}-{end} of {end}. Full output: {path}]")
        } else {
            format!(
                "[Showing lines {start}-{end} of {end} ({} limit). Full output: {path}]",
                format_size(DEFAULT_MAX_BYTES)
            )
        })
    } else {
        None
    };
    let mut content = vec![if snapshot.content.is_empty() {
        // senpi#7209: a silent run's place is the model-only placeholder, not output.
        empty_output_placeholder()
    } else {
        ToolContent::text(format!(
            "{text}{}",
            if notice.is_some() { "\n" } else { "" }
        ))
    }];
    let combined = if let Some(notice) = notice {
        content.push(model_only_text(&notice));
        format!("{text}\n\n{notice}")
    } else {
        text.into()
    };
    (
        ToolResult {
            content,
            details: truncation.truncated.then(
                || json!({"truncation":truncation,"fullOutputPath":snapshot.full_output_path}),
            ),
            structured_content: None,
            is_error: None,
        },
        combined,
    )
}
pub fn create_shell_tool_definition(
    cwd: PathBuf,
    config: ShellToolConfig,
    options: BashToolOptions,
) -> ToolDefinition {
    let expose_environment = options.expose_session_environment.unwrap_or(true);
    let server_pinned = options.operations.is_some() || options.spawn_hook.is_some();
    let ops = options
        .operations
        .clone()
        .unwrap_or_else(|| create_local_bash_operations(options.shell_path.as_deref()));
    let captured_config = config.clone();
    let sandbox_warned = Arc::new(AtomicBool::new(false));
    let execute: ToolExecutor = Arc::new(move |call| {
        let cwd = cwd.clone();
        let options = options.clone();
        let ops = Arc::clone(&ops);
        let config = captured_config.clone();
        let sandbox_warned = Arc::clone(&sandbox_warned);
        Box::pin(async move {
            let started_at = Instant::now();
            let input: BashToolInput = serde_json::from_value(call.params)?;
            if !server_pinned
                && let Some(refusal) = crate::kill_guard::refuse_engine_kill(&input.command)
            {
                return Err(ToolError::Message(refusal));
            }
            let command = match options.command_prefix.as_deref().filter(|p| !p.is_empty()) {
                Some(prefix) => format!("{prefix}\n{}", input.command),
                None => input.command,
            };
            let mut context = resolve_spawn_context(
                command,
                call.context
                    .map_or(cwd.as_path(), ToolContext::cwd)
                    .to_path_buf(),
                options.spawn_hook.as_ref(),
                options.expose_session_environment.unwrap_or(true),
                call.context,
                options.shell_env.as_ref(),
            )?;
            // SAFETY-DIVERGENCE(senpi tools/bash.ts): scrub the FINAL environment, after the spawn hook.
            // senpi#7901: a name the launch declared engine-only never reaches a command the model runs,
            // over any value the engine inherited and whatever the caller's passthrough setting.
            let engine_only = crate::env_scrub::engine_only_names();
            scrub_bash_env(
                &mut context.env,
                options.env_passthrough.as_deref(),
                &engine_only,
            );
            crate::env_scrub::retain_child_names(
                &mut context.non_utf8_env,
                options.env_passthrough.as_deref(),
                &engine_only,
            );
            // SAFETY-DIVERGENCE(senpi tools/bash.ts): bash runs unconfined; opt-in bwrap/sandbox-exec
            // write confinement via `bashSandbox` (default off), applied after the hook and scrub.
            if let Some(mode) = options
                .sandbox
                .filter(|mode| *mode != crate::bash_sandbox::BashSandboxMode::Off)
            {
                let agent_dir = options.sandbox_agent_dir.clone().ok_or_else(|| {
                    ToolError::Message(
                        "bashSandbox is enabled but no agent directory is configured".into(),
                    )
                })?;
                let session_id = call
                    .context
                    .map_or("default", |context| context.session_manager().session_id());
                let (private_tmp, writable) =
                    crate::bash_sandbox::prepare_dirs(&agent_dir, session_id)?;
                let (wrapped, notice) = crate::bash_sandbox::wrap_with_notice(
                    context,
                    mode,
                    &private_tmp,
                    &writable,
                    &crate::bash_sandbox::find_in_path,
                )?;
                context = wrapped;
                if let Some(notice) = notice
                    && !sandbox_warned.swap(true, Ordering::AcqRel)
                {
                    eprintln!("{notice}");
                }
            }
            let output = Arc::new(Mutex::new(OutputAccumulator::new(
                OutputAccumulatorOptions {
                    temp_file_prefix: config.temp_file_prefix,
                    ..Default::default()
                },
            )));
            if let Some(update) = &call.on_update {
                update(ToolResult {
                    content: Vec::new(),
                    details: None,
                    structured_content: None,
                    is_error: None,
                })?;
            }
            let captured = Arc::clone(&output);
            let changed = Arc::new(tokio::sync::Notify::new());
            let data_changed = Arc::clone(&changed);
            let accepting_output = Arc::new(AtomicBool::new(true));
            let accepting_data = Arc::clone(&accepting_output);
            let redact = options.redact_secrets_in_output;
            let identity_streams: Arc<
                Mutex<Vec<(BashStream, maho_machine_ops::IdentityOutputStream)>>,
            > = Arc::new(Mutex::new(Vec::new()));
            let data_identity_streams = Arc::clone(&identity_streams);
            let streams: Arc<
                Mutex<Vec<(BashStream, crate::secret_output_redactor::RedactedStream)>>,
            > = Arc::new(Mutex::new(Vec::new()));
            let data_streams = Arc::clone(&streams);
            let on_data: BashDataCallback = Arc::new(move |data, stream| {
                if !accepting_data.load(Ordering::Acquire) {
                    return Ok(());
                }
                let mut accumulator = captured
                    .lock()
                    .map_err(|_| ToolError::Message("Output accumulator lock poisoned".into()))?;
                if !accepting_data.load(Ordering::Acquire) {
                    return Ok(());
                }
                let clean = {
                    let mut id_streams = data_identity_streams.lock().map_err(|_| {
                        ToolError::Message("Identity redactor lock poisoned".into())
                    })?;
                    let index = match id_streams.iter().position(|(kind, _)| *kind == stream) {
                        Some(index) => index,
                        None => {
                            id_streams
                                .push((stream, maho_machine_ops::IdentityOutputStream::new()));
                            id_streams.len() - 1
                        }
                    };
                    id_streams[index].1.push_bytes(data)
                };
                if clean.is_empty() {
                    return Ok(());
                }
                if redact {
                    let mut streams = data_streams
                        .lock()
                        .map_err(|_| ToolError::Message("Redactor lock poisoned".into()))?;
                    let index = match streams.iter().position(|(kind, _)| *kind == stream) {
                        Some(index) => index,
                        None => {
                            streams.push((
                                stream,
                                crate::secret_output_redactor::RedactedStream::default(),
                            ));
                            streams.len() - 1
                        }
                    };
                    let redacted = streams[index].1.push_bytes(&clean);
                    accumulator.append_text(&redacted)?;
                } else {
                    accumulator.append(&clean)?;
                }
                data_changed.notify_one();
                Ok(())
            });
            let session_id = call
                .context
                .filter(|_| options.expose_session_environment.unwrap_or(true))
                .map(|context| context.session_manager().session_id().to_owned());
            let operation = ops.exec(
                &context.command,
                &context.cwd,
                BashExecOptions {
                    on_data,
                    redact_secrets_in_output: redact,
                    signal: call.signal,
                    timeout: input.timeout,
                    env: context.env,
                    non_utf8_env: context.non_utf8_env,
                    session_id,
                },
            );
            tokio::pin!(operation);
            let mut dirty = false;
            let mut next_update = tokio::time::Instant::now();
            let mut update_error = None;
            let emit_update = || -> Result<(), ToolError> {
                if let Some(update) = &call.on_update {
                    let snapshot = output
                        .lock()
                        .map_err(|_| ToolError::Message("Output accumulator lock poisoned".into()))?
                        .snapshot(true)?;
                    update(ToolResult {
                        content: vec![ToolContent::text(snapshot.content)],
                        details: Some(
                            json!({"truncation":snapshot.truncation.truncated.then_some(snapshot.truncation),"fullOutputPath":snapshot.full_output_path}),
                        ),
                        structured_content: None,
                        is_error: None,
                    })?;
                }
                Ok(())
            };
            let execution = loop {
                tokio::select! {
                    biased;
                    () = changed.notified() => { dirty = true; },
                    result = &mut operation => break result,
                    () = tokio::time::sleep_until(next_update), if dirty && update_error.is_none() => {
                        dirty = false;
                        if let Err(error) = emit_update() { update_error = Some(error); }
                        next_update = tokio::time::Instant::now() + Duration::from_millis(100);
                    }
                }
            };
            accepting_output.store(false, Ordering::Release);
            let mut output = output
                .lock()
                .map_err(|_| ToolError::Message("Output accumulator lock poisoned".into()))?;
            {
                let mut id_streams = identity_streams
                    .lock()
                    .map_err(|_| ToolError::Message("Identity redactor lock poisoned".into()))?;
                for (stream, id_state) in id_streams.iter_mut() {
                    let tail = id_state.finish_bytes();
                    if tail.is_empty() {
                        continue;
                    }
                    if redact {
                        let mut streams = streams
                            .lock()
                            .map_err(|_| ToolError::Message("Redactor lock poisoned".into()))?;
                        let index = match streams.iter().position(|(kind, _)| *kind == *stream) {
                            Some(index) => index,
                            None => {
                                streams.push((
                                    *stream,
                                    crate::secret_output_redactor::RedactedStream::default(),
                                ));
                                streams.len() - 1
                            }
                        };
                        let redacted = streams[index].1.push_bytes(&tail);
                        if let Err(error) = output.append_text(&redacted) {
                            return Err(output.cleanup_error(error));
                        }
                    } else if let Err(error) = output.append(&tail) {
                        return Err(output.cleanup_error(error));
                    }
                }
            }
            if redact {
                // Flush tokens still pending in each stream's redactor before truncation and spill.
                let mut streams = streams
                    .lock()
                    .map_err(|_| ToolError::Message("Redactor lock poisoned".into()))?;
                for (_, state) in streams.iter_mut() {
                    let text = state.finish_stream();
                    if let Err(error) = output.append_text(&text) {
                        return Err(output.cleanup_error(error));
                    }
                }
            }
            let snapshot = match output.finish_output() {
                Ok(snapshot) => snapshot,
                Err(finalization) => {
                    let primary = match (execution.err(), update_error) {
                        (Some(execution), Some(observer)) => {
                            Some(ToolError::Message(format!("{execution}; {observer}")))
                        }
                        (execution, observer) => execution.or(observer),
                    };
                    return Err(match primary {
                        Some(primary) => ToolError::Message(format!(
                            "{primary}; Bash output finalization failed: {finalization}"
                        )),
                        None => finalization,
                    });
                }
            };
            if update_error.is_none()
                && let Some(update) = &call.on_update
                && let Err(error) = update(ToolResult {
                    content: vec![ToolContent::text(snapshot.content.clone())],
                    details: Some(
                        json!({"truncation":snapshot.truncation.truncated.then_some(&snapshot.truncation),"fullOutputPath":snapshot.full_output_path}),
                    ),
                    structured_content: None,
                    is_error: None,
                })
            {
                update_error = Some(error);
            }
            if let Some(error) = update_error {
                let error = match execution {
                    Err(execution) => ToolError::Message(format!("{execution}; {error}")),
                    Ok(_) => error,
                };
                return Err(output.cleanup_error(error));
            }
            match execution {
                Ok(exit) => {
                    let (mut result, text) =
                        format_output(&snapshot, output.get_last_line_bytes(), "(no output)");
                    let code = exit.exit_code.ok_or_else(|| {
                        ToolError::Message(format!(
                            "{text}\n\nCommand terminated without an exit code"
                        ))
                    })?;
                    let elapsed = started_at.elapsed();
                    result.details.get_or_insert_with(|| json!({}))["durationMs"] =
                        json!((elapsed.as_secs_f64() * 1000.0).round() as u64);
                    let full_output = output.read_full_output(1024 * 1024)?;
                    result.structured_content = Some(
                        json!({"output":full_output.content,"truncated":full_output.truncated,"full_output_path":if full_output.truncated { snapshot.full_output_path.as_ref() } else { None },"exit_code":code,"wall_time_seconds":(elapsed.as_secs_f64()*10.0).round()/10.0}),
                    );
                    if code != 0 {
                        result.is_error = Some(true);
                        result.content = vec![ToolContent::text(format!(
                            "{text}\n\nCommand exited with code {code}"
                        ))];
                    }
                    Ok(result)
                }
                Err(error) => {
                    let (_, text) = format_output(&snapshot, output.get_last_line_bytes(), "");
                    let message = error.to_string();
                    let status = if message == "aborted" {
                        Some("Command aborted".into())
                    } else {
                        message
                            .strip_prefix("timeout:")
                            .map(|seconds| format!("Command timed out after {seconds} seconds"))
                    };
                    if let Some(status) = status {
                        Err(ToolError::Message(if text.is_empty() {
                            status
                        } else {
                            format!("{text}\n\n{status}")
                        }))
                    } else {
                        Err(output.cleanup_error(error))
                    }
                }
            }
        })
    });
    let mut tool = ToolDefinition::new(
        &config.name,
        &format!(
            "Execute a {} command in the current working directory. Returns stdout and stderr. Output is truncated to last 2000 lines or 50KB (whichever is hit first). If truncated, full output is saved to a temp file. Optionally provide a timeout in seconds.",
            config.shell_name
        ),
        core_bash_parameters(),
        execute,
    );
    tool.output_schema = Some(
        json!({"type":"object","properties":{"output":{"type":"string"},"truncated":{"type":"boolean"},"full_output_path":{"type":"string"},"exit_code":{"type":"number"},"wall_time_seconds":{"type":"number"}},"required":["output","truncated","exit_code","wall_time_seconds"]}),
    );
    tool.constrained_sampling = Some(maho_ai::types::ConstrainedSampling::Config(
        maho_ai::types::ConstrainedSamplingConfig::JsonSchema {
            strict: maho_ai::types::JsonSchemaStrictness::Prefer,
        },
    ));
    if expose_environment {
        tool.prompt_guidelines = Some(vec![
            "You can inspect PI_* environment variables for current model and session details."
                .into(),
        ]);
    }
    tool.prompt_snippet = Some(config.prompt_snippet);
    tool.exposure = Some(ToolExposure::Eval);
    if server_pinned {
        tool.server_pinned = Some(true);
    }
    tool
}
pub fn create_bash_tool_definition(cwd: PathBuf, options: BashToolOptions) -> ToolDefinition {
    create_shell_tool_definition(
        cwd,
        ShellToolConfig {
            name: "bash".into(),
            shell_name: "bash".into(),
            prompt_snippet: "Execute bash commands (ls, rg, find, etc.)".into(),
            temp_file_prefix: "pi-bash".into(),
        },
        options,
    )
}

#[cfg(test)]
mod browser_env_tests {
    use super::*;
    #[test]
    fn host_handoff_names_are_removed_from_inherited_shell_environment() {
        let shell_env: ShellEnvProvider = Arc::new(|| {
            BTreeMap::from([
                ("SENPI_RPC_HOST_GENERATION".into(), "7".into()),
                ("SENPI_RPC_HOST_INSTANCE_ID".into(), "host-1".into()),
                ("SENPI_RPC_INTERNAL_KEY_EXTRA".into(), "9".into()),
                ("MAHO_RPC_HOST_DAEMON_DIR".into(), "/daemon".into()),
                ("KEEP_ME".into(), "visible".into()),
            ])
        });
        let mut resolved = resolve_spawn_context(
            "true".into(),
            PathBuf::from("."),
            None,
            false,
            None,
            Some(&shell_env),
        )
        .expect("resolve shell context");
        scrub_bash_env(&mut resolved.env, None, &[]);
        for removed in [
            "SENPI_RPC_HOST_GENERATION",
            "SENPI_RPC_HOST_INSTANCE_ID",
            "SENPI_RPC_INTERNAL_KEY_EXTRA",
            "MAHO_RPC_HOST_DAEMON_DIR",
        ] {
            assert!(!resolved.env.contains_key(removed), "{removed}");
        }
        assert_eq!(
            resolved
                .env
                .get("SENPI_RPC_ORIGIN_HOST_INSTANCE")
                .map(String::as_str),
            Some("host-1")
        );
        assert_eq!(
            resolved.env.get("KEEP_ME").map(String::as_str),
            Some("visible")
        );
    }

    #[test]
    fn browser_engine_is_removed_from_inherited_shell_environment() {
        let shell_env: ShellEnvProvider =
            Arc::new(|| BTreeMap::from([("OMO_BROWSER_ENGINE".into(), "stale".into())]));
        let resolved = resolve_spawn_context(
            "true".into(),
            PathBuf::from("."),
            None,
            false,
            None,
            Some(&shell_env),
        )
        .expect("resolve shell context");
        assert!(!resolved.env.contains_key("OMO_BROWSER_ENGINE"));
    }
    struct BrowserContext {
        session: Session,
    }
    struct Session;
    impl ToolSessionManager for Session {
        fn session_id(&self) -> &str {
            "test"
        }
        fn session_file(&self) -> Option<&Path> {
            None
        }
    }
    impl ToolContext for BrowserContext {
        fn cwd(&self) -> &Path {
            Path::new(".")
        }
        fn model(&self) -> Option<&maho_ai::model::Model> {
            None
        }
        fn thinking_level(&self) -> Option<maho_ai::types::ThinkingLevel> {
            None
        }
        fn session_manager(&self) -> &dyn ToolSessionManager {
            &self.session
        }
        fn goal_store_file(&self) -> Option<&Path> {
            None
        }
        fn browser_engine(&self) -> Option<&str> {
            Some("chromium")
        }
    }
    #[test]
    fn browser_engine_is_exported_only_when_session_environment_is_exposed() {
        let context = BrowserContext { session: Session };
        let hidden = resolve_spawn_context(
            "true".into(),
            PathBuf::from("."),
            None,
            false,
            Some(&context),
            None,
        )
        .expect("resolve hidden context");
        let exposed = resolve_spawn_context(
            "true".into(),
            PathBuf::from("."),
            None,
            true,
            Some(&context),
            None,
        )
        .expect("resolve exposed context");
        assert!(!hidden.env.contains_key("OMO_BROWSER_ENGINE"));
        assert_eq!(
            exposed.env.get("OMO_BROWSER_ENGINE").map(String::as_str),
            Some("chromium")
        );
    }
}

#[cfg(test)]
mod shell_lifecycle_tests {
    use super::*;

    struct RetainedOutput {
        callback: Mutex<Option<BashDataCallback>>,
        exit_code: Option<i32>,
    }
    impl BashOperations for RetainedOutput {
        fn exec<'a>(
            &'a self,
            _: &'a str,
            _: &'a Path,
            options: BashExecOptions,
        ) -> ToolFuture<'a, BashExit> {
            Box::pin(async move {
                (options.on_data)(b"initial", BashStream::Stdout)?;
                *self.callback.lock().expect("callback lock") = Some(options.on_data);
                Ok(BashExit {
                    exit_code: self.exit_code,
                })
            })
        }
    }

    #[tokio::test]
    async fn nonzero_exit_returns_error_status_with_structured_output() {
        // Given: a custom shell that returns output and a nonzero exit code.
        let tool = create_bash_tool_definition(
            ".".into(),
            BashToolOptions {
                operations: Some(Arc::new(RetainedOutput {
                    callback: Mutex::new(None),
                    exit_code: Some(7),
                })),
                ..Default::default()
            },
        );
        // When: the shell definition executes through the agent wrapper.
        let wrapped = crate::tool_definition_wrapper::wrap_tool_definition(tool, None, None);
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            (wrapped.execute)("nonzero".into(), json!({"command":"ignored"}), None, None),
        )
        .await
        .expect("bounded shell execution");
        // Then: the failure flag and full structured output reach the agent together.
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.expect("structured shell result");
        assert_eq!(structured["exit_code"], 7);
        assert_eq!(structured["output"], "initial");
    }

    #[tokio::test]
    async fn retained_callback_ignores_output_after_completion() {
        let operations = Arc::new(RetainedOutput {
            callback: Mutex::new(None),
            exit_code: Some(0),
        });
        let tool = create_bash_tool_definition(
            ".".into(),
            BashToolOptions {
                operations: Some(operations.clone()),
                ..Default::default()
            },
        );
        let result = (tool.execute)(ToolCall {
            id: "late",
            params: json!({"command":"ignored"}),
            signal: AbortSignal::default(),
            on_update: None,
            context: None,
        })
        .await
        .expect("execute");
        let callback = operations
            .callback
            .lock()
            .expect("callback lock")
            .take()
            .expect("retained callback");
        assert!(callback(b"late", BashStream::Stdout).is_ok());
        assert_eq!(
            result.structured_content.expect("structured")["output"],
            "initial"
        );
    }

    /// senpi#7901: engine-only names present in the child environment are removed whether or not
    /// `env_passthrough` is configured, and without mutating process-global registration state.
    #[test]
    fn engine_only_names_are_withheld_from_seeded_bash_env_without_global_state() {
        let engine_only = vec!["OMO_SOCKET".to_owned(), "MAHO_ENGINE_ONLY_ENV".to_owned()];
        let seeded = || {
            BTreeMap::from([
                ("OMO_SOCKET".to_owned(), "/tmp/sock".to_owned()),
                ("MAHO_ENGINE_ONLY_ENV".to_owned(), "OMO_SOCKET".to_owned()),
                ("KEEP_ME".to_owned(), "visible".to_owned()),
            ])
        };

        // Default options (no env_passthrough): engine-only names still removed, unrelated keys kept.
        let mut default_env = seeded();
        scrub_bash_env(&mut default_env, None, &engine_only);
        assert!(!default_env.contains_key("OMO_SOCKET"), "{default_env:?}");
        assert!(
            !default_env.contains_key("MAHO_ENGINE_ONLY_ENV"),
            "{default_env:?}"
        );
        assert_eq!(
            default_env.get("KEEP_ME").map(String::as_str),
            Some("visible")
        );

        // Even when an explicit passthrough lists an engine-only name, withholding still strips it.
        let mut passthrough_env = seeded();
        scrub_bash_env(
            &mut passthrough_env,
            Some(&["OMO_SOCKET".to_owned()]),
            &engine_only,
        );
        assert!(
            !passthrough_env.contains_key("OMO_SOCKET"),
            "{passthrough_env:?}"
        );
        assert!(
            !passthrough_env.contains_key("MAHO_ENGINE_ONLY_ENV"),
            "{passthrough_env:?}"
        );
        assert_eq!(
            passthrough_env.get("KEEP_ME").map(String::as_str),
            Some("visible")
        );

        // Windows case-insensitive matching strips alternate-case spellings too.
        let mut windows_env = BTreeMap::from([
            ("Omo_Socket".to_owned(), "/tmp/sock".to_owned()),
            ("KEEP_ME".to_owned(), "visible".to_owned()),
        ]);
        crate::env_scrub::withhold_names_on(&mut windows_env, &engine_only, true);
        assert!(!windows_env.contains_key("Omo_Socket"), "{windows_env:?}");
        assert_eq!(
            windows_env.get("KEEP_ME").map(String::as_str),
            Some("visible")
        );
    }

    #[tokio::test]
    async fn custom_null_exit_is_an_execution_failure() {
        let tool = create_bash_tool_definition(
            ".".into(),
            BashToolOptions {
                operations: Some(Arc::new(RetainedOutput {
                    callback: Mutex::new(None),
                    exit_code: None,
                })),
                ..Default::default()
            },
        );
        let result = (tool.execute)(ToolCall {
            id: "null",
            params: json!({"command":"ignored"}),
            signal: AbortSignal::default(),
            on_update: None,
            context: None,
        })
        .await;
        assert!(matches!(result, Err(ToolError::Message(_))));
    }

    struct RecordingOperations(Arc<Mutex<Vec<String>>>);
    impl BashOperations for RecordingOperations {
        fn exec<'a>(
            &'a self,
            command: &'a str,
            _cwd: &'a Path,
            _options: BashExecOptions,
        ) -> ToolFuture<'a, BashExit> {
            self.0.lock().expect("commands").push(command.to_owned());
            Box::pin(async { Ok(BashExit { exit_code: Some(0) }) })
        }
    }

    fn nul_wrapper_options() -> BashExecOptions {
        BashExecOptions {
            on_data: Arc::new(|_, _| Ok(())),
            redact_secrets_in_output: false,
            signal: AbortSignal::default(),
            timeout: None,
            env: BTreeMap::new(),
            non_utf8_env: Vec::new(),
            session_id: None,
        }
    }

    fn shell_of_kind(kind: crate::shell::ShellKind) -> ShellConfigResolver {
        Arc::new(move || {
            Ok(crate::shell::ShellConfig {
                shell: "shell".into(),
                args: Vec::new(),
                command_transport: None,
                kind: Some(kind),
            })
        })
    }

    async fn commands_the_inner_operations_see(
        resolve_shell_config: ShellConfigResolver,
        command: &str,
    ) -> Vec<String> {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let operations = WindowsNulBashOperations {
            inner: RecordingOperations(Arc::clone(&seen)),
            resolve_shell_config,
        };
        operations
            .exec(command, Path::new("."), nul_wrapper_options())
            .await
            .expect("execute");
        let commands = seen.lock().expect("commands");
        commands.clone()
    }

    #[tokio::test]
    async fn windows_nul_wrapper_hands_a_posix_shell_dev_null() {
        for kind in [crate::shell::ShellKind::Bash, crate::shell::ShellKind::Sh] {
            assert_eq!(
                commands_the_inner_operations_see(
                    shell_of_kind(kind),
                    "echo kept 2>nul; echo tail >>nul"
                )
                .await,
                ["echo kept 2>/dev/null; echo tail >>/dev/null"],
                "{kind:?}"
            );
        }
    }

    #[tokio::test]
    async fn windows_nul_wrapper_leaves_cmd_and_powershell_their_own_nul() {
        for kind in [
            crate::shell::ShellKind::Cmd,
            crate::shell::ShellKind::Powershell,
        ] {
            assert_eq!(
                commands_the_inner_operations_see(shell_of_kind(kind), "dir 2>nul").await,
                ["dir 2>nul"],
                "{kind:?}"
            );
        }
    }

    #[tokio::test]
    async fn windows_nul_wrapper_resolves_the_shell_only_for_a_command_that_names_nul() {
        let resolved = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&resolved);
        let resolver: ShellConfigResolver = Arc::new(move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(ToolError::Message("no shell".into()))
        });
        assert_eq!(
            commands_the_inner_operations_see(Arc::clone(&resolver), "echo hi").await,
            ["echo hi"]
        );
        assert_eq!(resolved.load(std::sync::atomic::Ordering::SeqCst), 0);
        // A shell that cannot be resolved maps nothing: the inner operations report that failure themselves.
        assert_eq!(
            commands_the_inner_operations_see(resolver, "echo hi 2>nul").await,
            ["echo hi 2>nul"]
        );
        assert_eq!(resolved.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// senpi#5345: a session is on core bash when its `bash` tool carries exactly this schema.
    #[test]
    fn the_core_bash_definition_carries_the_schema_a_session_is_recognised_by() {
        let tool = create_bash_tool_definition(PathBuf::from("."), BashToolOptions::default());
        assert_eq!(tool.parameters, core_bash_parameters());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_signal_exit_uses_shell_status() {
        let operations = create_local_bash_operations(None);
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            operations.exec(
                "kill -TERM $$",
                Path::new("."),
                BashExecOptions {
                    on_data: Arc::new(|_, _| Ok(())),
                    redact_secrets_in_output: false,
                    signal: AbortSignal::default(),
                    timeout: None,
                    env: maho_support::env_vars().collect(),
                    non_utf8_env: Vec::new(),
                    session_id: None,
                },
            ),
        )
        .await
        .expect("bounded command")
        .expect("execute");
        assert_eq!(result.exit_code, Some(143));
    }
}

#[cfg(test)]
mod redaction_tests {
    use super::*;

    struct TwoStreams;
    impl BashOperations for TwoStreams {
        fn exec<'a>(
            &'a self,
            _: &'a str,
            _: &'a Path,
            options: BashExecOptions,
        ) -> ToolFuture<'a, BashExit> {
            Box::pin(async move {
                assert!(options.redact_secrets_in_output);
                // A secret split across chunks on stdout, interleaved with stderr output.
                (options.on_data)(b"TOKEN=abc", BashStream::Stdout)?;
                (options.on_data)(b"err line\n", BashStream::Stderr)?;
                (options.on_data)(b"def\nok\n", BashStream::Stdout)?;
                Ok(BashExit { exit_code: Some(0) })
            })
        }
    }

    #[tokio::test]
    async fn redacts_per_stream_and_flushes_pending_tokens_before_the_result() {
        let tool = create_bash_tool_definition(
            ".".into(),
            BashToolOptions {
                redact_secrets_in_output: true,
                operations: Some(Arc::new(TwoStreams)),
                ..Default::default()
            },
        );
        let result = (tool.execute)(ToolCall {
            id: "redact",
            params: json!({"command": "x"}),
            signal: AbortSignal::default(),
            on_update: None,
            context: None,
        })
        .await
        .expect("execute");
        let text = match &result.content[0] {
            ToolContent::Text { text, .. } => text.clone(),
            _ => panic!("text"),
        };
        assert!(text.contains("TOKEN=<redacted>"), "{text}");
        assert!(!text.contains("abcdef"), "{text}");
        assert!(text.contains("err line"), "{text}");
        assert!(text.contains("ok"), "{text}");
    }

    struct SplitIdentityChunks(String);
    impl BashOperations for SplitIdentityChunks {
        fn exec<'a>(
            &'a self,
            _: &'a str,
            _: &'a Path,
            options: BashExecOptions,
        ) -> ToolFuture<'a, BashExit> {
            Box::pin(async move {
                assert!(!options.redact_secrets_in_output);
                (options.on_data)(&self.0.as_bytes()[..15], BashStream::Stdout)?;
                (options.on_data)(&self.0.as_bytes()[15..], BashStream::Stdout)?;
                Ok(BashExit { exit_code: Some(0) })
            })
        }
    }

    #[tokio::test]
    async fn redacts_identity_credentials_even_when_secret_redaction_is_off() {
        let secret = "a".repeat(43);
        let payload = format!("signing = {secret}\n");
        let ops = Arc::new(SplitIdentityChunks(payload));
        let tool = create_bash_tool_definition(
            PathBuf::from("."),
            BashToolOptions {
                operations: Some(ops),
                redact_secrets_in_output: false,
                ..Default::default()
            },
        );
        let result = (tool.execute)(ToolCall {
            id: "identity-redact",
            params: json!({"command": "x"}),
            signal: AbortSignal::default(),
            on_update: None,
            context: None,
        })
        .await
        .expect("execute");
        let text = match &result.content[0] {
            ToolContent::Text { text, .. } => text.clone(),
            _ => panic!("text"),
        };
        assert!(text.contains("signing = [REDACTED]"), "{text}");
        assert!(!text.contains(&secret), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn non_unicode_environment_entries_are_left_out_instead_of_panicking() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        // Any byte but NUL is legal in a Unix environment value, and `std::env::vars` panics on it.
        let invalid = OsString::from_vec(vec![b'x', 0xff]);
        let env: std::collections::BTreeMap<String, String> =
            maho_support::utf8_vars([(invalid.clone(), invalid)]).collect();
        assert!(env.is_empty(), "{env:?}");
        assert!(
            !super::ambient_env()
                .keys()
                .any(|key| key.contains('\u{fffd}'))
        );
    }
}
