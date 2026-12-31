//! senpi kernel-path-env.test.ts (senpi#3989, omo#10894): the kernel shell environment.
//! Windows paths are simulated in memory (`is_file`), as upstream's final test does.
use maho_codemode::kernels::kernel_path_env::*;
use std::collections::HashMap;

const SYSTEM32: &str = r"C:\Windows\System32";
const GIT_CMD: &str = r"C:\Program Files\Git\cmd";
const GIT_BIN: &str = r"C:\Program Files\Git\bin";
const GIT_BASH: &str = r"C:\Program Files\Git\bin\bash.exe";
const WSL_LAUNCHER: &str = r"C:\Windows\System32\bash.exe";
const SH_EXE: &str = r"C:\Program Files\Git\bin\sh.exe";

fn windows_disk(files: &[&str]) -> impl Fn(&str) -> bool + Send + Sync + use<> {
    // Drive the production normalization so a shared misunderstanding cannot pass silently.
    let present: std::collections::HashSet<String> =
        files.iter().map(|file| comparable(file)).collect();
    move |path: &str| present.contains(&comparable(path))
}

fn windows_which(
    name: &str,
    path: &str,
    is_file: &(dyn Fn(&str) -> bool + Send + Sync),
) -> Option<String> {
    path.split(';')
        .filter(|dir| !dir.is_empty())
        .map(|dir| format!("{dir}\\{name}.exe"))
        .find(|candidate| is_file(candidate))
}

fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

fn inherited_path() -> String {
    format!("{SYSTEM32};{GIT_CMD}")
}

fn windows_env(extra: &[(&str, &str)]) -> HashMap<String, String> {
    let mut base = env(&[("Path", &inherited_path()), ("SystemRoot", r"C:\Windows")]);
    for (key, value) in extra {
        base.insert((*key).to_owned(), (*value).to_owned());
    }
    base
}

fn no_bash() -> HashMap<String, String> {
    env(&[(KERNEL_BASH_ENV, "")])
}

fn entry_for(
    env: &HashMap<String, String>,
    read_shell_path: Option<&(dyn Fn() -> Option<String> + Send + Sync)>,
    is_file: &(dyn Fn(&str) -> bool + Send + Sync),
) -> HashMap<String, String> {
    kernel_shell_env(&KernelShellEnvOptions {
        read_shell_path,
        env: Some(env),
        is_file: Some(is_file),
        windows: Some(true),
    })
}

#[test]
fn puts_the_git_for_windows_bin_directory_first_on_win32_so_a_bare_bash_resolves_to_git_bash() {
    let is_file = windows_disk(&[
        WSL_LAUNCHER,
        GIT_BASH,
        SH_EXE,
        r"C:\Program Files\Git\cmd\git.exe",
    ]);
    let probe: &(dyn Fn(&str) -> bool + Send + Sync) = &is_file;
    assert_eq!(
        windows_which("bash", &inherited_path(), probe).as_deref(),
        Some(WSL_LAUNCHER)
    );
    let entry = entry_for(
        &windows_env(&[("ProgramFiles", r"C:\Program Files")]),
        None,
        probe,
    );
    assert_eq!(
        entry.get("Path").map(String::as_str),
        Some(format!("{GIT_BIN};{SYSTEM32};{GIT_CMD}").as_str())
    );
    let path = entry.get("Path").map(String::as_str).unwrap_or("");
    assert_eq!(
        windows_which("bash", path, probe).as_deref(),
        Some(GIT_BASH)
    );
    assert_eq!(windows_which("sh", path, probe).as_deref(), Some(SH_EXE));
    assert_eq!(
        entry.get(KERNEL_BASH_ENV).map(String::as_str),
        Some(GIT_BASH)
    );
}

#[test]
fn keeps_the_git_bash_directory_once_when_path_already_lists_it_later() {
    let is_file = windows_disk(&[GIT_BASH, SH_EXE]);
    let probe: &(dyn Fn(&str) -> bool + Send + Sync) = &is_file;
    let entry = entry_for(
        &windows_env(&[
            (
                "Path",
                &format!("{SYSTEM32};{};{GIT_CMD}", GIT_BIN.to_uppercase()),
            ),
            ("ProgramFiles", r"C:\Program Files"),
        ]),
        None,
        probe,
    );
    assert_eq!(
        entry.get("Path").map(String::as_str),
        Some(format!("{GIT_BIN};{SYSTEM32};{GIT_CMD}").as_str())
    );
}

