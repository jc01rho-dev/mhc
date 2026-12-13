use maho_ext_api::{ExecOptions, ExecResult};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::io::AsyncReadExt;

/// Quiet grace after the direct child exits before abandoned inherited pipes are dropped.
const IDLE_GRACE: Duration = Duration::from_millis(250);
/// Time between SIGTERM and SIGKILL of the whole group, and the bound on the final drain.
const TERMINATE_GRACE: Duration = Duration::from_secs(1);
/// Win32 `CREATE_NO_WINDOW`.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub async fn exec_command(
    command: &str,
    args: &[String],
    cwd: &Path,
    options: ExecOptions,
) -> ExecResult {
    let mut command = tokio::process::Command::new(command);
    command
        .args(args)
        .current_dir(options.cwd.as_deref().unwrap_or(cwd))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("__PI_INTERNAL_SPAWN")
        .kill_on_drop(true);
    // senpi#3965 (senpi#6279): hide the console window for console-subsystem children on Windows.
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    // Its own group, so a timeout reaches the descendants that inherited its stdio, not just the
    // direct child.
    #[cfg(unix)]
    command.process_group(0);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return ExecResult {
                stdout: String::new(),
                stderr: error.to_string(),
                code: 1,
                killed: false,
            };
        }
    };
    // Read once: `child.id()` is `None` after the leader is reaped, while the group must stay
    // addressable as long as a descendant holds the inherited pipes.
    let group = child.id();
    let pre_aborted = options
        .signal
        .as_ref()
        .is_some_and(|signal| signal.is_aborted());
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut out_buffer = [0; 8192];
    let mut err_buffer = [0; 8192];
    let mut status = None;
    let mut killed = pre_aborted;
    // Set once the direct child exited: the remaining drain of inherited pipes gets one fixed
    // allowance that reads may not extend, so a surviving descendant cannot keep the call alive.
    let mut exit_drain_deadline = None;
    // Set once the call is being terminated. It bounds the drain independently of the child's
    // status, so reads below cannot extend the call the way the idle grace can.
    let mut terminate_deadline = None;
    let timeout = options
        .timeout_ms
        .filter(|ms| *ms > 0)
        .map(|ms| tokio::time::Instant::now() + Duration::from_millis(ms));
    if pre_aborted {
        terminate(&mut child, group);
        terminate_deadline = Some(tokio::time::Instant::now() + TERMINATE_GRACE);
    }
    loop {
        if status.is_some() && stdout.is_none() && stderr.is_none() {
            break;
        }
        tokio::select! {
            result = child.wait(), if status.is_none() => {
                let waited = match &result {
                    Ok(waited_status) => status_code(waited_status),
                    Err(_) => 1,
                };
                #[cfg(unix)]
                if let Ok(waited_status) = &result {
                    if status_is_signaled(waited_status) {
                        killed = true;
                    }
                }
                status = Some(waited);
                exit_drain_deadline = Some(tokio::time::Instant::now() + IDLE_GRACE);
            }
            result = async { stdout.as_mut().expect("open stdout").read(&mut out_buffer).await }, if stdout.is_some() => {
                match result {
                    Ok(0) | Err(_) => stdout = None,
                    Ok(count) => {
                        out.extend_from_slice(&out_buffer[..count]);
                    }
                }
            }
            result = async { stderr.as_mut().expect("open stderr").read(&mut err_buffer).await }, if stderr.is_some() => {
                match result {
                    Ok(0) | Err(_) => stderr = None,
                    Ok(count) => {
                        err.extend_from_slice(&err_buffer[..count]);
                    }
                }
            }
            () = async { options.signal.as_ref().expect("abort signal").cancelled().await }, if options.signal.is_some() && !killed => {
                killed = true;
                terminate(&mut child, group);
                terminate_deadline = Some(tokio::time::Instant::now() + TERMINATE_GRACE);
            }
            () = deadline(timeout), if timeout.is_some() && !killed => {
                killed = true;
                terminate(&mut child, group);
                terminate_deadline = Some(tokio::time::Instant::now() + TERMINATE_GRACE);
            }
            () = deadline(terminate_deadline), if terminate_deadline.is_some() => {
                // Hard end: kill what is left of the group and start no new read, so descendants
                // that keep writing to the inherited pipes are cut off here whatever their state.
                kill_group(&mut child, group);
                if status.is_none() {
                    // The kill can fail (EPERM, a disappeared group), so the wait is bounded too: a
                    // hard end must not become an unbounded one.
                    let reaped = tokio::time::timeout(
                        TERMINATE_GRACE,
                        child.wait(),
                    )
                    .await;
                    status = Some(
                        reaped
                            .ok()
                            .and_then(Result::ok)
                            .map(|reaped_status| status_code(&reaped_status))
                            .unwrap_or(1),
                    );
                }
                break;
            }
            () = deadline(exit_drain_deadline), if exit_drain_deadline.is_some() && terminate_deadline.is_none() => {
                // The direct child is gone but something it spawned still holds the pipes. Reads no
                // longer extend this deadline, so stop draining here rather than for as long as that
                // descendant keeps writing. Ending the drain does not signal it, but closing our read
                // ends of those pipes does: a descendant that writes again after this fails with
                // EPIPE/SIGPIPE. That is the accepted cost of a bounded call — a background process
                // the child started must not hold the extension host open.
                break;
            }
        }
    }
    ExecResult {
        stdout: String::from_utf8_lossy(&out).into_owned(),
        stderr: String::from_utf8_lossy(&err).into_owned(),
        code: status.unwrap_or(0),
        killed,
    }
}

async fn deadline(deadline: Option<tokio::time::Instant>) {
    tokio::time::sleep_until(deadline.expect("enabled deadline")).await;
}

/// SIGTERM the child's whole group, so descendants that inherited its stdio stop writing too.
#[cfg(unix)]
fn terminate(_child: &mut tokio::process::Child, group: Option<u32>) {
    signal_group(group, nix::sys::signal::Signal::SIGTERM);
}

#[cfg(not(unix))]
fn terminate(child: &mut tokio::process::Child, _group: Option<u32>) {
    let _ = child.start_kill();
}

/// SIGKILL whatever is left of the group once the termination grace has passed.
#[cfg(unix)]
fn kill_group(child: &mut tokio::process::Child, group: Option<u32>) {
    signal_group(group, nix::sys::signal::Signal::SIGKILL);
    let _ = child.start_kill();
}

#[cfg(not(unix))]
fn kill_group(child: &mut tokio::process::Child, _group: Option<u32>) {
    let _ = child.start_kill();
}

/// Signals the process group led by `group` (spawned with `process_group(0)`).
#[cfg(unix)]
fn signal_group(group: Option<u32>, signal: nix::sys::signal::Signal) {
    // `kill(-0)` would signal this process's own group, so a missing or zero group is a no-op.
    if let Some(raw) = group
        .filter(|id| *id > 0)
        .and_then(|id| i32::try_from(id).ok())
    {
        let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(-raw), signal);
    }
}
/// Whether a waited status reports death by signal rather than a plain exit code, so the
/// termination path's kill is not mistaken for a normal exit when the child dies by signal.
#[cfg(unix)]
fn status_is_signaled(status: &std::process::ExitStatus) -> bool {
    use std::os::unix::process::ExitStatusExt;
    status.signal().is_some()
}
/// The exit code `ExecResult.code` carries: the child's code when it exited normally, 1 when it
/// died by signal or could not be waited (there is no code to report), matching the wait arms.
#[cfg(unix)]
fn status_code(status: &std::process::ExitStatus) -> i32 {
    status.code().unwrap_or(1)
}
