//! Where the shells are: the one bash and PowerShell lookup of every shell runner in the workspace.
//!
//! DIVERGENCE(packages/coding-agent/src/utils/shell.ts, packages/agent/src/harness/env/nodejs.ts):
//! upstream asks `where` on Windows, which searches the current directory first, lists the WSL
//! launchers and answers in the console code page. This port reads the known install locations and
//! `PATH` itself, never takes a program from the current directory and never picks WSL on its own.

use maho_support::program::{ProgramSearch, find_program, windows_path_entries};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Environment variable that names the bash to use, before any lookup.
pub const GIT_BASH_PATH_ENV: &str = "SENPI_GIT_BASH_PATH";

/// The `shellPath` value that asks for the shell of this machine instead of the one the agent
/// brings (senpi#10005). This port bundles no shell, so it means the same as no `shellPath`.
pub const SYSTEM_SHELL: &str = "system";

/// Environment variable that carries the command for a shell whose runtime parses its command line
/// again (Git Bash, MSYS2; senpi#9822).
pub const SHELL_COMMAND_ENV: &str = "SENPI_SHELL_COMMAND";

/// The `bash -c` argument that runs the command from [`SHELL_COMMAND_ENV`]. The variable is unset
/// before the command runs, so no program sees it; the `unset` shares the first line so line numbers
/// stay as they are under `bash -c`. A caller that forgets the variable gets an error.
pub const RUN_COMMAND_FROM_ENV: &str = r#"eval "unset SENPI_SHELL_COMMAND; ${SENPI_SHELL_COMMAND?senpi: the command was not passed in SENPI_SHELL_COMMAND}""#;

/// What to start a shell with so that it runs `command`: the arguments, and what else carries the
/// command (stdin for the WSL launcher, the named environment variable for Cygwin shells).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellInvocation {
    pub args: Vec<String>,
    pub env: Option<(&'static str, String)>,
    pub stdin: Option<String>,
}

/// `shellInvocation` of `windows-bash.ts`: `command_transport` is `Some("stdin")` for the WSL
/// launcher, `Some("env")` for a Cygwin shell, and `None` (argv) for every other shell.
pub fn shell_invocation(
    args: &[String],
    command_transport: Option<&str>,
    command: &str,
) -> ShellInvocation {
    match command_transport {
        Some("stdin") => ShellInvocation {
            args: args.to_vec(),
            env: None,
            stdin: Some(command.to_owned()),
        },
        Some("env") => ShellInvocation {
            args: args.to_vec(),
            env: Some((SHELL_COMMAND_ENV, command.to_owned())),
            stdin: None,
        },
        _ => {
            let mut args = args.to_vec();
            args.push(command.to_owned());
            ShellInvocation {
                args,
                env: None,
                stdin: None,
            }
        }
    }
}

/// Puts the shell's command variable in a child environment map (senpi#9822). Windows names are
/// case-insensitive, so a map that already holds another spelling of the name loses it first: a
/// later entry that differs only in case would otherwise reach the child too and decide what runs.
pub fn put_shell_command_env(env: &mut BTreeMap<String, String>, name: &str, value: &str) {
    env.retain(|key, _| !key.eq_ignore_ascii_case(name));
    env.insert(name.to_owned(), value.to_owned());
}

/// Whether `shell` is a bash or sh built on Cygwin (Git Bash, MSYS2) on a Windows host: its runtime
/// parses the command line again, cutting a quoted argument near 8 KB without an error and turning
/// `\\` into `\` (senpi#9822). A bash below `WindowsApps` may start WSL, which does not get the
/// Windows environment.
pub fn is_cygwin_shell(shell: &str) -> bool {
    is_cygwin_shell_on(shell, cfg!(windows))
}

/// [`is_cygwin_shell`] for a caller that says whether the host is Windows, so tests run everywhere.
pub fn is_cygwin_shell_on(shell: &str, windows: bool) -> bool {
    if !windows || is_wsl_launcher(shell) {
        return false;
    }
    let path = shell.replace('/', "\\").to_lowercase();
    let file = path.rsplit('\\').next().unwrap_or_default();
    let is_bash = file == "bash" || file == "bash.exe" || file == "sh" || file == "sh.exe";
    is_bash && !path.contains("\\windowsapps\\")
}

/// What the Windows lookup reads from the machine. Paths are text, so tests run on every host.
pub struct WindowsSearch<'a> {
    pub env: &'a dyn Fn(&str) -> Option<OsString>,
    /// The current directory, whose files are never used.
    pub cwd: &'a str,
    /// Whether a path is an existing file.
    pub exists: &'a dyn Fn(&str) -> bool,
}

