//! How a tool child starts the Windows `launch-shim` (senpi#3566 todo 4, senpi#4230): the command line the shim runs, the
//! re-entry command it is started with, and its job mode for synchronous launches.
//!
//! Job mode: the tool job lets every process its members start leave silently, and a synchronous launch's pid reaches
//! the worker only after the call returned - too late for the server to assign the command. So the launch runs the shim
//! instead. The shim opens the generation's job by name, starts the command suspended, assigns it to that job and to a
//! kill-on-close job of its own (a caller's `timeout` that ends the shim ends the command too), resumes it and exits with
//! its exit code. What it started, or why it started nothing, it writes to a report file read once the call returned.
//!
//! senpi `modes/rpc/tool-child/shim-launch.ts`. The `node:child_process` module object upstream takes has no Rust
//! analogue, so the spawn-sync callers (`gated_child_process`, `gated_bun`) run the shim with `std::process::Command`.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use crate::channel::TOOL_CHILD_ROLE_ENV;
use crate::launch::ToolChildCommand;
use crate::launch_env_names::{
    LAUNCH_SHIM_COMMAND_LINE_ENV, LAUNCH_SHIM_REPORT_ENV, ProcessEnv, TOOL_CHILD_JOB_ENV,
    TOOL_CHILD_REENTRY_ENV, without_internal_env_on,
};
use crate::windows_breakaway::{
    BreakawayProcess, CommandJob, InJobStartError, Kernel32Process, start_in_jobs,
};
use crate::windows_command_line::{quote_windows_argument, windows_command_line};
use crate::windows_job::{Kernel32Job, WindowsJob};

/// What a job-mode shim reports: the command's pid, or the failure that kept it from running (`ENOENT`: no program).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobShimReport {
    Started { pid: u32 },
    Failed { code: String, message: String },
}

/// What starting the shim needs: the engine's re-entry command and, for job mode, the generation's job name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShimConfig {
    pub reentry: Option<String>,
    pub job_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShimLaunchError {
    pub code: String,
    /// The failure text (may already begin with `{code}: ` when forwarded from a shim report).
    pub message: String,
}

impl std::fmt::Display for ShimLaunchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(rest) = self.message.strip_prefix(&self.code)
            && rest.starts_with(": ")
        {
            f.write_str(&self.message)
        } else {
            write!(f, "{}: {}", self.code, self.message)
        }
    }
}

impl std::error::Error for ShimLaunchError {}

impl ShimLaunchError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
        }
    }
}

/// The engine's re-entry command (`TOOL_CHILD_REENTRY_ENV`), or an error when it is missing or malformed.
pub fn parse_reentry(raw: Option<&str>) -> Result<ToolChildCommand, ShimLaunchError> {
    raw.and_then(|raw| serde_json::from_str::<ToolChildCommand>(raw).ok())
        .ok_or_else(|| {
            ShimLaunchError::new(
                "tool_child_breakaway_failed",
                format!("{TOOL_CHILD_REENTRY_ENV} is missing or malformed"),
            )
        })
}

