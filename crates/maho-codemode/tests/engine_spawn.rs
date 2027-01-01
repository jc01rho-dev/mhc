//! senpi#2881: a stop's process-table reads are engine spawns, never the cell's children.
#[cfg(unix)]
#[tokio::test]
async fn a_stops_process_table_reads_are_not_tracked_as_the_cells_children() {
    let assets = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets")
        .join("kernels")
        .join("js");
    let root = std::env::temp_dir().join(format!(
        "mhc-engine-spawn-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let script = root.join("driver.mjs");
    std::fs::write(&script, DRIVER).unwrap();
    let output = tokio::process::Command::new("bun")
        .arg(&script)
        .arg(&assets)
        .output()
        .await
        .expect("bun driver");
    let _ = std::fs::remove_dir_all(&root);
    assert!(
        output.status.success(),
        "driver failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("driver report json");
    assert_eq!(report["engineDepth"], true, "{report}");
    assert_eq!(report["activeChecks"], 0, "{report}");
    assert_eq!(report["tracked"], serde_json::json!([]), "{report}");
    assert_eq!(report["grandchildGone"], true, "{report}");
}

#[tokio::test]
async fn windows_tree_kill_runs_its_tools_as_engine_spawns() {
    let assets = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets")
        .join("kernels")
        .join("js");
    let root = std::env::temp_dir().join(format!(
        "mhc-engine-spawn-windows-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let script = root.join("driver.mjs");
    std::fs::write(&script, WINDOWS_DRIVER).unwrap();
    let output = tokio::process::Command::new("bun")
        .arg(&script)
        .arg(&assets)
        .output()
        .await
        .expect("bun driver");
    let _ = std::fs::remove_dir_all(&root);
    assert!(
        output.status.success(),
        "driver failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("driver report json");
    assert_eq!(report["depthBefore"], false, "{report}");
    assert_eq!(report["depthAfter"], false, "{report}");
    let calls = report["calls"].as_array().expect("tool calls");
    assert_eq!(calls.len(), 2, "{report}");
    assert!(calls.iter().all(|call| call["engine"] == true), "{report}");
}

const WINDOWS_DRIVER: &str = r#"
import { pathToFileURL } from "node:url";
import { join } from "node:path";

const jsDir = process.argv[2];
const { killWindowsTree } = await import(pathToFileURL(join(jsDir, "windows-tree-kill.js")).href);
const { spawnAsEngine, isEngineSpawn } = await import(pathToFileURL(join(jsDir, "engine-spawn.js")).href);

const calls = [];
const run = (file, _args, _options, done) => {
	calls.push({ tool: file, engine: isEngineSpawn() });
	done(null, file.toLowerCase().includes("powershell") ? "7000 99 600 child.exe\r\n" : "", "");
};
let depthBefore = false;
spawnAsEngine(() => {
	depthBefore = isEngineSpawn();
});
await killWindowsTree(7000, { run, report: () => {}, selfPid: 99 });
console.log(JSON.stringify({ depthBefore, depthAfter: isEngineSpawn(), calls }));
"#;

#[cfg(unix)]
const DRIVER: &str = r#"
import { pathToFileURL } from "node:url";
import { join } from "node:path";

const jsDir = process.argv[2];
const { terminateProcessTrees } = await import(pathToFileURL(join(jsDir, "process-tree.js")).href);
const { installShellCapture } = await import(pathToFileURL(join(jsDir, "worker-shell-capture.js")).href);
const { spawnAsEngine, isEngineSpawn } = await import(pathToFileURL(join(jsDir, "engine-spawn.js")).href);

const shell = Bun.spawn(["sh", "-c", "sleep 300 & echo $!; wait"], { stdout: "pipe", stderr: "ignore" });
const reader = shell.stdout.getReader();
let line = "";
while (!line.includes("\n")) {
	const { value, done } = await reader.read();
	if (done) break;
	line += new TextDecoder().decode(value);
}
const grandchild = Number(line.trim());
if (!Number.isInteger(grandchild) || grandchild <= 0) {
	throw new Error(`driver read no grandchild pid: ${JSON.stringify(line)}`);
}

let engineDepth = false;
spawnAsEngine(() => {
	engineDepth = isEngineSpawn();
});
engineDepth = engineDepth && !isEngineSpawn();

let activeChecks = 0;
const tracked = [];
installShellCapture({
	isActive: () => {
		activeChecks += 1;
		return true;
	},
	emitText: () => {},
	onChild: (child) => {
		tracked.push(child.pid);
		try {
			process.kill(child.pid, "SIGKILL");
		} catch {}
	},
});

await terminateProcessTrees([shell.pid], { graceMs: 1000, killWaitMs: 1000 });

const state = Bun.spawnSync(["ps", "-o", "stat=", "-p", String(grandchild)], { env: { ...process.env } })
	.stdout.toString()
	.trim();
const grandchildGone = state.length === 0 || state.startsWith("Z");
try {
	process.kill(shell.pid, "SIGKILL");
} catch {}
try {
	process.kill(grandchild, "SIGKILL");
} catch {}
console.log(JSON.stringify({ engineDepth, activeChecks, tracked, grandchildGone }));
"#;