/// Which step of [`find_windows_bash`] found the shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BashSource {
    ProgramFiles,
    ProgramFilesX86,
    /// Git for Windows installed for one user.
    PerUser,
    Scoop,
    /// `PATH`: a `bash.exe`, or the one that belongs to a `git.exe`.
    Path,
}

/// Outcome of [`find_windows_bash`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BashSearch {
    pub found: Option<(String, BashSource)>,
    /// The install locations looked at and the `bash.exe` files met on `PATH`, in order.
    pub checked: Vec<String>,
    /// A WSL launcher was met and skipped.
    pub skipped_wsl: bool,
}

impl BashSearch {
    /// The shell found, or the message for the user. `shell_path_option` says how the caller's user
    /// names a shell explicitly.
    pub fn shell(&self, shell_path_option: &str) -> Result<&str, String> {
        if let Some((bash, _)) = &self.found {
            return Ok(bash);
        }
        let searched: Vec<String> = self
            .checked
            .iter()
            .map(|path| format!("  {path}"))
            .collect();
        let mut message = format!(
            "No bash shell found. Options:\n  1. Install Git for Windows: https://git-scm.com/download/win\n  2. Add your bash to PATH (Cygwin, MSYS2, etc.)\n  3. {shell_path_option}\n\nSearched Git Bash in:\n{}",
            searched.join("\n")
        );
        if self.skipped_wsl {
            message.push_str(
                "\n\nWSL bash was found but is not used automatically. Set \"shellPath\" to use it.",
            );
        }
        Err(message)
    }
}

/// The shell named by [`GIT_BASH_PATH_ENV`], used as given; `Err` when it names a missing file.
pub fn configured_bash(
    env: &dyn Fn(&str) -> Option<OsString>,
    exists: &dyn Fn(&str) -> bool,
) -> Option<Result<String, String>> {
    let path = env(GIT_BASH_PATH_ENV).filter(|path| !path.is_empty())?;
    let path = path.to_string_lossy().into_owned();
    Some(if exists(&path) {
        Ok(path)
    } else {
        Err(format!(
            "{GIT_BASH_PATH_ENV} points to a missing shell: {path}"
        ))
    })
}

/// Find a bash on Windows: Git for Windows for all users, then for this user, then the Git that
/// `PATH` names, then scoop's, then any other `bash.exe` on `PATH` that is not a WSL launcher.
pub fn find_windows_bash(search: &WindowsSearch<'_>) -> BashSearch {
    let var = |name: &str| {
        (search.env)(name)
            .filter(|value| !value.is_empty())
            .map(|value| value.to_string_lossy().into_owned())
    };
    // A program started with a reduced environment can lack the ProgramFiles variables.
    let mut locations = vec![
        (
            var("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".to_owned()) + r"\Git",
            BashSource::ProgramFiles,
        ),
        (
            var("ProgramFiles(x86)").unwrap_or_else(|| r"C:\Program Files (x86)".to_owned())
                + r"\Git",
            BashSource::ProgramFilesX86,
        ),
    ];
    if let Some(local) = var("LOCALAPPDATA") {
        locations.push((local + r"\Programs\Git", BashSource::PerUser));
    }
    let directories = searched_directories(search);
    locations.extend(
        directories
            .iter()
            .filter(|dir| (search.exists)(&format!(r"{dir}\git.exe")))
            .filter_map(|dir| git_root(dir))
            .map(|root| (root.to_owned(), BashSource::Path)),
    );
    if let Some(home) = var("USERPROFILE") {
        locations.push((home + r"\scoop\apps\git\current", BashSource::Scoop));
    }

    let mut result = BashSearch::default();
    for (root, source) in locations {
        let bash = format!(r"{root}\bin\bash.exe");
        if result.checked.contains(&bash) {
            continue;
        }
        result.checked.push(bash.clone());
        if (search.exists)(&bash) {
            result.found = Some((bash, source));
            return result;
        }
    }
    for dir in &directories {
        let bash = format!(r"{dir}\bash.exe");
        if result.checked.contains(&bash) || !(search.exists)(&bash) {
            continue;
        }
        result.checked.push(bash.clone());
        if is_wsl_launcher(&bash) {
            result.skipped_wsl = true;
            continue;
        }
        result.found = Some((bash, BashSource::Path));
        return result;
    }
    result
}

