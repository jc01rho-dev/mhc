//! senpi#8077 (`js-last-expression-display.test.ts`, `js-unawaited-helper.test.ts`) and senpi#8037
//! (`js-kernel-shell-capture-bun.test.ts`, `js-kernel.test.ts`) on a real Bun worker kernel: an assignment tail
//! is not auto-displayed, an auto-displayed value is capped at 8,192 bytes with a total-bytes marker, an
//! un-awaited helper Promise is called out in logs, `display()` and returned objects, a failed `Bun.$` names its
//! command with a bounded stderr (or stdout) tail, and `parallel()` reports every item's outcome in input order
//! with the settled results on `error.results`.

use maho_codemode::kernels::js::context_manager::JavaScriptKernel;
use maho_codemode::kernels::shared::subprocess_contract::KernelRunInput;
use serde_json::Value;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const CELL_TIMEOUT_MS: u64 = 15_000;
const START_BOUND: Duration = Duration::from_secs(30);
const CELL_BOUND: Duration = Duration::from_secs(30);
const EVENT_BOUND: Duration = Duration::from_secs(5);

struct CellRun {
    result: Value,
    messages: Vec<Value>,
}

impl CellRun {
    fn stderr(&self) -> String {
        self.messages
            .iter()
            .filter(|message| message["type"] == "text" && message["stream"] == "stderr")
            .filter_map(|message| message["data"].as_str())
            .collect()
    }

    fn display_count(&self) -> usize {
        self.messages
            .iter()
            .filter(|message| message["type"] == "display")
            .count()
    }

    fn value_repr(&self) -> &str {
        self.result["valueRepr"]
            .as_str()
            .unwrap_or_else(|| panic!("expected a valueRepr, got {}", self.result))
    }

    fn error_message(&self) -> &str {
        self.result["error"]["message"]
            .as_str()
            .unwrap_or_else(|| panic!("expected an error message, got {}", self.result))
    }
}

async fn start(cwd: &Path) -> JavaScriptKernel {
    tokio::time::timeout(
        START_BOUND,
        JavaScriptKernel::start(cwd, "js-value-repr", 4, None),
    )
    .await
    .expect("bounded start")
    .expect("js kernel")
}

async fn cell(kernel: &JavaScriptKernel, id: &str, code: &str) -> CellRun {
    let messages = Arc::new(Mutex::new(Vec::new()));
    let seen = messages.clone();
    let result = tokio::time::timeout(
        CELL_BOUND,
        kernel.run(
            KernelRunInput {
                cell_id: id.into(),
                code: code.into(),
                timeout_ms: Some(CELL_TIMEOUT_MS),
            },
            move |message| {
                seen.lock().expect("message log").push(message.clone());
            },
        ),
    )
    .await
    .expect("bounded cell")
    .expect("cell result");
    let messages = messages.lock().expect("message log").clone();
    CellRun { result, messages }
}

/// A kernel whose cwd holds `sample.txt`, so a helper Promise resolves on a real file read.
async fn kernel_with_sample() -> (tempfile::TempDir, JavaScriptKernel) {
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("sample.txt"), "hello world\n").expect("sample file");
    let kernel = start(dir.path()).await;
    (dir, kernel)
}

