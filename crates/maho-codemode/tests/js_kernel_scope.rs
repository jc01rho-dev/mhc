//! senpi js-kernel-scope-bun.test.ts (senpi#7381): `jsCells.scope` installs `scope()`, whose resources close when the
//! `await using` block exits.
use crate::js_typescript_cells::kernel_with;
use maho_codemode::{
    config::feature_settings::JsCellsSettings,
    kernels::{
        js::{context_manager::JavaScriptKernel, process_tree_host::is_process_alive},
        shared::subprocess_contract::KernelRunInput,
    },
};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc, time::Duration};

async fn scope_kernel(session: &str) -> JavaScriptKernel {
    let js_cells = JsCellsSettings {
        scope: true,
        ..Default::default()
    };
    kernel_with(session, js_cells).await
}

const CELL_TIMEOUT_MS: u64 = 20_000;

fn input(id: &str, code: &str) -> KernelRunInput {
    KernelRunInput {
        cell_id: id.into(),
        code: code.into(),
        timeout_ms: Some(CELL_TIMEOUT_MS),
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

#[cfg(unix)]
#[tokio::test]
async fn a_moved_stack_owns_descendants_after_the_group_leader_exits() {
    let kernel = scope_kernel("scope-group").await;
    // The server inherits the shell's process group and announces readiness on its stdout.
    let code = r#"await using s = scope();
const script = `const server = Bun.serve({hostname: '127.0.0.1', port: 0, fetch(req) {
  if (new URL(req.url).pathname === '/stop') server.stop();
  return new Response();
}});
console.log(server.port);`;
const leader = s.spawn(['sh', '-c', '"$1" -e "$2" &', 'sh', process.execPath, script], {stdout:'pipe'});
let address = '';
for await (const chunk of leader.stdout.pipeThrough(new TextDecoderStream())) {
  address += chunk;
  if (address.includes('\n')) break;
}
const url = 'http://127.0.0.1:' + address.trim();
await leader.exited;
globalThis.stack = s.move();
return leader.exitCode;"#;
    let first = kernel.run(input("move", code), |_| {}).await.expect("move");
    assert_eq!(value(&first), json!(0));
    let code = r#"const before = await fetch(url).then(r => r.ok);
await stack.disposeAsync();
const after = await fetch(url + '/stop').then(() => true, () => false);
return [before, after];"#;
    let second = kernel
        .run(input("dispose", code), |_| {})
        .await
        .expect("dispose");
    kernel.close().await.expect("close");
    assert_eq!(value(&second), json!([true, false]));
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

#[derive(serde::Deserialize)]
struct ScopeReady {
    dir: PathBuf,
    shell: Option<(u16, u32)>,
}

async fn stop_with_directory(kernel: &JavaScriptKernel, code: &str) -> ScopeReady {
    let (sender, mut events) = tokio::sync::mpsc::channel(1);
    let run = kernel.run_with_callbacks(
        input(
            "stopped",
            &format!(
                r#"const s = scope();
const dir = await s.tempDir();
const ready = shell => print("READY=" + JSON.stringify({{ dir, shell }}));
{code}"#
            ),
        ),
        Some(Arc::new(move |message: &Value| {
            if let Some(data) = message["data"]
                .as_str()
                .and_then(|s| s.strip_prefix("READY="))
            {
                sender.try_send(data.to_owned()).expect("one ready event");
            }
        })),
        None,
    );
    let stop = async {
        let data = events.recv().await.expect("scope ready");
        let ready: ScopeReady = serde_json::from_str(&data).expect("scope resources");
        assert!(ready.dir.is_dir(), "{:?}", ready.dir);
        if let Some((_, pid)) = ready.shell {
            assert!(is_process_alive(pid).await, "child {pid} not running");
        }
        let (retained, _) = kernel
            .interrupt("test stop", Some("stopped"))
            .await
            .expect("interrupt");
        (ready, retained)
    };
    let (result, (ready, retained)) =
        tokio::time::timeout(Duration::from_secs(15), async { tokio::join!(run, stop) })
            .await
            .expect("bounded stop");
    assert_eq!(result.expect("stopped result")["ok"], false);
    assert!(
        !ready.dir.try_exists().expect("ready directory probe"),
        "{:?}",
        ready.dir
    );
    assert!(!retained, "an active scoped stop must retire the worker");
    ready
}

async fn move_directory(kernel: &JavaScriptKernel) -> PathBuf {
    let code = r#"await using owner = scope();
const prior = 42;
const keptDir = await owner.tempDir();
globalThis.kept = owner.move();
return keptDir;"#;
    let before = kernel
        .run(input("before", code), |_| {})
        .await
        .expect("move");
    assert_eq!(before["ok"], true, "{before}");
    let dir = PathBuf::from(value(&before).as_str().expect("moved directory"));
    assert!(dir.is_dir(), "{dir:?}");
    dir
}

#[tokio::test]
async fn stopping_a_cell_removes_its_own_and_previously_moved_directories() {
    let kernel = scope_kernel("scope-stopped").await;
    let moved = move_directory(&kernel).await;
    stop_with_directory(
        &kernel,
        r#"await new Promise(resolve => { globalThis.resumeOld = resolve; ready(); });
print('stale'); await tool.late({}).catch(() => {});"#,
    )
    .await;
    assert!(!moved.try_exists().unwrap(), "{moved:?}");
    let after = kernel
        .run(
            input(
                "after",
                r#"globalThis.resumeOld?.();
await Promise.resolve();
return [typeof prior, typeof resumeOld, typeof dir, typeof kept, typeof keptDir];"#,
            ),
            |message| {
                assert_ne!(message["type"], "tool-call");
                assert_ne!(message["data"], "stale\n");
            },
        )
        .await
        .expect("after");
    kernel.close().await.expect("close");
    assert_eq!(value(&after), json!(vec!["undefined"; 5]));
}

#[tokio::test]
async fn a_stopped_await_cannot_overwrite_later_bindings() {
    let kernel = scope_kernel("scope-stale").await;
    stop_with_directory(
        &kernel,
        r#"const saved = await new Promise(resolve => {
  globalThis.resumeOld = resolve;
  ready();
});
globalThis.direct = 0;
state.value = 0;"#,
    )
    .await;
    let after = kernel
        .run(
            input(
                "after",
                r#"globalThis.saved = 42;
globalThis.direct = 43;
const state = { value: 44 };
globalThis.resumeOld?.(0);
await Promise.resolve();
return [typeof resumeOld, saved, direct, state.value];"#,
            ),
            |_| {},
        )
        .await
        .expect("after");
    kernel.close().await.expect("close");
    assert_eq!(value(&after), json!(["undefined", 42, 43, 44]));
}

#[tokio::test]
async fn catching_the_interruption_cannot_commit_a_declaration() {
    let kernel = scope_kernel("scope-caught").await;
    stop_with_directory(
        &kernel,
        r#"globalThis.guarded = 42;
const { value: guarded } = await new Promise(() => ready()).catch(() => ({ value: 0 }));"#,
    )
    .await;
    let after = kernel
        .run(input("after", "return typeof guarded;"), |_| {})
        .await
        .expect("after");
    kernel.close().await.expect("close");
    assert_eq!(value(&after), json!("undefined"));
}

const PENDING_GATE: &str =
    "globalThis.gate = new Promise(resolve => { globalThis.resumeOld = resolve; }); return 1;";
const NATIVE_ASYNC_GATE: &str = r#"globalThis.gate = (async () => {
  await new Promise(resolve => {
    globalThis.resumeOld = resolve;
  });
})();
return 1;"#;

