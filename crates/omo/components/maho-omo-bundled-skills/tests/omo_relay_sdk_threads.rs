// Port of the bun:test cases upstream commit 034d87e896 added/changed in
// packages/omo-senpi/skills/omo-relay/scripts/sdk/threads.test.ts. The bundle ships the SDK sources
// but drops the test files, so each case is replayed by a small bun program against the shipped
// omo-relay/scripts/sdk/threads.ts and its printed JSON is asserted from Rust.
//
// conformance.test.ts changes in 034d87e896 are compile-time-only type alignment between the SDK option types and the live thread tool param contracts; its test-local mapper functions and the unshipped src/components/thread/contracts/param-types.ts import have no runtime-observable equivalent in the shipped SDK, so none are ported.

use crate::support::{find_bun, skills_root};

use std::path::Path;
use std::process::Command;

// Reads argv[2] = absolute sdk dir, argv[3] = case name; imports the shipped threads.ts by file URL,
// drives it with the same fake ThreadPort the upstream test uses, and prints one JSON result.
const RUNNER: &str = r#"
import { pathToFileURL } from "node:url";

const sdkDir = process.argv[2];
const testCase = process.argv[3];

const { onEveryThread, readThreads, sendToThreads, ThreadListError } = await import(
  pathToFileURL(sdkDir + "/threads.ts").href
);

function fakeThreads(overrides = {}) {
  const sent = [];
  return {
    sent,
    list: async () => ({
      kind: "ok",
      threads: [
        { thread: "t-1", name: "one" },
        { thread: "t-2", name: "two", machine: "device-b" },
      ],
    }),
    read: async (thread) => ({
      kind: "ok",
      thread,
      items: [{ text: `pong from ${thread}` }],
    }),
    send: async (thread, message) => {
      sent.push(`${thread}:${message}`);
      if (thread === "t-missing") {
        return {
          kind: "error",
          error: { code: "not_found", message: "no such thread", next_action: "call thread_list" },
        };
      }
      return { kind: "ok", thread };
    },
    ...overrides,
  };
}

async function sendOptionsCase() {
  const seen = [];
  const threads = fakeThreads({
    send: async (thread, message, options) => {
      seen.push({ thread, message, options });
      return { kind: "ok", thread };
    },
  });
  const batch = await sendToThreads(threads, ["t-1"], "steer now", {
    delivery: "steer",
    expected_turn_id: "turn-42",
    deadline_ms: 15_000,
    summary: "urgent steer",
    idempotency_key: "key-1",
    collapse_key: "alert-1",
    all_scope: true,
  });
  return { ok: batch.ok, seen };
}

async function readOptionsCase() {
  const seen = [];
  const threads = fakeThreads({
    read: async (thread, options) => {
      seen.push({ thread, options });
      return { kind: "ok", thread, items: [] };
    },
  });
  const batch = await readThreads(threads, ["t-1"], {
    deadline_ms: 10_000,
    cursor: "cur-1",
    max_bytes: 4096,
    limit: 20,
    from_start: true,
    wait_ms: 5000,
    all_scope: true,
    idempotency_key: "r-1",
  });
  return { ok: batch.ok, seen };
}

async function listErrorDetailsCase() {
  const details = { reason: "device_unanswered", device: "device-b" };
  const threads = fakeThreads({
    list: async () => ({
      kind: "error",
      error: { code: "device_unavailable", message: "down", next_action: "retry later", details },
    }),
  });
  let ran = 0;
  let caught = null;
  try {
    await onEveryThread(threads, async () => {
      ran += 1;
      return { kind: "ok" };
    });
  } catch (error) {
    caught = error;
  }
  return {
    is_thread_list_error: caught instanceof ThreadListError,
    code: caught && caught.code,
    details: caught && caught.details,
    ran,
  };
}

const cases = {
  send_options: sendOptionsCase,
  read_options: readOptionsCase,
  list_error_details: listErrorDetailsCase,
};

const selected = cases[testCase];
if (!selected) {
  console.error("unknown case: " + String(testCase));
  process.exit(2);
}

const result = await selected();
console.log(JSON.stringify(result));
"#;