#[tokio::test]
async fn assignment_tails_are_not_auto_displayed() {
    let dir = tempfile::tempdir().expect("temp dir");
    let kernel = start(dir.path()).await;
    let cases = [
        "let c4Simple = 0;\nc4Simple = { big: [1, 2, 3] }",
        "let c4Compound = 10;\nc4Compound += 32",
        "let c4ObjA = 0, c4ObjB = 0;\n({ a: c4ObjA, b: c4ObjB } = { a: 1, b: 2 })",
        "let c4ArrA = 0, c4ArrB = 0;\n[c4ArrA, c4ArrB] = [3, 4]",
        "globalThis.AGG = { items: [\"a\", \"b\"] }",
        "let c4And = 1, c4Or = 0, c4Nullish = null;\nc4And &&= 2;\nc4Or ||= 3;\nc4Nullish ??= 4",
        "const c4Decl = { payload: \"large\" }",
        "let c4ComA = 0, c4ComB = 0;\n/* unpack */ ({ a: c4ComA, b: c4ComB } = { a: 5, b: 6 }) // trailing",
        "let c4SeqA = 0, c4SeqB = 0;\nc4SeqA = 1, c4SeqB = 2",
    ];
    for (index, code) in cases.iter().enumerate() {
        let run = cell(&kernel, &format!("assign-{index}"), code).await;
        assert_eq!(run.result["ok"], true, "{code}: {}", run.result);
        assert!(
            run.result.get("valueRepr").is_none(),
            "{code} must not auto-display a value: {}",
            run.result
        );
    }
    // The assignments still ran: reading the bindings back proves the tail was suppressed, not skipped.
    let readback = cell(
        &kernel,
        "assign-readback",
        "[c4Simple, c4Compound, c4ObjA, c4ObjB, c4ArrA, c4ArrB, AGG, c4And, c4Or, c4Nullish, c4ComA, c4ComB, c4SeqA, c4SeqB]",
    )
    .await;
    assert_eq!(readback.result["ok"], true, "{}", readback.result);
    assert_eq!(
        readback.value_repr(),
        r#"[{"big":[1,2,3]},42,1,2,3,4,{"items":["a","b"]},2,3,4,5,6,1,2]"#
    );
    kernel.close().await.expect("close");
}