/// The first `file_name` (with its extension) on `PATH`, never one from the current directory.
pub fn find_on_windows_path(file_name: &str, search: &WindowsSearch<'_>) -> Option<String> {
    searched_directories(search)
        .into_iter()
        .map(|dir| format!(r"{dir}\{file_name}"))
        .find(|path| (search.exists)(path))
}

/// Git's own shell for the `bin\bash.exe` launcher of a Git installation, when it has one.
///
/// The launcher may exit before the shell, losing the live tree root needed to end descendants
/// that hold stdout and stderr open.
pub fn shell_behind_git_launcher(bash: &str, exists: &dyn Fn(&str) -> bool) -> String {
    const LAUNCHER: &str = r"\bin\bash.exe";
    // A `PATH` entry may spell this with `/` or in any case; neither rewrite moves a byte.
    bash.replace('/', "\\")
        .to_ascii_lowercase()
        .ends_with(LAUNCHER)
        .then(|| {
            let root = &bash[..bash.len() - LAUNCHER.len()];
            format!(r"{root}\usr\bin\bash.exe")
        })
        .filter(|shell| exists(shell))
        .unwrap_or_else(|| bash.to_owned())
}

/// [`find_windows_bash`] on this machine.
pub fn find_system_windows_bash() -> BashSearch {
    with_system_search(find_windows_bash)
}

/// [`find_on_windows_path`] on this machine.
pub fn find_on_system_windows_path(file_name: &str) -> Option<String> {
    with_system_search(|search| find_on_windows_path(file_name, search))
}

/// `/bin/bash`, else the bash on `PATH`.
pub fn find_system_unix_bash() -> Option<String> {
    if Path::new("/bin/bash").exists() {
        return Some("/bin/bash".to_owned());
    }
    let bash = find_program(
        "bash",
        &ProgramSearch {
            env: &|name| std::env::var_os(name),
            cwd: &current_directory(),
            windows: false,
        },
    )?;
    Some(bash.to_string_lossy().into_owned())
}

