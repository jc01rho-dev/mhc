use crate::bridge::protocol::{decode_bridge_frame, encode_bridge_frame};
use serde_json::Value;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Child;
use tokio::sync::{mpsc, watch};

const MAX_FRAME_LINE_BYTES: usize = 64 * 1024 * 1024;
const DRAIN_AFTER_EXIT: Duration = Duration::from_millis(250);

enum BoundedLine {
    Complete,
    Final,
    End,
}

async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    line: &mut Vec<u8>,
    exited: &mut watch::Receiver<bool>,
) -> std::io::Result<BoundedLine> {
    line.clear();
    loop {
        let draining = *exited.borrow();
        let available = if draining {
            tokio::select! {
                biased;
                result = reader.fill_buf() => Some(result?),
                _ = tokio::time::sleep(DRAIN_AFTER_EXIT) => None,
            }
        } else {
            tokio::select! {
                biased;
                result = reader.fill_buf() => Some(result?),
                changed = exited.changed() => {
                    if changed.is_err() {
                        return Ok(BoundedLine::End);
                    }
                    continue;
                }
            }
        };
        let Some(available) = available else {
            return Ok(if line.is_empty() {
                BoundedLine::End
            } else {
                BoundedLine::Final
            });
        };
        if available.is_empty() {
            return Ok(if line.is_empty() {
                BoundedLine::End
            } else {
                BoundedLine::Final
            });
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let length = newline.unwrap_or(available.len());
        if length > MAX_FRAME_LINE_BYTES - line.len() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("kernel frame exceeded the {MAX_FRAME_LINE_BYTES}-byte limit"),
            ));
        }
        line.extend_from_slice(&available[..length]);
        reader.consume(length + usize::from(newline.is_some()));
        if newline.is_some() {
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Ok(BoundedLine::Complete);
        }
    }
}

