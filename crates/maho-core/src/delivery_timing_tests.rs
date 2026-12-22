//! Port of senpi test/suite/regressions/issue-8704-{delivery-timing,provider-wait-timing,supervised-timing}.test.ts.
//! The records go to the process stderr, so each scenario runs in a child of this test binary and the parent reads
//! that stream. The two delivery scenarios need a session and live in `agent_session_tests.rs`.
use super::*;
use std::io::{BufRead, BufReader, Read};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::Duration;

const SCENARIO: &str = "MAHO_TEST_DELIVERY_TIMING_SCENARIO";
const DEADLINE: Duration = Duration::from_secs(60);

struct Scenario(Child);

impl Drop for Scenario {
    fn drop(&mut self) {
        if let Ok(None) = self.0.try_wait() {
            self.0.kill().expect("kill the scenario");
            self.0.wait().expect("reap the scenario");
        }
    }
}

fn spawn_scenario(test: &str, scenario: &str, setting: &str) -> Scenario {
    Scenario(
        Command::new(std::env::current_exe().expect("test binary"))
            .args([test, "--exact", "--nocapture", "--test-threads=1"])
            .env(SCENARIO, scenario)
            .env("SENPI_DELIVERY_TIMING", setting)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn the scenario"),
    )
}

fn lines_of(stream: impl Read + Send + 'static) -> Receiver<String> {
    let (lines, received) = channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stream).lines() {
            if lines.send(line.expect("UTF-8 output")).is_err() {
                return;
            }
        }
    });
    received
}

/// Reads until `last` (then closes `stdin`, which ends the scenario) and on to the end of the stream.
fn read_to_end(lines: &Receiver<String>, last: &str, mut stdin: Option<ChildStdin>) -> Vec<String> {
    let mut read = Vec::new();
    loop {
        match lines.recv_timeout(DEADLINE) {
            Ok(line) => {
                if line.contains(last) {
                    drop(stdin.take());
                }
                read.push(line);
            }
            Err(RecvTimeoutError::Disconnected) => return read,
            Err(RecvTimeoutError::Timeout) => panic!("no {last:?} in {read:#?}"),
        }
    }
}

fn exit_status(mut scenario: Scenario) -> ExitStatus {
    scenario.0.wait().expect("scenario exit")
}

/// The record without its duration, which must have exactly three decimals.
fn untimed(record: &str) -> String {
    let Some((wait, duration)) = record.split_once(" finish ") else {
        return record.to_owned();
    };
    let (whole, decimals) = duration
        .strip_suffix("ms")
        .and_then(|duration| duration.split_once('.'))
        .unwrap_or_else(|| panic!("malformed duration: {record}"));
    assert!(whole.parse::<u64>().is_ok(), "{record}");
    assert!(
        decimals.len() == 3 && decimals.parse::<u16>().is_ok(),
        "{record}"
    );
    format!("{wait} finish")
}

/// The scenario this process was started for; `None` in the parent.
pub(crate) fn current_scenario() -> Option<String> {
    std::env::var(SCENARIO).ok()
}

/// Keeps the scenario's process alive until the parent has read its last record.
pub(crate) fn wait_for_parent() {
    std::io::copy(&mut std::io::stdin(), &mut std::io::sink()).expect("parent closes stdin");
}

/// Runs `scenario` of `test` in a child process and returns its records up to and past `last`, durations removed.
pub(crate) fn records_of(test: &str, scenario: &str, last: &str) -> Vec<String> {
    let mut child = spawn_scenario(test, scenario, "1");
    let stdout = lines_of(child.0.stdout.take().expect("stdout"));
    let stderr = lines_of(child.0.stderr.take().expect("stderr"));
    let stdin = child.0.stdin.take();
    let output = read_to_end(&stderr, last, stdin);
    let status = exit_status(child);
    assert!(
        status.success(),
        "{status}\n{output:#?}\n{:#?}",
        stdout.iter().collect::<Vec<_>>()
    );
    output
        .iter()
        .filter_map(|line| line.strip_prefix("senpi delivery-timing "))
        .map(untimed)
        .collect()
}

fn retry_start(error: &str) -> AgentSessionEvent {
    AgentSessionEvent::AutoRetryStart {
        attempt: 1,
        max_attempts: 3,
        delay_ms: 1_000,
        error_message: error.to_owned(),
    }
}

#[test]
fn a_provider_backoff_is_timed_apart_from_a_rate_limit_wait() {
    if current_scenario().is_some() {
        let mut wait = ProviderWait::default();
        wait.observe(&retry_start("503 overloaded"));
        wait.observe(&AgentSessionEvent::Agent(AgentEvent::AgentStart));
        wait.observe(&retry_start("429 rate_limit_error"));
        wait.observe(&AgentSessionEvent::AutoRetryEnd {
            success: false,
            attempt: 1,
            final_error: None,
        });
        return wait_for_parent();
    }
    assert_eq!(
        records_of(
            "delivery_timing::tests::a_provider_backoff_is_timed_apart_from_a_rate_limit_wait",
            "provider",
            "provider.rate_limit_wait finish",
        ),
        [
            "provider.retry_wait start",
            "provider.retry_wait finish",
            "provider.rate_limit_wait start",
            "provider.rate_limit_wait finish",
        ]
    );
}

type Seen = Arc<Mutex<Vec<String>>>;