fn with_system_search<T>(find: impl FnOnce(&WindowsSearch<'_>) -> T) -> T {
    find(&WindowsSearch {
        env: &|name| std::env::var_os(name),
        cwd: &current_directory().to_string_lossy(),
        exists: &|path| Path::new(path).is_file(),
    })
}

/// Empty when the directory is gone: then it holds no program either.
fn current_directory() -> PathBuf {
    std::env::current_dir().unwrap_or_default()
}

/// The absolute `PATH` directories without a trailing separator. Empty and relative entries mean the
/// current directory or one below it, so a repository could supply the program through them; an
/// absolute entry below it is the user's own choice.
fn searched_directories(search: &WindowsSearch<'_>) -> Vec<String> {
    let cwd = comparable_directory(search.cwd);
    windows_path_entries(search.env)
        .into_iter()
        .map(|dir| dir.to_string_lossy().into_owned())
        .filter(|dir| is_absolute_windows_path(dir) && comparable_directory(dir) != cwd)
        .map(|dir| dir.trim_end_matches(['\\', '/']).to_owned())
        .collect()
}

fn is_absolute_windows_path(path: &str) -> bool {
    let is_separator = |byte: &u8| matches!(byte, b'\\' | b'/');
    match path.as_bytes() {
        [drive, b':', separator, ..] => drive.is_ascii_alphabetic() && is_separator(separator),
        [first, second, ..] => is_separator(first) && is_separator(second),
        _ => false,
    }
}

fn comparable_directory(path: &str) -> String {
    let path = path.replace('/', "\\").to_lowercase();
    let mut path = path.as_str();
    while let Some(shorter) = path.strip_suffix(r"\.").or_else(|| path.strip_suffix('\\')) {
        path = shorter;
    }
    path.to_owned()
}

/// The installation a `git.exe` directory belongs to: Git puts `cmd` or `bin` on `PATH`.
fn git_root(dir: &str) -> Option<&str> {
    let (root, name) = dir.rsplit_once(['\\', '/'])?;
    (name.eq_ignore_ascii_case("cmd") || name.eq_ignore_ascii_case("bin")).then_some(root)
}

/// The `bash` files Windows ships to start WSL: its own launcher (`System32`, `Sysnative`)
/// or the Store WSL app execution alias (`Microsoft\WindowsApps`), which runs the same legacy
/// entry point (senpi f25589123a, senpi#9822). The extension is optional, like
/// [`is_cygwin_shell_on`], so an extensionless `bash` in those directories is not taken for a
/// Cygwin shell.
pub fn is_wsl_launcher(path: &str) -> bool {
    let normalized = path.replace('/', "\\").to_ascii_lowercase();
    let normalized = normalized
        .strip_prefix(r"\\?\")
        .unwrap_or(normalized.as_str());
    let segments: Vec<&str> = normalized
        .split('\\')
        .filter(|segment| !segment.is_empty())
        .collect();
    let Some((file, dir)) = segments.split_last() else {
        return false;
    };
    if *file != "bash" && *file != "bash.exe" {
        return false;
    }
    if dir.ends_with(&["microsoft", "windowsapps"]) {
        return true;
    }
    matches!(
        dir,
        [drive, windows, sub]
            if drive.len() == 2
                && drive.as_bytes()[0].is_ascii_alphabetic()
                && drive.as_bytes()[1] == b':'
                && *windows == "windows"
                && (*sub == "system32" || *sub == "sysnative")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPO: &str = r"C:\work\repo";
    const SYSTEM32_BASH: &str = r"C:\Windows\System32\bash.exe";

    /// A Windows machine with these variables and files, started in [`REPO`].
    fn on_machine<T>(
        vars: &[(&str, &str)],
        files: &[&str],
        find: impl FnOnce(&WindowsSearch<'_>) -> T,
    ) -> T {
        find(&WindowsSearch {
            env: &|name| {
                vars.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| OsString::from(value))
            },
            cwd: REPO,
            exists: &|path| files.contains(&path),
        })
    }

    fn found(vars: &[(&str, &str)], files: &[&str]) -> Option<(String, BashSource)> {
        on_machine(vars, files, find_windows_bash).found
    }

    #[test]
    fn per_user_git_is_chosen_over_wsl() {
        let git = r"C:\Users\me\AppData\Local\Programs\Git\bin\bash.exe";
        assert_eq!(
            found(
                &[
                    ("ProgramFiles", r"C:\Program Files"),
                    ("LOCALAPPDATA", r"C:\Users\me\AppData\Local"),
                    ("PATH", r"C:\Windows\System32"),
                ],
                &[SYSTEM32_BASH, git],
            ),
            Some((git.to_owned(), BashSource::PerUser))
        );
    }

    #[test]
    fn install_locations_are_tried_in_order() {
        let vars = [
            ("ProgramFiles", r"D:\Programs"),
            ("ProgramFiles(x86)", r"D:\Programs32"),
            ("LOCALAPPDATA", r"C:\Users\me\AppData\Local"),
        ];
        let all = [
            (r"D:\Programs\Git\bin\bash.exe", BashSource::ProgramFiles),
            (
                r"D:\Programs32\Git\bin\bash.exe",
                BashSource::ProgramFilesX86,
            ),
            (
                r"C:\Users\me\AppData\Local\Programs\Git\bin\bash.exe",
                BashSource::PerUser,
            ),
        ];
        for (index, (path, source)) in all.iter().enumerate() {
            let files: Vec<&str> = all[index..].iter().map(|(path, _)| *path).collect();
            assert_eq!(found(&vars, &files), Some(((*path).to_owned(), *source)));
        }
    }

    #[test]
    fn default_program_files_are_searched_without_the_variables() {
        let git = r"C:\Program Files\Git\bin\bash.exe";
        assert_eq!(
            found(&[], &[git]),
            Some((git.to_owned(), BashSource::ProgramFiles))
        );
    }

    #[test]
    fn wsl_only_machine_gets_an_error_that_says_what_to_do() {
        for launcher in [
            SYSTEM32_BASH,
            r"C:\Windows\Sysnative\bash.exe",
            r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\bash.exe",
        ] {
            let dir = launcher.strip_suffix(r"\bash.exe").expect("launcher");
            let search = on_machine(&[("PATH", dir)], &[launcher], find_windows_bash);
            assert_eq!(search.found, None, "{launcher}");
            assert!(search.skipped_wsl, "{launcher}");
            let message = search
                .shell("Set shellPath in settings.json")
                .expect_err("no usable bash");
            for part in [
                "Install Git for Windows",
                "3. Set shellPath in settings.json",
                r"C:\Program Files\Git\bin\bash.exe",
                "Set \"shellPath\" to use it.",
            ] {
                assert!(message.contains(part), "{part}: {message}");
            }
        }
    }

    #[test]
    fn wsl_is_not_mentioned_when_there_is_none() {
        let search = on_machine(&[], &[], find_windows_bash);
        let message = search.shell("Set it").expect_err("no bash");
        assert!(!message.contains("WSL"), "{message}");
    }

    #[test]
    fn programs_in_the_current_directory_are_ignored() {
        let files = [
            r"C:\work\repo\bash.exe",
            r"C:\work\repo\.\bash.exe",
            r"C:\work\repo\pwsh.exe",
            r".\bash.exe",
            r".\pwsh.exe",
            r"bash.exe",
            r"tools\bash.exe",
            r"\bash.exe",
        ];
        for path in [
            "",
            ";",
            ".",
            "tools",
            r"\",
            "C:",
            r"C:\work\repo",
            "c:/Work/Repo/",
            r"C:\work\repo\.",
        ] {
            assert_eq!(found(&[("PATH", path)], &files), None, "{path:?}");
            assert_eq!(
                on_machine(&[("PATH", path)], &files, |search| {
                    find_on_windows_path("pwsh.exe", search)
                }),
                None,
                "{path:?}"
            );
        }
    }

    #[test]
    fn path_scan_goes_past_the_current_directory_and_wsl() {
        let msys = r"D:\msys64\usr\bin\bash.exe";
        assert_eq!(
            found(
                &[(
                    "Path",
                    r#".;C:\work\repo;C:\Windows\System32;"D:\msys64\usr\bin\""#
                )],
                &[r"C:\work\repo\bash.exe", SYSTEM32_BASH, msys],
            ),
            Some((msys.to_owned(), BashSource::Path))
        );
    }

    #[test]
    fn non_ascii_install_paths_are_found() {
        let per_user = r"C:\사용자\홍길동\AppData\Local\Programs\Git\bin\bash.exe";
        assert_eq!(
            found(
                &[("LOCALAPPDATA", r"C:\사용자\홍길동\AppData\Local")],
                &[per_user]
            ),
            Some((per_user.to_owned(), BashSource::PerUser))
        );
        let on_path = r"C:\도구\bash.exe";
        assert_eq!(
            found(&[("PATH", r"C:\도구")], &[on_path]),
            Some((on_path.to_owned(), BashSource::Path))
        );
    }

    #[test]
    fn git_on_path_leads_to_its_bash() {
        for dir in ["cmd", "bin"] {
            let git = format!(r"D:\Git\{dir}\git.exe");
            let path = format!(r"C:\Windows\System32;D:\Git\{dir}\");
            assert_eq!(
                found(
                    &[("PATH", path.as_str())],
                    &[SYSTEM32_BASH, git.as_str(), r"D:\Git\bin\bash.exe"],
                ),
                Some((r"D:\Git\bin\bash.exe".to_owned(), BashSource::Path)),
                "{dir}"
            );
        }
    }

    #[test]
    fn scoop_git_is_found_behind_its_shims() {
        let bash = r"C:\Users\me\scoop\apps\git\current\bin\bash.exe";
        assert_eq!(
            found(
                &[
                    ("USERPROFILE", r"C:\Users\me"),
                    ("PATH", r"C:\Users\me\scoop\shims"),
                ],
                &[r"C:\Users\me\scoop\shims\git.exe", bash],
            ),
            Some((bash.to_owned(), BashSource::Scoop))
        );
    }

    #[test]
    fn configured_bash_is_used_as_given() {
        let configured = |value: &'static str| {
            configured_bash(
                &|name| (name == GIT_BASH_PATH_ENV).then(|| OsString::from(value)),
                &|path| path == SYSTEM32_BASH,
            )
        };
        assert_eq!(
            configured(SYSTEM32_BASH),
            Some(Ok(SYSTEM32_BASH.to_owned()))
        );
        assert_eq!(configured(""), None);
        assert_eq!(
            configured(r"D:\gone\bash.exe"),
            Some(Err(
                r"SENPI_GIT_BASH_PATH points to a missing shell: D:\gone\bash.exe".to_owned()
            ))
        );
    }

    #[test]
    fn git_launcher_is_replaced_only_by_an_existing_shell() {
        let launcher = r"C:\Program Files\Git\bin\bash.exe";
        let shell = r"C:\Program Files\Git\usr\bin\bash.exe";
        assert_eq!(
            shell_behind_git_launcher(launcher, &|path| path == shell),
            shell
        );
        assert_eq!(shell_behind_git_launcher(launcher, &|_| false), launcher);
        assert_eq!(
            shell_behind_git_launcher(r"D:/Git/BIN\bash.exe", &|_| true),
            r"D:/Git\usr\bin\bash.exe"
        );
        let msys = r"D:\msys64\usr\bin\bash.exe";
        assert_eq!(shell_behind_git_launcher(msys, &|path| path == msys), msys);
    }

    #[test]
    fn cygwin_shells_take_their_command_from_the_environment_on_windows() {
        // senpi#9822: Git Bash and MSYS2 parse the command line again; a bash below
        // WindowsApps may start WSL, which does not receive the Windows environment.
        for shell in [
            r"C:\Program Files\Git\bin\bash.exe",
            r"C:\Program Files\Git\bin\sh.exe",
            r"D:/msys64/usr/bin/bash",
            r"C:\tools\sh",
        ] {
            assert!(is_cygwin_shell_on(shell, true), "{shell}");
            assert!(!is_cygwin_shell_on(shell, false), "{shell}");
        }
        for shell in [
            r"C:\Program Files\WindowsApps\Ubuntu\bash.exe",
            r"C:\Users\u\AppData\Local\Microsoft\WindowsApps\bash.exe",
            r"C:\Users\u\AppData\Local\Microsoft\WindowsApps\bash",
            r"C:\tools\zsh.exe",
            r"C:\Windows\System32\bash.exe",
            r"C:\Windows\System32\bash",
            r"C:\Windows\Sysnative\bash",
        ] {
            assert!(!is_cygwin_shell_on(shell, true), "{shell}");
        }
    }

    /// senpi f25589123a, senpi#9822: the Store WSL alias is a WSL launcher like the ones Windows
    /// ships, also behind an extended-length prefix; a real bash that only looks similar is not.
    #[test]
    fn the_store_wsl_alias_is_a_wsl_launcher() {
        for launcher in [
            r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\bash.exe",
            r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\bash",
            r"C:/Users/me/AppData/Local/Microsoft/WindowsApps/bash.exe",
            r"\\?\C:\Users\me\AppData\Local\Microsoft\WindowsApps\bash.exe",
            SYSTEM32_BASH,
            r"C:\Windows\System32\bash",
            r"\\?\C:\Windows\System32\bash.exe",
            r"C:\Windows\\System32\bash.exe",
            r"C:/windows/sysnative/bash.exe",
            r"C:\Windows\Sysnative\bash",
            r"C:\Users\me\AppData\Local\Microsoft\\WindowsApps\\bash.exe",
        ] {
            assert!(is_wsl_launcher(launcher), "{launcher}");
        }
        for real in [
            r"C:\Program Files\Git\bin\bash.exe",
            r"/bin/bash",
            r"C:\Users\me\AppData\Local\Programs\Git\bin\bash.exe",
            r"C:\Windows\System32\bash.exe.bak",
            r"C:\fake\windows\system32\bash.exe\wrapper",
            r"C:\fake\windows\system32\bash.exe",
        ] {
            assert!(!is_wsl_launcher(real), "{real}");
        }
    }

    /// A Store WSL alias on `PATH` before a real bash is skipped, and the real bash is chosen.
    #[test]
    fn a_store_alias_on_path_is_skipped_for_a_real_bash() {
        let real = r"D:\msys64\usr\bin\bash.exe";
        assert_eq!(
            found(
                &[(
                    "PATH",
                    r"C:\Users\me\AppData\Local\Microsoft\WindowsApps;D:\msys64\usr\bin"
                )],
                &[
                    r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\bash.exe",
                    real
                ],
            ),
            Some((real.to_owned(), BashSource::Path))
        );
    }

    #[test]
    fn a_shell_invocation_carries_the_command_by_transport() {
        let args = vec!["-c".to_owned()];
        assert_eq!(
            shell_invocation(&args, None, "echo hi"),
            ShellInvocation {
                args: vec!["-c".to_owned(), "echo hi".to_owned()],
                env: None,
                stdin: None,
            }
        );
        let stdin = shell_invocation(&["-s".to_owned()], Some("stdin"), "echo hi");
        assert_eq!(stdin.args, ["-s"]);
        assert_eq!(stdin.stdin.as_deref(), Some("echo hi"));
        assert!(stdin.env.is_none());
        let env = shell_invocation(
            &["-c".to_owned(), RUN_COMMAND_FROM_ENV.to_owned()],
            Some("env"),
            "echo hi",
        );
        assert_eq!(env.args, ["-c", RUN_COMMAND_FROM_ENV]);
        assert_eq!(env.env, Some((SHELL_COMMAND_ENV, "echo hi".to_owned())));
        assert!(env.stdin.is_none());
    }
}