/// Win32 `CREATE_NO_WINDOW`.
#[cfg(windows)]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, thiserror::Error)]
pub enum ProcessError {
    #[error("Kernel process error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Kernel process did not exit after SIGKILL")]
    Retirement,
    #[error("Kernel is closed")]
    Closed,
    #[error("Kernel startup failed: {0}")]
    Startup(String),
    #[error("Kernel exited before completing the cell")]
    Exited,
    #[error("JavaScript worker exited: {0}")]
    ExitedWithStatus(std::process::ExitStatus),
    #[error("{message}")]
    WorkerFailure {
        message: String,
        name: Option<String>,
        stack: Option<String>,
    },
    #[error("Kernel frame serialization failed: {0}")]
    Json(#[from] serde_json::Error),
}

pub struct SubprocessProcess {
    child: Child,
    /// Captured at spawn: `Child::id` goes `None` once the child is reaped, and the group
    /// survives a crash.
    group_pid: Option<u32>,
    group_swept: bool,
    input: mpsc::UnboundedSender<String>,
    output: mpsc::Receiver<Result<Value, ProcessError>>,
    drain: watch::Sender<bool>,
    crash_cause: std::sync::Arc<std::sync::Mutex<Option<Value>>>,
    readers: Vec<tokio::task::JoinHandle<()>>,
    retiring: bool,
    /// The kernel process's spawn record for its session (senpi#6978), released when the process goes.
    attestation: Option<maho_tools::session_spawn_attestation::SessionSpawnAttestation>,
}

impl SubprocessProcess {
    pub fn spawn(
        command: impl AsRef<std::ffi::OsStr>,
        args: &[String],
        cwd: &Path,
        env: &std::collections::HashMap<String, String>,
        non_utf8_env: &[(String, std::ffi::OsString)],
    ) -> Result<Self, ProcessError> {
        Self::spawn_with_frame_token(command, args, cwd, env, non_utf8_env, None)
    }
    pub fn spawn_with_frame_token(
        command: impl AsRef<std::ffi::OsStr>,
        args: &[String],
        cwd: &Path,
        env: &std::collections::HashMap<String, String>,
        non_utf8_env: &[(String, std::ffi::OsString)],
        token: Option<String>,
    ) -> Result<Self, ProcessError> {
        let mut command = tokio::process::Command::new(command);
        command
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .envs(non_utf8_env.iter().map(|(name, value)| (name, value)))
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        // senpi#3965 (senpi#6279): kernel children can be console-subsystem exes on Windows.
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);
        let mut child = command.spawn()?;
        let group_pid = child.id();
        let mut input = child
            .stdin
            .take()
            .ok_or_else(|| ProcessError::Startup("stdin unavailable".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ProcessError::Startup("stdout unavailable".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| ProcessError::Startup("stderr unavailable".into()))?;
        let (sender, output) = mpsc::channel(256);
        let (drain, exit_rx) = watch::channel(false);
        let mut stdout_exit = exit_rx.clone();
        let mut stderr_exit = exit_rx;
        let error_sender = sender.clone();
        let write_errors = sender.downgrade();
        // Match child.stdin.write: enqueue in order without waiting for pipe capacity.
        let (input_sender, mut writes) = mpsc::unbounded_channel::<String>();
        let writer_task = tokio::spawn(async move {
            while let Some(frame) = writes.recv().await {
                if let Err(error) = input.write_all(frame.as_bytes()).await {
                    if let Some(sender) = write_errors.upgrade() {
                        let _ = sender.send(Err(ProcessError::Io(error))).await;
                    }
                    return;
                }
            }
        });
        let crash_cause = std::sync::Arc::new(std::sync::Mutex::new(None));
        let stderr_crash_cause = crash_cause.clone();
        let stderr_token = token.clone();
        let stdout_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut line = Vec::new();
            loop {
                match read_bounded_line(&mut reader, &mut line, &mut stdout_exit).await {
                    Ok(outcome @ (BoundedLine::Complete | BoundedLine::Final)) => {
                        let text = match std::str::from_utf8(&line) {
                            Ok(text) => text,
                            Err(error) => {
                                let _ = sender.send(Ok(serde_json::json!({"type":"init-failed","error":{"message":error.to_string()}}))).await;
                                return;
                            }
                        };
                        let message = match &token {
                            Some(token) => super::super::js::process_worker::decode_process_frame(text, token),
                            None => decode_bridge_frame(text, None).unwrap_or_else(|error| serde_json::json!({"type":"text","stream":"stderr","data":format!("{error}\n")})),
                        };
                        if sender.send(Ok(message)).await.is_err() {
                            return;
                        }
                        if line.capacity() > 1024 * 1024 {
                            line = Vec::new();
                        }
                        if matches!(outcome, BoundedLine::Final) {
                            return;
                        }
                    }
                    Ok(BoundedLine::End) => return,
                    Err(error) => {
                        if error.kind() == std::io::ErrorKind::InvalidData {
                            maho_ext_api::diagnostic(&error.to_string());
                        }
                        if sender.send(Ok(serde_json::json!({"type":"init-failed","error":{"message":error.to_string()}}))).await.is_err() { return; }
                        return;
                    }
                }
            }
        });
        let stderr_task = tokio::spawn(async move {
            let mut stderr = stderr;
            let mut chunk = [0u8; 8192];
            let mut tail = Vec::new();
            loop {
                let draining = *stderr_exit.borrow();
                let read = if draining {
                    tokio::select! {
                        biased;
                        result = stderr.read(&mut chunk) => Some(result),
                        _ = tokio::time::sleep(DRAIN_AFTER_EXIT) => None,
                    }
                } else {
                    tokio::select! {
                        biased;
                        result = stderr.read(&mut chunk) => Some(result),
                        changed = stderr_exit.changed() => {
                            if changed.is_err() {
                                return;
                            }
                            continue;
                        }
                    }
                };
                let Some(read) = read else {
                    return;
                };
                match read {
                    Ok(0) => return,
                    Ok(length) => {
                        if let Some(token) = &stderr_token {
                            tail.extend_from_slice(&chunk[..length]);
                            if tail.len() > 16 * 1024 {
                                tail.drain(..tail.len() - 16 * 1024);
                            }
                            if let Some(cause) = super::super::js::process_worker::crash_cause_from(
                                &String::from_utf8_lossy(&tail),
                                token,
                            ) {
                                *stderr_crash_cause.lock().expect("JS crash cause lock") =
                                    Some(cause);
                            }
                        }
                        if error_sender.send(Ok(serde_json::json!({"type":"text","stream":"stderr","data":String::from_utf8_lossy(&chunk[..length])}))).await.is_err() { return; }
                    }
                    Err(error) => {
                        maho_ext_api::diagnostic(&format!("kernel stderr read failed: {error}"));
                        return;
                    }
                }
            }
        });
        Ok(Self {
            child,
            group_pid,
            group_swept: false,
            input: input_sender,
            output,
            drain,
            crash_cause,
            readers: vec![stdout_task, stderr_task, writer_task],
            retiring: false,
            attestation: None,
        })
    }

