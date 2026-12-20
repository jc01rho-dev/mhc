//! Port of `test/install-ps1-downloader-pwsh.test.ts` (omo#12344, c1f0a563ba): the shipped
//! `install.ps1` downloader executed under real PowerShell.
//!
//! The harness extracts the real `Invoke-OmoFetch` and `Get-OmoFileSize` bodies out of the shipped
//! script and runs them inside a PowerShell whose PATH holds no `curl.exe`, so the `.NET` streaming
//! fallback is the downloader under test. A local fixture server (see `install_ps1_fixture`) faults
//! it with a stalled transfer, a slow but progressing one, and a redirecting size lookup.
//!
//! Upstream runs these cases under `pwsh` (7+), which is what the CI runner provides; they do not
//! skip when pwsh is missing (a Windows CI runner always has it), so a missing shell fails loudly.
//! The shipped 60 s inactivity window is substituted with 1 s so a test stays fast; the semantics
//! are unchanged.

#![cfg(windows)]

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use get_worker::INSTALL_PS1;

use crate::install_ps1_fixture::{
    FixtureServer, Harness, SLOW_BYTES, invoke_omo_fetch_source, pwsh, run_bounded, write_script,
};

/// Inactivity window substituted for the shipped 60 s: same semantics, fast enough to assert on.
const TEST_IDLE_MS: &str = "1000";
/// A child that outlives this has hung; it fails the assertion instead of the test runner's timeout.
const CIRCUIT_BREAKER: Duration = Duration::from_millis(4_500);
/// The outer bound on one harness run, comfortably past the breaker so a hang is reported as such.
const RUN_BOUND: Duration = Duration::from_secs(30);

/// `downloaderFunctions()`: the shipped downloader text with the idle window substituted.
fn downloader_functions() -> String {
    invoke_omo_fetch_source(INSTALL_PS1).replace("60000", TEST_IDLE_MS)
}

/// `writeHarness()`: a script that defines the shipped downloader and calls it once.
fn write_downloader_harness(root: &Path) -> String {
    let program = [
        "param([string]$Mode, [string]$Url, [string]$OutFile)",
        "$ErrorActionPreference = 'Stop'",
        "$ProgressPreference = 'SilentlyContinue'",
        // The progress notes format with `N1`; the invariant culture keeps that a dot, so the
        // assertion reads the shipped format rather than the runner's locale.
        "[System.Globalization.CultureInfo]::CurrentCulture = [System.Globalization.CultureInfo]::InvariantCulture",
        "$UserAgent = 'omo-install-test'",
        "$GitHubDownload = 'http://127.0.0.1:1/unused'",
        "function Write-OmoSay([string]$Message) { Write-Output \"SAY $Message\" }",
        "function Stop-OmoInstall([string]$Message) { throw \"STOP $Message\" }",
        &downloader_functions(),
        "$env:PATH = $env:HARNESS_PATH",
        "try {",
        "  if ($Mode -eq 'size') { Write-Output (\"SIZE \" + (Get-OmoFileSize '1.0.0' 'asset' $Url)) }",
        "  else { Invoke-OmoFetch $Url $OutFile; Write-Output 'FETCH-OK' }",
        "} catch {",
        "  Write-Output (\"FETCH-FAIL \" + $_.Exception.Message)",
        "  exit 1",
        "}",
    ]
    .join("\n");
    write_script(root, "harness.ps1", &program)
        .to_string_lossy()
        .into_owned()
}

struct HarnessRun {
    code: Option<i32>,
    output: String,
    elapsed: Duration,
    timed_out: bool,
}

fn run_harness(shell: &str, harness: &str, args: &[&str], isolated_path: &Path) -> HarnessRun {
    let capture = isolated_path
        .parent()
        .expect("the isolated PATH dir sits under the harness root");
    let mut command = Command::new(shell);
    command
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(harness)
        .args(args)
        .env("HARNESS_PATH", isolated_path);
    let run = run_bounded(&mut command, RUN_BOUND, capture);
    HarnessRun {
        code: run.code,
        output: run.output(),
        elapsed: run.elapsed,
        timed_out: run.timed_out,
    }
}

/// The shipped `{0:N1} of {1:N1} MB received` notes, read back as `(received, total)` megabytes.
fn progress_notes(output: &str) -> Vec<(f64, f64)> {
    let mut notes = Vec::new();
    for line in output.lines() {
        let Some(rest) = line.strip_prefix("SAY ") else {
            continue;
        };
        let Some((left, right)) = rest.trim().split_once(" of ") else {
            continue;
        };
        let Some(total) = right.strip_suffix(" MB received") else {
            continue;
        };
        if let (Ok(received), Ok(total)) = (left.trim().parse::<f64>(), total.trim().parse::<f64>())
        {
            notes.push((received, total));
        }
    }
    notes
}

