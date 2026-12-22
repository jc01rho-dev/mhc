//! Rust-side port of the two `bind-eval.test.ts` cases that upstream commits
//! `4faa597fc7` (preserve optional `device` on thread list rows) and
//! `034d87e896` (preserve structured `error.details` through the thread tool
//! binding) added or changed.
//!
//! The bundle ships the omo-relay SDK under `assets/` but drops its
//! `*.test.ts` files. Each test embeds the same fake tool results the upstream
//! test feeds, runs the shipped SDK under `bun -e`, prints JSON, and asserts
//! what the upstream `expect(...)` calls assert. The SDK is imported by
//! absolute path through `pathToFileURL`, so the test exercises the bundled
//! copy in this worktree.

use crate::support::{find_bun, skills_root};

use std::process::Command;

use serde_json::{Value, json};

const SDK_INDEX_REL: &str = "omo-relay/scripts/sdk/index.ts";

#[test]
fn thread_list_rows_keep_thread_name_machine_and_device_and_options_pass_through() {
    let Some(bun) = find_bun() else {
        return;
    };

    // Ports 4faa597fc7's changed bind-eval.test.ts case:
    // "#given a list answer #when listed #then rows keep thread, name, machine
    // and device and the call passes options through".
    let js = r#"
const { pathToFileURL } = await import("node:url");
const sdkPath = process.argv[1];
const { threadPortFromTools } = await import(pathToFileURL(sdkPath).href);

const calls = [];
const reply = (value) => ({ text: typeof value === "string" ? value : JSON.stringify(value) });
const tools = (answers) => ({
  calls,
  thread_list: async (args) => { calls.push(["list", args]); return reply(answers.list); },
  thread_read: async (args) => { calls.push(["read", args]); return reply(answers.read); },
  thread_send: async (args) => { calls.push(["send", args]); return reply(answers.send); },
});

const fake = tools({
  list: {
    kind: "ok",
    threads: [
      { thread: "t-1", name: "one", machine: "device-a", link: "x" },
      { thread: "t-2", name: "two", machine: "device-b", device: "dev-b-id", link: "y" },
    ],
    scope: "all",
  },
});
const answer = await threadPortFromTools(fake).list({ all_scope: true });
const threads = answer.kind === "ok" ? answer.threads : [];
console.log(JSON.stringify({ kind: answer.kind, threads, calls: fake.calls }));
"#;

    let output = Command::new(&bun)
        .arg("-e")
        .arg(js)
        .arg(skills_root().join(SDK_INDEX_REL))
        .output()
        .expect("run omo-relay bind-eval list scenario under bun");

    assert!(
        output.status.success(),
        "bun bind-eval list scenario failed:\nstdout:{}\nstderr:{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let out: Value = serde_json::from_slice(&output.stdout).expect("parse bun stdout as JSON");

    // The ternary in the upstream test selects answer.threads only on an ok
    // answer; asserting kind first makes a tool error fail with its payload.
    assert_eq!(out["kind"], json!("ok"));
    // rowOf keeps only thread/name/machine/device: the shipped-only `link`
    // field is dropped, row t-1 has no device key, and t-2 keeps device.
    assert_eq!(
        out["threads"],
        json!([
            { "thread": "t-1", "name": "one", "machine": "device-a" },
            { "thread": "t-2", "name": "two", "machine": "device-b", "device": "dev-b-id" }
        ])
    );
    // The port forwards the list options to thread_list unchanged.
    assert_eq!(out["calls"], json!([["list", { "all_scope": true }]]));
}

#[test]
fn tool_error_with_details_is_preserved_unchanged() {
    let Some(bun) = find_bun() else {
        return;
    };

    // Ports 034d87e896's added bind-eval.test.ts case:
    // "#given a tool error with details #when returned #then details is
    // preserved unchanged".
    let js = r#"
const { pathToFileURL } = await import("node:url");
const sdkPath = process.argv[1];
const { threadPortFromTools } = await import(pathToFileURL(sdkPath).href);

const calls = [];
const reply = (value) => ({ text: typeof value === "string" ? value : JSON.stringify(value) });
const tools = (answers) => ({
  calls,
  thread_list: async (args) => { calls.push(["list", args]); return reply(answers.list); },
  thread_read: async (args) => { calls.push(["read", args]); return reply(answers.read); },
  thread_send: async (args) => { calls.push(["send", args]); return reply(answers.send); },
});

const error = {
  code: "device_unavailable",
  message: "device did not answer",
  next_action: "retry with <device>/<thread>",
  details: { reason: "device_unanswered", device: "device-b" },
};
const answer = await threadPortFromTools(tools({ send: { kind: "error", error } })).send("t-x", "hi");
console.log(JSON.stringify(answer));
"#;

    let output = Command::new(&bun)
        .arg("-e")
        .arg(js)
        .arg(skills_root().join(SDK_INDEX_REL))
        .output()
        .expect("run omo-relay bind-eval error-details scenario under bun");

    assert!(
        output.status.success(),
        "bun bind-eval error-details scenario failed:\nstdout:{}\nstderr:{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let answer: Value = serde_json::from_slice(&output.stdout).expect("parse bun stdout as JSON");

    // toEqual({ kind: "error", error }): the binding reconstructs the error but
    // must carry code/message/next_action and the structured details through
    // unchanged.
    assert_eq!(
        answer,
        json!({
            "kind": "error",
            "error": {
                "code": "device_unavailable",
                "message": "device did not answer",
                "next_action": "retry with <device>/<thread>",
                "details": { "reason": "device_unanswered", "device": "device-b" }
            }
        })
    );
}