    /// senpi `attestKernelChild`: records this kernel process for the session it runs for.
    pub fn attest_session(
        &mut self,
        session_env: Option<&crate::kernels::session_env::SessionEnvironment>,
    ) {
        self.attestation =
            super::session_spawn_attestation::attest_kernel_spawn(session_env, self.child.id());
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }
    /// The process-group leader id, retained after reaping so descendants can still be killed.
    pub fn group_pid(&self) -> Option<u32> {
        self.group_pid
    }
    pub async fn send_token(&mut self, token: &str) -> Result<(), ProcessError> {
        self.input
            .send(format!("{token}\n"))
            .map_err(|_| ProcessError::Closed)?;
        Ok(())
    }
    pub async fn wait(&mut self) -> Result<std::process::ExitStatus, ProcessError> {
        self.child.wait().await.map_err(ProcessError::Io)
    }
    pub async fn try_wait(&mut self) -> Result<Option<std::process::ExitStatus>, ProcessError> {
        self.child.try_wait().map_err(ProcessError::Io)
    }
    pub fn is_retiring(&self) -> bool {
        self.retiring
    }
    pub async fn send(&mut self, message: &Value) -> Result<bool, ProcessError> {
        if self.retiring {
            return Ok(false);
        }
        self.input
            .send(encode_bridge_frame(message)?)
            .map_err(|_| ProcessError::Closed)?;
        Ok(true)
    }
    pub async fn next_message(&mut self) -> Result<Value, ProcessError> {
        if self.retiring {
            return Err(ProcessError::Exited);
        }
        if self.child.try_wait()?.is_some() {
            self.drain.send_replace(true);
            self.sweep_group(self.group_pid);
        }
        let (message, exited) = {
            let Self { child, output, .. } = self;
            tokio::select! {
                biased;
                message = output.recv() => (message, false),
                status = child.wait() => {
                    status?;
                    (None, true)
                }
            }
        };
        let message = if exited {
            self.drain.send_replace(true);
            self.sweep_group(self.group_pid);
            self.output.recv().await
        } else {
            message
        };
        match message {
            Some(message) => message,
            None => {
                let status = self.child.wait().await?;
                let cause = self.crash_cause.lock().expect("JS crash cause lock").take();
                // A crashed kernel still owns its group: reap descendants before reporting the exit.
                self.sweep_group(self.group_pid);
                match cause {
                    Some(cause) => Err(super::super::js::worker_host::error_from_bridge(&cause)),
                    None => Err(ProcessError::ExitedWithStatus(status)),
                }
            }
        }
    }
    pub fn retire(&mut self) {
        self.retiring = true;
        for task in &self.readers {
            task.abort();
        }
        self.sweep_group(self.group_pid);
    }
    pub async fn terminate(
        &mut self,
        initial_signal: &str,
        escalation: Duration,
    ) -> Result<(), ProcessError> {
        self.retire();
        let pid = self.child.id();
        if self.child.try_wait()?.is_some() {
            self.sweep_group(pid);
            self.join_readers().await;
            return Ok(());
        }
        self.signal(initial_signal).await?;
        if let Ok(status) = tokio::time::timeout(escalation, self.child.wait()).await {
            status?;
            self.sweep_group(pid);
            self.join_readers().await;
            return Ok(());
        }
        self.signal("KILL").await?;
        tokio::time::timeout(Duration::from_millis(500), self.child.wait())
            .await
            .map_err(|_| ProcessError::Retirement)??;
        self.sweep_group(pid);
        self.join_readers().await;
        Ok(())
    }
    async fn join_readers(&mut self) {
        for reader in self.readers.drain(..) {
            let _ = reader.await;
        }
    }
    fn sweep_group(&mut self, pid: Option<u32>) {
        if self.group_swept || pid.is_none() {
            return;
        }
        self.group_swept = true;
        #[cfg(unix)]
        if let Some(pid) = pid
            && let Some(pid) = i32::try_from(pid)
                .ok()
                .and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
        #[cfg(not(unix))]
        let _ = pid;
    }
    pub async fn shutdown(&mut self, frame: Option<&Value>) -> Result<(), ProcessError> {
        if let Some(frame) = frame {
            let _ = self.send(frame).await;
        }
        self.terminate("TERM", Duration::from_millis(1500)).await
    }
    async fn signal(&mut self, signal: &str) -> Result<(), ProcessError> {
        #[cfg(not(unix))]
        {
            let _ = signal;
            if let Some(pid) = self.child.id() {
                super::super::js::process_tree_host::terminate_process_trees(
                    &[pid],
                    super::super::js::process_tree_host::TerminateProcessTreesOptions {
                        grace_ms: 0,
                        kill_wait_ms: Some(500),
                        owner_pid: None,
                    },
                )
                .await;
            }
        }
        #[cfg(unix)]
        if let Some(pid) = self.child.id() {
            use rustix::process::Signal;
            let known = match signal {
                "HUP" | "1" => Some(Signal::HUP),
                "INT" | "2" => Some(Signal::INT),
                "QUIT" | "3" => Some(Signal::QUIT),
                "KILL" | "9" => Some(Signal::KILL),
                "TERM" | "15" => Some(Signal::TERM),
                _ => None,
            };
            if let Some(sig) = known {
                let sent = i32::try_from(pid)
                    .ok()
                    .and_then(rustix::process::Pid::from_raw)
                    .is_some_and(|pid| rustix::process::kill_process_group(pid, sig).is_ok());
                if sent {
                    return Ok(());
                }
                self.child.start_kill()?;
                return Ok(());
            }
            let status = tokio::process::Command::new("kill")
                .args([format!("-{signal}"), "--".into(), format!("-{pid}")])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await?;
            if status.success() {
                return Ok(());
            }
        }
        self.child.start_kill()?;
        Ok(())
    }
}

