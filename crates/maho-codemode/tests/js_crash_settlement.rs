use maho_codemode::kernels::{
    js::{
        process_worker::crash_cause_from,
        run_queue::JavaScriptRunQueue,
        worker_host::{bridge_error, error_from_bridge},
    },
    shared::{subprocess_contract::KernelRunInput, subprocess_process::SubprocessProcess},
};
use serde_json::json;

#[test]
fn crash_preserves_error_and_elapsed_time_without_settling_waiting_cell() {
    // Given an active cell and a queued successor.
    let mut queue = JavaScriptRunQueue::default();
    let active = queue.enqueue(
        KernelRunInput {
            cell_id: "active".into(),
            code: String::new(),
            timeout_ms: None,
        },
        None,
        None,
    );
    let waiting = queue.enqueue(
        KernelRunInput {
            cell_id: "waiting".into(),
            code: String::new(),
            timeout_ms: None,
        },
        None,
        None,
    );
    queue.start_next(100.0);
    let cause = json!({"message":"worker failed","name":"TypeError","stack":"TypeError: worker failed\n at cell:1"});
    let error = error_from_bridge(&cause);

    // When the worker crashes after 42.6 ms of execution.
    let mut run = queue.release_active().expect("active run");
    JavaScriptRunQueue::settle_crashed(&mut run, &error, 142.6);

    // Then its structured error and rounded duration survive, and the successor waits.
    let result = active.borrow();
    let result = result.as_ref().expect("settled").as_ref().expect("result");
    assert_eq!(result["error"], cause);
    assert_eq!(result["durationMs"], 43.0);
    assert_eq!(result["ok"], false);
    assert!(result.get("kernelState").is_none());
    assert!(waiting.borrow().is_none());
    assert_eq!(queue.snapshot(), (None, vec!["waiting".into()]));
}

#[test]
fn process_crash_cause_requires_matching_token() {
    // Given stderr with a process-owned crash report.
    let stderr =
        "output\nsenpi-kernel-crash secret {\"message\":\"boom\",\"name\":\"RangeError\"}\n";
    // When the host reads that report with its own token.
    let cause = crash_cause_from(stderr, "secret").expect("crash cause");
    // Then the error survives and reports for another process are ignored.
    assert_eq!(bridge_error(&error_from_bridge(&cause)), cause);
    assert!(crash_cause_from(stderr, "other").is_none());
}

#[tokio::test]
async fn subprocess_exit_keeps_exit_code() {
    // Given a real Bun subprocess that exits before producing a result.
    let cwd = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let env = maho_ext_api::process_env::vars().into_iter().collect();
    let mut process = SubprocessProcess::spawn(
        "bun",
        &["-e".into(), "process.exit(23)".into()],
        cwd,
        &env,
        &[],
    )
    .expect("Bun subprocess");
    // When the channel closes, await the exact closure with a bounded deadline.
    let error = tokio::time::timeout(std::time::Duration::from_secs(5), process.next_message())
        .await
        .expect("bounded exit")
        .expect_err("process exit");
    // Then the crash exposes the upstream exit identity.
    let error = bridge_error(&error);
    assert_eq!(error["name"], "JavaScriptWorkerExitedError");
    assert_eq!(error["message"], "JavaScript worker exited with code 23");
}

#[cfg(unix)]
#[tokio::test]
async fn subprocess_rejects_an_oversized_unterminated_frame() {
    let cwd = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let env = maho_ext_api::process_env::vars().into_iter().collect();
    let args = ["-c".into(), "67108865".into(), "/dev/zero".into()];
    let mut process = SubprocessProcess::spawn("head", &args, cwd, &env, &[]).expect("head");
    let message = tokio::time::timeout(std::time::Duration::from_secs(30), process.next_message())
        .await
        .expect("bounded frame")
        .expect("error frame");
    assert_eq!(message["type"], "init-failed");
}

#[cfg(unix)]
#[tokio::test]
async fn subprocess_drains_output_then_exits_when_descendant_holds_pipe() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fifo = temp.path().join("hold");
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo");
    assert!(made.success());
    let cwd = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let env = maho_ext_api::process_env::vars().into_iter().collect();
    let script = r#"cat "$1" & printf '%s\n' '{"type":"ready"}'; read token; printf '%s\n' '{"type":"text","stream":"stdout","data":"final"}'; printf '%s' '{"type":"text","stream":"stdout","data":"tail"}'; exit 23"#;
    let args = [
        "-c".into(),
        script.into(),
        "worker".into(),
        fifo.to_string_lossy().into_owned(),
    ];
    let mut process = SubprocessProcess::spawn("/bin/sh", &args, cwd, &env, &[]).expect("shell");
    let ready = tokio::time::timeout(std::time::Duration::from_secs(5), process.next_message())
        .await
        .expect("ready in time")
        .expect("ready frame");
    assert_eq!(ready["type"], "ready");
    process.send_token("exit").await.expect("release worker");
    tokio::time::timeout(std::time::Duration::from_secs(5), process.wait())
        .await
        .expect("worker exits in time")
        .expect("worker status");
    let final_frame =
        tokio::time::timeout(std::time::Duration::from_secs(5), process.next_message())
            .await
            .expect("final output in time")
            .expect("final frame");
    assert_eq!(final_frame["data"], "final");
    let tail = tokio::time::timeout(std::time::Duration::from_secs(5), process.next_message())
        .await
        .expect("partial output in time")
        .expect("partial frame");
    assert_eq!(tail["data"], "tail");
    let error = tokio::time::timeout(std::time::Duration::from_secs(5), process.next_message())
        .await
        .expect("exit in time")
        .expect_err("worker exited");
    assert!(matches!(
        error,
        maho_codemode::kernels::shared::subprocess_process::ProcessError::ExitedWithStatus(status)
            if status.code() == Some(23)
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn subprocess_drains_more_than_one_channel_capacity_after_exit() {
    let cwd = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let env = maho_ext_api::process_env::vars().into_iter().collect();
    let script = r#"i=0; while [ "$i" -lt 300 ]; do printf '{"type":"text","stream":"stdout","data":"%s"}\n' "$i"; i=$((i + 1)); done; exit 23"#;
    let mut process =
        SubprocessProcess::spawn("/bin/sh", &["-c".into(), script.into()], cwd, &env, &[])
            .expect("shell");
    tokio::time::timeout(std::time::Duration::from_secs(5), process.wait())
        .await
        .expect("worker exits in time")
        .expect("worker status");
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        for index in 0..300 {
            let frame = process.next_message().await.expect("buffered frame");
            let expected = index.to_string();
            assert_eq!(frame["data"].as_str(), Some(expected.as_str()));
        }
        let error = process.next_message().await.expect_err("worker exited");
        assert!(matches!(
            error,
            maho_codemode::kernels::shared::subprocess_process::ProcessError::ExitedWithStatus(status)
                if status.code() == Some(23)
        ));
    })
    .await
    .expect("buffered output is drained");
}