#[tokio::test]
async fn non_assignment_tails_still_display_their_value() {
    let dir = tempfile::tempdir().expect("temp dir");
    let kernel = start(dir.path()).await;
    for (index, (code, expected)) in [
        ("1 === 1", "true"),
        ("1 !== 2", "true"),
        ("({ a: 1, b: 2 })", r#"{"a":1,"b":2}"#),
        ("((x = 41) => x + 1)()", "42"),
        ("let c4CommaVal = 0;\nc4CommaVal = 40, c4CommaVal + 2", "42"),
        (
            "let c4ParenComma = 0;\n(c4ParenComma = [1, 2, 3], c4ParenComma.length)",
            "3",
        ),
        ("let c4Ret = 0; return (c4Ret = 99);", "99"),
    ]
    .iter()
    .enumerate()
    {
        let run = cell(&kernel, &format!("keep-{index}"), code).await;
        assert_eq!(run.result["ok"], true, "{code}: {}", run.result);
        assert_eq!(run.value_repr(), *expected, "{code}");
    }
    kernel.close().await.expect("close");
}

#[tokio::test]
async fn auto_displayed_value_is_capped_at_8192_bytes_with_a_total_bytes_marker() {
    let dir = tempfile::tempdir().expect("temp dir");
    let kernel = start(dir.path()).await;
    let run = cell(&kernel, "cap", "\"x\".repeat(1024 * 1024)").await;
    assert_eq!(run.result["ok"], true, "{}", run.result);
    let repr = run.value_repr();
    assert!(repr.len() <= 8_192, "{} bytes", repr.len());
    assert!(
        repr.contains(&(1024 * 1024 + 2).to_string()),
        "the marker must carry the total byte count"
    );

    let multi = cell(&kernel, "cap-multi", "\"한\".repeat(4_000)").await;
    assert_eq!(multi.result["ok"], true, "{}", multi.result);
    let repr = multi.value_repr();
    assert!(repr.len() <= 8_192, "{} chars", repr.len());
    assert!(!repr.contains('\u{FFFD}'), "a character was split");
    assert!(repr.contains(&(4_000 * 3 + 2).to_string()));

    // An explicit `return` is the cell's own value: it keeps its full size.
    let explicit = cell(&kernel, "cap-explicit", "return \"x\".repeat(20_000)").await;
    assert_eq!(explicit.result["ok"], true, "{}", explicit.result);
    assert_eq!(explicit.value_repr().len(), 20_002);
    kernel.close().await.expect("close");
}

#[tokio::test]
async fn un_awaited_helper_promise_in_a_log_names_the_helper_once() {
    let (_dir, kernel) = kernel_with_sample().await;
    let run = cell(
        &kernel,
        "log",
        "const t = read(\"sample.txt\");\nconsole.log(t);",
    )
    .await;
    assert_eq!(run.result["ok"], true, "{}", run.result);
    let notices = run
        .stderr()
        .lines()
        .filter(|line| line.contains("await"))
        .count();
    assert_eq!(notices, 1, "stderr: {:?}", run.stderr());
    let stderr = run.stderr();
    assert!(stderr.contains("read"), "{stderr}");
    kernel.close().await.expect("close");
}

#[tokio::test]
async fn display_of_a_promise_and_a_returned_promise_object_get_guidance_instead_of_data() {
    let (_dir, kernel) = kernel_with_sample().await;
    let displayed = cell(&kernel, "display", "display(read(\"sample.txt\"));").await;
    assert_eq!(displayed.result["ok"], true, "{}", displayed.result);
    assert_eq!(
        displayed.display_count(),
        0,
        "a Promise has no display frame"
    );
    let stderr = displayed.stderr();
    assert!(
        stderr.contains("read") && stderr.contains("await"),
        "{stderr}"
    );

    let returned = cell(
        &kernel,
        "returned",
        "const t = read(\"sample.txt\");\nreturn { t };",
    )
    .await;
    assert_eq!(returned.result["ok"], true, "{}", returned.result);
    let repr = returned.value_repr();
    assert_ne!(repr, r#"{"t":{}}"#, "a Promise must not serialize as {{}}");
    assert!(repr.contains("await") && repr.contains("read"), "{repr}");
    kernel.close().await.expect("close");
}

#[tokio::test]
async fn cell_end_reports_one_bounded_notice_and_an_awaited_cell_stays_quiet() {
    let (_dir, kernel) = kernel_with_sample().await;
    let run = cell(
        &kernel,
        "cell-end",
        "read(\"sample.txt\");\nwrite(\"out.txt\", \"ok\");\n\"done\"",
    )
    .await;
    assert_eq!(run.result["ok"], true, "{}", run.result);
    let stderr = run.stderr();
    let lines = stderr
        .split('\n')
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    assert_eq!(lines.len(), 1, "{stderr:?}");
    assert!(
        lines[0].contains("await") && lines[0].contains("read"),
        "{stderr}"
    );
    assert!(stderr.len() <= 300, "{} bytes", stderr.len());

    let clean = cell(
        &kernel,
        "clean",
        "const body = await read(\"sample.txt\");\nconsole.log(body);",
    )
    .await;
    assert_eq!(clean.result["ok"], true, "{}", clean.result);
    assert_eq!(clean.stderr(), "");

    // A cyclic object still reports the Promise it holds instead of throwing on JSON.stringify.
    let cyclic = cell(
        &kernel,
        "cyclic",
        "const o = { p: read(\"sample.txt\") }; o.self = o; display(o);",
    )
    .await;
    assert_eq!(cyclic.result["ok"], true, "{}", cyclic.result);
    assert!(cyclic.stderr().contains("read"), "{:?}", cyclic.stderr());
    assert!(cyclic.stderr().contains("await"), "{:?}", cyclic.stderr());
    kernel.close().await.expect("close");
}

#[tokio::test]
async fn failed_bun_shell_names_its_command_exit_code_and_stderr() {
    let dir = tempfile::tempdir().expect("temp dir");
    let kernel = start(dir.path()).await;
    let run = cell(
        &kernel,
        "shell-error",
        "await Bun.$`sh -c 'printf SHELL_FAIL_ERR >&2; exit 3'`.text()",
    )
    .await;
    assert_eq!(run.result["ok"], false, "{}", run.result);
    assert_eq!(
        run.error_message().lines().collect::<Vec<_>>(),
        [
            "Failed with exit code 3",
            "command: sh -c 'printf SHELL_FAIL_ERR >&2; exit 3'",
            "stderr: SHELL_FAIL_ERR",
        ]
    );
    kernel.close().await.expect("close");
}

#[tokio::test]
async fn failed_bun_shell_shows_interpolated_values_as_placeholders_never_their_contents() {
    let dir = tempfile::tempdir().expect("temp dir");
    let kernel = start(dir.path()).await;
    let run = cell(
        &kernel,
        "shell-secret",
        "const t = 'SECRET_TOKEN_123'; await Bun.$`sh -c 'exit 3' ${t}`.text()",
    )
    .await;
    assert_eq!(run.result["ok"], false, "{}", run.result);
    let message = run.error_message();
    assert!(!message.contains("SECRET_TOKEN_123"), "{message}");
    assert_eq!(
        message.lines().collect::<Vec<_>>(),
        ["Failed with exit code 3", "command: sh -c 'exit 3' ${…}"]
    );
    kernel.close().await.expect("close");
}

#[tokio::test]
async fn failed_bun_shell_without_stderr_keeps_a_bounded_stdout_tail() {
    let dir = tempfile::tempdir().expect("temp dir");
    let kernel = start(dir.path()).await;
    let run = cell(
        &kernel,
        "shell-stdout",
        "await Bun.$`sh -c 'seq 1 5000; exit 2'`.quiet()",
    )
    .await;
    assert_eq!(run.result["ok"], false, "{}", run.result);
    let message = run.error_message();
    assert!(message.starts_with("Failed with exit code 2"), "{message}");
    assert!(message.contains("stdout:\n[last "), "{message}");
    assert!(message.ends_with("\n5000"), "{message}");
    assert!(
        !message.contains("\n4980\n"),
        "the tail must be bounded: {message}"
    );
    assert!(message.len() < 2_640, "{} bytes", message.len());
    kernel.close().await.expect("close");
}

#[tokio::test]
async fn parallel_reports_every_outcome_in_input_order_after_every_worker_settles() {
    let dir = tempfile::tempdir().expect("temp dir");
    let kernel = start(dir.path()).await;
    // The lowest-index thunk is held on a host tool call, so it finishes last: the report is by input order, not
    // by completion order.
    let run = kernel.run_with_callbacks(
        KernelRunInput {
            cell_id: "parallel-error".into(),
            code: r#"return await parallel([
  async () => { await tool.gate({}); throw new Error("idx0"); },
  async () => "done-1",
  async () => { throw new Error("idx2"); }
]);"#
                .into(),
            timeout_ms: Some(CELL_TIMEOUT_MS),
        },
        None,
        None,
    );
    let gate = async {
        let call = tokio::time::timeout(EVENT_BOUND, kernel.next_tool_call())
            .await
            .expect("bounded tool call")
            .expect("tool call");
        assert_eq!(call["toolName"], "gate", "{call}");
        kernel
            .deliver_tool_reply(serde_json::json!({
                "type": "tool-reply",
                "callId": call["callId"],
                "ok": true,
                "value": "released"
            }))
            .expect("deliver reply");
        call
    };
    let (result, _) = tokio::join!(run, gate);
    let result = result.expect("cell result");
    kernel.close().await.expect("close");
    assert_eq!(result["ok"], false, "{result}");
    assert_eq!(result["error"]["name"], "ParallelError", "{result}");
    let message = result["error"]["message"].as_str().expect("message");
    assert_eq!(
        message.lines().collect::<Vec<_>>(),
        [
            "parallel(): 2 of 3 thunks failed",
            "[0] failed: idx0",
            "[1] ok: \"done-1\"",
            "[2] failed: idx2",
        ]
    );
}