#[test]
fn the_streaming_fallback_aborts_a_stalled_transfer_on_inactivity_with_the_stall_message() {
    let fixture = FixtureServer::start();
    for shell in [pwsh()] {
        let harness_root = Harness::new();
        let harness = write_downloader_harness(harness_root.path());
        let out_file = harness_root
            .file("stalled.out")
            .to_string_lossy()
            .into_owned();
        let url = format!("{}/stall", fixture.origin());

        let result = run_harness(
            shell,
            &harness,
            &["-Mode", "fetch", "-Url", &url, "-OutFile", &out_file],
            &harness_root.empty_path_dir(),
        );

        assert!(
            !result.timed_out,
            "{shell}: the fallback downloader outlived {RUN_BOUND:?} against a stalled transfer:\n{}",
            result.output
        );
        assert!(
            result.elapsed < CIRCUIT_BREAKER,
            "{shell}: the stalled transfer must abort on the idle window, not hang ({} ms):\n{}",
            result.elapsed.as_millis(),
            result.output
        );
        assert_eq!(result.code, Some(1), "{shell}:\n{}", result.output);
        let failure = result
            .output
            .lines()
            .find(|line| line.contains("FETCH-FAIL"))
            .unwrap_or_else(|| panic!("{shell}: no FETCH-FAIL line:\n{}", result.output));
        assert!(
            failure.to_ascii_lowercase().contains("stalled"),
            "{shell}: the abort must name the stall: {failure}"
        );
        assert!(
            result.elapsed >= Duration::from_millis(500),
            "{shell}: the idle window must actually elapse before the abort ({} ms)",
            result.elapsed.as_millis()
        );
    }
}

#[test]
fn the_streaming_fallback_completes_a_progressing_transfer_and_emits_byte_progress_notes() {
    let fixture = FixtureServer::start();
    for shell in [pwsh()] {
        let harness_root = Harness::new();
        let harness = write_downloader_harness(harness_root.path());
        let out_file = harness_root.file("slow.out").to_string_lossy().into_owned();
        let url = format!("{}/slow", fixture.origin());

        let result = run_harness(
            shell,
            &harness,
            &["-Mode", "fetch", "-Url", &url, "-OutFile", &out_file],
            &harness_root.empty_path_dir(),
        );

        assert!(!result.timed_out, "{shell}:\n{}", result.output);
        assert!(
            result.output.contains("FETCH-OK"),
            "{shell}: a slow but progressing transfer must finish:\n{}",
            result.output
        );
        assert_eq!(result.code, Some(0), "{shell}:\n{}", result.output);

        let notes = progress_notes(&result.output);
        assert!(
            !notes.is_empty(),
            "{shell}: progress must be visible during the body transfer:\n{}",
            result.output
        );
        let (received, total) = *notes.last().expect("a progress note");
        assert!(
            received >= 1.0,
            "{shell}: a note is due once 1 MB has arrived, got {received}"
        );
        assert!(
            (total - 1.5).abs() < 0.05,
            "{shell}: the note must carry the server's total, got {total}"
        );

        let written = std::fs::metadata(&out_file)
            .expect("the downloaded file")
            .len();
        assert_eq!(
            written as usize, SLOW_BYTES,
            "{shell}: the whole body must reach disk"
        );
    }
}

#[test]
fn the_size_lookup_follows_the_redirect_to_the_final_assets_length() {
    let fixture = FixtureServer::start();
    for shell in [pwsh()] {
        let harness_root = Harness::new();
        let harness = write_downloader_harness(harness_root.path());
        let out_file = harness_root
            .file("unused.out")
            .to_string_lossy()
            .into_owned();
        let url = format!("{}/r", fixture.origin());

        let result = run_harness(
            shell,
            &harness,
            &["-Mode", "size", "-Url", &url, "-OutFile", &out_file],
            &harness_root.empty_path_dir(),
        );

        assert!(!result.timed_out, "{shell}:\n{}", result.output);
        assert_eq!(result.code, Some(0), "{shell}:\n{}", result.output);
        assert!(
            result.output.contains("SIZE 123456"),
            "{shell}: the size lookup must report the final asset behind the redirects:\n{}",
            result.output
        );
    }
}
