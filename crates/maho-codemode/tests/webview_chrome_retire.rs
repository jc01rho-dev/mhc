//! senpi#9446: retiring Bun's Chrome on Windows lists the process tree through the PowerShell below
//! SystemRoot, ends it with taskkill.exe by full path and checks removal through tasklist.exe. When
//! Windows cannot be asked, Chrome is closed without a check and the reason goes to the session log
//! instead of replacing a view's own launch error.

#![cfg(unix)]

use std::path::Path;
use std::time::Duration;

#[cfg(unix)]
const DRIVER: &str = r#"
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { pathToFileURL } from "node:url";

const asset = await import(pathToFileURL(process.env.MHC_WEBVIEW_HOST_ASSET).href);
const root = mkdtempSync(join(tmpdir(), "mhc-webview-9446-"));
const agentDir = join(root, "agent");
const rowsFile = join(root, "rows");
const readinessLog = join(root, "readiness.log");
const powershell = join(root, "System32", "WindowsPowerShell", "v1.0", "powershell.exe");
const tasklist = join(root, "System32", "tasklist.exe");
const taskkill = join(root, "System32", "taskkill.exe");
const CHROME_PID = 2 ** 31 - 2;
const CHROME_ROWS = `${process.pid} 1 100 0 bun.exe\t\n${CHROME_PID} ${process.pid} 200 1 chrome.exe\t--remote-debugging-pipe`;
// A live process on this host: the kill plan keeps pids `alive()` still reports, so this one is ended by taskkill.
const child = Bun.spawn(["sleep", "300"], { stdio: ["ignore", "ignore", "ignore"] });

function script(file, body) {
	mkdirSync(dirname(file), { recursive: true });
	writeFileSync(file, `#!/bin/sh\n${body}\n`);
	chmodSync(file, 0o755);
}
function resetLog() {
	rmSync(join(agentDir, "logs"), { recursive: true, force: true });
	rmSync(readinessLog, { force: true });
}
function sessionLog() {
	const file = join(agentDir, "logs", "session.log");
	return existsSync(file) ? readFileSync(file, "utf8") : null;
}
function viewClass() {
	const closed = [];
	class NoView {
		url = "about:blank";
		title = "";
		loading = false;
		constructor() {
			throw new Error("no view is opened");
		}
		navigate() {
			return Promise.resolve();
		}
		close() {}
	}
	const webViewClass = Object.assign(NoView, { closeAll: () => closed.push(1) });
	return { webViewClass, closed };
}
function createView(port) {
	return new Promise((resolve) => {
		port.once("message", resolve);
		port.postMessage({ kind: "create", id: 1, viewId: "a", options: { backend: "chrome" }, captureConsole: false });
	});
}

const platform = Object.getOwnPropertyDescriptor(process, "platform");
Object.defineProperty(process, "platform", { configurable: true, value: "win32" });
process.env.SystemRoot = root;
delete process.env.SYSTEMROOT;
delete process.env.windir;
process.env.MAHO_CODING_AGENT_DIR = agentDir;

