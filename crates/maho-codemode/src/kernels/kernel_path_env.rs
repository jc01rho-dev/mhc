//! Port of senpi `extension/kernel-path-env.ts` (senpi#3989, fixes omo#10894 and senpi#3990).
//!
//! A bare `bash` in an eval cell resolves through the kernel's PATH, where a default Git for
//! Windows install lists only `Git\cmd`, so `System32\bash.exe` (the WSL launcher) won and
//! booted WSL. Kernel children get the bash the bash tool runs: its Git `bin` directory first
//! on PATH when it may be promoted (senpi#3989 security read), and its path named in
//! [`KERNEL_BASH_ENV`] on win32, empty when there is none so an inherited value never applies.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use maho_agent::shell_lookup::SYSTEM_SHELL;

pub const KERNEL_BASH_ENV: &str = "SENPI_KERNEL_BASH";
pub const GIT_BASH_PATH_ENV: &str = "SENPI_GIT_BASH_PATH";

const SHELLS: [&str; 2] = ["bash.exe", "sh.exe"];
const SYSTEM32_TOOLS: [&str; 3] = ["find.exe", "sort.exe", "timeout.exe"];
const MAX_PARENT_CONFIG_SEARCH_DEPTH: usize = 100;

/// The resolved bash for the kernels: its path and whether its directory may go first on PATH.
/// Only the Git for Windows install or a configured path may be promoted; a bash found on PATH
/// is named, never promoted (senpi#3989 security read).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KernelBash {
    pub path: String,
    pub promotable: bool,
}

/// Inputs to [`kernel_shell_env`], mirroring upstream `KernelPathEnvOptions`.
#[derive(Default)]
pub struct KernelShellEnvOptions<'a> {
    /// Reads the `shellPath` setting the bash tool uses; called only on win32.
    pub read_shell_path: Option<&'a (dyn Fn() -> Option<String> + Send + Sync)>,
    /// The host environment the entry is computed over. Defaults to the process environment.
    pub env: Option<&'a HashMap<String, String>>,
    /// Whether candidates count as files. Defaults to a filesystem probe.
    pub is_file: Option<&'a (dyn Fn(&str) -> bool + Send + Sync)>,
    /// Whether this host is win32. Defaults to the compile-time target.
    pub windows: Option<bool>,
}

/// The `shellPath` this session's bash tool reads, from `ctx` (upstream `sessionShellPath`:
/// agent dir, plus project settings only when the project is trusted). A stale context (its
/// session already gone) never panics here: it counts as untrusted, so the result is the
/// agent-dir setting alone.
pub fn session_shell_path_from_context(ctx: &maho_ext_api::ExtensionContext) -> Option<String> {
    let trusted = match ctx.session_manager.extension_context_actions() {
        Some(actions) => {
            trusted_if_active(actions.assert_active(), || actions.is_project_trusted())
        }
        None => (ctx.is_project_trusted_fn)(),
    };
    session_shell_path(&ctx.cwd, &ctx.agent_dir, &home_dir_path(), trusted)
}

/// Project trust for a context whose liveness check returned `active`: a stale context is
/// untrusted rather than a panic, so shell-path resolution falls back to the agent dir.
pub fn trusted_if_active<E>(active: Result<(), E>, trusted: impl FnOnce() -> bool) -> bool {
    active.is_ok() && trusted()
}

fn home_dir_path() -> PathBuf {
    PathBuf::from(home_dir_string())
}

/// The `shellPath` the session's bash tool reads: this session's agent dir, and project
/// settings only when the project is trusted (upstream `sessionShellPath`).
pub fn session_shell_path(
    cwd: &Path,
    agent_dir: &Path,
    home_dir: &Path,
    project_trusted: bool,
) -> Option<String> {
    session_shell_path_for(cwd, agent_dir, home_dir, project_trusted, cfg!(windows))
}