#[cfg(unix)]
#[tokio::test]
async fn subprocess_exits_when_a_descendant_keeps_writing_after_exit() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fifo = temp.path().join("started");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo")
            .success()
    );
    let cwd = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let env = maho_ext_api::process_env::vars().into_iter().collect();
    let script = r#"printf '%s\n' '{"type":"ready"}'; read token; (printf '%s\n' '{"type":"text","stream":"stdout","data":"child"}'; printf 'started\n' > "$1"; while :; do printf '%s\n' '{"type":"text","stream":"stdout","data":"child"}'; done) & read ack < "$1"; exit 23"#;
    let args = [
        "-c".into(),
        script.into(),
        "worker".into(),
        fifo.to_string_lossy().into_owned(),
    ];
    let mut process = SubprocessProcess::spawn("/bin/sh", &args, cwd, &env, &[]).expect("shell");
    let ready = tokio::time::timeout(std::time::Duration::from_secs(5), process.next_message())
        .await
        .expect("ready in time")
        .expect("ready frame");
    assert_eq!(ready["type"], "ready");
    process.send_token("exit").await.expect("release worker");
    tokio::time::timeout(std::time::Duration::from_secs(5), process.wait())
        .await
        .expect("worker exits in time")
        .expect("worker status");
    let error = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Err(error) = process.next_message().await {
                break error;
            }
        }
    })
    .await
    .expect("descendant is stopped");
    assert!(matches!(
        error,
        maho_codemode::kernels::shared::subprocess_process::ProcessError::ExitedWithStatus(status)
            if status.code() == Some(23)
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn subprocess_preserves_crash_cause_written_before_exit() {
    let cwd = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let env = maho_ext_api::process_env::vars().into_iter().collect();
    let script = r#"printf '%s\n' 'senpi-kernel-crash secret {"message":"boom","name":"TypeError"}' >&2; exit 23"#;
    let mut process = SubprocessProcess::spawn_with_frame_token(
        "/bin/sh",
        &["-c".into(), script.into()],
        cwd,
        &env,
        &[],
        Some("secret".into()),
    )
    .expect("shell");
    tokio::time::timeout(std::time::Duration::from_secs(5), process.wait())
        .await
        .expect("worker exits in time")
        .expect("worker status");
    let error = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Err(error) = process.next_message().await {
                break error;
            }
        }
    })
    .await
    .expect("crash is reported");
    assert!(matches!(
        error,
        maho_codemode::kernels::shared::subprocess_process::ProcessError::WorkerFailure {
            message,
            name: Some(name),
            ..
        } if message == "boom" && name == "TypeError"
    ));
}

#[tokio::test]
async fn worker_error_reaches_host_with_name_and_stack() {
    let cwd = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut worker = maho_codemode::kernels::js::worker_host::WorkerHost::spawn(
        &cwd.join("tests/fixtures/crashing-worker.js"),
        cwd,
        1,
        maho_codemode::kernels::js::worker_host::JavaScriptKernelMode::Worker,
    )
    .expect("worker");
    let error = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let ready = worker.next_message().await.expect("ready");
        assert_eq!(ready["type"], "ready");
        worker
            .post_message(&json!({"type":"run"}))
            .await
            .expect("trigger crash");
        worker.next_message().await.expect_err("worker crash")
    })
    .await
    .expect("bounded worker crash");
    worker.terminate().await.expect("retire worker");
    let error = bridge_error(&error);
    assert_eq!(error["name"], "TypeError");
    assert_eq!(error["message"], "worker crash fixture");
    assert!(
        error["stack"]
            .as_str()
            .is_some_and(|stack| stack.contains("crashing-worker.js"))
    );
}

#[cfg(unix)]
#[test]
fn process_signal_keeps_signal_identity() {
    use maho_codemode::kernels::shared::subprocess_process::ProcessError;
    use std::os::unix::process::ExitStatusExt;
    // Given a child killed by SIGKILL.
    let error = ProcessError::ExitedWithStatus(std::process::ExitStatus::from_raw(9));
    // When the exit is converted to the cell's bridge error.
    let error = bridge_error(&error);
    // Then the signal is retained instead of becoming a generic channel closure.
    assert_eq!(error["name"], "JavaScriptWorkerExitedError");
    assert_eq!(
        error["message"],
        "JavaScript worker exited with signal 9 (code -1)"
    );
}
