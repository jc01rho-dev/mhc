//! Regression coverage for the debugging skill DAP REPL's `launch` grammar (omo commit 6af94fd05c):
//! `launch <adapter> [adapter-args... --] <program> [args...]`.
//!
//! A temporary fixture adapter records the argv it was spawned with and the DAP launch request it
//! receives, then completes the handshake with a stopped event so the probe exits immediately.

use crate::support::{find_bun, skills_root};

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::Value;
use tempfile::tempdir;

const ADAPTER_JS: &str = r#"
import { writeFileSync } from "node:fs";

let nextSeq = 1;
let buffer = Buffer.alloc(0);

function send(message) {
  const body = Buffer.from(JSON.stringify({ seq: nextSeq++, ...message }));
  process.stdout.write(Buffer.concat([Buffer.from(`Content-Length: ${body.length}\r\n\r\n`), body]));
}
function respond(req, body = {}) {
  send({ type: "response", request_seq: req.seq, success: true, command: req.command, body });
}
function event(name, body = {}) {
  send({ type: "event", event: name, body });
}

function handle(message) {
  if (message.type !== "request") return;
  if (message.command === "initialize") {
    respond(message, { supportsConfigurationDoneRequest: true });
    event("initialized");
  } else if (message.command === "launch") {
    writeFileSync(
      process.env.DAP_RECORD,
      JSON.stringify({ argv: process.argv.slice(2), launch: message.arguments }),
    );
    respond(message);
  } else if (message.command === "configurationDone") {
    respond(message);
    event("stopped", { reason: "entry", threadId: 1 });
  } else {
    respond(message);
  }
}

process.stdin.on("data", (chunk) => {
  buffer = Buffer.concat([buffer, chunk]);
  while (true) {
    const separator = buffer.indexOf("\r\n\r\n");
    if (separator < 0) break;
    const header = buffer.subarray(0, separator).toString("ascii");
    const match = /Content-Length:\s*(\d+)/i.exec(header);
    if (!match) {
      buffer = buffer.subarray(separator + 4);
      continue;
    }
    const length = Number(match[1]);
    const start = separator + 4;
    if (buffer.length < start + length) break;
    const message = JSON.parse(buffer.subarray(start, start + length).toString("utf8"));
    buffer = buffer.subarray(start + length);
    handle(message);
  }
});
"#;

fn run_dap(bun: &Path, dir: &Path, command_line: &str, record: &Path) -> Output {
    let dap_script = skills_root().join("debugging/references/scripts/dap.mjs");
    let mut child = Command::new(bun)
        .arg(&dap_script)
        .current_dir(dir)
        .env("DAP_RECORD", record)
        .env("DAP_TIMEOUT_MS", "5000")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn dap.mjs");
    {
        let stdin = child.stdin.as_mut().expect("dap stdin");
        writeln!(stdin, "{command_line}").expect("write launch line");
        writeln!(stdin, "quit").expect("write quit line");
        stdin.flush().expect("flush dap stdin");
    }
    child.wait_with_output().expect("wait for dap.mjs")
}

fn wait_for_record(record: &Path) -> Value {
    let raw = fs::read_to_string(record).expect("read adapter record");
    serde_json::from_str(&raw).expect("parse adapter record")
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "dap probe exited {:?}:\n{}{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("READY: launch"),
        "expected READY line, stdout:\n{stdout}"
    );
}

#[test]
fn dap_launch_passes_adapter_args_before_the_separator_and_program_after_it() {
    let Some(bun) = find_bun() else {
        return;
    };
    let dir = tempdir().expect("create tempdir");
    let adapter = dir.path().join("fixture-adapter.mjs");
    fs::write(&adapter, ADAPTER_JS).expect("write fixture adapter");
    let record = dir.path().join("record.json");

    let output = run_dap(
        &bun,
        dir.path(),
        &format!(
            "launch {} --debug-port 5678 -- /tmp/program.py first second",
            adapter.display()
        ),
        &record,
    );
    assert_success(&output);

    let seen = wait_for_record(&record);
    assert_eq!(seen["argv"], serde_json::json!(["--debug-port", "5678"]));
    assert_eq!(seen["launch"]["program"], "/tmp/program.py");
    assert_eq!(
        seen["launch"]["args"],
        serde_json::json!(["first", "second"])
    );
}

#[test]
fn dap_launch_without_separator_treats_the_first_argument_as_the_program() {
    let Some(bun) = find_bun() else {
        return;
    };
    let dir = tempdir().expect("create tempdir");
    let adapter = dir.path().join("fixture-adapter.mjs");
    fs::write(&adapter, ADAPTER_JS).expect("write fixture adapter");
    let record = dir.path().join("record.json");

    let output = run_dap(
        &bun,
        dir.path(),
        &format!("launch {} /tmp/second.py arg", adapter.display()),
        &record,
    );
    assert_success(&output);

    let seen = wait_for_record(&record);
    assert_eq!(seen["argv"], serde_json::json!([]));
    assert_eq!(seen["launch"]["program"], "/tmp/second.py");
    assert_eq!(seen["launch"]["args"], serde_json::json!(["arg"]));
}

#[cfg(unix)]
#[test]
fn dap_launch_forwards_adapter_args_to_a_non_script_adapter() {
    use std::os::unix::fs::PermissionsExt;

    let Some(bun) = find_bun() else {
        return;
    };
    let dir = tempdir().expect("create tempdir");
    let adapter = dir.path().join("fixture-adapter.mjs");
    fs::write(&adapter, ADAPTER_JS).expect("write fixture adapter");
    let wrapper = dir.path().join("adapter-wrapper");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nexec \"{}\" \"{}\" \"$@\"\n",
            bun.display(),
            adapter.display()
        ),
    )
    .expect("write wrapper adapter");
    let mut perms = fs::metadata(&wrapper).expect("stat wrapper").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&wrapper, perms).expect("chmod wrapper");
    let record = dir.path().join("record.json");

    let output = run_dap(
        &bun,
        dir.path(),
        &format!(
            "launch {} -x 1 -- /tmp/program.ts --flag",
            wrapper.display()
        ),
        &record,
    );
    assert_success(&output);

    let seen = wait_for_record(&record);
    assert_eq!(seen["argv"], serde_json::json!(["-x", "1"]));
    assert_eq!(seen["launch"]["program"], "/tmp/program.ts");
    assert_eq!(seen["launch"]["args"], serde_json::json!(["--flag"]));
}
