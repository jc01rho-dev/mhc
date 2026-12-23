//! Port of `test/install-ps1-version-check.test.ts` (omo#12344 + f52d0d8902): the shipped
//! `install.ps1` binary check executed under real PowerShell.
//!
//! The harness extracts the real `Invoke-OmoVersionCheck` body out of the shipped script and runs it
//! against a child that exits 0 and one that exits non-zero. Windows PowerShell 5.1 loses `ExitCode`
//! for a `-PassThru` process waited on without `-Wait` unless its handle was opened first
//! (PowerShell #20400), so the success case is that regression, and it runs under 5.1 itself.
//!
//! Upstream runs each case under every PowerShell found and skips an absent shell. These tests do
//! not skip: at least one shell must answer, and `windows_powershell` additionally requires 5.1
//! because `powershell.exe` ships with Windows and the fix is unverifiable without it.

#![cfg(windows)]

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use get_worker::INSTALL_PS1;

use crate::install_ps1_fixture::{
    Harness, function_source, powershells, run_bounded, windows_powershell, write_script,
};

/// A child that outlives this has hung; it fails the assertion instead of the test runner's timeout.
const CIRCUIT_BREAKER: Duration = Duration::from_millis(4_500);
/// The outer bound on one harness run, comfortably past the breaker so a hang is reported as such.
const RUN_BOUND: Duration = Duration::from_secs(30);

/// `versionCheckFunction()`: the shipped `Invoke-OmoVersionCheck` definition, braces matched.
fn version_check_function() -> String {
    function_source(INSTALL_PS1, "Invoke-OmoVersionCheck")
}

/// `writeHarness()`: a script that defines the shipped check and runs it against `$Exe`, which is a
/// real child (`cmd.exe /c exit <Code>`) whose exit code the check must read back.
fn write_version_harness(root: &Path) -> String {
    let program = [
        "param([string]$Exe, [string]$Code, [string]$OutFile)",
        "$ErrorActionPreference = 'Stop'",
        "function Stop-OmoInstall([string]$Message) { throw \"STOP $Message\" }",
        &version_check_function(),
        "try {",
        "  Invoke-OmoVersionCheck $Exe @('/c', \"exit $Code\") $OutFile",
        "  Write-Output 'CHECK-OK'",
        "} catch {",
        "  Write-Output (\"CHECK-FAIL \" + $_.Exception.Message)",
        "  exit 1",
        "}",
    ]
    .join("\n");
    write_script(root, "harness.ps1", &program)
        .to_string_lossy()
        .into_owned()
}

/// `cmd.exe`: on every Windows host and takes `/c exit N`, so the checked binary needs no toolchain.
fn exit_code_child() -> String {
    std::env::var("COMSPEC").unwrap_or_else(|_| r"C:\Windows\system32\cmd.exe".to_string())
}

struct CheckRun {
    code: Option<i32>,
    output: String,
    elapsed: Duration,
    timed_out: bool,
}

fn run_check(shell: &str, harness: &str, exe: &str, code: u8, out_file: &Path) -> CheckRun {
    let capture = out_file
        .parent()
        .expect("the version output sits under the harness root");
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
        .args(["-Exe", exe, "-Code", &code.to_string(), "-OutFile"])
        .arg(out_file);
    let run = run_bounded(&mut command, RUN_BOUND, capture);
    CheckRun {
        code: run.code,
        output: run.output(),
        elapsed: run.elapsed,
        timed_out: run.timed_out,
    }
}

#[test]
fn a_binary_that_exits_zero_lets_the_install_continue() {
    for shell in powershells() {
        let harness_root = Harness::new();
        let harness = write_version_harness(harness_root.path());
        let out_file = harness_root.file("version.txt");

        let result = run_check(shell, &harness, &exit_code_child(), 0, &out_file);

        assert!(
            !result.timed_out,
            "{shell}: the version check outlived {RUN_BOUND:?}:\n{}",
            result.output
        );
        assert!(
            result.elapsed < CIRCUIT_BREAKER,
            "{shell}: a binary that exits at once must not be waited on ({} ms):\n{}",
            result.elapsed.as_millis(),
            result.output
        );
        assert!(
            result.output.contains("CHECK-OK"),
            "{shell}: a zero exit must let the install continue:\n{}",
            result.output
        );
        assert_eq!(result.code, Some(0), "{shell}:\n{}", result.output);
    }
}

#[test]
fn a_binary_that_exits_non_zero_stops_the_install_naming_the_exit_code() {
    for shell in powershells() {
        let harness_root = Harness::new();
        let harness = write_version_harness(harness_root.path());
        let out_file = harness_root.file("version.txt");

        let result = run_check(shell, &harness, &exit_code_child(), 7, &out_file);

        assert!(!result.timed_out, "{shell}:\n{}", result.output);
        assert!(
            result.output.contains("CHECK-FAIL STOP"),
            "{shell}: a non-zero exit must stop the install:\n{}",
            result.output
        );
        assert!(
            result.output.contains("exit code 7"),
            "{shell}: the message must name the child's exit code:\n{}",
            result.output
        );
        assert_eq!(result.code, Some(1), "{shell}:\n{}", result.output);
    }
}

#[test]
fn windows_powershell_51_keeps_the_exit_code_it_used_to_lose() {
    let shell = windows_powershell();
    for code in [0_u8, 7] {
        let harness_root = Harness::new();
        let harness = write_version_harness(harness_root.path());
        let out_file = harness_root.file("version.txt");

        let result = run_check(shell, &harness, &exit_code_child(), code, &out_file);

        assert!(!result.timed_out, "{shell}:\n{}", result.output);
        assert!(
            result.elapsed < CIRCUIT_BREAKER,
            "{shell}: the check must not hang ({} ms):\n{}",
            result.elapsed.as_millis(),
            result.output
        );
        if code == 0 {
            assert!(
                result.output.contains("CHECK-OK"),
                "{shell}: Windows PowerShell 5.1 must see exit code 0, not $null:\n{}",
                result.output
            );
            assert_eq!(result.code, Some(0), "{shell}:\n{}", result.output);
        } else {
            assert!(
                result.output.contains("exit code 7"),
                "{shell}: Windows PowerShell 5.1 must read the real exit code 7, not $null:\n{}",
                result.output
            );
            assert_eq!(result.code, Some(1), "{shell}:\n{}", result.output);
        }
    }
}
