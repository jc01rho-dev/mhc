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
  await s.monitor({ description: "wait for readiness", command: "printf ready", filter: "ready" });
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
                assert_eq!(message["scoped"], true);
                calls.push((message["toolName"].clone(), message["args"].clone()));
                let value = if message["toolName"] == "monitor" {
                    for field in ["description", "command"] {
                        assert!(message["args"][field].as_str().is_some_and(|text| !text.trim().is_empty()));
                    }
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
            (
                json!("monitor"),
                json!({"description":"wait for readiness","command":"printf ready","filter":"ready"})
            ),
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
const refused = await scope().monitor({ description: "standing", command: "x", persistent: true }).then(() => "accepted", (error) => error.name);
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
async fn disposal_rejects_new_resources_and_removes_a_racing_directory() {
    let kernel = scope_kernel("scope-disposed").await;
    let code = r#"import { readdirSync } from 'node:fs';
import { dirname } from 'node:path';
const s = scope();
const root = dirname(await s.tempDir());
const racing = s.tempDir('race-').catch(e => e.name);
await s.disposeAsync();
const errors = [await racing, await s.tempDir('after-').catch(e => e.name)];
for (const open of [() => s.serve({port:0, fetch:()=>new Response()}), () => s.spawn([process.execPath, '-v']), () => s.monitor({description:'test',command:'true'})]) {
  try { await open(); } catch (e) { errors.push(e.name); }
}
return [errors, readdirSync(root)];"#;
    let result = kernel
        .run(input("disposed", code), |message| {
            assert_ne!(message["type"], "tool-call");
        })
        .await
        .expect("cell");
    kernel.close().await.expect("close");
    assert_eq!(value(&result), json!([vec!["ReferenceError"; 5], []]));
}

#[tokio::test]
async fn a_moved_child_lives_until_the_new_stack_is_disposed() {
    let kernel = scope_kernel("scope-child").await;
    let first = kernel
        .run(
            input(
                "move",
                r#"await using s = scope();
globalThis.child = s.spawn([process.execPath, '-e', 'process.stdin.resume()'], { stdin: 'pipe' });
globalThis.kept = s.move();"#,
            ),
            |_| {},
        )
        .await
        .expect("move");
    assert_eq!(first["ok"], true, "{first}");
    let second = kernel
        .run(
            input(
                "close",
                r#"const alive = child.exitCode === null && child.signalCode === null;
await kept.disposeAsync();
return [alive, child.exitCode !== null || child.signalCode !== null];"#,
            ),
            |_| {},
        )
        .await
        .expect("close stack");
    kernel.close().await.expect("close");
    assert_eq!(value(&second), json!([true, true]));
}

#[tokio::test]
async fn a_monitor_acquired_during_disposal_is_stopped_and_failed_kills_stay_held() {
    let kernel = scope_kernel("scope-monitor-disposal").await;
    let code = r#"const s = scope();
const pending = s.monitor({description:'watch', command:'true'});
await s.disposeAsync();
return await pending.catch(error => error.message);"#;
    let mut events = Vec::new();
    let result = kernel.run(input("monitor", code), |message| {
        if message["event"]["op"] == "scope-monitor" {
            events.push(message["event"]["held"].clone());
        }
        if message["type"] == "tool-call" {
            let value = if message["toolName"] == "monitor" {
                json!({"details":{"bash_id":"late"}})
            } else {
                assert_eq!(message["toolName"], "kill_bash");
                assert_eq!(message["args"]["bash_id"], "late");
                json!({"hasError":true,"text":"denied"})
            };
            kernel.deliver_tool_reply(json!({"type":"tool-reply","callId":message["callId"],"ok":true,"value":value})).expect("reply");
        }
    }).await.expect("cell");
    kernel.close().await.expect("close");
    assert_eq!(events, [json!(true)]);
    assert_eq!(value(&result), json!("kill_bash late: denied"));
}

async fn stop_with_directory(kernel: &JavaScriptKernel, wait: &str) -> bool {
    let (sender, mut dirs) = tokio::sync::mpsc::unbounded_channel();
    let run = kernel.run_with_callbacks(
        input(
            "stopped",
            &format!(
                r#"const s = scope();
const dir = await s.tempDir();
print("DIR=" + dir);
{wait}"#
            ),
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
        let (retained, _) = kernel
            .interrupt("test stop", Some("stopped"))
            .await
            .expect("interrupt");
        (dir, existed, retained)
    };
    let (result, (dir, existed, retained)) =
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            tokio::join!(run, stop)
        })
        .await
        .expect("bounded stop");
    assert_eq!(result.expect("stopped result")["ok"], false);
    assert!(existed, "{dir}");
    assert!(!Path::new(&dir).exists(), "{dir}");
    retained
}

#[tokio::test]
async fn stopping_a_cell_removes_the_temp_dir_its_scope_holds() {
    let kernel = scope_kernel("scope-stopped").await;
    let before = kernel
        .run(input("before", "const prior = 42;"), |_| {})
        .await
        .expect("before");
    assert_eq!(before["ok"], true);
    assert!(
        stop_with_directory(
            &kernel,
            r#"await new Promise(resolve => globalThis.resumeOld = resolve);
print('stale'); await tool.late({}).catch(() => {});"#
        )
        .await
    );
    let after = kernel
        .run(
            input(
                "after",
                "resumeOld(); await Promise.resolve(); return prior;",
            ),
            |message| {
                assert_ne!(message["type"], "tool-call");
                assert_ne!(message["data"], "stale\n");
            },
        )
        .await
        .expect("after");
    kernel.close().await.expect("close");
    assert_eq!(value(&after), json!(42));
}

#[tokio::test]
async fn discarding_a_blocked_worker_removes_its_scope_directories() {
    let kernel = scope_kernel("scope-blocked").await;
    assert!(!stop_with_directory(&kernel, "while (true) {}").await);
    kernel.close().await.expect("close");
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