/// The command line the shim starts, by Node's own rules for `shell` on Windows: a shell named `cmd` or `cmd.exe` gets
/// `/d /s /c "<command>"` with the command passed through verbatim (cmd.exe does not understand the C runtime's `\"`
/// escaping); any other shell gets `-c <command>` with normal quoting. `shell: true` means `%ComSpec%`, else cmd.exe.
pub fn breakaway_command_line(
    command: &str,
    args: &[String],
    shell: Option<&crate::go_shim::Shell>,
    env: &ProcessEnv,
) -> String {
    use crate::go_shim::Shell;
    let program = match shell {
        None | Some(Shell::Enabled(false)) => {
            let mut argv = vec![command.to_string()];
            argv.extend(args.iter().cloned());
            return windows_command_line(&argv);
        }
        Some(Shell::Path(path)) => path.clone(),
        Some(Shell::Enabled(true)) => env
            .get("ComSpec")
            .cloned()
            .unwrap_or_else(|| "cmd.exe".to_string()),
    };
    let line = std::iter::once(command)
        .chain(args.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    // Both separators: `C:/Windows/System32/cmd.exe` is the same interpreter as the backslash form, and picking the
    // `-c` form for it silently makes cmd.exe ignore the command.
    let name = program
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(&program)
        .to_lowercase();
    if name == "cmd" || name == "cmd.exe" {
        return format!("{} /d /s /c \"{line}\"", quote_windows_argument(&program));
    }
    windows_command_line(&[program, "-c".to_string(), line])
}

/// The shim process for one synchronous launch: run it with `env`, then read `report()` and `dispose()`.
pub struct JobShimLaunch {
    pub command: String,
    pub args: Vec<String>,
    pub env: ProcessEnv,
    dir: PathBuf,
    report_path: PathBuf,
}

impl JobShimLaunch {
    /// The shim's report; `None` when the shim exited before writing one.
    pub fn report(&self) -> Option<Result<JobShimReport, ShimLaunchError>> {
        let text = std::fs::read_to_string(&self.report_path).ok()?;
        Some(parse_job_shim_report(&text))
    }

    pub fn dispose(self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The shim process for one synchronous launch: `command_line` runs with `env` inside the generation's job.
pub fn prepare_job_shim(
    config: &ShimConfig,
    command_line: &str,
    env: &ProcessEnv,
) -> Result<JobShimLaunch, ShimLaunchError> {
    let Some(job_name) = config.job_name.as_deref() else {
        return Err(ShimLaunchError::new(
            "tool_child_job_assign_failed",
            format!("{TOOL_CHILD_JOB_ENV} is missing"),
        ));
    };
    let reentry = parse_reentry(config.reentry.as_deref())?;
    let dir = std::env::temp_dir().join(format!("maho-shim-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).map_err(|error| {
        ShimLaunchError::new("tool_child_launch_shim_failed", error.to_string())
    })?;
    let report_path = dir.join("report.json");
    let mut shim_env = without_internal_env_on(env, true);
    shim_env.insert(TOOL_CHILD_ROLE_ENV.to_string(), "launch-shim".to_string());
    shim_env.insert(
        LAUNCH_SHIM_COMMAND_LINE_ENV.to_string(),
        command_line.to_string(),
    );
    shim_env.insert(TOOL_CHILD_JOB_ENV.to_string(), job_name.to_string());
    shim_env.insert(
        LAUNCH_SHIM_REPORT_ENV.to_string(),
        report_path.to_string_lossy().into_owned(),
    );
    Ok(JobShimLaunch {
        command: reentry.command,
        args: reentry.args,
        env: shim_env,
        dir,
        report_path,
    })
}

/// The report a job-mode shim wrote: `{"pid":N}` or `{"code":...,"message":...}`.
pub fn parse_job_shim_report(text: &str) -> Result<JobShimReport, ShimLaunchError> {
    let value: serde_json::Value = serde_json::from_str(text).map_err(|_| unreadable(text))?;
    if let Some(pid) = value.get("pid").and_then(serde_json::Value::as_u64)
        && let Ok(pid) = u32::try_from(pid)
    {
        return Ok(JobShimReport::Started { pid });
    }
    if let (Some(code), Some(message)) = (
        value.get("code").and_then(serde_json::Value::as_str),
        value.get("message").and_then(serde_json::Value::as_str),
    ) {
        return Ok(JobShimReport::Failed {
            code: code.to_string(),
            message: message.to_string(),
        });
    }
    Err(unreadable(text))
}

fn unreadable(text: &str) -> ShimLaunchError {
    ShimLaunchError::new(
        "tool_child_launch_shim_failed",
        format!(
            "unreadable report {}",
            serde_json::Value::String(text.to_string())
        ),
    )
}

/// What one synchronous launch through the shim produced, with the shim's own failure when the command never ran.
pub type JobShimOutcome = Result<JobShimRun, ShimLaunchError>;

/// The result of one synchronous launch through the shim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobShimRun {
    /// The command's pid reported by the shim.
    pub pid: u32,
    pub status: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// `spawnSync` through the job shim: Node's result, with the command's pid, or the shim's failure as the error.
pub fn job_spawn_sync(
    config: &ShimConfig,
    command_line: &str,
    env: &ProcessEnv,
    cwd: Option<&Path>,
) -> JobShimOutcome {
    let launch = prepare_job_shim(config, command_line, env)?;
    let outcome = spawn_shim(&launch, cwd);
    let report = launch.report();
    launch.dispose();
    let output = outcome.map_err(|error| {
        ShimLaunchError::new("tool_child_launch_shim_failed", error.to_string())
    })?;
    let status = output.status.code();
    let run = |pid: u32| JobShimRun {
        pid,
        status,
        stdout: output.stdout.clone(),
        stderr: output.stderr.clone(),
    };
    match report {
        None => {
            let detail = match status {
                Some(code) => format!("exit {code}"),
                None => "terminated by signal".to_string(),
            };
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stderr = stderr.trim();
            let message = if stderr.is_empty() {
                format!("launch shim exited ({detail}) without writing a report")
            } else {
                format!("launch shim exited ({detail}) without writing a report: {stderr}")
            };
            Err(ShimLaunchError::new(
                "tool_child_launch_shim_failed",
                message,
            ))
        }
        Some(Err(error)) => Err(error),
        Some(Ok(JobShimReport::Started { pid })) => Ok(run(pid)),
        Some(Ok(JobShimReport::Failed { code, message })) => Err(ShimLaunchError { code, message }),
    }
}

fn spawn_shim(launch: &JobShimLaunch, cwd: Option<&Path>) -> std::io::Result<std::process::Output> {
    let mut command = Command::new(&launch.command);
    command
        .args(&launch.args)
        .env_clear()
        .envs(&launch.env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    // `windowsHide: true`.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    command.output()
}

/// The failure a job-mode shim reports: `ENOENT` for a program `CreateProcessW` could not find, the error's own code
/// otherwise (`tool_child_job_assign_failed` for an assignment refusal).
pub fn failure_report(error: &InJobStartError) -> JobShimReport {
    const ERROR_FILE_NOT_FOUND: u32 = 2;
    const ERROR_PATH_NOT_FOUND: u32 = 3;
    let message = error.to_string();
    if let InJobStartError::Breakaway(breakaway) = error
        && breakaway.step == "CreateProcessW"
        && (breakaway.win32_error == ERROR_FILE_NOT_FOUND
            || breakaway.win32_error == ERROR_PATH_NOT_FOUND)
    {
        return JobShimReport::Failed {
            code: "ENOENT".to_string(),
            message,
        };
    }
    JobShimReport::Failed {
        code: error.code().to_string(),
        message,
    }
}

/// Job mode's placement: open the generation's job by name, create a kill-on-close job of the shim's own, and start
/// `command_line` suspended inside both.
pub fn start_in_generation_job(
    process: Arc<dyn Kernel32Process>,
    job_kernel: Arc<dyn Kernel32Job>,
    job_name: &str,
    command_line: &str,
    env: &HashMap<String, String>,
) -> Result<BreakawayProcess, InJobStartError> {
    let generation = Arc::new(WindowsJob::open(Arc::clone(&job_kernel), job_name)?);
    // Held only by this shim, kill-on-close: whatever ends the shim (a caller's timeout) ends the command with it.
    let own = match WindowsJob::create(job_kernel, None) {
        Ok(job) => Arc::new(job),
        Err(error) => {
            generation.close();
            return Err(error.into());
        }
    };
    let generation_job: Arc<WindowsJob> = Arc::clone(&generation);
    let own_job: Arc<WindowsJob> = Arc::clone(&own);
    let jobs: [Arc<dyn CommandJob>; 2] = [generation_job, own_job];
    let result = start_in_jobs(process, command_line, env, &jobs);
    // Close the generation handle unconditionally so this shim never keeps the generation's job alive past the server.
    generation.close();
    if result.is_err() {
        own.close();
    }
    // On Ok, `own` stays open until the shim exits (its KILL_ON_JOB_CLOSE terminates the command if the shim is killed).
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> ProcessEnv {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect()
    }

    const REENTRY: &str = r#"{"command":"senpi.exe","args":["--entry"]}"#;

    fn config() -> ShimConfig {
        ShimConfig {
            reentry: Some(REENTRY.to_string()),
            job_name: Some("Local\\senpi-tool-child-test".to_string()),
        }
    }

    #[test]
    fn reads_a_started_or_failed_report_and_refuses_an_unreadable_one() {
        assert_eq!(
            parse_job_shim_report(r#"{"pid":4321}"#).unwrap(),
            JobShimReport::Started { pid: 4321 }
        );
        assert_eq!(
            parse_job_shim_report(r#"{"code":"ENOENT","message":"missing"}"#).unwrap(),
            JobShimReport::Failed {
                code: "ENOENT".to_string(),
                message: "missing".to_string()
            }
        );
        let error = parse_job_shim_report("not json").unwrap_err();
        assert_eq!(error.code, "tool_child_launch_shim_failed");
        assert!(error.message.starts_with("unreadable report "));
    }

    #[test]
    fn parses_the_reentry_command_and_refuses_a_missing_or_malformed_one() {
        let command = parse_reentry(Some(REENTRY)).unwrap();
        assert_eq!(command.command, "senpi.exe");
        assert_eq!(command.args, vec!["--entry".to_string()]);
        for raw in [None, Some("not json"), Some(r#"{"command":1}"#), Some("{}")] {
            let error = parse_reentry(raw).unwrap_err();
            assert_eq!(error.code, "tool_child_breakaway_failed");
            assert!(error.message.contains(TOOL_CHILD_REENTRY_ENV));
        }
    }

    #[test]
    fn prepares_a_shims_environment_with_its_role_the_command_line_the_job_and_the_report_path() {
        let source = env(&[
            ("PATH", "C:\\bin"),
            (TOOL_CHILD_REENTRY_ENV, "stale"),
            (LAUNCH_SHIM_REPORT_ENV, "stale"),
        ]);
        let launch = prepare_job_shim(&config(), "x.exe \"a b\"", &source).unwrap();
        assert_eq!(launch.command, "senpi.exe");
        assert_eq!(launch.args, vec!["--entry".to_string()]);
        assert_eq!(
            launch.env.get(TOOL_CHILD_ROLE_ENV).map(String::as_str),
            Some("launch-shim")
        );
        assert_eq!(
            launch
                .env
                .get(LAUNCH_SHIM_COMMAND_LINE_ENV)
                .map(String::as_str),
            Some("x.exe \"a b\"")
        );
        assert_eq!(
            launch.env.get(TOOL_CHILD_JOB_ENV).map(String::as_str),
            Some("Local\\senpi-tool-child-test")
        );
        assert_eq!(launch.env.get(TOOL_CHILD_REENTRY_ENV), None);
        assert_eq!(launch.env.get("PATH").map(String::as_str), Some("C:\\bin"));
        assert!(
            launch
                .env
                .get(LAUNCH_SHIM_REPORT_ENV)
                .is_some_and(|path| path.ends_with("report.json"))
        );
        launch.dispose();
    }

    #[test]
    fn refuses_a_job_mode_launch_without_the_generations_job_name() {
        let config = ShimConfig {
            reentry: Some(REENTRY.to_string()),
            job_name: None,
        };
        let error = match prepare_job_shim(&config, "x.exe", &HashMap::new()) {
            Err(error) => error,
            Ok(_) => panic!("a launch without a job name must be refused"),
        };
        assert_eq!(error.code, "tool_child_job_assign_failed");
        assert_eq!(
            error.to_string(),
            format!("tool_child_job_assign_failed: {TOOL_CHILD_JOB_ENV} is missing")
        );
    }

    #[test]
    fn maps_missing_program_win32_errors_to_enoent_and_keeps_job_errors_as_refusals() {
        use crate::windows_breakaway::BreakawayError;
        use crate::windows_job::WindowsJobError;

        for win32_error in [2, 3] {
            let report = failure_report(&InJobStartError::Breakaway(BreakawayError::new(
                "CreateProcessW",
                win32_error,
            )));
            assert!(matches!(report, JobShimReport::Failed { ref code, .. } if code == "ENOENT"));
        }
        // OpenJobObjectW error 2 means the generation's job is missing: a refusal, never ENOENT.
        let report = failure_report(&InJobStartError::Job(WindowsJobError::new(
            "OpenJobObjectW",
            2,
        )));
        assert!(matches!(
            report,
            JobShimReport::Failed { ref code, .. } if code == "tool_child_job_assign_failed"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn fails_when_the_shim_exits_without_writing_a_report() {
        let silent_exit = ShimConfig {
            reentry: Some(
                serde_json::json!({ "command": "/bin/sh", "args": ["-c", "exit 0"] }).to_string(),
            ),
            job_name: Some("Local\\senpi-tool-child-test".to_string()),
        };
        let error = job_spawn_sync(&silent_exit, "x.exe", &HashMap::new(), None)
            .expect_err("shim exiting with status 0 without writing a report must fail");
        assert_eq!(error.code, "tool_child_launch_shim_failed");
        assert!(error.message.contains("exit 0"), "{}", error.message);

        let crashing_exit = ShimConfig {
            reentry: Some(
                serde_json::json!({
                    "command": "/bin/sh",
                    "args": ["-c", "printf '%s' 'shim crashed' >&2; exit 71"]
                })
                .to_string(),
            ),
            job_name: Some("Local\\senpi-tool-child-test".to_string()),
        };
        let error = job_spawn_sync(&crashing_exit, "x.exe", &HashMap::new(), None)
            .expect_err("shim crashing before writing a report must fail");
        assert_eq!(error.code, "tool_child_launch_shim_failed");
        assert!(error.message.contains("exit 71"), "{}", error.message);
        assert!(error.message.contains("shim crashed"), "{}", error.message);
    }
}
