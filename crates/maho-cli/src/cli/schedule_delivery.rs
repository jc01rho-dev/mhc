use maho_core::schedule::{
    Result, ScheduleError,
    runner_lease::*,
    types::{DeliveryFailure, ScheduledJob},
};
use maho_core::usage_limit_reset_marker::take_usage_limit_reset_marker;
use maho_ext_api::ChildPermissions;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduledPromptEvent {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub id: String,
    pub session_id: String,
    pub session_file: Option<String>,
    pub cwd: String,
    pub prompt: String,
    pub message: String,
    pub due_at: u64,
    pub fired_at: u64,
    pub every_ms: Option<u64>,
    pub fire_count: u64,
    /// The creating session's mode, applied to the delivering process; omitted when unset.
    #[serde(flatten)]
    pub permissions: ChildPermissions,
}
#[async_trait::async_trait]
pub trait Delivery: Sync {
    async fn should_defer(
        &self,
        job: &ScheduledJob,
        probes: &dyn ProcessProbes,
    ) -> Result<Option<String>>;
    async fn deliver(
        &self,
        event: &ScheduledPromptEvent,
        lock: &mut DeliveryLock,
        probes: &dyn ProcessProbes,
        timeout_ms: u64,
    ) -> std::result::Result<(), DeliveryFailure>;
}
pub struct ProcessDelivery {
    pub exec: Option<String>,
    pub executable: PathBuf,
}

/// The mhc arguments that deliver a job into its session: print mode, the creating session's
/// permission mode, the session to resume and the scheduled message.
fn delivery_args(event: &ScheduledPromptEvent) -> Vec<String> {
    let mut args = vec!["-p".to_owned()];
    args.extend(event.permissions.args());
    args.push("--session".to_owned());
    args.push(
        event
            .session_file
            .clone()
            .unwrap_or_else(|| event.session_id.clone()),
    );
    args.push(event.message.clone());
    args
}

pub fn moved_job_paths(job: &ScheduledJob) -> ScheduledJob {
    ScheduledJob {
        session_file: job
            .session_file
            .as_deref()
            .map(maho_core::session_manager::resolve_moved_session_path),
        cwd: maho_core::session_manager::resolve_moved_session_path(&job.cwd),
        ..job.clone()
    }
}

