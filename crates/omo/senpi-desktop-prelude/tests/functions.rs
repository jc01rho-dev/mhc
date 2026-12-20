//! Port of `packages/omo-computer-prelude/test/functions.test.ts`: the v3 eval helpers bound on
//! the kernel `computer` global of `prelude.js` and `prelude.py`, run in Bun and Python
//! subprocesses against a stand-in tool bridge.

use std::io::Write;
use std::process::{Command, Stdio};

use senpi_desktop_prelude::ComputerPreludeAssets;
use serde_json::{json, Value};

const JS_DRIVER: &str = r#"
const fs = require('fs');
const payload = JSON.parse(fs.readFileSync(0, 'utf8'));
const calls = [];
const kernelGlobal = {
  tool: {
    computer: async (args) => {
      const wire = JSON.parse(JSON.stringify(args));
      calls.push({ tool: "computer", args: wire });
      if (payload.responder) {
        const fn = new Function('args', payload.responder);
        return fn(wire);
      }
      return { text: "", details: { value: wire } };
    },
    computer_actions: async (args) => {
      const wire = JSON.parse(JSON.stringify(args));
      calls.push({ tool: "computer_actions", args: wire });
      if (payload.responder) {
        const fn = new Function('args', payload.responder);
        return fn(wire);
      }
      return { text: "", details: { value: wire } };
    },
  },
  display: () => {},
};
new Function('globalThis', payload.prelude)(kernelGlobal);

(async () => {
  try {
    const AsyncFunction = Object.getPrototypeOf(async () => {}).constructor;
    const runner = new AsyncFunction('computer', payload.script);
    const out = await runner(kernelGlobal.computer);
    process.stdout.write(JSON.stringify({ calls, out: out === undefined ? null : out, error: null }));
  } catch (err) {
    process.stdout.write(JSON.stringify({ calls, out: null, error: err.message || String(err) }));
  }
})();
"#;

const PYTHON_DRIVER: &str = r#"
import json, sys
payload = json.load(sys.stdin)
calls = []

class _Tool:
    def _reply(self, args, name):
        calls.append({"tool": name, "args": args})
        if payload.get("responder"):
            return json.loads(payload["responder"])
        return {"text": "", "details": {"value": args}, "images": [], "hasError": False}

    def computer(self, **args):
        return self._reply(args, "computer")

    def computer_actions(self, **args):
        return self._reply(args, "computer_actions")

ns = {"tool": _Tool(), "display": lambda image: None}
exec(payload["prelude"], ns)
error = None
try:
    exec(payload["script"], ns)
except Exception as caught:
    error = f"{type(caught).__name__}: {caught}"
print(json.dumps({"calls": calls, "out": ns.get("out"), "error": error}))
"#;

fn js_command() -> String {
    if Command::new("bun").arg("--version").output().is_ok() {
        "bun".to_string()
    } else {
        "node".to_string()
    }
}

fn run_js(script: &str, responder: Option<&str>) -> Value {
    let input = json!({
        "prelude": ComputerPreludeAssets::javascript(),
        "script": script,
        "responder": responder,
    });
    let cmd = js_command();
    let mut child = Command::new(&cmd)
        .arg("-e")
        .arg(JS_DRIVER)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|_| panic!("Failed to spawn {}", cmd));
    let input_bytes = serde_json::to_vec(&input).expect("input JSON");
    child
        .stdin
        .as_mut()
        .expect("runner stdin")
        .write_all(&input_bytes)
        .expect("write runner input");
    let output = child.wait_with_output().expect("wait for JS runner");
    assert!(
        output.status.success(),
        "JS runner failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("JS runner JSON")
}

fn run_python(script: &str, responder: Option<&str>) -> Value {
    let input = json!({
        "prelude": ComputerPreludeAssets::python(),
        "script": script,
        "responder": responder,
    });
    let cmd = if cfg!(windows) { "python" } else { "python3" };
    let mut child = Command::new(cmd)
        .arg("-B")
        .arg("-c")
        .arg(PYTHON_DRIVER)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Failed to spawn python runner");
    let input_bytes = serde_json::to_vec(&input).expect("input JSON");
    child
        .stdin
        .as_mut()
        .expect("runner stdin")
        .write_all(&input_bytes)
        .expect("write runner input");
    let output = child.wait_with_output().expect("wait for Python runner");
    assert!(
        output.status.success(),
        "Python runner failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("Python runner JSON")
}

#[test]
fn js_window_helper_calls_the_eval_bridge_once_and_carries_its_receipt() {
    let res = run_js(
        r#"
        return await computer.window("101").type("`literal`");
        "#,
        Some(
            "return { text: '', details: { value: { value: null, toolCallId: 'k', auditIds: ['42'] } } };",
        ),
    );
    assert!(res["error"].is_null(), "facade error: {}", res["error"]);
    assert_eq!(
        res["calls"],
        json!([{
            "tool": "computer",
            "args": {
                "action": "call",
                "chain": [
                    { "method": "window", "args": ["101"] },
                    { "method": "type", "args": ["`literal`"] },
                ],
            },
        }])
    );
    assert_eq!(res["out"]["auditIds"], json!(["42"]));
}

#[test]
fn js_batch_passes_its_target_and_ordered_actions_in_one_bridge_request() {
    let res = run_js(
        r#"
        const actions = [{ action: "type", text: "hi" }, { action: "screenshot" }];
        return await computer.window("101").batch(actions);
        "#,
        None,
    );
    assert!(res["error"].is_null(), "facade error: {}", res["error"]);
    assert_eq!(
        res["out"],
        json!({
            "action": "batch",
            "target": "101",
            "actions": [{ "action": "type", "text": "hi" }, { "action": "screenshot" }],
        })
    );
    let calls = res["calls"].as_array().expect("calls");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["tool"], "computer_actions");
}

