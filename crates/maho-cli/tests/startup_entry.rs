const SAFETY_BOUND: std::time::Duration = std::time::Duration::from_secs(60);

fn run(args: &[&str]) -> std::process::Output {
    let dir = tempfile::tempdir().expect("isolated CLI directory");
    std::process::Command::new(env!("CARGO_BIN_EXE_mhc"))
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env_remove("__PI_INTERNAL_SPAWN")
        .args(args)
        .output()
        .expect("run real CLI")
}
#[test]
fn real_entry_rejects_rpc_attachments_before_mode_dispatch() {
    let result = run(&["--mode", "rpc", "@missing.txt"]);
    assert_eq!(result.status.code(), Some(1));
    assert!(
        String::from_utf8(result.stderr)
            .unwrap()
            .contains("@file arguments are not supported in RPC mode")
    );
}
/// senpi#2889: a --session or --fork path that names no file is reported with exit 1 and
/// never starts a new session at that path.
#[test]
fn real_entry_reports_a_missing_session_file_and_starts_no_session() {
    let dir = tempfile::tempdir().expect("isolated CLI directory");
    let sessions = dir.path().join("sessions");
    let missing = dir.path().join("typo-does-not-exist.jsonl");
    let missing_text = missing.to_string_lossy().into_owned();
    for args in [
        vec!["--session", missing_text.as_str(), "-p", "hi"],
        vec!["--session", missing_text.as_str(), "--mode", "rpc"],
        vec!["--fork", missing_text.as_str(), "-p", "hi"],
    ] {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_mhc"));
        command
            .current_dir(dir.path())
            .env("HOME", dir.path())
            .env("MAHO_CODING_AGENT_DIR", dir.path().join("agent"))
            .env_remove("__PI_INTERNAL_SPAWN")
            .arg("--session-dir")
            .arg(&sessions)
            .args(&args);
        if cfg!(windows) {
            command.env("USERPROFILE", dir.path());
        }
        let output = command.output().expect("run real CLI");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(
            stderr.contains(&format!("No session file at {missing_text}")),
            "{args:?}: {stderr}"
        );
        assert!(!missing.exists(), "{args:?}");
    }
    assert!(
        !sessions.exists()
            || std::fs::read_dir(&sessions)
                .expect("sessions dir")
                .next()
                .is_none(),
        "a missing --session path must not start a session"
    );
}
#[test]
fn real_entry_rejects_session_conflicts_before_mode_dispatch() {
    let result = run(&["--fork", "source", "--continue"]);
    assert_eq!(result.status.code(), Some(1));
    assert!(
        String::from_utf8(result.stderr)
            .unwrap()
            .contains("--fork cannot be combined with --continue")
    );
    let result = run(&["--session-id", "bad/id"]);
    assert_eq!(result.status.code(), Some(1));
    assert!(
        String::from_utf8(result.stderr)
            .unwrap()
            .contains("Session id must be non-empty")
    );
}

#[tokio::test]
async fn real_rpc_entry_dispatches_message_query_and_preserves_correlation() {
    use tokio::io::AsyncWriteExt;
    let dir = tempfile::tempdir().expect("isolated CLI directory");
    // Onboarding state lives under the agent home (`getOmoNativeStateDir` -> `<agentDir>/omo-senpi/omo-native`).
    let state = dir
        .path()
        .join("agent")
        .join("omo-senpi")
        .join("omo-native");
    std::fs::create_dir_all(&state).expect("isolated omo state");
    std::fs::write(state.join("onboarding-completed"), "{}\n")
        .expect("onboarding already complete");
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_mhc"));
    command
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env("MAHO_CODING_AGENT_DIR", dir.path().join("agent"))
        .env_remove("__PI_INTERNAL_SPAWN")
        .args([
            "--mode",
            "rpc",
            "--offline",
            "--no-session",
            "--model",
            "openai/gpt-4o",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if cfg!(windows) {
        command.env("USERPROFILE", dir.path());
    }
    let mut child = command.spawn().expect("real RPC process");
    let mut input = child.stdin.take().expect("stdin");
    let mut stdout = child.stdout.take().expect("stdout");
    let mut stderr = child.stderr.take().expect("stderr");
    let result = tokio::time::timeout(SAFETY_BOUND, async {
        use tokio::io::AsyncReadExt;
        input.write_all(b"{\"id\":\"query\",\"type\":\"get_messages\"}\n{\"id\":\"query-repeat\",\"type\":\"get_messages\"}\n").await?;
        drop(input);
        let mut output = Vec::new();
        let mut errors = Vec::new();
        let (status, _, _) = tokio::try_join!(child.wait(), stdout.read_to_end(&mut output), stderr.read_to_end(&mut errors))?;
        Ok::<_, std::io::Error>(std::process::Output { status, stdout: output, stderr: errors })
    }).await;
    let output = match result {
        Ok(Ok(output)) => output,
        other => {
            child
                .kill()
                .await
                .expect("kill RPC after failed bounded wait");
            child
                .wait()
                .await
                .expect("reap RPC after failed bounded wait");
            panic!("RPC exit failed: {other:?}");
        }
    };
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).expect("utf8 responses");
    let responses: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("JSON response"))
        .filter(|record| record["type"].as_str() == Some("response"))
        .collect();
    assert_eq!(responses.len(), 2);
    for (response, id) in responses.iter().zip(["query", "query-repeat"]) {
        assert_eq!(response["id"], id);
        assert_eq!(response["command"], "get_messages");
        assert_eq!(response["success"], true);
        assert_eq!(response["data"]["messages"], serde_json::json!([]));
    }
}

#[test]
fn native_startup_registers_shipped_api_streams() {
    maho_cli::cli::setup::register_builtin_apis();
    for api in [
        "anthropic-messages",
        "azure-openai-responses",
        "bedrock-converse-stream",
        "cursor-agent",
        "devin-agent",
        "google-generative-ai",
        "google-interactions",
        "google-vertex",
        "mistral-conversations",
        "openai-codex-responses",
        "openai-completions",
        "openai-responses",
        "pi-messages",
    ] {
        assert!(
            maho_ai::api_registry::get_builtin_api_provider(api).is_some(),
            "{api}"
        );
    }
}