#[tokio::test]
async fn an_interrupted_cell_ends_with_its_interruption_not_a_parallel_error() {
    let dir = tempfile::tempdir().expect("temp dir");
    let kernel = start(dir.path()).await;
    let run = kernel.run_with_callbacks(
        KernelRunInput {
            cell_id: "parallel-stop".into(),
            code: "await parallel([async () => { await tool.park({}); }, async () => 1]);".into(),
            timeout_ms: Some(CELL_TIMEOUT_MS),
        },
        None,
        None,
    );
    let stop = async {
        tokio::time::timeout(EVENT_BOUND, kernel.next_tool_call())
            .await
            .expect("bounded tool call")
            .expect("tool call");
        kernel
            .interrupt("test stop", Some("parallel-stop"))
            .await
            .expect("interrupt")
    };
    let (result, _) = tokio::join!(run, stop);
    let result = result.expect("cell result");
    kernel.close().await.expect("close");
    assert_eq!(result["ok"], false, "{result}");
    assert_ne!(result["error"]["name"], "ParallelError", "{result}");
    let message = result["error"]["message"].as_str().unwrap_or_default();
    assert!(!message.contains("parallel():"), "{message}");
}

#[tokio::test]
async fn logging_a_pathologically_deep_object_does_not_overflow_the_stack() {
    let dir = tempfile::tempdir().expect("temp dir");
    let kernel = start(dir.path()).await;
    let run = cell(
        &kernel,
        "deep-log",
        "let deep = {}; let cur = deep; for (let i = 0; i < 100000; i++) { cur.n = {}; cur = cur.n; } console.log(deep); 'logged'",
    )
    .await;
    assert_eq!(run.result["ok"], true, "{}", run.result);
    assert!(run.value_repr().contains("logged"), "{}", run.result);
    kernel.close().await.expect("close");
}

