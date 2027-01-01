use super::*;
use crate::channel::{ChannelSend, ToolChildChannel, wrap_channel_socket};
use crate::launch_gate::LaunchGate;
use crate::protocol::{ChildToServer, ServerToChild, ToolChildMessage};
use std::io::Write;
use std::time::Duration;
use tokio::net::{TcpListener, UnixStream};

const BOUND: Duration = Duration::from_secs(20);

struct RecordingChannel(mpsc::UnboundedSender<ToolChildMessage>);

impl ChannelSend for RecordingChannel {
    fn send(&self, message: ToolChildMessage) -> bool {
        self.0.send(message).is_ok()
    }
}

struct ReleaseOnDrop(std::fs::File);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        let _ = self.0.write_all(b"release\n");
    }
}

struct Rig {
    gate: Arc<LaunchGate>,
    signal: maho_ext_api::AbortSignal,
    channel: ToolChildChannel,
    _peer: UnixStream,
    frames: mpsc::UnboundedReceiver<ToolChildMessage>,
    updates: mpsc::UnboundedReceiver<Value>,
    update_sender: mpsc::UnboundedSender<Value>,
    cwd: String,
    timeout_seconds: Option<f64>,
}

impl Rig {
    fn new(dir: &Path) -> Self {
        let (client, peer) = UnixStream::pair().expect("socket pair");
        let (frames_tx, frames) = mpsc::unbounded_channel();
        let gate = LaunchGate::new(
            Arc::new(RecordingChannel(frames_tx)),
            None,
            &HashMap::new(),
            None,
        )
        .expect("gate");
        let (update_sender, updates) = mpsc::unbounded_channel();
        Self {
            gate: Arc::new(gate),
            signal: maho_ext_api::AbortSignal::default(),
            channel: wrap_channel_socket(client),
            _peer: peer,
            frames,
            updates,
            update_sender,
            cwd: dir.to_string_lossy().into_owned(),
            timeout_seconds: None,
        }
    }

    fn start(&self, command: String) -> tokio::task::JoinHandle<Result<Value, ToolChildJobError>> {
        let updates = self.update_sender.clone();
        let update: crate::entry::UpdateFn = Arc::new(move |value| {
            let updates = updates.clone();
            async move {
                updates.send(value).map_err(|_| {
                    ToolChildJobError::new("test_update_closed", "update receiver closed")
                })?;
                Ok(())
            }
            .boxed()
        });
        self.start_with_update(command, update)
    }

    fn start_with_update(
        &self,
        command: String,
        update: crate::entry::UpdateFn,
    ) -> tokio::task::JoinHandle<Result<Value, ToolChildJobError>> {
        let job = ToolChildJobContext {
            job_id: "user-bash-test".into(),
            signal: self.signal.clone(),
            channel: self.channel.clone(),
            gate: Arc::clone(&self.gate),
            host_call: Arc::new(|_, _| async { Ok(Value::Null) }.boxed()),
            update,
            generation: 1,
            wake: Arc::new(|_, _| async { Ok(()) }.boxed()),
        };
        let args = UserBashJobArgs {
            command,
            cwd: self.cwd.clone(),
            env: HashMap::new(),
            non_utf8_env: Vec::new(),
            shell_path: Some("/bin/bash".into()),
            timeout_seconds: self.timeout_seconds,
            redact_secrets_in_output: false,
        };
        tokio::spawn(async move { run_user_bash(args, &job).await })
    }

    async fn next_frame(&mut self) -> ToolChildMessage {
        tokio::time::timeout(BOUND, self.frames.recv())
            .await
            .expect("frame in time")
            .expect("frame channel open")
    }

    async fn acknowledge_launch(&mut self) {
        let ToolChildMessage::Child(ChildToServer::Launch { launch_id, .. }) =
            self.next_frame().await
        else {
            panic!("expected launch");
        };
        assert!(
            self.gate
                .handle(&ToolChildMessage::Server(ServerToChild::LaunchAck {
                    launch_id
                }))
        );
    }