#[async_trait::async_trait]
impl Delivery for ProcessDelivery {
    async fn should_defer(
        &self,
        job: &ScheduledJob,
        probes: &dyn ProcessProbes,
    ) -> Result<Option<String>> {
        if self.exec.is_some() {
            return Ok(None);
        }
        let Some(file) = &job.session_file else {
            return Ok(None);
        };
        if !Path::new(file).try_exists()? {
            return Ok(None);
        }
        let pids = live_session_holder_pids(Path::new(file), &job.session_id, probes).await?;
        if pids.is_empty() {
            return Ok(None);
        }
        Ok(Some(format!(
            "session is open in pid {}; waiting until it closes",
            pids.iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        )))
    }
    async fn deliver(
        &self,
        event: &ScheduledPromptEvent,
        lock: &mut DeliveryLock,
        probes: &dyn ProcessProbes,
        timeout_ms: u64,
    ) -> std::result::Result<(), DeliveryFailure> {
        self.run(event, lock, probes, timeout_ms).await
    }
}
impl ProcessDelivery {
    async fn run(
        &self,
        event: &ScheduledPromptEvent,
        lock: &mut DeliveryLock,
        probes: &dyn ProcessProbes,
        timeout_ms: u64,
    ) -> std::result::Result<(), DeliveryFailure> {
        let (program, args, cwd, input) = if let Some(exec) = &self.exec {
            #[cfg(unix)]
            let shell = (PathBuf::from("/bin/sh"), vec!["-c".into(), exec.clone()]);
            #[cfg(windows)]
            let shell = (
                std::env::var_os("ComSpec")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("cmd.exe")),
                vec!["/d".into(), "/s".into(), "/c".into(), exec.clone()],
            );
            (
                shell.0,
                shell.1,
                std::env::current_dir()?,
                format!("{}\n", serde_json::to_string(event)?),
            )
        } else {
            if !Path::new(&event.cwd).try_exists()? {
                return Err(ScheduleError::Invalid(format!(
                    "working directory no longer exists: {}",
                    event.cwd
                ))
                .into());
            }
            if let Some(file) = &event.session_file
                && !Path::new(file).try_exists()?
            {
                return Err(ScheduleError::Invalid(format!(
                    "session file no longer exists: {file}"
                ))
                .into());
            }
            (
                self.executable.clone(),
                delivery_args(event),
                PathBuf::from(&event.cwd),
                String::new(),
            )
        };
        #[cfg(unix)]
        let mut command = {
            let mut command = tokio::process::Command::new("/bin/sh");
            command
                .args(["-c", "IFS= read -r _ || exit 75; exec \"$0\" \"$@\""])
                .arg(&program)
                .args(&args);
            command.process_group(0);
            command
        };
        #[cfg(windows)]
        let mut command = {
            let mut command = tokio::process::Command::new(&program);
            if let Some(exec) = &self.exec {
                command.raw_arg(format!("/d /s /c \"{exec}\""));
            } else {
                command.args(&args);
            }
            command
        };
        command
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .env("SENPI_SCHEDULE_ID", &event.id)
            .env("SENPI_SCHEDULE_SESSION_ID", &event.session_id)
            .env(
                "SENPI_SCHEDULE_SESSION_FILE",
                event.session_file.as_deref().unwrap_or(""),
            )
            .env("SENPI_SCHEDULE_CWD", &event.cwd);
        let mut child = command.spawn()?;
        let pid = child
            .id()
            .ok_or_else(|| ScheduleError::Invalid("delivery process has no pid".into()))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| ScheduleError::Invalid("delivery stderr unavailable".into()))?;
        let collect = async move {
            let mut tail = Vec::new();
            let mut chunk = [0_u8; 4096];
            loop {
                let count = stderr.read(&mut chunk).await?;
                if count == 0 {
                    break;
                }
                tail.extend_from_slice(&chunk[..count]);
                if tail.len() > 8000 {
                    tail.drain(..tail.len() - 8000);
                }
            }
            Ok::<_, std::io::Error>(
                String::from_utf8_lossy(&tail)
                    .chars()
                    .rev()
                    .take(2000)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect::<String>(),
            )
        };
        let mut collected = tokio::spawn(collect);
        let delivery = async {
            if let Err(error) = lock.attach_delivery(pid, probes.now()) {
                kill_tree(pid).await?;
                child.wait().await?;
                return Err(DeliveryFailure::new(format!(
                    "could not register the delivery: {error}"
                )));
            }
            let work = async {
                let mut stdin = child
                    .stdin
                    .take()
                    .ok_or_else(|| ScheduleError::Invalid("delivery stdin unavailable".into()))?;
                #[cfg(unix)]
                stdin.write_all(b"go\n").await?;
                match stdin.write_all(input.as_bytes()).await {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {}
                    Err(error) => return Err(ScheduleError::Io(error)),
                }
                drop(stdin);
                Ok::<_, ScheduleError>(child.wait().await?)
            };
            let status = work.await?;
            let tail = (&mut collected)
                .await
                .map_err(|error| DeliveryFailure::new(error.to_string()))??;
            Ok::<_, DeliveryFailure>((status, tail))
        };
        match tokio::time::timeout(Duration::from_millis(timeout_ms), delivery).await {
            Ok(Ok((status, _))) if status.success() => Ok(()),
            Ok(Ok((status, tail))) => Err(delivery_failure(exit_status_label(&status), &tail)),
            Ok(Err(error)) => {
                kill_tree(pid).await?;
                child.wait().await?;
                collected.abort();
                Err(error)
            }
            Err(_) => {
                kill_tree(pid).await?;
                child.wait().await?;
                collected
                    .await
                    .map_err(|error| DeliveryFailure::new(error.to_string()))??;
                Err(DeliveryFailure::new(format!(
                    "delivery timed out after {}s",
                    (timeout_ms + 500) / 1000
                )))
            }
        }
    }
}
/// senpi's failed-delivery status: `exit code N` or `signal SIG`.
fn exit_status_label(status: &std::process::ExitStatus) -> String {
    if let Some(code) = status.code() {
        return format!("exit code {code}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return match nix::sys::signal::Signal::try_from(signal) {
                Ok(signal) => format!("signal {}", signal.as_str()),
                Err(_) => format!("signal {signal}"),
            };
        }
    }
    status.to_string()
}