#[test]
fn names_an_empty_bash_on_win32_when_the_only_bash_on_path_is_the_wsl_launcher() {
    let is_file = windows_disk(&[WSL_LAUNCHER, r"C:\inherited\bash.exe"]);
    let probe: &(dyn Fn(&str) -> bool + Send + Sync) = &is_file;
    let entry = entry_for(
        &windows_env(&[(KERNEL_BASH_ENV, r"C:\inherited\bash.exe")]),
        None,
        probe,
    );
    assert_eq!(entry, no_bash());
}

#[test]
fn never_names_a_configured_wsl_launcher() {
    let is_file = windows_disk(&[WSL_LAUNCHER]);
    let probe: &(dyn Fn(&str) -> bool + Send + Sync) = &is_file;
    let read = || Some(WSL_LAUNCHER.to_owned());
    let entry = entry_for(&windows_env(&[]), Some(&read), probe);
    assert_eq!(entry, no_bash());
}

#[test]
fn skips_the_wsl_launcher_under_a_renamed_system_root_with_a_trailing_backslash_and_under_a_dotted_path_entry()
 {
    let is_file = windows_disk(&[
        r"D:\WinNT\System32\bash.exe",
        r"D:\WinNT\Sysnative\bash.exe",
        WSL_LAUNCHER,
    ]);
    let probe: &(dyn Fn(&str) -> bool + Send + Sync) = &is_file;
    let entry = entry_for(
        &windows_env(&[
            ("SystemRoot", r"D:\WinNT\"),
            (
                "Path",
                "D:\\WinNT\\System32\\;d:/winnt/Sysnative;C:/Windows/System32/../System32",
            ),
        ]),
        None,
        probe,
    );
    assert_eq!(entry, no_bash());
}

#[test]
fn skips_the_stores_wsl_alias_on_path() {
    let alias = r"C:\Users\Jane\AppData\Local\Microsoft\WindowsApps\bash.exe";
    let is_file = windows_disk(&[alias]);
    let probe: &(dyn Fn(&str) -> bool + Send + Sync) = &is_file;
    let entry = entry_for(
        &windows_env(&[("Path", r"C:\Users\Jane\AppData\Local\Microsoft\WindowsApps")]),
        None,
        probe,
    );
    assert_eq!(entry, no_bash());
}

#[test]
fn finds_a_bash_later_on_path_past_the_wsl_launcher_without_running_where() {
    let usr_bin = r"C:\msys64\usr\bin";
    let usr_bash = r"C:\msys64\usr\bin\bash.exe";
    let is_file = windows_disk(&[
        WSL_LAUNCHER,
        usr_bash,
        r"C:\msys64\usr\bin\sh.exe",
        r"C:\msys64\usr\bin\find.exe",
    ]);
    let probe: &(dyn Fn(&str) -> bool + Send + Sync) = &is_file;
    let entry = entry_for(
        &windows_env(&[("Path", &format!("{SYSTEM32};{usr_bin}"))]),
        None,
        probe,
    );
    assert_eq!(entry, env(&[(KERNEL_BASH_ENV, usr_bash)]));
}

#[test]
fn names_a_bash_found_on_path_but_never_moves_its_directory_first_even_when_it_holds_both_shells() {
    let shims = r"C:\Users\me\scoop\shims";
    let is_file = windows_disk(&[
        WSL_LAUNCHER,
        r"C:\Users\me\scoop\shims\bash.exe",
        r"C:\Users\me\scoop\shims\sh.exe",
    ]);
    let probe: &(dyn Fn(&str) -> bool + Send + Sync) = &is_file;
    let entry = entry_for(
        &windows_env(&[("Path", &format!("{SYSTEM32};{shims}"))]),
        None,
        probe,
    );
    assert_eq!(
        entry,
        env(&[(KERNEL_BASH_ENV, r"C:\Users\me\scoop\shims\bash.exe")])
    );
}

#[test]
fn ignores_relative_path_entries_so_a_projects_own_bash_is_never_named_or_put_first() {
    let is_file = windows_disk(&[
        "bash.exe",
        "sh.exe",
        r"node_modules\.bin\bash.exe",
        r"node_modules\.bin\sh.exe",
        r"tools\bash.exe",
        WSL_LAUNCHER,
    ]);
    let probe: &(dyn Fn(&str) -> bool + Send + Sync) = &is_file;
    let entry = entry_for(
        &windows_env(&[("Path", &format!(r".\;.\node_modules\.bin;{SYSTEM32};tools"))]),
        None,
        probe,
    );
    assert_eq!(entry, no_bash());
}

#[test]
fn never_names_or_puts_first_a_relative_configured_shell_path() {
    let is_file = windows_disk(&[r"tools\bash.exe", r"tools\sh.exe"]);
    let probe: &(dyn Fn(&str) -> bool + Send + Sync) = &is_file;
    let entry = entry_for(
        &windows_env(&[(GIT_BASH_PATH_ENV, r"tools\bash.exe")]),
        None,
        probe,
    );
    assert_eq!(entry, no_bash());
}

#[test]
fn never_probes_a_unc_or_device_path_entry() {
    let probed: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let probe = |path: &str| {
        probed.lock().expect("probed").push(path.to_owned());
        true
    };
    let entry = entry_for(
        &windows_env(&[(
            "Path",
            &format!(r"\\server\share\bin;\\?\C:\tools;\\.\C:\tools;{SYSTEM32}"),
        )]),
        None,
        &probe,
    );
    assert_eq!(entry, no_bash());
    let probed = probed.lock().expect("probed");
    assert!(
        probed.iter().all(|path| !path.starts_with("\\\\")),
        "{probed:?}"
    );
}

#[test]
fn puts_the_configured_shell_paths_git_bin_first_over_senpi_git_bash_path_and_the_default_install()
{
    let portable_bin = r"D:\PortableGit\bin";
    let portable_bash = r"D:\PortableGit\bin\bash.exe";
    let override_bash = r"D:\OverrideGit\bin\bash.exe";
    let is_file = windows_disk(&[
        GIT_BASH,
        SH_EXE,
        portable_bash,
        r"D:\PortableGit\bin\sh.exe",
        override_bash,
    ]);
    let probe: &(dyn Fn(&str) -> bool + Send + Sync) = &is_file;
    let read = || Some(portable_bash.to_owned());
    let entry = entry_for(
        &windows_env(&[
            ("ProgramFiles", r"C:\Program Files"),
            (GIT_BASH_PATH_ENV, override_bash),
        ]),
        Some(&read),
        probe,
    );
    assert_eq!(
        entry.get("Path").map(String::as_str),
        Some(format!("{portable_bin};{SYSTEM32};{GIT_CMD}").as_str())
    );
    let path = entry.get("Path").map(String::as_str).unwrap_or("");
    assert_eq!(
        windows_which("bash", path, probe).as_deref(),
        Some(portable_bash)
    );
    assert_eq!(
        entry.get(KERNEL_BASH_ENV).map(String::as_str),
        Some(portable_bash)
    );
}

#[test]
fn puts_senpi_git_bash_paths_git_bin_first_over_the_default_install() {
    let override_bin = r"D:\OverrideGit\bin";
    let override_bash = r"D:\OverrideGit\bin\bash.exe";
    let is_file = windows_disk(&[
        GIT_BASH,
        SH_EXE,
        override_bash,
        r"D:\OverrideGit\bin\sh.exe",
    ]);
    let probe: &(dyn Fn(&str) -> bool + Send + Sync) = &is_file;
    let entry = entry_for(
        &windows_env(&[
            ("ProgramFiles", r"C:\Program Files"),
            (GIT_BASH_PATH_ENV, override_bash),
        ]),
        None,
        probe,
    );
    assert_eq!(
        entry.get("Path").map(String::as_str),
        Some(format!("{override_bin};{SYSTEM32};{GIT_CMD}").as_str())
    );
    assert_eq!(
        entry.get(KERNEL_BASH_ENV).map(String::as_str),
        Some(override_bash)
    );
}

#[test]
fn shell_path_system_uses_the_machines_own_git_bash() {
    let is_file = windows_disk(&[GIT_BASH, SH_EXE]);
    let probe: &(dyn Fn(&str) -> bool + Send + Sync) = &is_file;
    let read = || Some("system".to_owned());
    let entry = entry_for(
        &windows_env(&[("ProgramFiles", r"C:\Program Files")]),
        Some(&read),
        probe,
    );
    assert_eq!(
        entry.get("Path").map(String::as_str),
        Some(format!("{GIT_BIN};{SYSTEM32};{GIT_CMD}").as_str())
    );
    assert_eq!(
        entry.get(KERNEL_BASH_ENV).map(String::as_str),
        Some(GIT_BASH)
    );
}

#[test]
fn names_nothing_when_the_configured_shell_path_is_missing() {
    let is_file = windows_disk(&[GIT_BASH, SH_EXE]);
    let probe: &(dyn Fn(&str) -> bool + Send + Sync) = &is_file;
    let read = || Some(r"D:\missing\bash.exe".to_owned());
    let entry = entry_for(
        &windows_env(&[("ProgramFiles", r"C:\Program Files")]),
        Some(&read),
        probe,
    );
    assert_eq!(entry, no_bash());
}

#[test]
fn leaves_path_unchanged_but_still_names_the_bash_when_it_lives_in_a_usr_bin_with_coreutils() {
    let usr_bin = r"C:\msys64\usr\bin";
    let usr_bash = r"C:\msys64\usr\bin\bash.exe";
    let is_file = windows_disk(&[
        usr_bash,
        r"C:\msys64\usr\bin\sh.exe",
        r"C:\msys64\usr\bin\find.exe",
        r"C:\msys64\usr\bin\sort.exe",
    ]);
    let probe: &(dyn Fn(&str) -> bool + Send + Sync) = &is_file;
    let read = move || Some(usr_bash.to_owned());
    let entry = entry_for(&windows_env(&[]), Some(&read), probe);
    assert_eq!(entry, env(&[(KERNEL_BASH_ENV, usr_bash)]));
    let _ = usr_bin;
}

#[test]
fn leaves_path_unchanged_but_still_names_the_bash_when_no_sh_sits_beside_it() {
    let lone = r"C:\tools\bash.exe";
    let is_file = windows_disk(&[lone]);
    let probe: &(dyn Fn(&str) -> bool + Send + Sync) = &is_file;
    let read = move || Some(lone.to_owned());
    let entry = entry_for(&windows_env(&[]), Some(&read), probe);
    assert_eq!(entry, env(&[(KERNEL_BASH_ENV, lone)]));
}

#[test]
fn leaves_path_unchanged_off_windows_and_never_reads_the_shell_path_setting() {
    let is_file = windows_disk(&[GIT_BASH, SH_EXE]);
    let probe: &(dyn Fn(&str) -> bool + Send + Sync) = &is_file;
    let read = || panic!("shellPath read off win32");
    let entry = kernel_shell_env(&KernelShellEnvOptions {
        read_shell_path: Some(&read),
        env: Some(&env(&[("PATH", "/usr/bin:/bin")])),
        is_file: Some(probe),
        windows: Some(false),
    });
    assert!(entry.is_empty());
}

#[test]
fn composes_with_the_bundled_bun_path_entry() {
    let bun_dir = r"C:\senpi\bin";
    let is_file = windows_disk(&[GIT_BASH, SH_EXE]);
    let probe: &(dyn Fn(&str) -> bool + Send + Sync) = &is_file;
    let base = windows_env(&[("ProgramFiles", r"C:\Program Files")]);
    let entry = kernel_shell_env_with_bun(
        &KernelShellEnvOptions {
            read_shell_path: None,
            env: Some(&base),
            is_file: Some(probe),
            windows: Some(true),
        },
        |env_at_bun| {
            let mut env_at_bun = env_at_bun.clone();
            let key = env_at_bun
                .keys()
                .find(|key| key.eq_ignore_ascii_case("path"))
                .cloned()
                .unwrap_or_else(|| "PATH".to_owned());
            let rest = env_at_bun.get(&key).cloned().unwrap_or_default();
            env_at_bun.insert(key, format!("{bun_dir};{rest}"));
            env_at_bun
        },
    );
    assert_eq!(
        entry.get("Path").map(String::as_str),
        Some(format!("{GIT_BIN};{bun_dir};{SYSTEM32};{GIT_CMD}").as_str())
    );
}

#[test]
fn never_names_or_promotes_a_root_relative_configured_shell_path() {
    for configured in [r"\tools\bash.exe", "/tools/bash.exe"] {
        let is_file = windows_disk(&[r"\tools\bash.exe", r"\tools\sh.exe"]);
        let probe: &(dyn Fn(&str) -> bool + Send + Sync) = &is_file;
        let read = move || Some(configured.to_owned());
        let entry = entry_for(&windows_env(&[]), Some(&read), probe);
        assert_eq!(entry, no_bash(), "{configured}");
    }
}

#[test]
fn never_names_or_promotes_a_unc_or_device_configured_shell_path() {
    for configured in [
        r"\\server\share\bash.exe",
        r"\\?\C:\tools\bash.exe",
        r"\\.\C:\tools\bash.exe",
    ] {
        let is_file = windows_disk(&[configured, r"\\server\share\sh.exe"]);
        let probe: &(dyn Fn(&str) -> bool + Send + Sync) = &is_file;
        let read = move || Some(configured.to_owned());
        let entry = entry_for(&windows_env(&[]), Some(&read), probe);
        assert_eq!(entry, no_bash(), "{configured}");
    }
}

#[test]
fn normalizes_a_file_url_configured_shell_path_before_gating() {
    let portable_bin = r"D:\PortableGit\bin";
    let is_file = windows_disk(&[r"D:\PortableGit\bin\bash.exe", r"D:\PortableGit\bin\sh.exe"]);
    let probe: &(dyn Fn(&str) -> bool + Send + Sync) = &is_file;
    let read = || Some("file:///D:/PortableGit/bin/bash.exe".to_owned());
    let entry = entry_for(&windows_env(&[]), Some(&read), probe);
    assert_eq!(
        entry.get("Path").map(String::as_str),
        Some(format!("{portable_bin};{SYSTEM32};{GIT_CMD}").as_str())
    );
    assert_eq!(
        entry.get(KERNEL_BASH_ENV).map(String::as_str),
        Some(r"D:\PortableGit\bin\bash.exe")
    );
}

#[test]
fn reads_environment_keys_case_insensitively() {
    let is_file = windows_disk(&[GIT_BASH, SH_EXE, WSL_LAUNCHER]);
    let probe: &(dyn Fn(&str) -> bool + Send + Sync) = &is_file;
    let lower = env(&[
        ("path", &format!("{SYSTEM32};{GIT_CMD}")),
        ("systemroot", r"C:\Windows"),
        ("programfiles", r"C:\Program Files"),
    ]);
    let entry = entry_for(&lower, None, probe);
    assert_eq!(
        entry.get("path").map(String::as_str),
        Some(format!("{GIT_BIN};{SYSTEM32};{GIT_CMD}").as_str())
    );
    assert_eq!(
        entry.get(KERNEL_BASH_ENV).map(String::as_str),
        Some(GIT_BASH)
    );
}

#[test]
fn session_shell_path_falls_through_to_settings_json_when_jsonc_has_no_shell_path() {
    let root = tempfile::tempdir().expect("tempdir");
    let agent = root.path().join("agent");
    std::fs::create_dir_all(&agent).expect("agent dir");
    std::fs::write(agent.join("settings.jsonc"), r#"{"other":true}"#).expect("jsonc");
    std::fs::write(
        agent.join("settings.json"),
        r#"{"shellPath":"C:\\global\\bash.exe"}"#,
    )
    .expect("json");
    let project = root.path().join("project");
    let home = root.path().join("home");
    assert_eq!(
        session_shell_path(&project, &agent, &home, false).as_deref(),
        Some(r"C:\global\bash.exe")
    );
}

#[test]
fn session_shell_path_reads_the_agent_dir_and_for_a_trusted_project_its_project_setting() {
    let root = tempfile::tempdir().expect("tempdir");
    let agent = root.path().join("agent");
    let project = root.path().join("project");
    std::fs::create_dir_all(&agent).expect("agent dir");
    std::fs::create_dir_all(project.join(".omo")).expect("project config dir");
    std::fs::write(
        agent.join("settings.json"),
        r#"{"shellPath":"C:\\global\\bash.exe"}"#,
    )
    .expect("agent settings");
    std::fs::write(
        project.join(".omo").join("settings.json"),
        r#"{"shellPath":"C:\\project\\bash.exe"}"#,
    )
    .expect("project settings");
    let home = root.path().join("home");
    assert_eq!(
        session_shell_path(&project, &agent, &home, true).as_deref(),
        Some(r"C:\project\bash.exe")
    );
}

#[test]
fn session_shell_path_ignores_an_untrusted_projects_shell_path_and_keeps_the_agent_dir_setting() {
    let root = tempfile::tempdir().expect("tempdir");
    let agent = root.path().join("agent");
    let project = root.path().join("project");
    std::fs::create_dir_all(&agent).expect("agent dir");
    std::fs::create_dir_all(project.join(".omo")).expect("project config dir");
    std::fs::write(
        agent.join("settings.json"),
        r#"{"shellPath":"C:\\global\\bash.exe"}"#,
    )
    .expect("agent settings");
    std::fs::write(
        project.join(".omo").join("settings.json"),
        r#"{"shellPath":"C:\\project\\bash.exe"}"#,
    )
    .expect("project settings");
    let home = root.path().join("home");
    assert_eq!(
        session_shell_path(&project, &agent, &home, false).as_deref(),
        Some(r"C:\global\bash.exe")
    );
}

// LOW 2/3: win32 string logic exercised host-independently through the exposed transform
// and production normalization, with hardcoded expected values.

#[test]
fn production_comparable_matches_hardcoded_windows_normalization() {
    assert_eq!(
        comparable(r"C:\Program Files\Git\bin\bash.exe"),
        r"c:\program files\git\bin\bash.exe"
    );
    assert_eq!(
        comparable("C:/Program Files/Git/bin/bash.exe"),
        r"c:\program files\git\bin\bash.exe"
    );
    assert_eq!(
        comparable(r"C:\\Windows\\System32\\bash.exe"),
        r"c:\windows\system32\bash.exe"
    );
    assert_eq!(
        comparable(r"C:\Windows\System32\..\System32\bash.exe"),
        r"c:\windows\system32\bash.exe"
    );
    assert_eq!(
        comparable(r"\\server\share\bash.exe"),
        r"\\server\share\bash.exe"
    );
    assert_eq!(comparable("tools\\bash.exe"), r"tools\bash.exe");
}

#[test]
fn normalize_shell_path_value_converts_msys_drive_paths_on_any_host() {
    let home = r"C:\Users\me";
    assert_eq!(
        normalize_shell_path_value("/c/Tools/bash.exe", true, home),
        r"C:\Tools\bash.exe"
    );
    assert_eq!(
        normalize_shell_path_value("/mnt/d/Tools/bash.exe", true, home),
        r"D:\Tools\bash.exe"
    );
    assert_eq!(
        normalize_shell_path_value("/cygdrive/e/Tools/bash.exe", true, home),
        r"E:\Tools\bash.exe"
    );
    assert_eq!(normalize_shell_path_value("/c", true, home), r"C:\");
    assert_eq!(
        normalize_shell_path_value("/c/Tools/bash.exe", false, home),
        "/c/Tools/bash.exe"
    );
}

#[test]
fn normalize_shell_path_value_expands_tilde_and_strips_file_urls() {
    let home = r"C:\Users\me";
    assert_eq!(normalize_shell_path_value("~", true, home), home);
    assert_eq!(
        normalize_shell_path_value("~/Tools/bash.exe", true, home),
        format!(r"{home}\Tools\bash.exe")
    );
    assert_eq!(
        normalize_shell_path_value(r"~\Tools\bash.exe", true, home),
        format!(r"{home}\Tools\bash.exe")
    );
    // win32: a file URL becomes the drive path the local-drive gate accepts. Off win32 the URL
    // path is kept as maho-core's normalizePath keeps it.
    assert_eq!(
        normalize_shell_path_value("file:///C:/Tools/bash.exe", true, home),
        r"C:\Tools\bash.exe"
    );
    assert_eq!(
        normalize_shell_path_value("file:///C:/Tools/bash.exe", false, home),
        "/C:/Tools/bash.exe"
    );
}

#[test]
fn configured_cmd_powershell_and_pwsh_are_never_named_or_promoted() {
    for configured in [
        r"C:\Tools\cmd.exe",
        r"C:\Tools\powershell.exe",
        r"C:\Tools\pwsh",
    ] {
        let is_file = windows_disk(&[configured]);
        let probe: &(dyn Fn(&str) -> bool + Send + Sync) = &is_file;
        let read = move || Some(configured.to_owned());
        let entry = entry_for(&windows_env(&[]), Some(&read), probe);
        assert_eq!(entry, no_bash(), "{configured}");
    }
}

#[test]
fn puts_program_files_x86_install_first_when_program_files_is_absent() {
    let x86_bin = r"C:\Program Files (x86)\Git\bin";
    let is_file = windows_disk(&[
        r"C:\Program Files (x86)\Git\bin\bash.exe",
        r"C:\Program Files (x86)\Git\bin\sh.exe",
    ]);
    let probe: &(dyn Fn(&str) -> bool + Send + Sync) = &is_file;
    let entry = entry_for(
        &windows_env(&[("ProgramFiles(x86)", r"C:\Program Files (x86)")]),
        None,
        probe,
    );
    assert_eq!(
        entry.get("Path").map(String::as_str),
        Some(format!("{x86_bin};{SYSTEM32};{GIT_CMD}").as_str())
    );
    assert_eq!(
        entry.get(KERNEL_BASH_ENV).map(String::as_str),
        Some(r"C:\Program Files (x86)\Git\bin\bash.exe")
    );
}

#[test]
fn session_shell_path_stops_the_project_search_at_the_home_dir() {
    let root = tempfile::tempdir().expect("tempdir");
    let home = root.path().join("home");
    let project = home.join("project");
    let agent = root.path().join("agent");
    std::fs::create_dir_all(&agent).expect("agent dir");
    std::fs::create_dir_all(home.join(".omo")).expect("home config dir");
    std::fs::write(
        agent.join("settings.json"),
        r#"{"shellPath":"C:\\global\\bash.exe"}"#,
    )
    .expect("agent settings");
    std::fs::write(
        home.join(".omo").join("settings.json"),
        r#"{"shellPath":"C:\\home\\bash.exe"}"#,
    )
    .expect("home settings");
    assert_eq!(
        session_shell_path(&project, &agent, &home, true).as_deref(),
        Some(r"C:\global\bash.exe")
    );
}

// M-a: a file-URL shellPath read from a settings FILE reaches the local-drive gate as a
// drive path, so it is named instead of blocking the install/PATH fallback.

fn agent_dir_with(file: &str, content: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let root = tempfile::tempdir().expect("tempdir");
    let agent = root.path().join("agent");
    std::fs::create_dir_all(&agent).expect("agent dir");
    std::fs::write(agent.join(file), content).expect("settings file");
    (root, agent)
}

fn settings_shell_path(file: &str, content: &str, windows: bool, home: &str) -> Option<String> {
    let (root, agent) = agent_dir_with(file, content);
    session_shell_path_for(
        &root.path().join("project"),
        &agent,
        std::path::Path::new(home),
        false,
        windows,
    )
}

#[test]
fn settings_file_url_shell_paths_normalize_to_drive_paths_on_win32() {
    let home = r"C:\Users\me";
    for (setting, expected) in [
        (
            "file:///D:/PortableGit/bin/bash.exe",
            r"D:\PortableGit\bin\bash.exe",
        ),
        (
            "file://D:/PortableGit/bin/bash.exe",
            r"D:\PortableGit\bin\bash.exe",
        ),
        (
            "file:///mnt/d/PortableGit/bin/bash.exe",
            r"D:\PortableGit\bin\bash.exe",
        ),
    ] {
        let content = format!(r#"{{"shellPath":{setting:?}}}"#);
        assert_eq!(
            settings_shell_path("settings.json", &content, true, home).as_deref(),
            Some(expected),
            "{setting}"
        );
    }
}

#[test]
fn settings_file_url_shell_path_is_named_and_promoted_through_the_gate() {
    let (root, agent) = agent_dir_with(
        "settings.json",
        r#"{"shellPath":"file:///D:/PortableGit/bin/bash.exe"}"#,
    );
    let is_file = windows_disk(&[r"D:\PortableGit\bin\bash.exe", r"D:\PortableGit\bin\sh.exe"]);
    let probe: &(dyn Fn(&str) -> bool + Send + Sync) = &is_file;
    let read = || {
        session_shell_path_for(
            &root.path().join("project"),
            &agent,
            std::path::Path::new(r"C:\Users\me"),
            false,
            true,
        )
    };
    let entry = entry_for(&windows_env(&[]), Some(&read), probe);
    assert_eq!(
        entry.get(KERNEL_BASH_ENV).map(String::as_str),
        Some(r"D:\PortableGit\bin\bash.exe")
    );
    assert_eq!(
        entry.get("Path").map(String::as_str),
        Some(format!(r"D:\PortableGit\bin;{SYSTEM32};{GIT_CMD}").as_str())
    );
}

// M-b: Git Bash exports HOME=/c/Users/<user>; win32 resolves home from USERPROFILE, and an
// MSYS HOME is converted, so `~` expands to a drive path the gate accepts.

fn env_getter(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
    let map: HashMap<String, String> = env(pairs);
    move |key: &str| map.get(key).cloned()
}

#[test]
fn resolve_home_dir_prefers_userprofile_and_converts_an_msys_home_on_win32() {
    assert_eq!(
        resolve_home_dir(
            env_getter(&[("USERPROFILE", r"C:\Users\me"), ("HOME", "/c/Users/me")]),
            true
        ),
        r"C:\Users\me"
    );
    assert_eq!(
        resolve_home_dir(env_getter(&[("HOME", "/c/Users/me")]), true),
        r"C:\Users\me"
    );
    assert_eq!(
        resolve_home_dir(
            env_getter(&[("HOME", "/home/me"), ("USERPROFILE", "x")]),
            false
        ),
        "/home/me"
    );
    assert_eq!(resolve_home_dir(env_getter(&[]), true), ".");
}

#[test]
fn tilde_shell_path_under_an_msys_home_expands_to_a_drive_path() {
    let home = resolve_home_dir(env_getter(&[("HOME", "/c/Users/me")]), true);
    assert_eq!(
        settings_shell_path(
            "settings.json",
            r#"{"shellPath":"~/bin/bash.exe"}"#,
            true,
            &home
        )
        .as_deref(),
        Some(r"C:\Users\me\bin\bash.exe")
    );
}

// M-c: a stale context is untrusted instead of a panic, and the trust query is never made.

#[test]
fn trusted_if_active_treats_a_stale_context_as_untrusted_without_asking() {
    assert!(!trusted_if_active(Err("stale"), || panic!(
        "trust must not be read on a stale context"
    )));
    assert!(trusted_if_active(Ok::<(), &str>(()), || true));
    assert!(!trusted_if_active(Ok::<(), &str>(()), || false));
}

// M-e: settings.jsonc parsing through session_shell_path.

#[test]
fn jsonc_settings_accept_comments_trailing_commas_and_comment_markers_in_strings() {
    let content =
        "// leading comment\n{\n  /* block */ \"shellPath\": \"C:\\\\a//b\\\\bash.exe\",\n}\n";
    assert_eq!(
        settings_shell_path("settings.jsonc", content, false, "/home/me").as_deref(),
        Some(r"C:\a//b\bash.exe")
    );
}

#[test]
fn jsonc_settings_keep_escaped_quotes_and_strip_a_bom() {
    let escaped = r#"{"note":"say \"hi\" // not a comment","shellPath":"C:\\q\\bash.exe"}"#;
    assert_eq!(
        settings_shell_path("settings.jsonc", escaped, false, "/home/me").as_deref(),
        Some(r"C:\q\bash.exe")
    );
    let bom = format!("\u{feff}{}", r#"{"shellPath":"C:\\bom\\bash.exe"}"#);
    assert_eq!(
        settings_shell_path("settings.jsonc", &bom, false, "/home/me").as_deref(),
        Some(r"C:\bom\bash.exe")
    );
}

#[test]
fn unterminated_jsonc_block_comment_falls_back_to_settings_json() {
    let (root, agent) = agent_dir_with(
        "settings.jsonc",
        r#"{"shellPath":"C:\\bad\\bash.exe" /* never closed"#,
    );
    std::fs::write(
        agent.join("settings.json"),
        r#"{"shellPath":"C:\\json\\bash.exe"}"#,
    )
    .expect("settings.json");
    assert_eq!(
        session_shell_path_for(
            &root.path().join("project"),
            &agent,
            std::path::Path::new("/home/me"),
            false,
            false,
        )
        .as_deref(),
        Some(r"C:\json\bash.exe")
    );
}

// LOW: SENPI_GIT_BASH_PATH is read case-insensitively, like PATH and ProgramFiles.
#[test]
fn reads_a_lowercase_senpi_git_bash_path_key() {
    let override_bin = r"D:\OverrideGit\bin";
    let override_bash = r"D:\OverrideGit\bin\bash.exe";
    let is_file = windows_disk(&[override_bash, r"D:\OverrideGit\bin\sh.exe"]);
    let probe: &(dyn Fn(&str) -> bool + Send + Sync) = &is_file;
    let entry = entry_for(
        &windows_env(&[("senpi_git_bash_path", override_bash)]),
        None,
        probe,
    );
    assert_eq!(
        entry.get(KERNEL_BASH_ENV).map(String::as_str),
        Some(override_bash)
    );
    assert_eq!(
        entry.get("Path").map(String::as_str),
        Some(format!("{override_bin};{SYSTEM32};{GIT_CMD}").as_str())
    );
}

// LOW: a drive-relative path is not folded into the rooted path of the same drive.
#[test]
fn comparable_keeps_drive_relative_paths_distinct_from_rooted_ones() {
    assert_eq!(comparable("C:tools"), "c:tools");
    assert_eq!(comparable(r"C:\tools"), r"c:\tools");
    assert_ne!(comparable("C:tools"), comparable(r"C:\tools"));
    assert_eq!(comparable(r"C:..\tools"), r"c:..\tools");
}

// LOW: when cwd is home, `~/.omo/settings.json` is the project file, as for the bash tool.
#[test]
fn session_shell_path_reads_home_dot_omo_as_the_project_file_when_cwd_is_home() {
    let root = tempfile::tempdir().expect("tempdir");
    let home = root.path().join("home");
    let agent = root.path().join("agent");
    std::fs::create_dir_all(home.join(".omo")).expect("home config dir");
    std::fs::create_dir_all(&agent).expect("agent dir");
    std::fs::write(
        home.join(".omo").join("settings.json"),
        r#"{"shellPath":"C:\\home\\bash.exe"}"#,
    )
    .expect("home settings");
    std::fs::write(
        agent.join("settings.json"),
        r#"{"shellPath":"C:\\global\\bash.exe"}"#,
    )
    .expect("agent settings");
    assert_eq!(
        session_shell_path(&home, &agent, &home, true).as_deref(),
        Some(r"C:\home\bash.exe")
    );
    assert_eq!(
        session_shell_path(&home, &agent, &home, false).as_deref(),
        Some(r"C:\global\bash.exe")
    );
}

// LOW: promotion keeps relative, UNC and unexpanded `%VAR%` entries in place and in order.
#[test]
fn promotion_retains_relative_unc_and_unexpanded_path_entries_in_order() {
    let inherited = [
        ".",
        r"\\server\share\bin",
        r"%SystemRoot%\system32",
        SYSTEM32,
        GIT_CMD,
    ]
    .join(";");
    let is_file = windows_disk(&[GIT_BASH, SH_EXE]);
    let probe: &(dyn Fn(&str) -> bool + Send + Sync) = &is_file;
    let entry = entry_for(
        &windows_env(&[("Path", &inherited), ("ProgramFiles", r"C:\Program Files")]),
        None,
        probe,
    );
    assert_eq!(
        entry.get("Path").map(String::as_str),
        Some(format!("{GIT_BIN};{inherited}").as_str())
    );
}