async fn assert_pending_callback_retires_worker(session: &str, gate: &str, code: &str) {
    let kernel = scope_kernel(session).await;
    let before = kernel
        .run(input("before", gate), |_| {})
        .await
        .expect("before");
    assert_eq!(value(&before), json!(1));
    let pid = kernel.pid().expect("original worker");
    stop_with_directory(&kernel, code).await;
    let after = kernel
        .run(
            input(
                "after",
                r#"globalThis.state = { value: 42 };
globalThis.resumeOld?.();
if (typeof gate !== "undefined") await gate;
await Promise.resolve();
return [typeof gate, typeof resumeOld, state.value];"#,
            ),
            |_| {},
        )
        .await
        .expect("after");
    assert_ne!(kernel.pid().expect("next worker"), pid);
    kernel.close().await.expect("close");
    assert_eq!(value(&after), json!(["undefined", "undefined", 42]));
}

#[tokio::test]
async fn a_rejected_all_cannot_leave_a_callback_to_mutate_the_next_cell() {
    assert_pending_callback_retires_worker(
        "scope-pending-sibling",
        PENDING_GATE,
        r#"await Promise.all([
  gate.then(() => { globalThis.state.value = 0; }),
  new Promise(() => ready())
]);"#,
    )
    .await;
}

#[tokio::test]
async fn rejecting_a_wrapper_does_not_cancel_its_callback_on_an_earlier_promise() {
    assert_pending_callback_retires_worker(
        "scope-pending-callback",
        PENDING_GATE,
        r#"await Promise.all([
  new Promise(resolve => {
    gate.then(() => { globalThis.state.value = 0; resolve(); });
  }),
  new Promise(() => ready())
]);"#,
    )
    .await;
}