/// [`session_shell_path`] with the win32 value normalization selectable, so settings-file
/// cases (MSYS drives, `~`, file URLs) are testable on any host.
pub fn session_shell_path_for(
    cwd: &Path,
    agent_dir: &Path,
    home_dir: &Path,
    project_trusted: bool,
    windows: bool,
) -> Option<String> {
    let home = home_dir.to_string_lossy();
    if project_trusted {
        // Same rule as maho-core's get_settings_directory, which the bash tool reads: the nearest
        // `.omo` below home, else `<cwd>/.omo`. When cwd is home itself the search stops at once
        // and `~/.omo/settings.json` serves as the project file, exactly as for the bash tool.
        let dir = nearest_project_settings_dir(cwd, home_dir).unwrap_or_else(|| cwd.join(".omo"));
        if let Some(value) = read_shell_path_in_dir(&dir, windows, &home) {
            return Some(value);
        }
    }
    read_shell_path_in_dir(agent_dir, windows, &home)
}

fn read_shell_path_in_dir(dir: &Path, windows: bool, home_dir: &str) -> Option<String> {
    for name in ["settings.jsonc", "settings.json"] {
        let path = dir.join(name);
        if !path.is_file() {
            continue;
        }
        let value = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| parse_settings_object(&raw))
            .and_then(|settings| {
                settings
                    .get("shellPath")
                    .and_then(|v| v.as_str().map(str::to_owned))
            });
        if let Some(value) = value {
            return Some(normalize_shell_path_value(&value, windows, home_dir));
        }
    }
    None
}

