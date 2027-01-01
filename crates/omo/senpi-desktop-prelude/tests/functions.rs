//! Port of `packages/omo-computer-prelude/test/functions.test.ts`: the standalone v3 eval
//! helpers in `v3_functions.js` (`createComputerPrelude`) and `v3_computer.py` (`Computer`),
//! plus v2 non-regression checks proving `ComputerPreludeAssets` keeps its window-snapshot handle.

use std::io::Write;
use std::process::{Command, Stdio};

use senpi_desktop_prelude::{ComputerPreludeAssets, ComputerV3PreludeAssets};
use serde_json::{json, Value};

const V3_JS_DRIVER: &str = r#"
const fs = require('fs');
const payload = JSON.parse(fs.readFileSync(0, 'utf8'));
const calls = [];
const createComputerPrelude = new Function(payload.prelude + '\nreturn createComputerPrelude;')();
const tool = {
  computer: async (data) => {
    const wire = JSON.parse(JSON.stringify(data));
    calls.push({ tool: "computer", args: wire });
    if (payload.responder) {
      const fn = new Function('data', payload.responder);
      return fn(wire);
    }
    return wire;
  },
  computer_actions: async (data) => {
    const wire = JSON.parse(JSON.stringify(data));
    calls.push({ tool: "computer_actions", args: wire });
    if (payload.responder) {
      const fn = new Function('data', payload.responder);
      return fn(wire);
    }
    return wire;
  },
};
const computer = createComputerPrelude(tool);

(async () => {
  try {
    const AsyncFunction = Object.getPrototypeOf(async () => {}).constructor;
    const runner = new AsyncFunction('computer', payload.script);
    const out = await runner(computer);
    process.stdout.write(JSON.stringify({ calls, out: out === undefined ? null : out, error: null }));
  } catch (err) {
    process.stdout.write(JSON.stringify({ calls, out: null, error: (err && err.name ? err.name + ': ' : '') + (err && err.message ? err.message : String(err)) }));
  }
})();
"#;

const V3_PYTHON_DRIVER: &str = r#"
import json, sys
payload = json.load(sys.stdin)
calls = []

class _Bridge:
    def _reply(self, data, name):
        calls.append({"tool": name, "args": data})
        if payload.get("responder"):
            return json.loads(payload["responder"])
        return data

    def computer(self, data):
        return self._reply(data, "computer")

    def computer_actions(self, data):
        return self._reply(data, "computer_actions")

ns = {}
exec(payload["prelude"], ns)
ns["computer"] = ns["Computer"](_Bridge())
error = None
try:
    exec(payload["script"], ns)
except Exception as caught:
    error = f"{type(caught).__name__}: {caught}"
print(json.dumps({"calls": calls, "out": ns.get("out"), "error": error}))
"#;