#[tokio::test]
async fn a_native_async_promise_callback_cannot_mutate_the_next_cell() {
    assert_pending_callback_retires_worker(
        "scope-pending-native-async",
        NATIVE_ASYNC_GATE,
        r#"await new Promise(resolve => {
  gate.then(() => {
    globalThis.state.value = 0;
    resolve();
  });
  ready();
});"#,
    )
    .await;
}

#[tokio::test]
async fn a_detached_native_await_cannot_mutate_the_next_cell() {
    assert_pending_callback_retires_worker(
        "scope-detached-native-await",
        NATIVE_ASYNC_GATE,
        r#"if (typeof gate === 'undefined' || typeof resumeOld !== 'function') throw new Error('missing gate');
await new Promise(resolve => {
  void (async () => { await gate; globalThis.state.value = 0; resolve(); })();
  ready();
});"#,
    )
    .await;
}

#[tokio::test]
async fn stopping_all_with_no_pending_siblings_retires_the_worker() {
    let kernel = scope_kernel("scope-settled-siblings").await;
    stop_with_directory(
        &kernel,
        "await Promise.all([Promise.resolve(1), new Promise(() => ready())]);",
    )
    .await;
    let after = kernel
        .run(input("after", "return typeof dir;"), |_| {})
        .await
        .expect("after");
    kernel.close().await.expect("close");
    assert_eq!(value(&after), json!("undefined"));
}

