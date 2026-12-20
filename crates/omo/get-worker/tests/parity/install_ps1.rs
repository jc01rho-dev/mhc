//! Regression pins for the Windows installer's bounded downloader and PowerShell 5.1 version check.
//!
//! The served PowerShell script is exercised on Windows by the upstream suite. These structural
//! checks keep the exact platform-specific contracts in the shipped bytes visible on all hosts.

use get_worker::INSTALL_PS1;

fn function_source(name: &str, next: &str) -> &'static str {
    let opener = format!("function {name}(");
    let start = INSTALL_PS1
        .find(&opener)
        .unwrap_or_else(|| panic!("install.ps1 has no {name}"));
    let end = INSTALL_PS1[start..]
        .find(next)
        .unwrap_or_else(|| panic!("install.ps1 has no {next} boundary"));
    &INSTALL_PS1[start..start + end]
}

#[test]
fn windows_downloads_have_inactivity_bounds_progress_and_a_pre_download_size_note() {
    let fetch = function_source("Invoke-OmoFetch", "function Get-OmoFileSize");
    assert!(fetch.contains("--speed-limit 1024"));
    assert!(fetch.contains("--speed-time 60"));
    assert!(fetch.contains("--progress-bar"));
    assert!(fetch.contains("$code -eq 28"));
    assert!(fetch.contains("[Net.HttpWebRequest]::Create($Url)"));
    assert!(fetch.contains("$stream.ReadAsync"));
    assert!(fetch.contains("$idle.ElapsedMilliseconds -ge 60000"));
    assert!(fetch.contains("MB received"));

    let size = function_source("Get-OmoFileSize", "function Resolve-OmoVersion");
    assert!(size.contains("-Method Head"));
    assert!(size.contains("--max-time 20"));
    let announce = INSTALL_PS1
        .find("Write-OmoSay \"  Downloading $asset$sizeNote\"")
        .expect("installer announces the asset and size");
    let size_lookup = INSTALL_PS1
        .find("$size = Get-OmoFileSize $version $asset $base")
        .expect("installer looks up the asset size");
    let download = INSTALL_PS1
        .find("Save-OmoReleaseFile $version $asset $download $base -Progress")
        .expect("asset download enables progress");
    assert!(size_lookup < announce && announce < download);
}

#[test]
fn version_check_opens_process_handle_before_bounded_wait_and_preserves_exit_status() {
    let check = function_source("Invoke-OmoVersionCheck", "\n  $want = $Target");
    let handle = check
        .find("$null = $proc.Handle")
        .expect("process handle is opened");
    let wait = check
        .find("$proc.WaitForExit(60000)")
        .expect("version process has a bounded wait");
    let exit_code = check
        .find("$proc.ExitCode -ne 0")
        .expect("version check reads the child exit code");
    assert!(handle < wait && wait < exit_code);
    assert!(check.contains("$proc.Dispose()"));
    assert!(check.contains("first run"));
    assert!(INSTALL_PS1.contains("Invoke-OmoVersionCheck $exe @('--version') $versionOut"));
}