fn run_case(bun: &Path, case: &str) -> serde_json::Value {
    let sdk_dir = skills_root().join("omo-relay/scripts/sdk");
    let temp = tempfile::tempdir().expect("create tempdir for omo-relay sdk runner");
    let runner = temp.path().join("omo_relay_sdk_threads_runner.mjs");
    std::fs::write(&runner, RUNNER).expect("write omo-relay sdk runner");

    let output = Command::new(bun)
        .arg(&runner)
        .arg(&sdk_dir)
        .arg(case)
        .output()
        .expect("spawn bun for omo-relay sdk runner");

    assert!(
        output.status.success(),
        "omo-relay sdk runner case {case:?} failed:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    serde_json::from_slice(&output.stdout).expect("parse omo-relay sdk runner json")
}

// Upstream threads.test.ts sendToThreads: steer/deadline send options forward expected_turn_id and
// every ThreadSendOptions contract key to the port.
#[test]
fn send_to_threads_forwards_steer_deadline_and_contract_options() {
    let Some(bun) = find_bun() else {
        return;
    };
    let value = run_case(&bun, "send_options");

    assert_eq!(value["ok"].as_bool(), Some(true));

    let seen = value["seen"].as_array().expect("seen array");
    assert_eq!(seen.len(), 1);
    let call = &seen[0];
    assert_eq!(call.as_object().map(serde_json::Map::len), Some(3));
    assert_eq!(call["thread"].as_str(), Some("t-1"));
    assert_eq!(call["message"].as_str(), Some("steer now"));

    let options = &call["options"];
    assert_eq!(options.as_object().map(serde_json::Map::len), Some(7));
    assert_eq!(options["delivery"].as_str(), Some("steer"));
    assert_eq!(options["expected_turn_id"].as_str(), Some("turn-42"));
    assert_eq!(options["deadline_ms"].as_u64(), Some(15000));
    assert_eq!(options["summary"].as_str(), Some("urgent steer"));
    assert_eq!(options["idempotency_key"].as_str(), Some("key-1"));
    assert_eq!(options["collapse_key"].as_str(), Some("alert-1"));
    assert_eq!(options["all_scope"].as_bool(), Some(true));
}

// Upstream threads.test.ts readThreads: paging/deadline read options forward every
// ThreadReadOptions contract key to the port.
#[test]
fn read_threads_forwards_paging_deadline_and_contract_options() {
    let Some(bun) = find_bun() else {
        return;
    };
    let value = run_case(&bun, "read_options");

    assert_eq!(value["ok"].as_bool(), Some(true));

    let seen = value["seen"].as_array().expect("seen array");
    assert_eq!(seen.len(), 1);
    let call = &seen[0];
    assert_eq!(call.as_object().map(serde_json::Map::len), Some(2));
    assert_eq!(call["thread"].as_str(), Some("t-1"));

    let options = &call["options"];
    assert_eq!(options.as_object().map(serde_json::Map::len), Some(8));
    assert_eq!(options["deadline_ms"].as_u64(), Some(10000));
    assert_eq!(options["cursor"].as_str(), Some("cur-1"));
    assert_eq!(options["max_bytes"].as_u64(), Some(4096));
    assert_eq!(options["limit"].as_u64(), Some(20));
    assert_eq!(options["from_start"].as_bool(), Some(true));
    assert_eq!(options["wait_ms"].as_u64(), Some(5000));
    assert_eq!(options["all_scope"].as_bool(), Some(true));
    assert_eq!(options["idempotency_key"].as_str(), Some("r-1"));
}

// Upstream threads.test.ts onEveryThread: a list failure rejects with a ThreadListError carrying
// the list error's code and structured details, and the per-thread op never runs.
#[test]
fn on_every_thread_list_failure_preserves_code_and_details_and_runs_nothing() {
    let Some(bun) = find_bun() else {
        return;
    };
    let value = run_case(&bun, "list_error_details");

    assert_eq!(value["is_thread_list_error"].as_bool(), Some(true));
    assert_eq!(value["code"].as_str(), Some("device_unavailable"));

    let details = &value["details"];
    assert_eq!(details.as_object().map(serde_json::Map::len), Some(2));
    assert_eq!(details["reason"].as_str(), Some("device_unanswered"));
    assert_eq!(details["device"].as_str(), Some("device-b"));

    assert_eq!(value["ran"].as_u64(), Some(0));
}
