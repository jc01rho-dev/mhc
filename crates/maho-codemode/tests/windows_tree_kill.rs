//! senpi#9446: the JS kernel's Windows tree kill starts PowerShell and taskkill by their full
//! path below SystemRoot, reads Win32_Process through [wmisearcher], and reports a listing or
//! taskkill that failed instead of taking it for "none".

use std::{path::Path, time::Duration};

const DRIVER: &str = r#"
import { pathToFileURL } from "node:url";
import { join } from "node:path";

const asset = await import(pathToFileURL(process.env.MHC_WINDOWS_TREE_KILL_ASSET).href);
const root = process.env.MHC_WINDOWS_TREE_KILL_ROOT;
// The lookup reads SystemRoot from the worker's copy of the environment: point it at the fixture
// here, never at the interpreter that runs this driver.
process.env.SystemRoot = root;
const powershell = join(root, "System32", "WindowsPowerShell", "v1.0", "powershell.exe");
const taskkill = join(root, "System32", "taskkill.exe");
const SELF = 99;
const LISTING = `7000 ${SELF} 600 child.exe\r\n`;
const failure = (code) => Object.assign(new Error(`Command failed: ${code}`), { code });

async function kill(answers) {
	const started = [];
	const reports = [];
	const run = (file, args, _options, done) => {
		started.push({ file, args: [...args] });
		const answer = file === powershell ? (answers.listing ?? LISTING) : (answers.taskkill ?? "");
		if (typeof answer === "string") done(null, answer, "");
		else done(answer, "", "Access is denied.\r\n");
	};
	await asset.killWindowsTree(7000, { run, report: (message) => reports.push(message), selfPid: SELF });
	return { started, reports };
}

let emptyListing = "";
try {
	await asset.listWindowsRows((_file, _args, _options, done) => done(null, "", ""));
} catch (error) {
	emptyListing = error.message;
}

console.log(JSON.stringify({
	powershell,
	taskkill,
	clean: await kill({}),
	failedListing: await kill({ listing: failure(5) }),
	refused: await kill({ taskkill: failure(1) }),
	cannotStart: await kill({ taskkill: failure("ENOENT") }),
	alreadyGone: await kill({ taskkill: failure(128) }),
	emptyListing,
}));
"#;

#[tokio::test]
async fn starts_cleanup_tools_by_full_path_and_reports_a_failure() {
    let root = tempfile::tempdir().expect("tempdir");
    let powershell_dir = root
        .path()
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0");
    std::fs::create_dir_all(&powershell_dir).expect("powershell dir");
    std::fs::write(powershell_dir.join("powershell.exe"), "").expect("powershell file");
    std::fs::create_dir_all(root.path().join("System32")).expect("System32");
    std::fs::write(root.path().join("System32").join("taskkill.exe"), "").expect("taskkill file");
    let driver = root.path().join("driver.mjs");
    std::fs::write(&driver, DRIVER).expect("driver");
    let asset =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/kernels/js/windows-tree-kill.js");
    let output = tokio::time::timeout(
        Duration::from_secs(60),
        tokio::process::Command::new("bun")
            .arg(&driver)
            .env("MHC_WINDOWS_TREE_KILL_ASSET", &asset)
            .env("MHC_WINDOWS_TREE_KILL_ROOT", root.path())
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
    let powershell = powershell_dir
        .join("powershell.exe")
        .to_string_lossy()
        .into_owned();
    let taskkill = root
        .path()
        .join("System32")
        .join("taskkill.exe")
        .to_string_lossy()
        .into_owned();
    assert_eq!(value["powershell"], powershell);
    assert_eq!(value["taskkill"], taskkill);
    let files = |case: &serde_json::Value| -> Vec<String> {
        case["started"]
            .as_array()
            .expect("started")
            .iter()
            .map(|entry| entry["file"].as_str().expect("file").to_owned())
            .collect()
    };
    assert_eq!(
        files(&value["clean"]),
        [powershell.clone(), taskkill.clone()]
    );
    assert_eq!(
        value["clean"]["started"][1]["args"],
        serde_json::json!(["/F", "/PID", "7000"])
    );
    assert_eq!(value["clean"]["reports"], serde_json::json!([]));
    assert_eq!(
        value["failedListing"]["started"][1]["args"],
        serde_json::json!(["/F", "/T", "/PID", "7000"])
    );
    let failed = value["failedListing"]["reports"][0]
        .as_str()
        .expect("listing report");
    assert!(
        failed.contains("powershell.exe exited with code 5: Access is denied."),
        "{failed}"
    );
    for (case, reason) in [
        (
            "refused",
            "taskkill.exe exited with code 1: Access is denied.",
        ),
        ("cannotStart", "taskkill.exe could not run: ENOENT"),
    ] {
        let reports = value[case]["reports"].as_array().expect("reports");
        assert_eq!(reports.len(), 1, "{case}: {reports:?}");
        let report = reports[0].as_str().expect("report");
        assert!(report.contains(reason), "{case}: {report}");
    }
    assert_eq!(value["alreadyGone"]["reports"], serde_json::json!([]));
    assert_eq!(value["emptyListing"], "powershell.exe listed no process");
}
