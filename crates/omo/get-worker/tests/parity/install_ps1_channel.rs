//! Port of `test/install-ps1-channel.test.ts`: the channel lookup asks the mirror only, never an
//! npm dist-tag fallback that could name an older release.

#![cfg(windows)]

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use get_worker::INSTALL_PS1;

use crate::install_ps1_fixture::{
    Harness, Run, function_source, powershells, run_bounded, write_script,
};

/// The outer bound on one harness run; every case is local and must finish well inside it.
const RUN_BOUND: Duration = Duration::from_secs(30);

/// `resolveHarness()`: the shipped `Resolve-OmoVersion` definition with `Invoke-OmoFetch` replaced
/// by a recorder that writes `$Answer` to the requested file, or throws in `fail` mode.
fn write_channel_harness(root: &Path) -> String {
    let program = [
        "param([string]$Want, [string]$Base, [string]$Work, [string]$Mode, [string]$Answer, [string]$Log)",
        "$ErrorActionPreference = 'Stop'",
        "function Stop-OmoInstall([string]$Message) { throw \"STOP $Message\" }",
        "function Invoke-OmoFetch([string]$Url, [string]$OutFile, [switch]$Progress) {",
        "  [IO.File]::AppendAllText($Log, $Url + \"`n\")",
        "  if ($Mode -eq 'fail') { throw 'mirror down' }",
        "  [IO.File]::WriteAllText($OutFile, $Answer)",
        "}",
        &function_source(INSTALL_PS1, "Test-OmoVersion"),
        &function_source(INSTALL_PS1, "Resolve-OmoVersion"),
        "try {",
        "  $version = Resolve-OmoVersion $Want $Base $Work",
        "  Write-Output (\"VERSION \" + $version)",
        "} catch {",
        "  Write-Output (\"FAIL \" + $_.Exception.Message)",
        "  exit 1",
        "}",
    ]
    .join("\n");
    write_script(root, "harness.ps1", &program)
        .to_string_lossy()
        .into_owned()
}

struct Resolved {
    run: Run,
    asked: Vec<String>,
}

fn resolve(shell: &str, want: &str, mode: &str, answer: &str) -> Resolved {
    let harness_root = Harness::new();
    let harness = write_channel_harness(harness_root.path());
    let work = harness_root.file("work");
    fs::create_dir_all(&work).expect("create the channel work dir");
    let log = harness_root.file("asked.log");
    let mut command = Command::new(shell);
    command
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&harness)
        .args(["-Want", want, "-Base", "https://mirror.test", "-Work"])
        .arg(&work)
        .args(["-Mode", mode, "-Answer", answer, "-Log"])
        .arg(&log);
    let run = run_bounded(&mut command, RUN_BOUND, harness_root.path());
    let asked = fs::read_to_string(&log)
        .map(|text| text.trim().lines().map(str::to_owned).collect())
        .unwrap_or_default();
    Resolved { run, asked }
}

#[test]
fn the_mirrors_answer_is_the_version() {
    for shell in powershells() {
        let resolved = resolve(shell, "latest", "ok", "5.1.201\n");
        assert!(
            !resolved.run.timed_out,
            "{shell}: the channel lookup outlived {RUN_BOUND:?}:\n{}",
            resolved.run.output()
        );
        assert_eq!(
            resolved.run.code,
            Some(0),
            "{shell}:\n{}",
            resolved.run.output()
        );
        assert!(
            resolved.run.stdout.contains("VERSION 5.1.201"),
            "{shell}:\n{}",
            resolved.run.output()
        );
        assert_eq!(
            resolved.asked,
            ["https://mirror.test/channels/latest"],
            "{shell}"
        );
    }
}

#[test]
fn without_a_usable_answer_it_stops_and_asks_no_other_source_which_could_name_an_older_release() {
    for shell in powershells() {
        for (mode, answer) in [("fail", ""), ("ok", "<html>")] {
            let resolved = resolve(shell, "latest", mode, answer);
            assert!(
                !resolved.run.timed_out,
                "{shell} ({mode}, {answer:?}): the channel lookup outlived {RUN_BOUND:?}:\n{}",
                resolved.run.output()
            );
            assert_eq!(
                resolved.run.code,
                Some(1),
                "{shell} ({mode}, {answer:?}):\n{}",
                resolved.run.output()
            );
            assert!(
                resolved
                    .run
                    .stdout
                    .contains("Nothing was installed. Try again later"),
                "{shell} ({mode}, {answer:?}):\n{}",
                resolved.run.output()
            );
            assert!(
                resolved
                    .run
                    .stdout
                    .contains("does not name the latest version right now"),
                "{shell} ({mode}, {answer:?}):\n{}",
                resolved.run.output()
            );
            assert_eq!(
                resolved.asked,
                ["https://mirror.test/channels/latest"],
                "{shell} ({mode}, {answer:?}): no npm dist-tag lookup may follow"
            );
        }
    }
}

#[test]
fn an_exact_version_needs_no_lookup() {
    for shell in powershells() {
        let resolved = resolve(shell, "5.1.200", "fail", "");
        assert!(
            !resolved.run.timed_out,
            "{shell}: the exact version check outlived {RUN_BOUND:?}:\n{}",
            resolved.run.output()
        );
        assert_eq!(
            resolved.run.code,
            Some(0),
            "{shell}:\n{}",
            resolved.run.output()
        );
        assert!(
            resolved.run.stdout.contains("VERSION 5.1.200"),
            "{shell}:\n{}",
            resolved.run.output()
        );
        assert!(resolved.asked.is_empty(), "{shell}: {:?}", resolved.asked);
    }
}
