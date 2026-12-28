//! senpi js-kernel-scope-bun.test.ts (senpi#7381): `jsCells.scope` installs `scope()`, whose resources close when the
//! `await using` block exits.
use crate::js_typescript_cells::kernel_with;
use maho_codemode::{
    config::feature_settings::JsCellsSettings,
    kernels::{js::context_manager::JavaScriptKernel, shared::subprocess_contract::KernelRunInput},
};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc};

async fn scope_kernel(session: &str) -> JavaScriptKernel {
    let js_cells = JsCellsSettings {
        scope: true,
        ..Default::default()
    };
    kernel_with(session, js_cells).await
}

fn input(id: &str, code: &str) -> KernelRunInput {
    KernelRunInput {
        cell_id: id.into(),
        code: code.into(),
        timeout_ms: Some(20_000),
    }
}

fn value(result: &Value) -> Value {
    serde_json::from_str(
        result["valueRepr"]
            .as_str()
            .unwrap_or_else(|| panic!("{result}")),
    )
    .expect("value")
}

#[tokio::test]
async fn a_scope_closes_what_it_opened_when_its_block_exits() {
    let kernel = scope_kernel("scope-success").await;
    let mut calls = Vec::new();
    let mut held = Vec::new();
    let code = r#"import { existsSync } from "node:fs";
let dir; let child; let port;
{
  await using s = scope();
  dir = await s.tempDir();
  port = s.serve({ port: 0, fetch: () => new Response("ok") }).port;
  child = s.spawn([process.execPath, "-e", "setInterval(() => {}, 1000)"]);
  await s.monitor({ command: "watch", filter: "x" });
}
const served = await fetch("http://127.0.0.1:" + port + "/").then(() => true, () => false);
return { dirExists: existsSync(dir), childEnded: child.exitCode !== null || child.signalCode !== null, served };"#;
    let result = kernel
        .run(input("success", code), |message| {
            let event = &message["event"];
            if message["type"] == "status" && event["op"] == "scope-monitor" {
                held.push((event["bashId"].clone(), event["held"].clone()));
            }
            if message["type"] == "tool-call" {
                calls.push((message["toolName"].clone(), message["args"].clone()));
                let value = if message["toolName"] == "monitor" {
                    json!({"text":"started","details":{"bash_id":"bash_9","monitor":true}})
                } else {
                    json!({"text":"Killed bash_9."})
                };
                kernel
                    .deliver_tool_reply(json!({"type":"tool-reply","callId":message["callId"],"ok":true,"value":value}))
                    .expect("tool reply");
            }
        })
        .await
        .expect("cell result");
    kernel.close().await.expect("close");
    assert_eq!(
        value(&result),
        json!({"dirExists":false,"childEnded":true,"served":false})
    );
    assert_eq!(
        calls,
        [
            (json!("monitor"), json!({"command":"watch","filter":"x"})),
            (json!("kill_bash"), json!({"bash_id":"bash_9"})),
        ]
    );
    assert_eq!(
        held,
        [
            (json!("bash_9"), json!(true)),
            (json!("bash_9"), json!(false))
        ]
    );
}

#[tokio::test]
async fn a_scope_closes_on_a_throw_once_and_can_be_handed_on() {
    let kernel = scope_kernel("scope-lifetimes").await;
    let mut results = Vec::new();
    for (id, code) in [
        (
            "thrown",
            r#"import { existsSync } from "node:fs";
let dir;
try {
  await using s = scope();
  dir = await s.tempDir();
  throw new Error("boom");
} catch (error) {
  return { message: error.message, dirExists: existsSync(dir) };
}"#,
        ),
        (
            "idempotent",
            r#"import { existsSync } from "node:fs";
const s = scope();
const dir = await s.tempDir();
await s.disposeAsync();
await s.disposeAsync();
const refused = await scope().monitor({ command: "x", persistent: true }).then(() => "accepted", (error) => error.name);
return { dirExists: existsSync(dir), disposed: s.disposed, refused };"#,
        ),
        (
            "handoff",
            r#"import { existsSync } from "node:fs";
{
  await using s = scope();
  globalThis.keptDir = await s.tempDir();
  globalThis.keptStack = s.move();
}
return existsSync(keptDir);"#,
        ),
        (
            "handoff-later",
            r#"import { existsSync } from "node:fs";
const before = existsSync(keptDir);
await keptStack.disposeAsync();
return { before, after: existsSync(keptDir) };"#,
        ),
    ] {
        let result = kernel.run(input(id, code), |_| {}).await.expect("result");
        results.push(value(&result));
    }
    kernel.close().await.expect("close");
    assert_eq!(
        results,
        [
            json!({"message":"boom","dirExists":false}),
            json!({"dirExists":false,"disposed":true,"refused":"TypeError"}),
            json!(true),
            json!({"before":true,"after":false}),
        ]
    );
}

#[tokio::test]
async fn stopping_a_cell_removes_the_temp_dir_its_scope_holds() {
    let kernel = scope_kernel("scope-stopped").await;
    let (sender, mut dirs) = tokio::sync::mpsc::unbounded_channel();
    let run = kernel.run_with_callbacks(
        input(
            "stopped",
            r#"const s = scope();
const dir = await s.tempDir();
print("DIR=" + dir);
await new Promise(() => {});"#,
        ),
        Some(Arc::new(move |message: &Value| {
            if let Some(dir) = message["data"]
                .as_str()
                .and_then(|data| data.trim_end().strip_prefix("DIR="))
            {
                let _ = sender.send(dir.to_owned());
            }
        })),
        None,
    );
    let stop = async {
        let dir = dirs.recv().await.expect("temp dir");
        let existed = Path::new(&dir).is_dir();
        kernel
            .interrupt("test stop", Some("stopped"))
            .await
            .expect("interrupt");
        (dir, existed)
    };
    let (result, (dir, existed)) = tokio::join!(run, stop);
    let gone = !Path::new(&dir).exists();
    kernel.close().await.expect("close");
    assert_eq!(result.expect("stopped result")["ok"], false);
    assert!(existed, "{dir}");
    assert!(gone, "{dir}");
}

#[tokio::test]
async fn scope_is_not_installed_by_default() {
    let kernel = kernel_with("scope-off", JsCellsSettings::default()).await;
    let result = kernel
        .run(input("typeof", "typeof scope"), |_| {})
        .await
        .expect("result");
    kernel.close().await.expect("close");
    assert_eq!(value(&result), json!("undefined"));
}