#[tokio::test]
async fn parallel_exposes_settled_results_and_returns_the_plain_list_when_all_succeed() {
    let dir = tempfile::tempdir().expect("temp dir");
    let kernel = start(dir.path()).await;
    let run = cell(
        &kernel,
        "parallel-results",
        r#"const ok = await parallel([async () => 1, async () => "two"]);
try {
  await parallel([async () => "kept", async () => { throw new Error("boom"); }]);
} catch (error) {
  return { ok, name: error.name, results: error.results.map((r) => r.status === "fulfilled" ? [r.status, r.value] : [r.status, r.reason.message]) };
}"#,
    )
    .await;
    assert_eq!(run.result["ok"], true, "{}", run.result);
    assert_eq!(
        run.value_repr(),
        r#"{"ok":[1,"two"],"name":"ParallelError","results":[["fulfilled","kept"],["rejected","boom"]]}"#
    );
    kernel.close().await.expect("close");
}

#[tokio::test]
async fn parallel_reports_a_finished_thunk_and_a_failing_shell_command_together() {
    let dir = tempfile::tempdir().expect("temp dir");
    let kernel = start(dir.path()).await;
    let run = cell(
        &kernel,
        "parallel-shell",
        "await parallel([() => Bun.$`echo first-thunk-finished`.text(), () => Bun.$`definitely-not-a-command-zz --flag`.text()])",
    )
    .await;
    assert_eq!(run.result["ok"], false, "{}", run.result);
    let message = run.error_message();
    assert!(
        message.contains("[0] ok: \"first-thunk-finished\\n\""),
        "{message}"
    );
    assert!(
        message.contains("[1] failed: ShellError: Failed with exit code 1"),
        "{message}"
    );
    assert!(
        message.contains("command: definitely-not-a-command-zz --flag"),
        "{message}"
    );
    assert!(message.contains("command not found"), "{message}");
    kernel.close().await.expect("close");
}