#[tokio::test]
async fn a_scoped_timeout_retires_the_worker_and_removes_active_and_moved_directories() {
    let kernel = scope_kernel("scope-timeout").await;
    let moved = move_directory(&kernel).await;
    let pid = kernel.pid().expect("original worker");
    let thrown = kernel
        .run(
            input(
                "throw",
                r#"globalThis.shared = prior + 1;
throw new Error('boom');"#,
            ),
            |_| {},
        )
        .await
        .expect("throw");
    assert_eq!(thrown["ok"], false);
    assert_eq!(thrown["error"]["message"], "boom");

    let code = r#"const activeDir = await scope().tempDir();
await tool.started({shared, keptDir, activeDir});"#;
    let run = kernel.run_with_callbacks(input("timeout", code), None, None);
    let expire = async {
        let call = tokio::time::timeout(Duration::from_secs(10), kernel.next_tool_call())
            .await
            .expect("active cell")
            .expect("tool call");
        assert_eq!(call["toolName"], "started");
        // Both the successful move and the throwing cell must have shared their bindings.
        assert_eq!(call["args"]["shared"], 43);
        assert_eq!(call["args"]["keptDir"], json!(moved));
        let active = PathBuf::from(
            call["args"]["activeDir"]
                .as_str()
                .expect("active directory"),
        );
        assert!(moved.is_dir() && active.is_dir());
        // Advance the kernel deadline only once the worker is parked in the bridge.
        tokio::time::pause();
        tokio::time::advance(Duration::from_millis(CELL_TIMEOUT_MS)).await;
        tokio::time::resume();
        active
    };
    let (result, active) =
        tokio::time::timeout(Duration::from_secs(40), async { tokio::join!(run, expire) })
            .await
            .expect("bounded timeout");
    let result = result.expect("timeout result");
    assert_eq!(result["ok"], false);
    assert!(
        result["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("timed out")),
        "{result}"
    );
    assert_eq!(result["durationMs"], CELL_TIMEOUT_MS);
    for dir in [active, moved] {
        assert!(!dir.try_exists().unwrap(), "{dir:?}");
    }
    let check =
        "return [typeof prior, typeof shared, typeof kept, typeof keptDir, typeof activeDir];";
    let after = kernel
        .run(input("after", check), |_| {})
        .await
        .expect("after");
    assert_ne!(kernel.pid().expect("next worker"), pid);
    kernel.close().await.expect("close");
    assert_eq!(value(&after), json!(vec!["undefined"; 5]));
}

#[tokio::test]
async fn an_uninterruptible_await_does_not_authorize_worker_reuse() {
    let kernel = scope_kernel("scope-unsettled").await;
    stop_with_directory(
        &kernel,
        r#"const events = await import('node:events');
const emitter = new events.EventEmitter();
const pending = events.once(emitter, 'go');
ready();
await Promise.all([pending]);
globalThis.saved = 0;"#,
    )
    .await;
    kernel.close().await.expect("close");
}

#[tokio::test]
async fn stopping_during_a_shell_wait_releases_the_server_and_directory() {
    let kernel = scope_kernel("scope-shell").await;
    // A move is not committed until cell success. The shell waits on the server, which waits on the child.
    let code = r#"const gate = s.spawn({cmd: [process.execPath, '-e', 'process.stdin.resume()'], stdin:'pipe'});
const server = s.serve({hostname:'127.0.0.1', port:0, async fetch() {
  ready([server.port, gate.pid]);
  await gate.exited;
  return new Response('ok');
}});
globalThis.moved = s.move();
const script = 'fetch("http://127.0.0.1:' + server.port + '/").catch(() => {})';
await Bun.$`${process.execPath} -e ${script}`;"#;
    let (port, pid) = stop_with_directory(&kernel, code)
        .await
        .shell
        .expect("shell port and child PID");
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::TcpStream::connect(("127.0.0.1", port)),
    )
    .await
    .expect("bounded server probe")
    .expect_err("server still listening");
    assert_eq!(error.kind(), std::io::ErrorKind::ConnectionRefused);
    #[cfg(unix)]
    {
        // A terminated child can still have a PID until its new parent reaps it.
        let status = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::process::Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .kill_on_drop(true)
                .output(),
        )
        .await
        .expect("bounded child probe")
        .expect("ps");
        let state = String::from_utf8_lossy(&status.stdout);
        assert!(
            (status.status.success() && state.trim().starts_with('Z'))
                || (status.status.code() == Some(1)
                    && state.trim().is_empty()
                    && status.stderr.is_empty()),
            "child {pid} not confirmed terminated: {status:?}"
        );
    }
    #[cfg(not(unix))]
    assert!(!is_process_alive(pid).await, "child {pid} still alive");
    let check = "return [typeof gate, typeof server, typeof moved];";
    let after = kernel
        .run(input("after", check), |_| {})
        .await
        .expect("after");
    kernel.close().await.expect("close");
    assert_eq!(
        value(&after),
        json!(["undefined", "undefined", "undefined"])
    );
}

#[tokio::test]
async fn discarding_a_blocked_worker_removes_its_scope_directories() {
    let kernel = scope_kernel("scope-blocked").await;
    stop_with_directory(&kernel, "ready(); while (true) {}").await;
    kernel.close().await.expect("close");
}

const SCOPE_DECLARATIONS: [(&str, &str); 3] = [
    ("simple", "const scope = 1;"),
    ("object", "const { value: scope } = { value: 2 };"),
    ("array", "const [scope] = [3];"),
];

#[tokio::test]
async fn enabled_scope_rejects_shadowing_and_remains_callable() {
    let kernel = scope_kernel("scope-protected").await;
    for (id, code) in SCOPE_DECLARATIONS {
        let result = kernel
            .run(input(id, code), |_| {})
            .await
            .expect("declaration");
        assert_eq!(result["ok"], false, "{id}: {result}");
    }
    let result = kernel
        .run(
            input(
                "after",
                "const s = scope(); await s.disposeAsync(); return s.disposed;",
            ),
            |_| {},
        )
        .await
        .expect("after");
    kernel.close().await.expect("close");
    assert_eq!(value(&result), json!(true));
}