/// senpi `runDeliveryProcess` close handler: the status, then the trimmed stderr tail when any.
/// A usage-limit reset marker the delivered turn wrote becomes the failure's `usage_limit_resets_at`
/// and is removed from the reported error (senpi#8793).
fn delivery_failure(status: String, stderr_tail: &str) -> DeliveryFailure {
    let taken = take_usage_limit_reset_marker(stderr_tail.trim());
    let tail = taken.rest;
    let error = if tail.is_empty() {
        status
    } else {
        format!("{status}: {tail}")
    };
    DeliveryFailure {
        error,
        usage_limit_resets_at: taken.resets_at,
    }
}

async fn kill_tree(pid: u32) -> Result<()> {
    #[cfg(unix)]
    {
        use nix::{
            sys::signal::{Signal, kill},
            unistd::Pid,
        };
        let pid = i32::try_from(pid).map_err(|error| ScheduleError::Invalid(error.to_string()))?;
        match kill(Pid::from_raw(-pid), Signal::SIGKILL) {
            Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
            Err(error) => return Err(ScheduleError::Invalid(error.to_string())),
        }
    }
    #[cfg(windows)]
    {
        let status = tokio::process::Command::new("taskkill.exe")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .status()
            .await?;
        if !status.success() {
            return Err(ScheduleError::Invalid(format!("taskkill failed: {status}")));
        }
    }
    Ok(())
}

#[cfg(test)]
mod delivery_failure_tests {
    use super::*;

    #[test]
    fn a_failed_delivery_reports_the_status_and_only_a_non_empty_stderr_tail() {
        let failure = delivery_failure("exit code 3".into(), "  boom\n");
        assert_eq!(failure.error, "exit code 3: boom");
        assert_eq!(failure.usage_limit_resets_at, None);
        assert_eq!(
            delivery_failure("exit code 3".into(), " \n").error,
            "exit code 3"
        );
    }

    fn event(permissions: ChildPermissions) -> ScheduledPromptEvent {
        ScheduledPromptEvent {
            kind: "scheduled_prompt",
            id: "sch_000000000001".into(),
            session_id: "session-a".into(),
            session_file: Some("/s/a.jsonl".into()),
            cwd: "/work".into(),
            prompt: "stretch".into(),
            message: "message".into(),
            due_at: 1,
            fired_at: 2,
            every_ms: None,
            fire_count: 1,
            permissions,
        }
    }

    #[test]
    fn given_a_creator_permission_mode_when_a_job_is_delivered_then_mhc_runs_with_it() {
        let event = event(ChildPermissions {
            preset: Some("read-only".into()),
            rules: Some("bash=deny".into()),
            exclude_tools: vec!["computer".into(), "bash".into()],
            ..ChildPermissions::default()
        });
        assert_eq!(
            delivery_args(&event),
            [
                "-p",
                "--exclude-tools",
                "computer,bash",
                "--permission-preset",
                "read-only",
                "--permission",
                "bash=deny",
                "--session",
                "/s/a.jsonl",
                "message",
            ]
        );
        let stdin = serde_json::to_value(&event).expect("event json");
        assert_eq!(stdin["permissionPreset"], "read-only");
        assert_eq!(stdin["permission"], "bash=deny");
        assert_eq!(
            stdin["excludeTools"],
            serde_json::json!(["computer", "bash"])
        );
    }

    #[test]
    fn given_no_creator_permission_mode_when_a_job_is_delivered_then_the_command_is_unchanged() {
        let event = event(ChildPermissions::default());
        assert_eq!(
            delivery_args(&event),
            ["-p", "--session", "/s/a.jsonl", "message"]
        );
        let stdin = serde_json::to_value(&event).expect("event json");
        for key in ["permissionPreset", "permission", "excludeTools"] {
            assert!(stdin.get(key).is_none(), "{key} must be omitted");
        }
    }

    #[test]
    fn a_delivery_that_reports_a_usage_limit_carries_its_reset_out_of_the_error() {
        let failure = delivery_failure(
            "exit code 1".into(),
            "Usage limit reached\n[senpi:usage-limit-resets-at 1790003600000]\n",
        );
        assert_eq!(failure.error, "exit code 1: Usage limit reached");
        assert_eq!(failure.usage_limit_resets_at, Some(1_790_003_600_000));
    }

    #[cfg(unix)]
    #[test]
    fn exit_statuses_use_the_upstream_labels() {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            exit_status_label(&std::process::ExitStatus::from_raw(3 << 8)),
            "exit code 3"
        );
        assert_eq!(
            exit_status_label(&std::process::ExitStatus::from_raw(9)),
            "signal SIGKILL"
        );
    }
}
