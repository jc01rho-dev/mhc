//! senpi#8075: `tools/qa-inproc-latency.mjs` is the installed-session tool-call latency probe; CI has no step for
//! its `--self-test`, so this runs it with bun and requires a clean exit.

use std::{path::Path, time::Duration};

#[tokio::test]
async fn the_inproc_latency_probe_passes_its_self_test() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/qa-inproc-latency.mjs");
    let output = tokio::time::timeout(
        Duration::from_secs(60),
        tokio::process::Command::new("bun")
            .arg(&script)
            .arg("--self-test")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("bounded self-test")
    .expect("bun runs the probe");
    assert!(
        output.status.success(),
        "self-test failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