#[tokio::test]
async fn scope_is_not_installed_by_default() {
    let kernel = kernel_with("scope-off", JsCellsSettings::default()).await;
    let result = kernel
        .run(input("typeof", "typeof scope"), |_| {})
        .await
        .expect("result");
    assert_eq!(value(&result), json!("undefined"));
    for (id, code) in SCOPE_DECLARATIONS {
        let result = kernel
            .run(input(id, code), |_| {})
            .await
            .expect("declaration");
        assert_eq!(result["ok"], true, "{id}: {result}");
    }
    let after = kernel
        .run(input("after", "return scope;"), |_| {})
        .await
        .expect("after");
    kernel.close().await.expect("close");
    assert_eq!(value(&after), json!(3));
}

#[cfg(unix)]
#[tokio::test]
async fn discarding_a_blocked_worker_retires_a_moved_group_after_leader_exit() {
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let kernel = scope_kernel("scope-orphan-retirement").await;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    // The successor stays in the moved group but does not inherit its environment.
    // Both clients exit on peer close even if retirement fails.
    let code = format!(
        r#"await using owner = scope();
const script = `const socket = require('node:net').connect({port}, '127.0.0.1');
socket.on('end', () => process.exit(0));
socket.on('data', data => {{
  if (data.toString() === '>') {{
    Bun.spawn([process.execPath, '-e', process.env.SUCCESSOR_CODE], {{env: {{}}, stdin:'ignore', stdout:'ignore', stderr:'ignore'}});
    process.exit(0);
  }}
  socket.write(data);
}});`;
const leader = owner.spawn(['sh', '-c', '"$1" -e "$2" &', 'sh', process.execPath, script], {{
  env: {{ ...process.env, SUCCESSOR_CODE: script }}, stdout:'ignore', stderr:'ignore'
}});
await leader.exited;
globalThis.kept = owner.move();
return leader.exitCode;"#
    );
    let first = kernel
        .run(input("move", &code), |_| {})
        .await
        .expect("move");
    assert_eq!(value(&first), json!(0));
    let mut socket = tokio::time::timeout(Duration::from_secs(10), async {
        let (mut socket, _) = listener.accept().await.unwrap();
        socket.write_all(b"!").await.unwrap();
        assert_eq!(socket.read_u8().await.unwrap(), b'!');
        socket.write_all(b">").await.unwrap();
        assert_eq!(socket.read(&mut [0]).await.unwrap(), 0);
        let (mut successor, _) = listener.accept().await.unwrap();
        successor.write_all(b"?").await.unwrap();
        assert_eq!(successor.read_u8().await.unwrap(), b'?');
        successor
    })
    .await
    .expect("successor alive after the successful move");

    stop_with_directory(&kernel, "ready(); while (true) {}").await;
    let closed = tokio::time::timeout(Duration::from_secs(5), socket.read(&mut [0])).await;
    kernel.close().await.expect("close");
    assert_eq!(closed.expect("descendant socket closed").unwrap(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn discarding_a_worker_retires_a_group_whose_leader_exited_while_it_was_blocked() {
    use std::time::Duration;
    use tokio::io::AsyncReadExt;

    let kernel = scope_kernel("scope-unreaped-leader").await;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    // Both reads block the worker: the first ends when the leader exits, the second once the
    // grandchild is connected. The worker never returns to its event loop to reap the leader.
    let code = format!(
        r#"const fs = await import('node:fs');
const left = dir + '/left', joined = dir + '/joined';
Bun.spawnSync(['mkfifo', left, joined]);
const script = `const socket = require('node:net').connect({port}, '127.0.0.1', () => require('node:fs').writeFileSync(${{JSON.stringify(joined)}}, 'x'));
socket.on('end', () => process.exit(0));
socket.resume();`;
s.spawn(['sh', '-c', 'exec 3>"$3"; "$1" -e "$2" 3>&- &', 'sh', process.execPath, script, left], {{stdout:'ignore', stderr:'ignore'}});
fs.readFileSync(left);
fs.readFileSync(joined);
ready();
while (true) {{}}"#
    );
    stop_with_directory(&kernel, &code).await;
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        let (mut socket, _) = listener.accept().await.unwrap();
        socket.read(&mut [0]).await.unwrap()
    })
    .await;
    kernel.close().await.expect("close");
    assert_eq!(closed.expect("descendant socket closed"), 0);
}