fn recording_callbacks(seen: &Seen) -> RetryCallbacks<'static> {
    let push = |seen: &Seen, call: String| seen.lock().expect("seen").push(call);
    let (scheduled, attempted, finished) = (seen.clone(), seen.clone(), seen.clone());
    RetryCallbacks {
        on_retry_scheduled: Some(Box::new(move |attempt, max, delay, error| {
            push(&scheduled, format!("{attempt} {max} {delay} {error}"));
        })),
        on_retry_attempt_start: Some(Box::new(move || push(&attempted, "attempt".to_owned()))),
        on_retry_finished: Some(Box::new(move |success, attempt, error| {
            push(&finished, format!("{success} {attempt} {error:?}"));
        })),
    }
}

#[tokio::test]
async fn a_summary_backoff_is_closed_when_retried_or_cancelled_and_keeps_its_callbacks() {
    if current_scenario().is_some() {
        let seen = Seen::default();
        let own = recording_callbacks(&seen);
        assert!(observe_summary_retries(Some(&own)).is_none());
        delivery_gate(true, DeliveryGate::Final, async {
            let hooks = observe_summary_retries(Some(&own)).expect("inside a gate");
            let scheduled = hooks.on_retry_scheduled.as_ref().expect("scheduled hook");
            let attempted = hooks.on_retry_attempt_start.as_ref().expect("attempt hook");
            let finished = hooks.on_retry_finished.as_ref().expect("finished hook");
            scheduled(1, 2, 5_000, "429 Too Many Requests");
            attempted();
            scheduled(2, 2, 5_000, "private-error");
            finished(false, 2, Some("private-error"));
        })
        .await;
        assert_eq!(
            *seen.lock().expect("seen"),
            [
                "1 2 5000 429 Too Many Requests",
                "attempt",
                "2 2 5000 private-error",
                "false 2 Some(\"private-error\")",
            ]
        );
        return wait_for_parent();
    }
    assert_eq!(
        records_of(
            "delivery_timing::tests::a_summary_backoff_is_closed_when_retried_or_cancelled_and_keeps_its_callbacks",
            "summary",
            "timing final finish",
        ),
        [
            "final start",
            "final.rate_limit_wait start",
            "final.rate_limit_wait finish",
            "final.retry_wait start",
            "final.retry_wait finish",
            "final finish",
        ]
    );
}

#[tokio::test]
async fn detached_work_and_ordinary_turns_are_not_attributed_to_a_gate() {
    if current_scenario().is_some() {
        let summary = || drop(begin_delivery_operation(DeliveryOperation::SummaryHistory));
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let mut detached = None;
        delivery_gate(true, DeliveryGate::PrePrompt, async {
            detached = Some(tokio::spawn(async move {
                released.await.expect("release");
                summary();
            }));
        })
        .await;
        release.send(()).expect("detached summary");
        detached
            .expect("the gate spawned the summary")
            .await
            .expect("detached summary ran");
        delivery_gate(false, DeliveryGate::BeforeAgentStart, async { summary() }).await;
        delivery_gate(true, DeliveryGate::Final, async {}).await;
        return wait_for_parent();
    }
    assert_eq!(
        records_of(
            "delivery_timing::tests::detached_work_and_ordinary_turns_are_not_attributed_to_a_gate",
            "detached",
            "timing final finish",
        ),
        [
            "pre_prompt start",
            "pre_prompt finish",
            "final start",
            "final finish",
        ]
    );
}

/// Far more output than a pipe and the queue hold together.
const STALLING_GATES: usize = 4_000;

async fn stderr_scenario(gates: usize) {
    let mut go = String::new();
    std::io::stdin().read_line(&mut go).expect("go");
    for _ in 0..gates {
        assert_eq!(
            delivery_gate(true, DeliveryGate::Final, async { 42 }).await,
            42
        );
    }
    println!("\ncontinued");
    wait_for_parent();
}

#[tokio::test]
async fn a_delivery_never_waits_on_a_stalled_or_closed_stderr_reader() {
    if current_scenario().is_some() {
        return stderr_scenario(STALLING_GATES).await;
    }
    for reader in ["stalled", "closed"] {
        let mut child = spawn_scenario(
            "delivery_timing::tests::a_delivery_never_waits_on_a_stalled_or_closed_stderr_reader",
            reader,
            "1",
        );
        let stderr = child.0.stderr.take().expect("stderr");
        let stalled = (reader == "stalled").then_some(stderr);
        let stdout = lines_of(child.0.stdout.take().expect("stdout"));
        let mut stdin = child.0.stdin.take().expect("stdin");
        stdin.write_all(b"go\n").expect("start the deliveries");
        let output = read_to_end(&stdout, "continued", Some(stdin));
        assert!(
            output.iter().any(|line| line == "continued"),
            "{reader}: {output:#?}"
        );
        assert!(exit_status(child).success(), "{reader}: {output:#?}");
        drop(stalled);
    }
}

#[tokio::test]
async fn nothing_is_written_unless_the_setting_is_one() {
    if current_scenario().is_some() {
        return stderr_scenario(1).await;
    }
    let mut child = spawn_scenario(
        "delivery_timing::tests::nothing_is_written_unless_the_setting_is_one",
        "disabled",
        "0",
    );
    let stderr = lines_of(child.0.stderr.take().expect("stderr"));
    let stdout = lines_of(child.0.stdout.take().expect("stdout"));
    let mut stdin = child.0.stdin.take().expect("stdin");
    stdin.write_all(b"go\n").expect("start the delivery");
    let output = read_to_end(&stdout, "continued", Some(stdin));
    assert!(exit_status(child).success(), "{output:#?}");
    assert!(
        !stderr
            .iter()
            .any(|line| line.starts_with("senpi delivery-timing "))
    );
}
