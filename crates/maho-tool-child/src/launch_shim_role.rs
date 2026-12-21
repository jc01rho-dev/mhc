//! The `launch-shim` role (senpi#3566, plan todo 4, Windows), started by a tool child for one command.
//!
//! Breakaway mode, for an explicit `detached: true` launch: it starts the command outside the child's Job Object, writes
//! `{"pid":N}` on fd 3 so the child can report `command_started{breakaway:true}`, waits, and exits with the command's
//! exit code. The shim, a plain child of the tool child, is outside the job as well (senpi#4230): it only waits on a
//! command that outlives the job by contract.
//!
//! Job mode (`SENPI_TOOL_CHILD_JOB` set), for a synchronous launch (senpi#4230): it starts the command suspended inside
//! the generation's job and a kill-on-close job of its own, resumes it, writes its report and exits with its exit code.
use crate::launch_env_names::{LAUNCH_SHIM_COMMAND_LINE_ENV, ProcessEnv};
#[cfg(windows)]
use crate::launch_env_names::{LAUNCH_SHIM_REPORT_ENV, TOOL_CHILD_JOB_ENV};
#[cfg(windows)]
use crate::shim_launch::{JobShimReport, failure_report, start_in_generation_job};
#[cfg(windows)]
use crate::windows_job::load_kernel32_job;
#[cfg(windows)]
use std::io::Write;

/// The descriptor the shim reports the command's pid on.
pub const PID_FD: i32 = 3;

/// `runLaunchShimRole`. `write_pid` writes the given line to [`PID_FD`]; the Windows caller passes [`write_pid_fd`].
pub fn run_launch_shim_role(
    env: &ProcessEnv,
    write_pid: impl FnOnce(&str) -> std::io::Result<()>,
) -> ! {
    let command_line = env.get(LAUNCH_SHIM_COMMAND_LINE_ENV);
    let kernel = crate::windows_breakaway::load_kernel32_process();
    let kernel_available = kernel.is_some();
    if command_line.is_none_or(|line| line.is_empty()) || !kernel_available {
        eprintln!(
            "launch-shim: {}",
            if kernel_available {
                "command line unavailable"
            } else {
                "kernel32 unavailable"
            }
        );
        std::process::exit(70);
    }
    #[cfg(windows)]
    {
        let command_line = command_line.map(String::as_str).unwrap_or_default();
        let Some(kernel) = kernel else {
            std::process::exit(70);
        };
        if let Some(job_name) = env.get(TOOL_CHILD_JOB_ENV) {
            run_in_job(kernel, command_line, job_name, env);
        }
        // start_breakaway hands the command an environment without the shim's own role and command line.
        let code = match crate::windows_breakaway::start_breakaway(kernel, command_line, env) {
            Ok(command) => {
                let line = format!("{}\n", serde_json::json!({ "pid": command.pid }));
                if let Err(error) = write_pid(&line) {
                    eprintln!("launch-shim: {error}");
                    std::process::exit(1);
                }
                command.wait()
            }
            Err(error) => Err(error),
        };
        match code {
            // Windows exit codes are unsigned 32-bit; `process.exit` passes them through unchanged.
            Ok(code) => std::process::exit(code as i32),
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (write_pid, kernel);
        std::process::exit(70);
    }
}

/// Job mode: the command runs suspended inside the generation's job and the shim's own kill-on-close job, and the shim
/// reports what it started (or why nothing started) in `SENPI_LAUNCH_SHIM_REPORT`.
#[cfg(windows)]
fn run_in_job(
    kernel: std::sync::Arc<dyn crate::windows_breakaway::Kernel32Process>,
    command_line: &str,
    job_name: &str,
    env: &ProcessEnv,
) -> ! {
    let report_path = env.get(LAUNCH_SHIM_REPORT_ENV);
    let report = |value: &JobShimReport| {
        if let Some(path) = report_path {
            let text = match value {
                JobShimReport::Started { pid } => serde_json::json!({ "pid": pid }).to_string(),
                JobShimReport::Failed { code, message } => {
                    serde_json::json!({ "code": code, "message": message }).to_string()
                }
            };
            let _ = std::fs::write(path, text);
        }
    };
    let Some(job_kernel) = load_kernel32_job() else {
        report(&JobShimReport::Failed {
            code: "tool_child_job_assign_failed".to_string(),
            message: "launch-shim: kernel32 unavailable".to_string(),
        });
        std::process::exit(70);
    };
    let command = match start_in_generation_job(kernel, job_kernel, job_name, command_line, env) {
        Ok(command) => command,
        Err(error) => {
            report(&failure_report(&error));
            std::process::exit(70);
        }
    };
    report(&JobShimReport::Started { pid: command.pid });
    match command.wait() {
        Ok(code) => std::process::exit(code as i32),
        Err(error) => {
            let _ = std::io::stderr().write_all(format!("{error}\n").as_bytes());
            std::process::exit(1);
        }
    }
}

/// `writeSync(PID_FD, line)`: writes to the C runtime's descriptor 3 (the pipe the parent tool child handed the shim).
/// Rust's std has no handle for a raw CRT descriptor, so this calls the CRT `_write` directly.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn write_pid_fd(line: &str) -> std::io::Result<()> {
    unsafe extern "C" {
        fn _write(fd: i32, buffer: *const std::ffi::c_void, count: u32) -> i32;
    }
    let mut rest = line.as_bytes();
    while !rest.is_empty() {
        let count = u32::try_from(rest.len()).unwrap_or(u32::MAX);
        // SAFETY: `rest` is a live slice of at least `count` bytes and `_write` only reads from it.
        let written = unsafe { _write(PID_FD, rest.as_ptr().cast(), count) };
        if written <= 0 {
            return Err(std::io::Error::last_os_error());
        }
        rest = &rest[written as usize..];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pid_is_reported_on_descriptor_three() {
        assert_eq!(PID_FD, 3);
    }
}