const V2_JS_DRIVER: &str = r#"
const fs = require('fs');
const payload = JSON.parse(fs.readFileSync(0, 'utf8'));
const calls = [];
const WINDOW = { id: "101", app: "Code", title: "main.ts", pid: 42, bounds: { x: 0, y: 0, width: 800, height: 600 }, focused: true };
const kernelGlobal = {
  tool: {
    computer: async (args) => {
      const wire = JSON.parse(JSON.stringify(args));
      calls.push(wire);
      if (wire.chain && wire.chain.length === 1 && wire.chain[0].method === "window") {
        return { text: "", details: { value: WINDOW } };
      }
      return { text: "", details: { value: null } };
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

const V2_PYTHON_DRIVER: &str = r#"
import json, sys
payload = json.load(sys.stdin)
calls = []
WINDOW = {"id": "101", "app": "Code", "title": "main.ts", "pid": 42, "bounds": {"x": 0, "y": 0, "width": 800, "height": 600}, "focused": True}

class _Tool:
    def computer(self, **args):
        calls.append(args)
        chain = args.get("chain") or []
        if len(chain) == 1 and chain[0]["method"] == "window":
            return {"text": "", "details": {"value": WINDOW}, "images": [], "hasError": False}
        return {"text": "", "details": {"value": None}, "images": [], "hasError": False}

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

fn run_js_driver(driver: &str, prelude: &str, script: &str, responder: Option<&str>) -> Value {
    let input = json!({
        "prelude": prelude,
        "script": script,
        "responder": responder,
    });
    let cmd = js_command();
    let mut child = Command::new(&cmd)
        .arg("-e")
        .arg(driver)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|_| panic!("Failed to spawn {cmd}"));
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

fn run_python_driver(driver: &str, prelude: &str, script: &str, responder: Option<&str>) -> Value {
    let input = json!({
        "prelude": prelude,
        "script": script,
        "responder": responder,
    });
    let cmd = if cfg!(windows) { "python" } else { "python3" };
    let mut child = Command::new(cmd)
        .arg("-B")
        .arg("-c")
        .arg(driver)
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
    let res = run_js_driver(
        V3_JS_DRIVER,
        ComputerV3PreludeAssets::javascript(),
        r#"
        const result = await computer.window("101").type("`literal`");
        return { result, hasRun: "run" in computer };
        "#,
        Some("return { value: null, toolCallId: 'k', auditIds: ['42'] };"),
    );
    assert!(res["error"].is_null(), "v3 prelude error: {}", res["error"]);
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
    assert_eq!(res["out"]["result"]["auditIds"], json!(["42"]));
    assert_eq!(res["out"]["hasRun"], json!(false));
}

#[test]
fn js_batch_passes_its_target_and_ordered_actions_in_one_bridge_request() {
    let res = run_js_driver(
        V3_JS_DRIVER,
        ComputerV3PreludeAssets::javascript(),
        r#"
        const actions = [{ action: "type", text: "hi" }, { action: "screenshot" }];
        return await computer.window("101").batch(actions);
        "#,
        None,
    );
    assert!(res["error"].is_null(), "v3 prelude error: {}", res["error"]);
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
    let res = run_js_driver(
        V3_JS_DRIVER,
        ComputerV3PreludeAssets::javascript(),
        r#"computer.window("");"#,
        None,
    );
    let error = res["error"].as_str().expect("window error");
    assert!(error.contains("TypeError"), "{error}");
    assert!(error.contains("Expected window ID"), "{error}");
    assert!(res["calls"].as_array().expect("calls").is_empty());
}

#[test]
fn js_observe_batch_capabilities_displays_and_ax_helpers_match_v3_wire_shape() {
    let res = run_js_driver(
        V3_JS_DRIVER,
        ComputerV3PreludeAssets::javascript(),
        r#"
        await computer.observe();
        await computer.window("101").observe();
        await computer.capabilities();
        await computer.displays();
        await computer.ax.node("e1");
        await computer.ax.children("e1");
        await computer.ax.drill("e1");
        await computer.batch([{ action: "type", text: "hi" }]);
        return null;
        "#,
        None,
    );
    assert!(res["error"].is_null(), "v3 prelude error: {}", res["error"]);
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
                "args": { "action": "call", "chain": [{ "method": "capabilities", "args": [] }] },
            },
            {
                "tool": "computer",
                "args": { "action": "call", "chain": [{ "method": "displays", "args": [] }] },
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
        "value": null,
        "toolCallId": "k",
        "auditIds": ["42"],
    })
    .to_string();
    let res = run_python_driver(
        V3_PYTHON_DRIVER,
        ComputerV3PreludeAssets::python(),
        r#"out = {"result": computer.window("101").type("`literal`"), "has_run": hasattr(computer, "run")}"#,
        Some(responder.as_str()),
    );
    assert!(res["error"].is_null(), "v3 prelude error: {}", res["error"]);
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
    assert_eq!(res["out"]["result"]["auditIds"], json!(["42"]));
    assert_eq!(res["out"]["has_run"], json!(false));
}

#[test]
fn py_batch_passes_its_target_and_ordered_actions_in_one_bridge_request() {
    let res = run_python_driver(
        V3_PYTHON_DRIVER,
        ComputerV3PreludeAssets::python(),
        r#"out = computer.window("101").batch([{"action": "type", "text": "hi"}, {"action": "screenshot"}])"#,
        None,
    );
    assert!(res["error"].is_null(), "v3 prelude error: {}", res["error"]);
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
    let res = run_python_driver(
        V3_PYTHON_DRIVER,
        ComputerV3PreludeAssets::python(),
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
fn py_observe_batch_capabilities_displays_and_ax_helpers_match_v3_wire_shape() {
    let res = run_python_driver(
        V3_PYTHON_DRIVER,
        ComputerV3PreludeAssets::python(),
        r#"
computer.observe()
computer.window("101").observe()
computer.capabilities()
computer.displays()
computer.ax.node("e1")
computer.ax.children("e1")
computer.ax.drill("e1")
computer.batch([{"action": "type", "text": "hi"}])
"#,
        None,
    );
    assert!(res["error"].is_null(), "v3 prelude error: {}", res["error"]);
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
                "args": { "action": "call", "chain": [{ "method": "capabilities" }] },
            },
            {
                "tool": "computer",
                "args": { "action": "call", "chain": [{ "method": "displays" }] },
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
fn v2_js_and_python_window_id_still_resolve_snapshot_handles() {
    let js = run_js_driver(
        V2_JS_DRIVER,
        ComputerPreludeAssets::javascript(),
        r#"
        const win = await computer.window("101");
        await win.click(10, 20, { button: "right" });
        return {
          id: win.id,
          app: win.app,
          title: win.title,
          hasRaise: typeof win.raise === "function",
          hasFind: typeof win.find === "function",
          hasAx: typeof win.ax === "function",
          hasRef: typeof win.ref === "function",
        };
        "#,
        None,
    );
    assert!(js["error"].is_null(), "v2 js error: {}", js["error"]);
    assert_eq!(
        js["out"],
        json!({
            "id": "101",
            "app": "Code",
            "title": "main.ts",
            "hasRaise": true,
            "hasFind": true,
            "hasAx": true,
            "hasRef": true,
        })
    );
    assert_eq!(
        js["calls"][1],
        json!({
            "action": "call",
            "chain": [
                { "method": "window", "args": ["101"] },
                { "method": "click", "args": [10, 20, { "button": "right" }] },
            ],
        })
    );

    let py = run_python_driver(
        V2_PYTHON_DRIVER,
        ComputerPreludeAssets::python(),
        r#"
win = computer.window("101")
win.click(10, 20, button="right")
out = {
    "id": win.id,
    "app": win.app,
    "title": win.title,
    "has_raise": callable(getattr(win, "raise_", None)),
    "has_find": callable(getattr(win, "find", None)),
    "has_ax": callable(getattr(win, "ax", None)),
    "has_ref": callable(getattr(win, "ref", None)),
}
"#,
        None,
    );
    assert!(py["error"].is_null(), "v2 py error: {}", py["error"]);
    assert_eq!(
        py["out"],
        json!({
            "id": "101",
            "app": "Code",
            "title": "main.ts",
            "has_raise": true,
            "has_find": true,
            "has_ax": true,
            "has_ref": true,
        })
    );
}

#[test]
fn js_stopped_receipts_reject_both_bridge_paths_and_forward_the_next_refusal() {
    let responder = r#"
        globalThis.__stopCalls = (globalThis.__stopCalls ?? 0) + 1;
        if (globalThis.__stopCalls === 2) {
            const refusal = new Error('observe first');
            refusal.code = 'ControlRequired';
            refusal.reason = 'needs_observe';
            throw refusal;
        }
        if (globalThis.__stopCalls === 1) {
            return {
                stop: { step: 2, effect: 'refused' },
                report: { effect: 'refused', observation: { untrustedText: true } },
                observation: { generation: 7 },
                toolCallId: 'stop-call',
                reports: [{ effect: 'unverifiable' }, { effect: 'refused' }],
                auditIds: ['a', 'b'],
            };
        }
        return { stop: { step: 1, effect: 'partial' } };
    "#;
    let res = run_js_driver(
        V3_JS_DRIVER,
        ComputerV3PreludeAssets::javascript(),
        r#"
        const capture = async promise => {
            try {
                await promise;
                return { ok: true };
            } catch (err) {
                return {
                    ok: false,
                    name: err.name,
                    message: err.message,
                    code: err.code ?? null,
                    reason: err.reason ?? null,
                    stop: err.stop ?? null,
                    step: err.step ?? null,
                    report: err.report ?? null,
                    observation: err.observation ?? null,
                    toolCallId: err.toolCallId ?? null,
                    reports: err.reports ?? null,
                    auditIds: err.auditIds ?? null,
                };
            }
        };
        const action = { action: 'type', text: 'hi' };
        return {
            batch: await capture(computer.batch([action, action, action, action])),
            type: await capture(computer.type('third')),
            click: await capture(computer.window('101').click(1, 2)),
        };
        "#,
        Some(responder),
    );
    assert!(res["error"].is_null(), "v3 prelude error: {}", res["error"]);
    assert_eq!(
        res["out"],
        json!({
            "batch": {
                "ok": false,
                "name": "ComputerCellStopped",
                "message": "Computer cell stopped",
                "code": "COMPUTER_CELL_STOPPED",
                "reason": null,
                "stop": { "step": 2, "effect": "refused" },
                "step": 2,
                "report": { "effect": "refused", "observation": { "untrustedText": true } },
                "observation": { "generation": 7 },
                "toolCallId": "stop-call",
                "reports": [{ "effect": "unverifiable" }, { "effect": "refused" }],
                "auditIds": ["a", "b"],
            },
            "type": {
                "ok": false,
                "name": "Error",
                "message": "observe first",
                "code": "ControlRequired",
                "reason": "needs_observe",
                "stop": null,
                "step": null,
                "report": null,
                "observation": null,
                "toolCallId": null,
                "reports": null,
                "auditIds": null,
            },
            "click": {
                "ok": false,
                "name": "ComputerCellStopped",
                "message": "Computer cell stopped",
                "code": "COMPUTER_CELL_STOPPED",
                "reason": null,
                "stop": { "step": 1, "effect": "partial" },
                "step": 1,
                "report": null,
                "observation": null,
                "toolCallId": null,
                "reports": null,
                "auditIds": null,
            },
        })
    );
    let calls = res["calls"].as_array().expect("calls");
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0]["tool"], "computer_actions");
    assert_eq!(
        calls[0]["args"]["actions"]
            .as_array()
            .expect("actions")
            .len(),
        4
    );
    assert_eq!(calls[1]["tool"], "computer");
    assert_eq!(calls[1]["args"]["chain"][0]["method"], "type");
    assert_eq!(calls[2]["tool"], "computer");
    assert_eq!(calls[2]["args"]["chain"][1]["method"], "click");
}

#[test]
fn js_stopped_bridge_exposes_only_a_safe_generation() {
    let responder = r#"
        return {
            stop: { step: 1, effect: 'partial' },
            observation: { generation: 7, selectedText: 'private selection' },
        };
    "#;
    let res = run_js_driver(
        V3_JS_DRIVER,
        ComputerV3PreludeAssets::javascript(),
        r#"
        const observation = async promise => {
            try {
                await promise;
                return null;
            } catch (err) {
                return err.observation;
            }
        };
        return {
            type: await observation(computer.type('text')),
            batch: await observation(computer.batch([{ action: 'screenshot' }])),
        };
        "#,
        Some(responder),
    );
    assert!(res["error"].is_null(), "v3 prelude error: {}", res["error"]);
    assert_eq!(
        res["out"],
        json!({
            "type": { "generation": 7 },
            "batch": { "generation": 7 },
        })
    );
}

#[test]
fn py_bridge_exposes_stop_and_forwards_the_next_call() {
    let res = run_python_driver(
        V3_PYTHON_DRIVER,
        ComputerV3PreludeAssets::python(),
        r#"
stopped = {
    "stop": {"step": 2, "effect": "refused"},
    "report": {"effect": "refused", "observation": {"untrustedText": True}},
    "observation": {"generation": 7},
    "auditIds": ["a", "b"],
}
calls = []

class ControlRequired(Exception):
    reason = "needs_observe"

class Bridge:
    def computer_actions(self, data):
        calls.append(len(data["actions"]))
        return stopped

    def computer(self, data):
        method = data["chain"][-1]["method"]
        calls.append(method)
        if method == "type":
            raise ControlRequired()
        if method == "observe":
            return {"stop": None, "value": stopped["observation"]}
        return {"stop": {"step": 1, "effect": "partial"}}

def fields(error):
    return {
        "code": error.code,
        "stop": error.stop,
        "step": error.step,
        "report": error.report,
        "observation": error.observation,
        "toolCallId": error.toolCallId,
        "reports": error.reports,
        "auditIds": error.auditIds,
    }

bridge = Computer(Bridge())
batch_error = None
try:
    bridge.batch([{"action": "type", "text": "hi"}] * 4)
except ComputerCellStopped as error:
    batch_error = fields(error)
type_reason = None
try:
    bridge.type("third")
except ControlRequired as error:
    type_reason = error.reason
observe_value = bridge.observe()["value"]
click_error = None
try:
    bridge.window("101").click(1, 2)
except ComputerCellStopped as error:
    click_error = fields(error)
calls_before_generations = list(calls)
generations = []
for generation, expected in [(7, {"generation": 7}), (True, None), (-1, None), (2**53, None)]:
    stopped["observation"] = {"generation": generation, "selectedText": "private selection"}
    try:
        bridge.batch([{"action": "screenshot"}])
    except ComputerCellStopped as error:
        generations.append([str(generation), error.observation, expected])
out = {
    "batch": batch_error,
    "type_reason": type_reason,
    "observe_value": observe_value,
    "click": click_error,
    "calls": calls_before_generations,
    "generations": generations,
}
"#,
        None,
    );
    assert!(res["error"].is_null(), "v3 prelude error: {}", res["error"]);
    assert_eq!(
        res["out"],
        json!({
            "batch": {
                "code": "COMPUTER_CELL_STOPPED",
                "stop": { "step": 2, "effect": "refused" },
                "step": 2,
                "report": { "effect": "refused", "observation": { "untrustedText": true } },
                "observation": { "generation": 7 },
                "toolCallId": null,
                "reports": null,
                "auditIds": ["a", "b"],
            },
            "type_reason": "needs_observe",
            "observe_value": { "generation": 7 },
            "click": {
                "code": "COMPUTER_CELL_STOPPED",
                "stop": { "step": 1, "effect": "partial" },
                "step": 1,
                "report": null,
                "observation": null,
                "toolCallId": null,
                "reports": null,
                "auditIds": null,
            },
            "calls": [4, "type", "observe", "click"],
            "generations": [
                ["7", { "generation": 7 }, { "generation": 7 }],
                ["True", null, null],
                ["-1", null, null],
                ["9007199254740992", null, null],
            ],
        })
    );
}

#[test]
fn py_bare_stopping_reports_stop_and_ordinary_reports_pass_through() {
    let res = run_python_driver(
        V3_PYTHON_DRIVER,
        ComputerV3PreludeAssets::python(),
        r#"
class ReportBridge:
    def __init__(self, receipt):
        self.receipt = receipt

    def computer_actions(self, data):
        return self.receipt

    def computer(self, data):
        return self.receipt

def capture(effect, delivery):
    report = {
        "effect": effect,
        "disposition": {"delivery": delivery, "retry": "unsafe"},
        "observation": {"untrustedText": True},
    }
    base = {
        "report": report,
        "observation": {"generation": 7, "selectedText": "private selection"},
        "toolCallId": "report-only",
        "auditIds": ["a", "b"],
    }
    cases = [
        (base, 1),
        ({**base, "stop": None, "reports": [{"effect": "unverifiable"}, report]}, 2),
    ]
    results = []
    for receipt, expected_step in cases:
        for method in ("call", "batch"):
            bridge = Computer(ReportBridge(receipt))
            try:
                if method == "call":
                    bridge.type("next")
                else:
                    bridge.batch([{"action": "type", "text": "next"}])
            except ComputerCellStopped as error:
                results.append({
                    "effect": effect,
                    "delivery": delivery,
                    "method": method,
                    "expected_step": expected_step,
                    "step": error.step,
                    "stop": error.stop,
                    "report": error.report,
                    "observation": error.observation,
                    "toolCallId": error.toolCallId,
                    "auditIds": error.auditIds,
                })
            else:
                results.append({"effect": effect, "delivery": delivery, "method": method, "returned": True})
    return results

out = []
for effect, delivery in [
    ("partial", "delivered_unverified"),
    ("suspected_noop", "delivered_unverified"),
    ("refused", "not_delivered"),
    ("unverifiable", "delivery_uncertain"),
]:
    out.extend(capture(effect, delivery))

ordinary = {
    "stop": None,
    "report": {
        "effect": "unverifiable",
        "disposition": {"delivery": "delivered_unverified", "retry": "unsafe"},
    },
    "observation": {"generation": 7},
}
out = {
    "results": out,
    "ordinary_type": Computer(ReportBridge(ordinary)).type("ok"),
    "ordinary_batch": Computer(ReportBridge(ordinary)).batch([{"action": "screenshot"}]),
}
"#,
        None,
    );
    assert!(res["error"].is_null(), "v3 prelude error: {}", res["error"]);
    let results = res["out"]["results"].as_array().expect("results");
    assert_eq!(results.len(), 16);
    let cases = [
        ("partial", "delivered_unverified"),
        ("suspected_noop", "delivered_unverified"),
        ("refused", "not_delivered"),
        ("unverifiable", "delivery_uncertain"),
    ];
    for (index, (effect, delivery)) in cases.iter().enumerate() {
        for offset in 0..4 {
            let entry = &results[index * 4 + offset];
            let expected_step = if offset < 2 { 1 } else { 2 };
            let method = if offset % 2 == 0 { "call" } else { "batch" };
            assert_eq!(entry["effect"], *effect);
            assert_eq!(entry["delivery"], *delivery);
            assert_eq!(entry["method"], method);
            assert_eq!(entry["expected_step"], json!(expected_step));
            assert_eq!(entry["step"], json!(expected_step));
            assert_eq!(
                entry["stop"],
                json!({ "step": expected_step, "effect": *effect })
            );
            assert_eq!(entry["report"]["effect"], *effect);
            assert_eq!(entry["observation"], json!({ "generation": 7 }));
            assert_eq!(entry["toolCallId"], "report-only");
            assert_eq!(entry["auditIds"], json!(["a", "b"]));
        }
    }
    let ordinary = json!({
        "stop": null,
        "report": {
            "effect": "unverifiable",
            "disposition": { "delivery": "delivered_unverified", "retry": "unsafe" },
        },
        "observation": { "generation": 7 },
    });
    assert_eq!(res["out"]["ordinary_type"], ordinary);
    assert_eq!(res["out"]["ordinary_batch"], ordinary);
}
