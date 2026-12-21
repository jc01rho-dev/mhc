use crate::{definition::AbortSignal, grep::engine::GrepEngineError};
use std::{path::Path, time::Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

const MAX_LIST_BYTES: usize = 8 << 20;
const MAX_LIST_PATHS: usize = 65_536;
const MAX_STDERR_BYTES: usize = 64 << 10;

async fn bounded_output(
    mut pipe: impl AsyncRead + Unpin,
    limit: usize,
    listing: bool,
) -> Result<Vec<u8>, GrepEngineError> {
    let mut bytes = Vec::new();
    let mut paths = 0;
    let mut chunk = [0; 8192];
    loop {
        let count = pipe
            .read(&mut chunk)
            .await
            .map_err(|error| GrepEngineError::EngineUnavailable(error.to_string()))?;
        if count == 0 {
            return Ok(bytes);
        }
        if listing {
            paths += chunk[..count].iter().filter(|&&byte| byte == 0).count();
        }
        if listing && (count > limit - bytes.len() || paths > MAX_LIST_PATHS) {
            return Err(GrepEngineError::EngineUnavailable(
                "ripgrep output resource limit exceeded".into(),
            ));
        }
        let retained = count.min(limit - bytes.len());
        bytes.extend_from_slice(&chunk[..retained]);
    }
}

pub fn check(deadline: Instant, signal: &AbortSignal) -> Result<(), GrepEngineError> {
    if signal.is_aborted() {
        return Err(GrepEngineError::Aborted);
    }
    if Instant::now() >= deadline {
        return Err(GrepEngineError::EngineUnavailable("TIMED_OUT".into()));
    }
    Ok(())
}
pub async fn run(
    args: &[String],
    cwd: &Path,
    input: Option<Vec<u8>>,
    deadline: Instant,
    signal: &AbortSignal,
) -> Result<Vec<u8>, GrepEngineError> {
    run_with_descriptors(args, cwd, input, deadline, signal, &[]).await
}

pub async fn run_with_descriptors(
    args: &[String],
    cwd: &Path,
    input: Option<Vec<u8>>,
    deadline: Instant,
    signal: &AbortSignal,
    descriptors: &[i32],
) -> Result<Vec<u8>, GrepEngineError> {
    if signal.is_aborted() {
        return Err(GrepEngineError::Aborted);
    }
    if Instant::now() >= deadline {
        return Err(GrepEngineError::EngineUnavailable("TIMED_OUT".into()));
    }
    if let Some(overflow) = super::argv::command_line_overflow(args, super::argv::platform()) {
        return Err(GrepEngineError::EngineUnavailable(format!(
            "Cannot run ripgrep: {overflow}. Search fewer paths at once."
        )));
    }
    let executable = crate::managed_tools::ensure_tool(crate::managed_tools::ManagedTool::Rg)
        .await
        .ok_or_else(|| {
            GrepEngineError::EngineUnavailable(
                "ripgrep is unavailable and could not be downloaded".into(),
            )
        })?;
    if signal.is_aborted() {
        return Err(GrepEngineError::Aborted);
    }
    if Instant::now() >= deadline {
        return Err(GrepEngineError::EngineUnavailable("TIMED_OUT".into()));
    }
    let mut command = tokio::process::Command::new(executable);
    command
        .arg("--no-config")
        .args(args)
        .current_dir(cwd)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    if !descriptors.is_empty() {
        descriptors::attach(&mut command, descriptors);
    }
    #[cfg(not(unix))]
    let _ = descriptors;
    let mut child = command
        .spawn()
        .map_err(|e| GrepEngineError::EngineUnavailable(format!("Failed to run ripgrep: {e}")))?;
    let stdin = child.stdin.take();
    let operation = async {
        let writer = async {
            if let (Some(mut stdin), Some(input)) = (stdin, input)
                && let Err(error) = stdin.write_all(&input).await
                && error.kind() != std::io::ErrorKind::BrokenPipe
            {
                return Err(GrepEngineError::EngineUnavailable(format!(
                    "Failed to write ripgrep input: {error}"
                )));
            }
            Ok(())
        };
        let reader = async {
            let stdout = child.stdout.take().expect("piped rg stdout");
            let stderr = child.stderr.take().expect("piped rg stderr");
            let listing = args.first().is_some_and(|arg| arg == "--files");
            let (stdout, stderr) = tokio::try_join!(
                bounded_output(
                    stdout,
                    if listing { MAX_LIST_BYTES } else { usize::MAX },
                    listing
                ),
                bounded_output(stderr, MAX_STDERR_BYTES, false),
            )?;
            let status = child
                .wait()
                .await
                .map_err(|error| GrepEngineError::EngineUnavailable(error.to_string()))?;
            Ok(std::process::Output {
                status,
                stdout,
                stderr,
            })
        };
        let (_, output) = tokio::try_join!(writer, reader)?;
        let error = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if !(matches!(output.status.code(), Some(0 | 1))
            || output.status.code() == Some(2)
                && error.lines().all(|line| {
                    line.starts_with("No files were searched")
                        || line == "Running with --debug will show why files are being skipped."
                }))
        {
            let lower = error.to_lowercase();
            return Err(
                if lower.contains("look-around") || lower.contains("backreference") {
                    GrepEngineError::UnsupportedRegex(error)
                } else if lower.contains("regex parse error")
                    || lower.contains("error compiling pattern")
                    || lower.contains("not allowed in a regex")
                {
                    GrepEngineError::InvalidPattern(error)
                } else if lower.contains("error parsing glob") {
                    GrepEngineError::InvalidGlob(error)
                } else if lower.contains("file type") {
                    GrepEngineError::UnknownType(error)
                } else {
                    GrepEngineError::EngineUnavailable(error)
                },
            );
        }
        Ok(output.stdout)
    };
    tokio::select! {
        result = operation => result,
        () = signal.cancelled() => Err(GrepEngineError::Aborted),
        () = tokio::time::sleep_until(deadline.into()) => Err(GrepEngineError::EngineUnavailable("TIMED_OUT".into())),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::process::Stdio;

    async fn child_output(
        count: usize,
        zero: bool,
        limit: usize,
        listing: bool,
    ) -> Result<Vec<u8>, GrepEngineError> {
        let byte = if zero { "b'\\x00'" } else { "b'x'" };
        let script = format!("import sys; sys.stdout.buffer.write({byte} * {count})");
        let mut child = tokio::process::Command::new("python3")
            .args(["-c", &script])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("output producer");
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            bounded_output(child.stdout.take().expect("stdout"), limit, listing),
        )
        .await
        .expect("bounded output");
        let status = tokio::time::timeout(std::time::Duration::from_secs(30), child.wait())
            .await
            .expect("bounded producer")
            .expect("producer exits");
        if result.is_ok() {
            assert!(status.success());
        }
        result
    }

    #[tokio::test]
    async fn output_limits_allow_the_boundary_and_reject_the_next_byte_or_path() {
        for (size, zero, limit, listing) in [
            (MAX_LIST_BYTES, false, MAX_LIST_BYTES, true),
            (MAX_LIST_PATHS, true, MAX_LIST_BYTES, true),
        ] {
            let bytes = child_output(size, zero, limit, listing)
                .await
                .expect("boundary is allowed");
            assert_eq!(bytes.len(), size);
            assert!(matches!(
                child_output(size + 1, zero, limit, listing).await,
                Err(GrepEngineError::EngineUnavailable(_))
            ));
        }
        let stderr = child_output(MAX_STDERR_BYTES + 1, false, MAX_STDERR_BYTES, false)
            .await
            .expect("oversized stderr is drained");
        assert_eq!(stderr, vec![b'x'; MAX_STDERR_BYTES]);
    }
}

#[cfg(unix)]
pub(crate) mod descriptors {
    #![allow(unsafe_code)]

    /// Clears `FD_CLOEXEC` on each already-open descriptor in the post-fork child so `rg` reads
    /// `/dev/fd/<fd>` directly without `dup2` (which could clobber `Command::spawn`'s internal
    /// exec-error pipe) and without doubling descriptor usage under tight `RLIMIT_NOFILE`.
    pub(super) fn attach(command: &mut tokio::process::Command, fds: &[i32]) {
        use std::os::unix::process::CommandExt;
        let fds = fds.to_vec();
        // SAFETY: runs post-fork pre-exec with a pre-allocated Vec and calls only async-signal-safe
        // `fcntl(fd, F_SETFD, 0)` on caller-owned open descriptors kept alive until `spawn` returns;
        // clearing `FD_CLOEXEC` in the child never mutates parent flags or `Command`'s exec pipe.
        unsafe {
            command.as_std_mut().pre_exec(move || {
                for &fd in &fds {
                    let _ = nix::fcntl::fcntl(
                        fd,
                        nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::empty()),
                    )?;
                }
                Ok(())
            });
        }
    }

    /// Caps descriptor batching within current `RLIMIT_NOFILE` headroom (e.g. macOS default 256).
    pub(in crate::grep::rg) fn batch_limit(default_max: usize) -> usize {
        // SAFETY: `libc::rlimit` is plain C integer fields and `getrlimit` writes into `limit`.
        let (rc, limit) = unsafe {
            let mut limit: nix::libc::rlimit = std::mem::zeroed();
            let rc = nix::libc::getrlimit(nix::libc::RLIMIT_NOFILE, &mut limit);
            (rc, limit)
        };
        if rc != 0 || limit.rlim_cur == nix::libc::RLIM_INFINITY {
            return default_max;
        }
        let Ok(soft) = usize::try_from(limit.rlim_cur) else {
            return default_max;
        };
        if default_max == 0 {
            return 0;
        }
        let headroom_cap = (soft / 2).min(soft.saturating_sub(48));
        headroom_cap.clamp(1, default_max)
    }
}