#[test]
fn js_window_requires_a_non_empty_id() {
    let res = run_js(r#"computer.window("");"#, None);
    let error = res["error"].as_str().expect("window error");
    assert!(error.contains("Expected window ID"), "{error}");
    assert!(res["calls"].as_array().expect("calls").is_empty());
}

#[test]
fn js_observe_batch_and_ax_helpers_bind_on_the_computer_global() {
    let res = run_js(
        r#"
        await computer.observe();
        await computer.window("101").observe();
        await computer.ax.node("e1");
        await computer.ax.children("e1");
        await computer.ax.drill("e1");
        await computer.batch([{ action: "type", text: "hi" }]);
        return null;
        "#,
        None,
    );
    assert!(res["error"].is_null(), "facade error: {}", res["error"]);
    assert_eq!(
        res["calls"],
        json!([
            {
                "tool": "computer",
                "args": { "action": "call", "chain": [{ "method": "observe", "args": ["desktop"] }] },
            },
            {
                "tool": "computer",
                "args": {
                    "action": "call",
                    "chain": [
                        { "method": "window", "args": ["101"] },
                        { "method": "observe", "args": [] },
                    ],
                },
            },
            {
                "tool": "computer",
                "args": { "action": "call", "chain": [{ "method": "ax.node", "args": ["e1"] }] },
            },
            {
                "tool": "computer",
                "args": { "action": "call", "chain": [{ "method": "ax.children", "args": ["e1"] }] },
            },
            {
                "tool": "computer",
                "args": { "action": "call", "chain": [{ "method": "ax.drill", "args": ["e1"] }] },
            },
            {
                "tool": "computer_actions",
                "args": {
                    "action": "batch",
                    "target": "desktop",
                    "actions": [{ "action": "type", "text": "hi" }],
                },
            },
        ])
    );
}

#[test]
fn py_window_helper_calls_the_eval_bridge_once_and_carries_its_receipt() {
    let responder = json!({
        "text": "",
        "details": { "value": { "value": null, "toolCallId": "k", "auditIds": ["42"] } },
        "images": [],
        "hasError": false,
    })
    .to_string();
    let res = run_python(
        r#"out = computer.window("101").type("`literal`")"#,
        Some(responder.as_str()),
    );
    assert!(res["error"].is_null(), "facade error: {}", res["error"]);
    assert_eq!(
        res["calls"],
        json!([{
            "tool": "computer",
            "args": {
                "action": "call",
                "chain": [
                    { "method": "window", "args": ["101"] },
                    { "method": "type", "args": ["`literal`"] },
                ],
            },
        }])
    );
    assert_eq!(res["out"]["auditIds"], json!(["42"]));
}

#[test]
fn py_batch_passes_its_target_and_ordered_actions_in_one_bridge_request() {
    let res = run_python(
        r#"out = computer.window("101").batch([{"action": "type", "text": "hi"}, {"action": "screenshot"}])"#,
        None,
    );
    assert!(res["error"].is_null(), "facade error: {}", res["error"]);
    assert_eq!(
        res["out"],
        json!({
            "action": "batch",
            "target": "101",
            "actions": [{ "action": "type", "text": "hi" }, { "action": "screenshot" }],
        })
    );
    let calls = res["calls"].as_array().expect("calls");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["tool"], "computer_actions");
}

#[test]
fn py_window_requires_a_non_empty_id() {
    let res = run_python(
        r#"
try:
    computer.window("")
    out = "no-error"
except TypeError:
    out = "TypeError"
"#,
        None,
    );
    assert_eq!(res["out"], "TypeError");
    assert!(res["calls"].as_array().expect("calls").is_empty());
}

#[test]
fn py_observe_batch_and_ax_helpers_bind_on_the_computer_global() {
    let res = run_python(
        r#"
computer.observe()
computer.window("101").observe()
computer.ax.node("e1")
computer.ax.children("e1")
computer.ax.drill("e1")
computer.batch([{"action": "type", "text": "hi"}])
"#,
        None,
    );
    assert!(res["error"].is_null(), "facade error: {}", res["error"]);
    assert_eq!(
        res["calls"],
        json!([
            {
                "tool": "computer",
                "args": { "action": "call", "chain": [{ "method": "observe", "args": ["desktop"] }] },
            },
            {
                "tool": "computer",
                "args": {
                    "action": "call",
                    "chain": [
                        { "method": "window", "args": ["101"] },
                        { "method": "observe", "args": [] },
                    ],
                },
            },
            {
                "tool": "computer",
                "args": { "action": "call", "chain": [{ "method": "ax.node", "args": ["e1"] }] },
            },
            {
                "tool": "computer",
                "args": { "action": "call", "chain": [{ "method": "ax.children", "args": ["e1"] }] },
            },
            {
                "tool": "computer",
                "args": { "action": "call", "chain": [{ "method": "ax.drill", "args": ["e1"] }] },
            },
            {
                "tool": "computer_actions",
                "args": {
                    "action": "batch",
                    "target": "desktop",
                    "actions": [{ "action": "type", "text": "hi" }],
                },
            },
        ])
    );
}
