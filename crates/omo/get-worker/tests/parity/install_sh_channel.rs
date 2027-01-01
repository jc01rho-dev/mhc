//! Port of `test/install-sh-channel.test.ts`: the channel lookup asks the mirror only.

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn installer_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/install.sh")
}

struct Resolved {
    result: Output,
    asked: Vec<String>,
}

/// Resolves a channel with `fetch` replaced: it records each address and answers `answer`, or fails
/// without one.
fn resolve(want: &str, answer: Option<&str>) -> Resolved {
    let root = tempfile::tempdir().expect("temp dir");
    let log = root.path().join("asked");
    let script = r#"source "$INSTALLER"
fetch() { printf "%s\n" "$1" >> "$ASKED"; [ -n "$ANSWER" ] && printf "%s\n" "$ANSWER"; }
resolve_version "$1" https://mirror.test"#;
    let result = Command::new("/bin/bash")
        .arg("-c")
        .arg(script)
        .arg("installer-test")
        .arg(want)
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root.path())
        .env("INSTALLER", installer_path())
        .env("ASKED", &log)
        .env("ANSWER", answer.unwrap_or(""))
        .output()
        .expect("run bash");
    let asked = fs::read_to_string(&log)
        .map(|text| text.trim().lines().map(str::to_owned).collect())
        .unwrap_or_default();
    Resolved { result, asked }
}

#[test]
fn the_mirrors_answer_is_the_version() {
    let resolved = resolve("latest", Some("5.1.201"));
    assert!(resolved.result.status.success());
    assert_eq!(
        String::from_utf8_lossy(&resolved.result.stdout).trim(),
        "5.1.201"
    );
    assert_eq!(resolved.asked, ["https://mirror.test/channels/latest"]);
}

#[test]
fn without_a_usable_answer_it_stops_and_asks_no_other_source_which_could_name_an_older_release() {
    for answer in [None, Some("<html>")] {
        let resolved = resolve("latest", answer);
        assert_eq!(resolved.result.status.code(), Some(1), "{answer:?}");
        assert_eq!(String::from_utf8_lossy(&resolved.result.stdout), "");
        let stderr = String::from_utf8_lossy(&resolved.result.stderr);
        assert!(
            stderr.contains("Nothing was installed. Try again later"),
            "{stderr}"
        );
        assert_eq!(resolved.asked, ["https://mirror.test/channels/latest"]);
    }
}

#[test]
fn an_exact_version_needs_no_lookup() {
    let resolved = resolve("5.1.200", None);
    assert!(resolved.result.status.success());
    assert_eq!(
        String::from_utf8_lossy(&resolved.result.stdout).trim(),
        "5.1.200"
    );
    assert!(resolved.asked.is_empty());
}
