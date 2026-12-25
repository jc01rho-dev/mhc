//! `curated-readonly-bash.test.ts`.

use std::sync::Arc;

use utils::process_tree::ProcessTreeCancel;

use crate::runners::in_process::curated_readonly_bash::{
    CuratedReadonlyBashInput, CuratedReadonlyBashTool, CuratedReadonlyCommand,
    CuratedReadonlyCommandError, DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, ReadonlyProgram,
    plan_curated_readonly_command,
};

fn execute_fake_github(endpoint: &str) -> Result<String, CuratedReadonlyCommandError> {
    let endpoint_owned = endpoint.to_string();
    let tool = CuratedReadonlyBashTool::new(
        "/fixture",
        Some(Arc::new(
            move |_command: &CuratedReadonlyCommand,
                  _cwd: &str,
                  _timeout: u64,
                  _cancel: &ProcessTreeCancel| match endpoint_owned.as_str() {
                "lines" => Ok((0..2501)
                    .map(|index| format!("row {index}"))
                    .collect::<Vec<_>>()
                    .join("\n")),
                "bytes" => Ok("x".repeat(60_000)),
                "error" => Err(CuratedReadonlyCommandError(format!(
                    "Read-only gh request failed: {}",
                    "e".repeat(100_000)
                ))),
                _ => Ok("line one\nline two".to_string()),
            },
        )),
    );
    tool.execute(&CuratedReadonlyBashInput {
        program: ReadonlyProgram::Gh,
        args: vec!["api".to_string(), endpoint.to_string()],
        timeout_seconds: None,
    })
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

#[test]
fn given_output_beyond_the_line_limit_when_the_tool_returns_then_it_keeps_the_head_and_reports_truncation()
 {
    let result = execute_fake_github("lines").expect("result");
    assert!(result.starts_with("row 0\nrow 1\n"));
    assert!(result.contains("[truncated:"));
    assert!(!result.contains("row 2500"));
    assert!(result.split('\n').count() <= DEFAULT_MAX_LINES);
}

#[test]
fn given_output_beyond_the_byte_limit_when_the_tool_returns_then_it_is_bounded_and_reports_truncation()
 {
    let result = execute_fake_github("bytes").expect("result");
    assert!(result.len() <= DEFAULT_MAX_BYTES);
    assert!(result.starts_with(&"x".repeat(1024)));
    assert!(result.contains("[truncated:"));
}

#[test]
fn given_failed_output_beyond_the_byte_limit_when_the_tool_rejects_then_the_diagnostic_head_is_retained_within_budget()
 {
    let message = execute_fake_github("error").expect_err("must reject").0;
    assert!(message.len() <= DEFAULT_MAX_BYTES);
    assert!(message.starts_with(&format!(
        "Read-only gh request failed: {}",
        "e".repeat(1024)
    )));
    assert!(message.contains("[truncated:"));
}

#[test]
fn given_output_within_both_limits_when_the_tool_returns_then_it_stays_byte_identical() {
    assert_eq!(
        execute_fake_github("small").expect("result"),
        "line one\nline two"
    );
}

#[test]
fn given_read_only_curl_and_github_requests_when_planned_then_direct_executables_are_returned_without_a_shell()
 {
    assert_eq!(
        plan_curated_readonly_command(
            ReadonlyProgram::Curl,
            &strings(&["--silent", "https://example.com/docs"])
        ),
        Ok(CuratedReadonlyCommand {
            program: ReadonlyProgram::Curl,
            args: strings(&["--disable", "--silent", "https://example.com/docs"]),
        })
    );
    let search = strings(&["search", "code", "createTaskEngine", "--limit", "5"]);
    assert_eq!(
        plan_curated_readonly_command(ReadonlyProgram::Gh, &search),
        Ok(CuratedReadonlyCommand {
            program: ReadonlyProgram::Gh,
            args: search.clone(),
        })
    );
}

#[test]
fn given_mutation_capable_flags_or_commands_when_planned_then_every_request_is_rejected() {
    let requests = [
        (
            ReadonlyProgram::Curl,
            strings(&["--request", "POST", "https://example.com"]),
        ),
        (
            ReadonlyProgram::Curl,
            strings(&["--output", "artifact", "https://example.com"]),
        ),
        (
            ReadonlyProgram::Curl,
            strings(&["--data", "x=1", "https://example.com"]),
        ),
        (
            ReadonlyProgram::Gh,
            strings(&["api", "repos/acme/repo", "--method", "DELETE"]),
        ),
        (
            ReadonlyProgram::Gh,
            strings(&["repo", "clone", "acme/repo"]),
        ),
    ];
    for (program, args) in requests {
        let error = plan_curated_readonly_command(program, &args).expect_err("must reject");
        assert!(error.0.contains("read-only"), "{args:?}");
    }
}

/// Cancelling the call ends the client process, as upstream's `execFile(.., { signal })` does.
#[cfg(unix)]
#[tokio::test]
async fn given_a_running_request_when_its_signal_aborts_then_the_client_process_is_terminated() {
    use std::collections::HashMap;

    use utils::process_tree::{ProcessTreeRunOptions, run_cancellable_process_with_tree_timeout};

    use crate::runners::in_process::shared_tool_filter::ChildTool;

    let dir = tempfile::tempdir().expect("dir");
    let started = dir.path().join("started");
    let made = std::process::Command::new("mkfifo")
        .arg(&started)
        .status()
        .expect("mkfifo");
    assert!(made.success());
    let script = format!("echo started > '{}'; exec sleep 30", started.display());
    let tool = CuratedReadonlyBashTool::new(
        "/fixture",
        Some(Arc::new(
            move |_command: &CuratedReadonlyCommand,
                  _cwd: &str,
                  _timeout: u64,
                  cancel: &ProcessTreeCancel| {
                let result = run_cancellable_process_with_tree_timeout(
                    &ProcessTreeRunOptions {
                        command: "/bin/sh".to_string(),
                        args: vec!["-c".to_string(), script.clone()],
                        cwd: std::env::temp_dir(),
                        env: HashMap::from([(
                            "PATH".to_string(),
                            std::env::var("PATH").unwrap_or_default(),
                        )]),
                        max_buffer: 1024,
                        timeout_ms: 30_000,
                        termination_grace_ms: None,
                        termination_wait_ms: None,
                        on_termination_report: None,
                    },
                    cancel,
                );
                if result.termination.is_some() && !result.timed_out {
                    Err(CuratedReadonlyCommandError("terminated".to_string()))
                } else {
                    Ok("ran to its end".to_string())
                }
            },
        )),
    );
    let controller = maho_ai::utils::abort::AbortController::new();
    let input = serde_json::json!({"program":"gh","args":["api","repos/o/r"]});
    let call = tool.execute_async("call-1", &input, Some(controller.signal()));
    // Reading the fifo waits for the process to write it, so the abort reaches a running client.
    let abort = async {
        tokio::task::spawn_blocking(move || std::fs::read_to_string(started))
            .await
            .expect("reader")
            .expect("started");
        controller.abort(None);
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        tokio::join!(call, abort)
    })
    .await
    .expect("bounded cancel");

    assert_eq!(result.expect_err("cancelled").message, "terminated");
}