    async fn wait_for_launch_done(&mut self) -> Option<String> {
        assert!(matches!(
            self.next_frame().await,
            ToolChildMessage::Child(ChildToServer::LaunchProof { .. })
        ));
        let ToolChildMessage::Child(ChildToServer::LaunchDone { signal, .. }) =
            self.next_frame().await
        else {
            panic!("expected launch completion");
        };
        signal
    }

    async fn wait_for_output(&mut self) {
        tokio::time::timeout(BOUND, self.updates.recv())
            .await
            .expect("output in time")
            .expect("update channel open");
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.channel.close();
    }
}

fn release_pipe(dir: &Path) -> (std::path::PathBuf, ReleaseOnDrop) {
    let path = dir.join("release");
    crate::go_shim::make_fifo(&path).expect("fifo");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .expect("open fifo");
    (path, ReleaseOnDrop(file))
}

#[tokio::test]
async fn dropping_the_running_job_stops_its_owned_process_group() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (fifo, _release) = release_pipe(dir.path());
    let mut rig = Rig::new(dir.path());
    let task = rig.start(format!("printf ready; read line < '{}'", fifo.display()));
    rig.acknowledge_launch().await;
    rig.wait_for_output().await;
    task.abort();
    assert!(
        tokio::time::timeout(BOUND, task)
            .await
            .expect("task ends in time")
            .expect_err("task is cancelled")
            .is_cancelled()
    );
    assert_eq!(rig.wait_for_launch_done().await.as_deref(), Some("SIGKILL"));
}

#[tokio::test]
async fn cancelling_a_running_job_terminates_its_process_group() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (fifo, _release) = release_pipe(dir.path());
    let mut rig = Rig::new(dir.path());
    let task = rig.start(format!("printf ready; read line < '{}'", fifo.display()));
    rig.acknowledge_launch().await;
    rig.wait_for_output().await;
    rig.signal.abort();
    let error = tokio::time::timeout(BOUND, task)
        .await
        .expect("job ends in time")
        .expect("job task")
        .expect_err("job was cancelled");
    assert_eq!(error.code, "user_bash_aborted");
    assert_eq!(rig.wait_for_launch_done().await.as_deref(), Some("SIGKILL"));
}

#[tokio::test]
async fn cancelling_a_running_job_flushes_an_in_flight_update() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (fifo, _release) = release_pipe(dir.path());
    let mut rig = Rig::new(dir.path());
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let entered = Arc::new(std::sync::Mutex::new(Some(entered_tx)));
    let release = Arc::new(std::sync::Mutex::new(Some(release_rx)));
    let (delivered, mut received) = mpsc::unbounded_channel();
    let update: crate::entry::UpdateFn = Arc::new(move |value| {
        let entered = entered.lock().expect("entered lock").take();
        let release = release.lock().expect("release lock").take();
        let delivered = delivered.clone();
        async move {
            if let Some(entered) = entered {
                let _ = entered.send(());
            }
            if let Some(release) = release {
                release.await.map_err(|_| {
                    ToolChildJobError::new("test_update_closed", "update release closed")
                })?;
            }
            delivered.send(value).map_err(|_| {
                ToolChildJobError::new("test_update_closed", "update receiver closed")
            })?;
            Ok(())
        }
        .boxed()
    });
    let task = rig.start_with_update(
        format!("printf ready; read line < '{}'", fifo.display()),
        update,
    );
    rig.acknowledge_launch().await;
    tokio::time::timeout(BOUND, entered_rx)
        .await
        .expect("update starts in time")
        .expect("update starts");
    rig.signal.abort();
    assert_eq!(rig.wait_for_launch_done().await.as_deref(), Some("SIGKILL"));
    release_tx.send(()).expect("release update");
    let value = tokio::time::timeout(BOUND, received.recv())
        .await
        .expect("update arrives in time")
        .expect("update channel open");
    assert_eq!(value["data"], base64_encode(b"ready"));
    let error = tokio::time::timeout(BOUND, task)
        .await
        .expect("job ends in time")
        .expect("job task")
        .expect_err("job was cancelled");
    assert_eq!(error.code, "user_bash_aborted");
}