try {
	// A process list that fails closes Chrome and logs the reason.
	resetLog();
	script(powershell, "echo 'access denied' >&2; exit 5");
	script(tasklist, "exit 0");
	script(taskkill, "exit 0");
	const failedListing = viewClass();
	await asset.retireBunChrome(failedListing.webViewClass);
	const powershellFails = { closed: failedListing.closed, log: sessionLog() };

	// A final check that fails or prints nothing does not count the tree as gone.
	writeFileSync(rowsFile, `${CHROME_ROWS}\n`);
	script(powershell, `cat '${rowsFile}'`);
	script(tasklist, "exit 1");
	resetLog();
	const tasklistFailed = viewClass();
	await asset.retireBunChrome(tasklistFailed.webViewClass);
	const tasklistFails = { closed: tasklistFailed.closed, log: sessionLog() };

	script(tasklist, "exit 0");
	resetLog();
	const tasklistEmptyView = viewClass();
	await asset.retireBunChrome(tasklistEmptyView.webViewClass);
	const tasklistEmpty = { closed: tasklistEmptyView.closed, log: sessionLog() };

	// A view that fails to launch keeps its own error when retiring its Chrome fails too.
	script(powershell, "echo 'access denied' >&2; exit 5");
	script(tasklist, "exit 0");
	resetLog();
	const launch = viewClass();
	const service = new asset.WebViewService(launch.webViewClass);
	const owner = {};
	const { clientId, port } = service.connect(owner);
	const reply = await createView(port);
	const launchError = { closed: launch.closed, reply, log: sessionLog() };
	await service.release(clientId, owner);
	port.close();

	// A list without the Chrome tree retires quietly.
	script(powershell, `cat '${rowsFile}'`);
	script(tasklist, `echo '"bun.exe","${process.pid}","Console","1","1 K"'`);
	resetLog();
	const noTree = viewClass();
	await asset.retireBunChrome(noTree.webViewClass);
	const withoutTree = { closed: noTree.closed, log: sessionLog() };

	// A Chrome still alive is ended: taskkill /F gets its pid, the list shows it gone, nothing is logged.
	const liveRows = `${process.pid} 1 100 0 bun.exe\t\n${child.pid} ${process.pid} 200 1 chrome.exe\t--remote-debugging-pipe\n`;
	const killArgs = join(root, "taskkill-args");
	writeFileSync(rowsFile, `${liveRows}\n`);
	script(powershell, `cat '${rowsFile}'`);
	script(taskkill, `printf '%s\\n' "$@" > '${killArgs}'`);
	script(tasklist, `echo '"bun.exe","${process.pid}","Console","1","1 K"'`);
	resetLog();
	const liveTree = viewClass();
	await asset.retireBunChrome(liveTree.webViewClass);
	const liveKill = {
		closed: liveTree.closed,
		args: existsSync(killArgs) ? readFileSync(killArgs, "utf8").split("\n") : null,
		log: sessionLog(),
	};

	// A tree that adopted a protected image is not killed and the refusal goes to the readiness log.
	const protectedRows = `${process.pid} 1 100 0 bun.exe\t\n70 ${process.pid} 200 1 chrome.exe\t--remote-debugging-pipe\n71 70 300 0 csrss.exe\t\n`;
	const parsed = asset.parseWindowsProcessRows(protectedRows);
	const plan = asset.bunChromeKillPlan(parsed, process.pid);
	writeFileSync(rowsFile, `${protectedRows}\n`);
	script(powershell, `cat '${rowsFile}'`);
	process.env.SENPI_WEBVIEW_READINESS_LOG = readinessLog;
	resetLog();
	const protectedTree = viewClass();
	await asset.retireBunChrome(protectedTree.webViewClass);
	const protectedPlan = {
		plan,
		closed: protectedTree.closed,
		log: sessionLog(),
		readiness: existsSync(readinessLog) ? readFileSync(readinessLog, "utf8") : null,
	};
	delete process.env.SENPI_WEBVIEW_READINESS_LOG;

	console.log(
		JSON.stringify({
			powershellFails,
			tasklistFails,
			tasklistEmpty,
			launchError,
			withoutTree,
			liveKill,
			protectedPlan,
		}),
	);
} finally {
	child.kill();
	if (platform) Object.defineProperty(process, "platform", platform);
	rmSync(root, { recursive: true, force: true });
}
"#;

#[cfg(unix)]
#[tokio::test]
async fn retiring_chrome_on_windows_reports_a_failed_check_without_hiding_a_launch_error() {
    let directory = tempfile::tempdir().expect("tempdir");
    let driver = directory.path().join("driver.mjs");
    std::fs::write(&driver, DRIVER).expect("driver");
    let asset = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/kernels/js/webview-host.js");
    let output = tokio::time::timeout(
        Duration::from_secs(60),
        tokio::process::Command::new("bun")
            .arg(&driver)
            .env("MHC_WEBVIEW_HOST_ASSET", &asset)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("bounded bun run")
    .expect("bun runs the driver");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("driver answers json");

    let log = |case: &str| value[case]["log"].as_str().expect("session log").to_owned();
    assert_eq!(value["powershellFails"]["closed"], serde_json::json!([1]));
    assert!(log("powershellFails").contains("\"event\":\"webview_chrome_retire_failed\""));
    assert!(log("powershellFails").contains("powershell.exe exited with code 5: access denied"));
    assert!(log("tasklistFails").contains("tasklist.exe exited with code 1"));
    assert!(log("tasklistEmpty").contains("tasklist.exe listed no process"));

    let launch = &value["launchError"];
    assert_eq!(launch["closed"], serde_json::json!([1]));
    assert_eq!(launch["reply"]["ok"], false);
    assert_eq!(launch["reply"]["error"]["message"], "no view is opened");
    assert!(!launch["reply"].to_string().contains("powershell"));
    assert!(log("launchError").contains("powershell.exe exited with code 5: access denied"));

    assert_eq!(value["withoutTree"]["closed"], serde_json::json!([1]));
    assert!(value["withoutTree"]["log"].is_null());
    for failed in ["powershellFails", "tasklistFails", "tasklistEmpty"] {
        assert_eq!(value[failed]["closed"], serde_json::json!([1]), "{failed}");
    }
    let live = &value["liveKill"];
    assert_eq!(live["closed"], serde_json::json!([1]));
    let args = live["args"].as_array().expect("taskkill args");
    assert_eq!(args[0], "/F");
    assert!(
        args.iter()
            .any(|arg| arg.as_str().is_some_and(|pid| pid.parse::<u32>().is_ok())),
        "{args:?}"
    );
    assert!(live["log"].is_null(), "{live}");

    let plan = &value["protectedPlan"];
    assert_eq!(
        plan["plan"],
        serde_json::json!({
            "kill": [],
            "skipped": [{"pid": 71, "name": "csrss.exe", "reason": "protected_image"}]
        })
    );
    assert!(plan["log"].is_null());
    assert!(
        plan["readiness"]
            .as_str()
            .expect("readiness log")
            .contains("chrome-retire skipped csrss.exe (71): protected_image")
    );
}