/// Maho-core `parseSettingsJson` subset: strip comments and trailing commas outside strings.
fn parse_settings_object(raw: &str) -> Option<serde_json::Map<String, serde_json::Value>> {
    let chars: Vec<char> = raw
        .strip_prefix('\u{feff}')
        .unwrap_or(raw)
        .chars()
        .collect();
    let mut without_comments: Vec<char> = Vec::with_capacity(chars.len());
    let mut in_string = false;
    let mut escaped = false;
    let mut index = 0usize;
    while index < chars.len() {
        let character = chars[index];
        let next = chars.get(index + 1).copied();
        if in_string {
            without_comments.push(character);
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        if character == '"' {
            in_string = true;
            without_comments.push(character);
            index += 1;
            continue;
        }
        if character == '/' && next == Some('/') {
            without_comments.push(' ');
            without_comments.push(' ');
            index += 2;
            while index < chars.len() && chars[index] != '\n' && chars[index] != '\r' {
                without_comments.push(' ');
                index += 1;
            }
            if index < chars.len() {
                without_comments.push(chars[index]);
            }
            index += 1;
            continue;
        }
        if character == '/' && next == Some('*') {
            without_comments.push(' ');
            without_comments.push(' ');
            index += 2;
            let mut closed = false;
            while index < chars.len() {
                if chars[index] == '*' && chars.get(index + 1) == Some(&'/') {
                    without_comments.push(' ');
                    without_comments.push(' ');
                    index += 2;
                    closed = true;
                    break;
                }
                without_comments.push(if chars[index] == '\n' || chars[index] == '\r' {
                    chars[index]
                } else {
                    ' '
                });
                index += 1;
            }
            if !closed {
                return None;
            }
            continue;
        }
        without_comments.push(character);
        index += 1;
    }
    let mut normalized = without_comments;
    in_string = false;
    escaped = false;
    let mut index = 0usize;
    while index < normalized.len() {
        let character = normalized[index];
        if in_string {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        if character == '"' {
            in_string = true;
            index += 1;
            continue;
        }
        if character != ',' {
            index += 1;
            continue;
        }
        let mut next_index = index + 1;
        while next_index < normalized.len() && normalized[next_index].is_whitespace() {
            next_index += 1;
        }
        if matches!(normalized.get(next_index), Some('}') | Some(']')) {
            normalized[index] = ' ';
        }
        index += 1;
    }
    let text: String = normalized.into_iter().collect();
    match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(serde_json::Value::Object(object)) => Some(object),
        _ => None,
    }
}

/// `getShellPath` normalization (`normalizePath`): `~` expansion, `file:` URLs, and the
/// Windows drive-path form. Duplicated from maho-core's copy so this crate gains no new
/// dependency on it; values the bash tool refuses stay refused downstream.
///
/// Exposed for tests so the win32 string logic can be exercised on any host: `windows`
/// selects the win32 conversion (and the drive-form `~\` join) as if the host were win32,
/// and `home_dir` replaces the process home. Production passes `cfg!(windows)` and the
/// resolved home (see [`session_shell_path`] and [`resolve_home_dir`]).
pub fn normalize_shell_path_value(value: &str, windows: bool, home_dir: &str) -> String {
    let normalized = if windows {
        normalize_windows_shell_path(value)
    } else {
        value.to_owned()
    };
    if normalized == "~" {
        return home_dir.to_owned();
    }
    if let Some(rest) = normalized.strip_prefix("~/") {
        // On win32 the rest's separators canonicalize to backslashes (maho-core does the same);
        // off win32 the join keeps the host form.
        let rest = if windows {
            rest.replace('/', "\\")
        } else {
            rest.to_owned()
        };
        return join_with_home(home_dir, &rest);
    }
    if normalized.strip_prefix("~\\").is_some() && windows {
        let rest = &normalized[2..];
        return join_with_home(home_dir, rest);
    }
    if let Some(rest) = normalized.strip_prefix("file://") {
        // win32: a file URL names a drive path (`file:///D:/x`, `file://D:/x`) or an MSYS one
        // (`file:///mnt/d/x`); the configured-path conversion turns each into `D:\x` so the
        // local-drive gate in resolve_kernel_bash accepts it. Off win32 the URL path is kept.
        return if windows {
            normalize_configured_bash_path(&normalized)
        } else {
            rest.to_owned()
        };
    }
    normalized
}

fn join_with_home(home_dir: &str, rest: &str) -> String {
    if home_dir.ends_with(['\\', '/']) {
        format!("{home_dir}{rest}")
    } else if home_dir.is_empty() {
        rest.to_owned()
    } else {
        format!("{home_dir}\\{rest}")
    }
}

fn home_dir_string() -> String {
    resolve_home_dir(maho_ext_api::process_env::var, cfg!(windows))
}

/// The home `~` expands to. On win32 it is `USERPROFILE` (Node's `os.homedir()`), falling
/// back to `HOME` converted from its MSYS form: Git Bash exports `HOME=/c/Users/<user>`,
/// which would otherwise expand `~/x` to `/c/...` and fail the local-drive gate. Off win32
/// it is `HOME`, then `USERPROFILE`.
pub fn resolve_home_dir(get: impl Fn(&str) -> Option<String>, windows: bool) -> String {
    let non_empty = |key: &str| get(key).filter(|value| !value.is_empty());
    let home = if windows {
        non_empty("USERPROFILE")
            .or_else(|| non_empty("HOME").map(|home| normalize_windows_shell_path(&home)))
    } else {
        non_empty("HOME").or_else(|| non_empty("USERPROFILE"))
    };
    home.unwrap_or_else(|| ".".to_owned())
}

/// `normalizeWindowsShellPath`: convert Git Bash/MSYS/Cygwin/WSL drive paths.
fn normalize_windows_shell_path(file_path: &str) -> String {
    if !file_path.starts_with('/') || file_path.starts_with("//") || file_path.contains('\\') {
        return file_path.to_owned();
    }
    let rest = file_path.strip_prefix('/').unwrap_or(file_path);
    let rest = rest
        .strip_prefix("mnt/")
        .or_else(|| rest.strip_prefix("cygdrive/"))
        .unwrap_or(rest);
    let Some(drive) = rest.chars().next().filter(|c| c.is_ascii_alphabetic()) else {
        return file_path.to_owned();
    };
    let suffix = &rest[drive.len_utf8()..];
    if !suffix.is_empty() && !suffix.starts_with('/') {
        return file_path.to_owned();
    }
    let suffix = suffix
        .strip_prefix('/')
        .unwrap_or(suffix)
        .replace('/', "\\");
    if suffix.is_empty() {
        format!("{}:\\", drive.to_ascii_uppercase())
    } else {
        format!("{}:\\{}", drive.to_ascii_uppercase(), suffix)
    }
}

/// The nearest ancestor project config dir (`.omo`), stopping at the home dir, mirroring
/// maho-core's `findNearestParentConfigDir` over the fork's `.omo` config dir.
fn nearest_project_settings_dir(cwd: &Path, home_dir: &Path) -> Option<PathBuf> {
    let home = home_dir.to_string_lossy();
    for dir in cwd.ancestors().take(MAX_PARENT_CONFIG_SEARCH_DEPTH + 1) {
        // win32 paths compare case-insensitively and across separator styles.
        let at_home = if cfg!(windows) {
            same_dir(&dir.to_string_lossy(), &home)
        } else {
            dir == home_dir
        };
        if at_home {
            return None;
        }
        let candidate = dir.join(".omo");
        if candidate.is_dir() {
            return Some(candidate);
        }
    }
    None
}

/// Shell environment override for every kernel child, or an empty map when the inherited one
/// is already right. On win32 `SENPI_KERNEL_BASH` is always set (empty when there is no bash),
/// so a value the host inherited never reaches the kernel.
pub fn kernel_shell_env(options: &KernelShellEnvOptions<'_>) -> HashMap<String, String> {
    kernel_shell_env_with_bun(options, |env| env.clone())
}

/// [`kernel_shell_env`] with the bundled-bun PATH step (upstream `withBundledBunCommands`)
/// applied first. The fork bundles no bun directory into kernel PATHs today, so production
/// passes the identity step; tests use it to prove composition order.
pub fn kernel_shell_env_with_bun(
    options: &KernelShellEnvOptions<'_>,
    with_bundled_bun: impl FnOnce(&HashMap<String, String>) -> HashMap<String, String>,
) -> HashMap<String, String> {
    let captured;
    let base_owned;
    let base: &HashMap<String, String> = match options.env {
        Some(env) => {
            base_owned = with_bundled_bun(env);
            &base_owned
        }
        None => {
            captured = maho_ext_api::process_env::vars().into_iter().collect();
            base_owned = with_bundled_bun(&captured);
            &base_owned
        }
    };
    let default_probe = |path: &str| Path::new(path).is_file();
    let is_file: &(dyn Fn(&str) -> bool + Send + Sync) = match options.is_file {
        Some(probe) => probe,
        None => &default_probe,
    };
    let windows = options.windows.unwrap_or(cfg!(windows));
    let bash = if windows {
        // `shellPath: "system"` asks for the shell of this machine (senpi#10005), which is
        // the default here, so it falls through like an unset `shellPath`.
        let configured = options
            .read_shell_path
            .and_then(|read| read())
            .filter(|value| !value.is_empty() && value != SYSTEM_SHELL)
            .or_else(|| {
                env_value_ci(base, GIT_BASH_PATH_ENV)
                    .cloned()
                    .filter(|value| !value.is_empty())
            });
        resolve_kernel_bash(configured.as_deref(), base, is_file)
    } else {
        None
    };
    let mut entry = HashMap::new();
    if let Some(promoted) = with_bash_dir_first(base, bash.as_ref(), is_file) {
        entry.insert(path_key_of(base), promoted);
    }
    if windows {
        entry.insert(
            KERNEL_BASH_ENV.into(),
            bash.map_or_else(String::new, |resolved| resolved.path),
        );
    }
    entry
}

// The bash tool's win32 order (`getShellConfig`): the `shellPath` setting, then
// `SENPI_GIT_BASH_PATH`, then the Git for Windows install, then bash.exe on PATH. Its last
// step runs `where bash.exe` synchronously for up to 5 s, and the WSL launcher it usually
// finds first is no use here (senpi#3990), so the kernel scans PATH itself and skips the
// launcher. A configured path that is missing names nothing; the bash tool reports it.
// Only absolute paths count: a relative PATH entry or configured path is the kernel's
// working directory, a project the agent works in, whose own bash.exe must never run for a
// bare `bash`. The install and PATH steps probe only local drive paths (senpi#3989 security
// read), so a UNC or device entry never makes runtime creation wait on the network.
fn resolve_kernel_bash(
    configured: Option<&str>,
    env: &HashMap<String, String>,
    is_file: &(dyn Fn(&str) -> bool + Send + Sync),
) -> Option<KernelBash> {
    let system_root = env_value_ci(env, "SystemRoot").or_else(|| env_value_ci(env, "windir"));
    let system_root_str = system_root.map(String::as_str);
    if let Some(path) = configured {
        let normalized = normalize_configured_bash_path(path);
        return (is_local_drive_path(&normalized)
            && is_bash_like(&normalized)
            && usable(&normalized, system_root_str, is_file))
        .then_some(KernelBash {
            path: normalized,
            promotable: true,
        });
    }
    let install_dirs: Vec<String> = ["ProgramFiles", "ProgramFiles(x86)"]
        .into_iter()
        .filter_map(|key| env_value_ci(env, key))
        .filter(|dir| is_local_drive_path(dir))
        .map(|dir| join_windows(&join_windows(dir, "Git"), "bin"))
        .collect();
    if let Some(path) = first_usable(&install_dirs, system_root_str, is_file) {
        return Some(KernelBash {
            path,
            promotable: true,
        });
    }
    first_usable(&path_entries(env), system_root_str, is_file).map(|path| KernelBash {
        path,
        promotable: false,
    })
}

fn first_usable(
    dirs: &[String],
    system_root: Option<&str>,
    is_file: &(dyn Fn(&str) -> bool + Send + Sync),
) -> Option<String> {
    dirs.iter()
        .filter(|dir| is_local_drive_path(dir))
        .map(|dir| join_windows(dir, "bash.exe"))
        .find(|candidate| usable(candidate, system_root, is_file))
}

fn usable(
    candidate: &str,
    system_root: Option<&str>,
    is_file: &(dyn Fn(&str) -> bool + Send + Sync),
) -> bool {
    !is_wsl_launcher(candidate, system_root) && is_file(candidate)
}

// A bare `bash` in a cell resolves through the kernel's PATH, where a default Git for Windows
// install lists only Git\cmd, so System32\bash.exe (the WSL launcher) won and booted WSL
// (omo#10894). The kernel gets the directory of the bash the bash tool runs, so `bash` and
// `sh` resolve to Git Bash first. Only a Git-style `bin` directory qualifies: a usr\bin with
// coreutils would shadow System32's find/sort/timeout for every kernel child.
//
// Retention policy: promotion only moves the Git bin directory to the front (dropping its
// later duplicate). Every other inherited entry stays as-is and in order, including relative,
// UNC and unexpanded `%VAR%` entries: the kernel inherits the PATH the bash tool does, and
// this step never rewrites or filters what the user's environment chose.
fn with_bash_dir_first(
    env: &HashMap<String, String>,
    bash: Option<&KernelBash>,
    is_file: &(dyn Fn(&str) -> bool + Send + Sync),
) -> Option<String> {
    let bash = bash?;
    if !bash.promotable {
        return None;
    }
    let dir = dirname_windows(&bash.path);
    if !is_git_bash_bin_dir(&dir, is_file) {
        return None;
    }
    let owned = path_entries(env);
    let mut entries: Vec<String> = vec![dir.clone()];
    entries.extend(owned.into_iter().filter(|entry| !same_dir(entry, &dir)));
    Some(entries.join(";"))
}

fn is_git_bash_bin_dir(dir: &str, is_file: &(dyn Fn(&str) -> bool + Send + Sync)) -> bool {
    SHELLS.iter().all(|name| is_file(&join_windows(dir, name)))
        && !SYSTEM32_TOOLS
            .iter()
            .any(|name| is_file(&join_windows(dir, name)))
}

// The bash tool runs a configured cmd.exe or PowerShell as that shell; only bash-family
// shells take `-c` here.
fn is_bash_like(path: &str) -> bool {
    let lower = path_base(path).to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    !matches!(stem, "cmd" | "powershell" | "pwsh")
}

// The WSL launcher is <SystemRoot>\System32\bash.exe (or Sysnative for a 32-bit process),
// whatever the Windows directory is called; C:\Windows covers an environment without
// SystemRoot. The Store puts a second one on PATH.
fn is_wsl_launcher(path: &str, system_root: Option<&str>) -> bool {
    let file = comparable(path);
    if file.ends_with(&comparable(r"\Microsoft\WindowsApps\bash.exe")) {
        return true;
    }
    let mut roots: Vec<&str> = vec![r"C:\Windows"];
    if let Some(root) = system_root.filter(|root| !root.is_empty()) {
        roots.push(root);
    }
    roots.iter().any(|root| {
        ["system32", "sysnative"]
            .iter()
            .any(|dir| file == comparable(&join_windows(&join_windows(root, dir), "bash.exe")))
    })
}

// `C:\...` only: a UNC (`\\server\share`) or device (`\\?\`, `\\.\`) path may sit on the
// network, and a rooted or drive-relative path depends on the current drive or directory.
fn is_local_drive_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

/// A configured shell path counts only as a local-drive absolute path. `file:///C:/...`
/// (and `file://C:/...`) is normalized to `C:\...` first; root-relative, UNC, and device
/// paths are rejected so a promoted directory or a startup probe never waits on the network.
fn normalize_configured_bash_path(path: &str) -> String {
    let Some(rest) = path
        .strip_prefix("file:///")
        .or_else(|| path.strip_prefix("file://"))
    else {
        return path.to_owned();
    };
    // `file:///D:/x` leaves `D:/x`: a drive path, written with Windows separators. Any other
    // rest (`/c/x`, `/mnt/c/x`) goes through the MSYS drive-path conversion.
    if is_local_drive_path(rest) {
        return rest.replace('/', "\\");
    }
    normalize_windows_shell_path(&format!("/{}", rest.trim_start_matches('/')))
}

fn path_entries(env: &HashMap<String, String>) -> Vec<String> {
    let key = path_key_of(env);
    env.get(&key)
        .map(|value| {
            value
                .split(';')
                .filter(|entry| !entry.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn env_value_ci<'a>(env: &'a HashMap<String, String>, key: &str) -> Option<&'a String> {
    env.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v)
}

fn path_key_of(env: &HashMap<String, String>) -> String {
    env.keys()
        .find(|key| key.eq_ignore_ascii_case("path"))
        .cloned()
        .unwrap_or_else(|| "PATH".to_owned())
}

fn same_dir(a: &str, b: &str) -> bool {
    comparable(a) == comparable(b)
}

/// `win32.normalize` for comparison: `.`/`..` resolved, duplicate and trailing separators
/// dropped, case folded. Exposed so tests drive the production normalization instead of a
/// second copy.
pub fn comparable(path: &str) -> String {
    let unified = path.replace('/', "\\");
    let (prefix, rest): (&str, &str) = if let Some(stripped) = unified.strip_prefix("\\\\") {
        ("\\\\", stripped)
    } else if unified.len() >= 2 && unified.as_bytes()[1] == b':' {
        (&unified[..2], &unified[2..])
    } else if let Some(stripped) = unified.strip_prefix('\\') {
        ("\\", stripped)
    } else {
        ("", unified.as_str())
    };
    // `C:tools` is drive-relative (resolved against C:'s current directory), not `C:\tools`:
    // only a drive followed by a separator is rooted, as in Node's win32.normalize.
    let drive = prefix.len() == 2 && prefix.as_bytes().get(1) == Some(&b':');
    let drive_rooted = drive && rest.starts_with('\\');
    let rooted = if drive {
        drive_rooted
    } else {
        !prefix.is_empty()
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in rest.split('\\') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|last| *last != "..") {
                    parts.pop();
                } else if !rooted {
                    parts.push("..");
                }
            }
            keep => parts.push(keep),
        }
    }
    let joined = parts.join("\\");
    let mut out = prefix.to_lowercase();
    if drive_rooted {
        out.push('\\');
    }
    out.push_str(&joined.to_lowercase());
    out
}

fn join_windows(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        return name.to_owned();
    }
    if dir.ends_with('\\') || dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}\\{name}")
    }
}

fn dirname_windows(path: &str) -> String {
    let trimmed = path.trim_end_matches(['\\', '/']);
    match trimmed.rfind(['\\', '/']) {
        Some(2) if trimmed.len() > 2 && trimmed.as_bytes().get(1) == Some(&b':') => {
            format!("{}\\", &trimmed[..2])
        }
        Some(0) => trimmed[..1].to_owned(),
        Some(index) => trimmed[..index].to_owned(),
        None => String::new(),
    }
}

fn path_base(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}