impl Drop for SubprocessProcess {
    fn drop(&mut self) {
        for task in &self.readers {
            task.abort();
        }
        if let Some(attestation) = self.attestation.take() {
            attestation.release();
        }
        self.sweep_group(self.group_pid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn exit_waits_for_a_reader_delayed_past_the_old_drain_window() {
        let cwd = Path::new(env!("CARGO_MANIFEST_DIR"));
        let env = maho_ext_api::process_env::vars().into_iter().collect();
        let mut process = SubprocessProcess::spawn(
            "bun",
            &["-e".into(), "process.exit(0)".into()],
            cwd,
            &env,
            &[],
        )
        .expect("worker");
        tokio::time::timeout(Duration::from_secs(5), process.wait())
            .await
            .expect("worker exits")
            .expect("status");
        for reader in &process.readers {
            reader.abort();
        }
        let (sender, output) = mpsc::channel(1);
        process.output = output;
        let mut exited = process.drain.subscribe();
        tokio::time::pause();
        let frame = serde_json::json!({"type": "ready"});
        let pending = process.next_message();
        tokio::pin!(pending);
        let deliver = async {
            exited.changed().await.expect("exit observed");
            tokio::time::advance(Duration::from_secs(1)).await;
            let _elapsed = tokio::time::timeout(Duration::ZERO, std::future::pending::<()>())
                .await
                .expect_err("timer driver tick");
            sender
                .send(Ok(frame.clone()))
                .await
                .expect("delayed output");
        };
        tokio::pin!(deliver);
        tokio::select! {
            biased;
            result = &mut pending => panic!("reader completed before output: {result:?}"),
            () = &mut deliver => {}
        }
        assert_eq!(pending.await.expect("frame"), frame);
    }
}