#[tokio::test]
async fn cancelling_after_leader_exit_does_not_kill_remaining_group_members() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (fifo, mut release) = release_pipe(dir.path());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let port = listener.local_addr().expect("address").port();
    let mut rig = Rig::new(dir.path());
    let task = rig.start(format!(
        "( read line < '{}'; printf survived > /dev/tcp/127.0.0.1/{port} ) & printf ready",
        fifo.display()
    ));
    rig.acknowledge_launch().await;
    rig.wait_for_output().await;
    assert_eq!(rig.wait_for_launch_done().await, None);
    rig.signal.abort();
    let error = tokio::time::timeout(BOUND, task)
        .await
        .expect("job ends in time")
        .expect("job task")
        .expect_err("job was cancelled");
    assert_eq!(error.code, "user_bash_aborted");
    release.0.write_all(b"release\n").expect("release child");
    let (mut stream, _) = tokio::time::timeout(BOUND, listener.accept())
        .await
        .expect("child survives in time")
        .expect("connection");
    let mut message = [0; 8];
    tokio::time::timeout(BOUND, stream.read_exact(&mut message))
        .await
        .expect("message in time")
        .expect("message");
    assert_eq!(&message, b"survived");
}

#[tokio::test]
async fn a_timeout_terminates_a_running_jobs_process_group() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (fifo, _release) = release_pipe(dir.path());
    let mut rig = Rig::new(dir.path());
    rig.timeout_seconds = Some(0.3);
    let task = rig.start(format!("read line < '{}'", fifo.display()));
    rig.acknowledge_launch().await;
    let result = tokio::time::timeout(BOUND, task)
        .await
        .expect("job ends in time")
        .expect("job task");
    let value = match result {
        Ok(value) => value,
        Err(error) => panic!("a timeout is not a job error: {}", error.code),
    };
    assert_eq!(value["exitCode"], 137);
    assert_eq!(rig.wait_for_launch_done().await.as_deref(), Some("SIGKILL"));
}

#[tokio::test]
async fn a_timeout_after_leader_exit_returns_normally_and_spares_the_group() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (fifo, mut release) = release_pipe(dir.path());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let port = listener.local_addr().expect("address").port();
    let mut rig = Rig::new(dir.path());
    rig.timeout_seconds = Some(0.3);
    let task = rig.start(format!(
        "( read line < '{}'; printf survived > /dev/tcp/127.0.0.1/{port} ) & printf ready",
        fifo.display()
    ));
    rig.acknowledge_launch().await;
    let result = tokio::time::timeout(BOUND, task)
        .await
        .expect("job ends in time")
        .expect("job task");
    let value = match result {
        Ok(value) => value,
        Err(error) => panic!("a timeout is not a job error: {}", error.code),
    };
    assert_eq!(value["exitCode"], 0);
    release.0.write_all(b"release\n").expect("release child");
    let (mut stream, _) = tokio::time::timeout(BOUND, listener.accept())
        .await
        .expect("child survives in time")
        .expect("connection");
    let mut message = [0; 8];
    tokio::time::timeout(BOUND, stream.read_exact(&mut message))
        .await
        .expect("message in time")
        .expect("message");
    assert_eq!(&message, b"survived");
}

#[tokio::test]
async fn cancelling_a_running_job_also_terminates_the_other_group_members() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (fifo, _release) = release_pipe(dir.path());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let port = listener.local_addr().expect("address").port();
    let mut rig = Rig::new(dir.path());
    let task = rig.start(format!(
        "( exec 3<>/dev/tcp/127.0.0.1/{port}; read line < '{fifo}' ) & read line < '{fifo}'",
        fifo = fifo.display()
    ));
    rig.acknowledge_launch().await;
    let (mut stream, _) = tokio::time::timeout(BOUND, listener.accept())
        .await
        .expect("member connects in time")
        .expect("connection");
    rig.signal.abort();
    let error = tokio::time::timeout(BOUND, task)
        .await
        .expect("job ends in time")
        .expect("job task")
        .expect_err("job was cancelled");
    assert_eq!(error.code, "user_bash_aborted");
    let mut rest = Vec::new();
    tokio::time::timeout(BOUND, stream.read_to_end(&mut rest))
        .await
        .expect("member connection closes in time")
        .expect("read to end");
    assert!(rest.is_empty());
}
