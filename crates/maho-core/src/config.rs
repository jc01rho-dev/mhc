//! Port of the user-config path layer of senpi `packages/coding-agent/src/config.ts`.
//!
//! The engine's own identity is maho (`maho` / `.omo` / `mhc`); an injected brand profile
//! overrides it, and the legacy `SENPI_`/`PI_` prefixes stay readable.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::brand::{BrandProfile, brand_profile, env_value};
use crate::paths::normalize_path;

pub const FLAT_LAYOUT_SENTINEL: &str = "settings.json";

/// Names the directory that replaces `<home>/.omo` for one process and everything it starts (#17049).
pub const OMO_HOME_ENV: &str = "OMO_HOME";

pub fn app_name() -> String {
    brand_profile().name
}

pub fn app_command() -> String {
    let profile = brand_profile();
    profile.command.clone().unwrap_or(profile.name)
}

/// Product title; senpi's `APP_TITLE` is the brand name (with `π` for an unbranded install).
pub fn app_title() -> String {
    let profile = brand_profile();
    if profile.name == "maho" {
        "maho code".to_owned()
    } else {
        profile.name
    }
}

pub fn config_dir_name() -> String {
    brand_profile().config_dir
}

pub fn config_flat_layout() -> bool {
    brand_profile().flat_layout
}

pub fn env_prefix() -> String {
    brand_profile().env_prefix
}

pub fn env_agent_dir_var() -> String {
    format!("{}_CODING_AGENT_DIR", env_prefix())
}

pub fn env_session_dir_var() -> String {
    format!("{}_CODING_AGENT_SESSION_DIR", env_prefix())
}

/// `ENV_HOME`: relocates the brand's home directory, e.g. `OMO_HOME` (oh-my-openagent#17049).
pub fn env_home_var() -> String {
    format!("{}_HOME", env_prefix())
}

/// `getBrandHomeDir`: `<home>/<config dir>`, unless `<ENV_PREFIX>_HOME` names another one.
pub fn brand_home_dir(home_dir: &str) -> String {
    brand_home_dir_with(home_dir, &current_env())
}

pub fn brand_home_dir_with(home_dir: &str, env: &HashMap<String, String>) -> String {
    match env
        .get(&env_home_var())
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        Some(configured) => crate::paths::lexical_resolve(
            &std::path::absolute(configured)
                .unwrap_or_else(|_| PathBuf::from(configured))
                .to_string_lossy(),
        ),
        None => join(home_dir, &config_dir_name()),
    }
}

/// `hasRelocatedBrandHome`: true when `<ENV_PREFIX>_HOME` gives this process a brand home of its own.
pub fn has_relocated_brand_home() -> bool {
    has_relocated_brand_home_with(&current_env())
}

pub fn has_relocated_brand_home_with(env: &HashMap<String, String>) -> bool {
    env.get(&env_home_var())
        .is_some_and(|value| !value.trim().is_empty())
}

pub fn agent_dir_label() -> String {
    if config_flat_layout() {
        format!("~/{}", config_dir_name())
    } else {
        format!("~/{}/agent", config_dir_name())
    }
}

fn configured_omo_home(env: &HashMap<String, String>) -> Option<&str> {
    env.get(OMO_HOME_ENV)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
}

/// `path.resolve`: an absolute path keeps its root, a relative one resolves against the process cwd,
/// and `.`/`..` collapse lexically.
pub fn resolve_omo_home_path(configured: &str) -> String {
    let absolute =
        std::path::absolute(Path::new(configured)).unwrap_or_else(|_| PathBuf::from(configured));
    crate::paths::lexical_resolve(&absolute.to_string_lossy())
}

/// `omoHomeDir` (omo `packages/utils/src/home-directory.ts`): `OMO_HOME` when set (a blank value
/// counts as unset), resolved to an absolute path, else `<home>/.omo`. `HOME` itself is untouched,
/// so tools the engine starts still see the user's real home.
pub fn omo_home_dir_in(home: &str, env: &HashMap<String, String>) -> String {
    match configured_omo_home(env) {
        Some(configured) => resolve_omo_home_path(configured),
        None => join(home, ".omo"),
    }
}

/// [`omo_home_dir_in`] for the process environment and `HOME`/`USERPROFILE`.
pub fn omo_home_dir() -> String {
    omo_home_dir_in(&home_dir(), &current_env())
}

/// `omo --omo-home` flag spelling: sets `OMO_HOME` and is removed from argv before anything runs.
pub const OMO_HOME_FLAG: &str = "--omo-home";

/// `--omo-home` without a directory: the start refuses instead of silently using the user's omo home.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("--omo-home needs a directory: --omo-home <dir> or --omo-home=<dir>")]
pub struct OmoHomeFlagError;

/// What applying `--omo-home` (or normalizing an existing `OMO_HOME` env var) exported: the
/// resolved absolute omo home directory, if any.
pub struct AppliedOmoHomeFlag {
    pub directory: Option<String>,
}

/// The CLI spelling of `OMO_HOME` (#17049): removes every `--omo-home <dir>` / `--omo-home=<dir>`
/// before a `--` from `argv` and exports the last one as `OMO_HOME`, resolved to an absolute path;
/// when no flag is given, an existing non-blank `OMO_HOME` in `env` is normalized to an absolute
/// path once at startup so the command, the engine and every child process (regardless of its own
/// working directory) see one omo home. `argv` excludes the program name. A flag with no directory,
/// an empty one, or a separate value starting with `-` refuses and exports nothing.
pub fn apply_omo_home_flag(
    argv: &mut Vec<String>,
    env: &mut HashMap<String, String>,
) -> Result<AppliedOmoHomeFlag, OmoHomeFlagError> {
    let inline_prefix = format!("{OMO_HOME_FLAG}=");
    let mut directory: Option<String> = None;
    let mut index = 0;
    while index < argv.len() && argv[index] != "--" {
        let argument = argv[index].as_str();
        let (inline, value) = if argument == OMO_HOME_FLAG {
            (false, argv.get(index + 1).cloned())
        } else if let Some(rest) = argument.strip_prefix(&inline_prefix) {
            (true, Some(rest.to_owned()))
        } else {
            index += 1;
            continue;
        };
        let Some(value) =
            value.filter(|value| !value.trim().is_empty() && (inline || !value.starts_with('-')))
        else {
            return Err(OmoHomeFlagError);
        };
        directory = Some(value);
        let removed = if inline { 1 } else { 2 };
        argv.drain(index..index + removed);
    }
    let resolved = directory
        .as_deref()
        .or_else(|| configured_omo_home(env))
        .map(resolve_omo_home_path);
    if let Some(dir) = &resolved {
        env.insert(OMO_HOME_ENV.to_owned(), dir.clone());
    }
    Ok(AppliedOmoHomeFlag {
        directory: resolved,
    })
}

/// `resolveAgentDir(cwd, homeDir, envDir)`: reads `<ENV_PREFIX>_HOME` / `OMO_HOME` from the process environment.
pub fn resolve_agent_dir(cwd: &str, home_dir: &str, env_dir: Option<&str>) -> String {
    resolve_agent_dir_in(cwd, home_dir, env_dir, &current_env())
}

/// `resolveAgentDir` against an explicit environment: the agent-dir override and the brand home
/// both come from `env`, never from the process environment.
pub fn resolve_agent_dir_with(
    cwd: &str,
    home_dir: &str,
    env_dir: Option<&str>,
    env: &HashMap<String, String>,
) -> String {
    resolve_agent_dir_in(cwd, home_dir, env_dir, env)
}

/// [`resolve_agent_dir`] over an explicit environment: an explicit agent dir still wins, then
/// `<ENV_PREFIX>_HOME` or `OMO_HOME`, else the brand config dir under `home_dir`.
pub fn resolve_agent_dir_in(
    cwd: &str,
    home_dir: &str,
    env_dir: Option<&str>,
    env: &HashMap<String, String>,
) -> String {
    if let Some(env_dir) = env_dir.filter(|value| !value.is_empty()) {
        return normalize_path(
            env_dir,
            &crate::paths::PathInputOptions {
                home_dir: Some(home_dir.to_owned()),
                ..Default::default()
            },
        );
    }
    let config_dir = config_dir_name();
    let default_home = if has_relocated_brand_home_with(env) {
        brand_home_dir_with(home_dir, env)
    } else {
        configured_omo_home(env)
            .map(resolve_omo_home_path)
            .unwrap_or_else(|| join(home_dir, &config_dir))
    };
    // Standalone mhc shares omo's `.omo` home, and omo pins its agent dir to `~/.omo/agent`
    // (launcher `canonicalAgentDir`). Projects keep omo state under `.omo/` too, so a project
    // `.omo/agent` (e.g. project skills) must not be taken for a separate, login-less agent home.
    if crate::brand::injected_brand_profile().is_none() {
        return join(&default_home, "agent");
    }
    if config_flat_layout() {
        let flat = crate::nearest_parent_config::find_nearest_parent_config_dir(
            cwd,
            home_dir,
            &config_dir,
            None,
            Some(FLAT_LAYOUT_SENTINEL),
        );
        return flat.unwrap_or(default_home);
    }
    match crate::nearest_parent_config::find_nearest_parent_config_dir(
        cwd,
        home_dir,
        &config_dir,
        Some("agent"),
        None,
    ) {
        Some(project) => join(&project, "agent"),
        None => join(&default_home, "agent"),
    }
}

fn join(base: &str, child: &str) -> String {
    Path::new(base).join(child).to_string_lossy().into_owned()
}

const KNOWN_BRAND_CONFIG_DIRS: &[&str] = &[".senpi", ".omo", ".pi"];

/// A test run resolved a path inside the real user's config directory, where its writes would land in live state:
/// the agent directory (#3867) or a settings file written there (#6246).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "Refusing to use the real {what} {agent_dir} from a test run. \
     Point <BRAND>_CODING_AGENT_DIR at a temp dir, or set SENPI_TEST_USE_REAL_AGENT_DIR=1 to opt in."
)]
pub struct RealAgentDirInTestError {
    pub agent_dir: String,
    /// What the refused path is: `agent directory` or `settings file`.
    pub what: &'static str,
}

fn is_guarded_test_run(env: &HashMap<String, String>) -> bool {
    env.get("SENPI_TEST_AGENT_DIR_GUARD").map(|v| v.as_str()) == Some("1")
}

fn real_home_dir() -> Option<PathBuf> {
    maho_support::account_home().or_else(maho_support::home_dir)
}

/// Throws `RealAgentDirInTestError` when a test run (`SENPI_TEST_AGENT_DIR_GUARD=1`) resolves an agent
/// directory inside the real user's brand config directory.
pub fn assert_agent_dir_allowed_in_tests(
    agent_dir: &str,
    active_config_dir_name: &str,
    env: &HashMap<String, String>,
) -> Result<(), RealAgentDirInTestError> {
    assert_agent_dir_allowed_in_tests_with_home(agent_dir, active_config_dir_name, env, None)
}

pub fn assert_agent_dir_allowed_in_tests_with_home(
    agent_dir: &str,
    active_config_dir_name: &str,
    env: &HashMap<String, String>,
    home_override: Option<&str>,
) -> Result<(), RealAgentDirInTestError> {
    if !is_guarded_test_run(env)
        || env.get("SENPI_TEST_USE_REAL_AGENT_DIR").map(|v| v.as_str()) == Some("1")
    {
        return Ok(());
    }
    let home = match home_override.map(str::trim).filter(|home| !home.is_empty()) {
        Some(home) => PathBuf::from(home),
        None => match real_home_dir() {
            Some(home) => home,
            None => return Ok(()),
        },
    };
    if is_in_config_dir_of(&home, agent_dir, active_config_dir_name) {
        return Err(RealAgentDirInTestError {
            agent_dir: agent_dir.to_owned(),
            what: "agent directory",
        });
    }
    Ok(())
}

/// The canonical spelling of `path`, resolving its deepest existing ancestor so a file not written yet still compares
/// under a symlinked home.
fn canonical_form(path: &Path) -> PathBuf {
    if let Ok(canonical) = path.canonicalize() {
        return canonical;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) if parent != path => canonical_form(parent).join(name),
        _ => path.to_path_buf(),
    }
}

fn is_in_real_config_dir(path: &str, active_config_dir_name: &str) -> bool {
    real_home_dir().is_some_and(|home| is_in_config_dir_of(&home, path, active_config_dir_name))
}

/// Case folding for the guard's path comparison where the file system is case-insensitive: Windows, and macOS by
/// default. Applied after canonicalization, so a path whose tail does not exist yet is still compared
/// case-insensitively (senpi#8526). A false match on a case-sensitive macOS volume only blocks a test.
fn fold_agent_dir_guard_case(path: &Path) -> PathBuf {
    if cfg!(any(target_os = "windows", target_os = "macos")) {
        PathBuf::from(path.to_string_lossy().to_lowercase())
    } else {
        path.to_path_buf()
    }
}

fn is_in_config_dir_of(home: &Path, path: &str, active_config_dir_name: &str) -> bool {
    let target = fold_agent_dir_guard_case(&canonical_form(Path::new(path)));
    let mut brand_dirs = KNOWN_BRAND_CONFIG_DIRS.to_vec();
    if !brand_dirs.contains(&active_config_dir_name) {
        brand_dirs.push(active_config_dir_name);
    }
    brand_dirs.into_iter().any(|config_dir| {
        let root = fold_agent_dir_guard_case(&canonical_form(&home.join(config_dir)));
        target == root || target.starts_with(&root)
    })
}

/// senpi `assertSettingsWriteAllowedInTests` (#6246): a test run (`SENPI_TEST_AGENT_DIR_GUARD=1`) may not write a
/// settings file inside the real user's brand config directory: `~/.senpi/settings.json` is the project settings file
/// of a project rooted at the home directory, so a fixture whose project resolved there broke every later session
/// opened in that home. A refusal is also one stderr line naming the path, so a test that swallows the error shows it.
pub fn assert_settings_write_allowed_in_tests(
    path: &str,
    env: &HashMap<String, String>,
) -> Result<(), RealAgentDirInTestError> {
    if !is_guarded_test_run(env)
        || env.get("SENPI_TEST_USE_REAL_AGENT_DIR").map(|v| v.as_str()) == Some("1")
        || !is_in_real_config_dir(path, &config_dir_name())
    {
        return Ok(());
    }
    eprintln!("senpi test guard: refused the real settings file {path}");
    Err(RealAgentDirInTestError {
        agent_dir: path.to_owned(),
        what: "settings file",
    })
}

/// `getAgentDir()`: resolves against the process cwd, `$HOME` and the env override.
pub fn get_agent_dir() -> String {
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".to_owned());
    let home = home_dir();
    let env = current_env();
    let env_override = env_value("CODING_AGENT_DIR", &env);
    let agent_dir = resolve_agent_dir_in(&cwd, &home, env_override.as_deref(), &env);
    if let Err(error) = assert_agent_dir_allowed_in_tests(&agent_dir, &config_dir_name(), &env) {
        panic!("{}", error);
    }
    agent_dir
}

/// `getBinDir()`: managed helper binaries live under the agent dir.
pub fn get_bin_dir() -> String {
    Path::new(&get_agent_dir())
        .join("bin")
        .to_string_lossy()
        .into_owned()
}

pub fn get_agent_dir_with(cwd: &str, home_dir: &str, env: &HashMap<String, String>) -> String {
    let env_dir = env_value("CODING_AGENT_DIR", env);
    resolve_agent_dir_in(cwd, home_dir, env_dir.as_deref(), env)
}

/// The parent of the claude CLI account dirs (senpi `accountDirFor`: `<agentDir>/anthropic-subscription-claude`).
pub fn claude_cli_account_root(agent_dir: &Path) -> PathBuf {
    claude_cli_account_root_with(agent_dir, &current_env())
}

pub fn claude_cli_account_root_with(agent_dir: &Path, env: &HashMap<String, String>) -> PathBuf {
    // SAFETY-DIVERGENCE(packages/coding-agent/src/core/extensions/builtin/anthropic-subscription/claude-cli-account-dir.ts): upstream always nests account dirs under the agent dir; mhc lets `<PREFIX>_CLAUDE_ACCOUNT_ROOT` replace that parent, because the claude CLI keys its macOS Keychain login on the exact config-dir path and a separate mhc agent dir must reuse omo's existing logins.
    match env_value("CLAUDE_ACCOUNT_ROOT", env).filter(|root| !root.is_empty()) {
        Some(root) => PathBuf::from(normalize_path(
            &root,
            &crate::paths::PathInputOptions {
                home_dir: Some(home_dir()),
                ..Default::default()
            },
        )),
        None => agent_dir.join("anthropic-subscription-claude"),
    }
}

pub fn get_sessions_dir() -> String {
    join(&get_agent_dir(), "sessions")
}

pub fn get_auth_path() -> String {
    join(&get_agent_dir(), "auth.json")
}

pub fn get_settings_path() -> String {
    join(&get_agent_dir(), "settings.json")
}

pub fn get_models_path() -> String {
    join(&get_agent_dir(), "models.json")
}

pub fn get_trust_path() -> String {
    join(&get_agent_dir(), "trust.json")
}

/// senpi `ensureAgentDir` (#6560): agent dir와 없는 조상을 top-down으로 만들고, 새로 만든 것만
/// 0700으로 chmod한다. 이미 있는 디렉터리는 건드리지 않는다(느슨한 디렉터리를 조용히 조이지 않음).
/// Windows에서는 mode를 적용하지 않는다.
pub fn ensure_agent_dir(agent_dir: &str) -> std::io::Result<()> {
    let path = Path::new(agent_dir);
    let mut missing: Vec<PathBuf> = Vec::new();
    let mut current: Option<&Path> = Some(path);
    while let Some(dir) = current {
        // 상대 경로의 조상은 결국 빈 Path("")에서 멈춘다. 빈 경로는 missing에 넣지 않는다.
        if dir.as_os_str().is_empty() {
            break;
        }
        match std::fs::symlink_metadata(dir) {
            Ok(_) => {
                // 링크를 따라가 판정한다: 디렉터리를 가리키는 심링크는 유효한 agent dir다.
                if dir == path && !path_is_dir(path) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::NotADirectory,
                        format!("agent dir is not a directory: {}", dir.display()),
                    ));
                }
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                missing.push(dir.to_path_buf());
                current = dir.parent();
            }
            Err(error) => return Err(error),
        }
    }
    for dir in missing.iter().rev() {
        let created = create_dir_0700(dir);
        match created {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if dir == path && !path_is_dir(path) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::NotADirectory,
                        format!("agent dir is not a directory: {}", dir.display()),
                    ));
                }
                continue;
            }
            Err(error) => return Err(error),
        }
    }
    if !path_is_dir(path) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotADirectory,
            format!("agent dir is not a directory: {}", path.display()),
        ));
    }
    Ok(())
}

fn path_is_dir(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

/// Unix에서는 DirBuilderExt::mode(0o700)으로 원자적으로 만들고, 그 외 플랫폼은 일반 create_dir다.
fn create_dir_0700(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(dir)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir(dir)
    }
}

pub fn get_debug_log_path() -> String {
    join(&get_agent_dir(), &format!("{}-debug.log", app_name()))
}

/// `getPackageDir`: the `PACKAGE_DIR` override, else the running executable's directory.
pub fn get_package_dir() -> String {
    if let Some(env_dir) =
        env_value("PACKAGE_DIR", &current_env()).filter(|value| !value.is_empty())
    {
        return normalize_path(&env_dir, &crate::paths::PathInputOptions::default());
    }
    std::env::current_exe()
        .ok()
        .and_then(|exe| {
            exe.parent()
                .map(|parent| parent.to_string_lossy().into_owned())
        })
        .unwrap_or_default()
}

/// `getReadmePath`.
pub fn get_readme_path() -> String {
    resolve_in_package("README.md")
}

/// `getDocsPath`.
pub fn get_docs_path() -> String {
    resolve_in_package("docs")
}

/// `getExamplesPath`.
pub fn get_examples_path() -> String {
    resolve_in_package("examples")
}

fn resolve_in_package(child: &str) -> String {
    crate::paths::lexical_resolve(&Path::new(&get_package_dir()).join(child).to_string_lossy())
}

/// `homedir()`. The CLI entry refuses to start without a home ([`require_home_dir`]), so the `.` is
/// reached only when the agent directory is set explicitly.
pub fn home_dir() -> String {
    maho_support::home_dir().map_or_else(
        || ".".to_owned(),
        |home| home.to_string_lossy().into_owned(),
    )
}

/// The home directory that `env` names, else the one of the operating-system account.
pub fn home_dir_in(env: &HashMap<String, String>) -> Option<PathBuf> {
    home_dir_in_with(env, maho_support::account_home)
}

fn home_dir_in_with(
    env: &HashMap<String, String>,
    account: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    maho_support::home_dir_from(|key| env.get(key).map(std::ffi::OsString::from), account)
}

/// Refuses to run without a home directory, where every `~` path would land in the working
/// directory. An explicit agent directory or a relocated omo home is accepted instead of a home.
pub fn require_home_dir(env: &HashMap<String, String>) -> Result<(), String> {
    require_home_dir_with(env, maho_support::account_home)
}

fn require_home_dir_with(
    env: &HashMap<String, String>,
    account: impl FnOnce() -> Option<PathBuf>,
) -> Result<(), String> {
    if env_value("CODING_AGENT_DIR", env).is_some_and(|dir| !dir.is_empty())
        || has_relocated_brand_home_with(env)
        || configured_omo_home(env).is_some()
        || home_dir_in_with(env, account).is_some()
    {
        return Ok(());
    }
    Err(format!(
        "Cannot find your home directory. Set HOME (or USERPROFILE on Windows), or set {}.",
        env_agent_dir_var()
    ))
}

pub fn home_dir_path() -> PathBuf {
    PathBuf::from(home_dir())
}

pub fn current_env() -> HashMap<String, String> {
    maho_support::env_vars().collect()
}

/// senpi `getShareViewerBase`: the configured share viewer base (`<PREFIX>_SHARE_VIEWER_URL`, trimmed),
/// `None` when unset or empty. There is no default viewer: a gist link is all `/share` shows then.
pub fn get_share_viewer_base() -> Option<String> {
    env_value("SHARE_VIEWER_URL", &current_env())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// senpi `isShareDisabledByEnvironment`: `<PREFIX>_DISABLE_SHARE` set to anything but empty, `0` or `false`.
pub fn is_share_disabled_by_environment() -> bool {
    env_value("DISABLE_SHARE", &current_env()).is_some_and(|value| {
        let value = value.trim().to_lowercase();
        !value.is_empty() && value != "0" && value != "false"
    })
}

/// A brand profile's display version, else the engine version.
pub fn display_version(engine_version: &str) -> String {
    brand_profile()
        .display_version
        .unwrap_or_else(|| engine_version.to_owned())
}

pub fn brand() -> BrandProfile {
    brand_profile()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_cli_account_root_defaults_under_the_agent_dir_and_the_env_override_replaces_it() {
        let agent = Path::new("/agent");
        assert_eq!(
            claude_cli_account_root_with(agent, &HashMap::new()),
            PathBuf::from("/agent/anthropic-subscription-claude")
        );
        let override_env: HashMap<String, String> = [(
            "MAHO_CLAUDE_ACCOUNT_ROOT".to_owned(),
            "/shared/claude-accounts".to_owned(),
        )]
        .into();
        assert_eq!(
            claude_cli_account_root_with(agent, &override_env),
            PathBuf::from("/shared/claude-accounts")
        );
    }

    #[test]
    fn a_start_needs_a_home_or_an_explicit_agent_dir() {
        let name = env_agent_dir_var();
        let agent_dir = name.as_str();
        let account = || Some(PathBuf::from("/account"));
        let none = || None;
        let env = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
            pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect()
        };
        assert!(require_home_dir_with(&env(&[]), account).is_ok());
        assert!(require_home_dir_with(&env(&[("HOME", "/h")]), none).is_ok());
        assert!(require_home_dir_with(&env(&[("HOME", ""), ("USERPROFILE", "/u")]), none).is_ok());
        assert!(require_home_dir_with(&env(&[(agent_dir, "/agent")]), none).is_ok());
        assert!(require_home_dir_with(&env(&[(OMO_HOME_ENV, "/omo")]), none).is_ok());
        for refused in [
            env(&[]),
            env(&[("HOME", ""), ("USERPROFILE", "")]),
            env(&[(agent_dir, "")]),
        ] {
            let error = require_home_dir_with(&refused, none).expect_err("no home");
            assert!(error.contains(agent_dir), "{error}");
        }
    }

    #[test]
    fn empty_override_falls_back_to_the_home_agent_dir() {
        // Given
        let root = tempfile::tempdir().expect("tempdir");
        let home = root.path().join("home");
        let project = root.path().join("project");
        std::fs::create_dir_all(project.join(config_dir_name()).join("agent")).expect("agent");
        // When
        let resolved = resolve_agent_dir(
            &project.to_string_lossy(),
            &home.to_string_lossy(),
            Some(""),
        );
        // Then
        assert_eq!(
            resolved,
            home.join(config_dir_name()).join("agent").to_string_lossy()
        );
    }

    #[test]
    fn omo_home_relocates_the_omo_home_and_the_default_agent_dir() {
        // Given OMO_HOME naming an omo home of the app's own, beside the user's HOME.
        // The paths are absolute on the platform under test: `/app/omo` is relative on Windows.
        let (home, omo_home, explicit) = (
            std::env::temp_dir()
                .join("omo-home-test")
                .join("home-u")
                .to_string_lossy()
                .into_owned(),
            std::env::temp_dir()
                .join("omo-home-test")
                .join("app-omo")
                .to_string_lossy()
                .into_owned(),
            std::env::temp_dir()
                .join("omo-home-test")
                .join("explicit")
                .to_string_lossy()
                .into_owned(),
        );
        let work = std::env::temp_dir()
            .join("omo-home-test")
            .join("work")
            .to_string_lossy()
            .into_owned();
        let env = HashMap::from([
            ("HOME".to_owned(), home.clone()),
            (OMO_HOME_ENV.to_owned(), omo_home.clone()),
        ]);
        // When resolving the omo home and the default agent dir.
        assert_eq!(omo_home_dir_in(&home, &env), omo_home);
        assert_eq!(
            resolve_agent_dir_in(&work, &home, None, &env),
            Path::new(&omo_home).join("agent").to_string_lossy()
        );
        // Then an explicit agent-dir override still wins.
        assert_eq!(
            resolve_agent_dir_in(&work, &home, Some(&explicit), &env),
            explicit
        );
        // And a blank or absent OMO_HOME keeps the home's `.omo`.
        let blank = HashMap::from([(OMO_HOME_ENV.to_owned(), "  ".to_owned())]);
        assert_eq!(
            omo_home_dir_in(&home, &blank),
            Path::new(&home).join(".omo").to_string_lossy()
        );
        assert_eq!(
            omo_home_dir_in(&home, &HashMap::new()),
            Path::new(&home).join(".omo").to_string_lossy()
        );
        // A relative OMO_HOME resolves against the process cwd, like `path.resolve`.
        let cwd = std::env::current_dir().expect("cwd");
        assert_eq!(
            omo_home_dir_in(
                &home,
                &HashMap::from([(OMO_HOME_ENV.to_owned(), "app-omo".to_owned())])
            ),
            cwd.join("app-omo").to_string_lossy()
        );
    }

    #[test]
    fn apply_omo_home_flag_strips_flag_resolves_last_and_stops_at_double_dash() {
        let first = std::env::temp_dir()
            .join("omo-flag/first/omo")
            .to_string_lossy()
            .into_owned();
        let second = std::env::temp_dir()
            .join("omo-flag/second/omo")
            .to_string_lossy()
            .into_owned();
        let mut argv: Vec<String> = vec![
            "status".to_owned(),
            "--foo".to_owned(),
            "--omo-home".to_owned(),
            first.clone(),
            format!("--omo-home={second}"),
            "--".to_owned(),
            "--omo-home".to_owned(),
            "/after-dash".to_owned(),
        ];
        let mut env = HashMap::new();
        let applied = apply_omo_home_flag(&mut argv, &mut env).expect("apply");
        let resolved = resolve_omo_home_path(&second);
        assert_eq!(applied.directory.as_deref(), Some(resolved.as_str()));
        assert_eq!(
            env.get(OMO_HOME_ENV).map(String::as_str),
            Some(resolved.as_str())
        );
        assert_eq!(
            argv,
            vec!["status", "--foo", "--", "--omo-home", "/after-dash"]
        );

        // Missing, blank, or flag-like separate values refuse without touching env.
        for bad in [
            &["--omo-home"][..],
            &["--omo-home="][..],
            &["--omo-home=   "][..],
            &["--omo-home", "--help"][..],
        ] {
            let mut argv: Vec<String> = bad.iter().copied().map(str::to_owned).collect();
            let mut env = HashMap::new();
            assert_eq!(
                apply_omo_home_flag(&mut argv, &mut env).err(),
                Some(OmoHomeFlagError)
            );
            assert!(!env.contains_key(OMO_HOME_ENV));
        }
    }

    #[test]
    fn apply_omo_home_flag_normalizes_relative_omo_home_env_for_children_in_other_cwds() {
        const CHILD_EXPECTED_ENV: &str = "MAHO_CORE_TEST_NORMALIZED_OMO_HOME";
        if let Ok(expected) = std::env::var(CHILD_EXPECTED_ENV) {
            assert_eq!(omo_home_dir(), expected);
            let child_cwd = std::env::current_dir().expect("child cwd");
            assert_eq!(
                resolve_agent_dir(&child_cwd.to_string_lossy(), "/home/u", None),
                Path::new(&expected).join("agent").to_string_lossy()
            );
            println!("normalized-omo-home-child-ran");
            std::process::exit(0);
        }

        let mut blank_env = HashMap::from([(OMO_HOME_ENV.to_owned(), "   ".to_owned())]);
        let blank =
            apply_omo_home_flag(&mut vec!["status".to_owned()], &mut blank_env).expect("blank env");
        assert_eq!(blank.directory, None);

        let mut argv = vec!["status".to_owned()];
        let mut env = HashMap::from([(OMO_HOME_ENV.to_owned(), "./rel-omo".to_owned())]);
        let expected = resolve_omo_home_path("./rel-omo");
        assert!(Path::new(&expected).is_absolute());
        let applied = apply_omo_home_flag(&mut argv, &mut env).expect("normalize env");
        assert_eq!(applied.directory.as_deref(), Some(expected.as_str()));
        assert_eq!(
            env.get(OMO_HOME_ENV).map(String::as_str),
            Some(expected.as_str())
        );

        // Spawn a child in a different working directory carrying the exported OMO_HOME.
        let other_dir = tempfile::tempdir().expect("tempdir");
        let test_exe = std::env::current_exe().expect("test binary");
        let output = std::process::Command::new(test_exe)
            .env(CHILD_EXPECTED_ENV, &expected)
            .env(OMO_HOME_ENV, &expected)
            .args([
                "config::tests::apply_omo_home_flag_normalizes_relative_omo_home_env_for_children_in_other_cwds",
                "--exact",
                "--nocapture",
            ])
            .current_dir(other_dir.path())
            .output()
            .expect("run normalized omo home child");
        assert!(
            output.status.success(),
            "child: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("normalized-omo-home-child-ran"),
            "child did not run the body: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    #[test]
    fn resolves_the_default_agent_dir_under_the_config_dir() {
        let expected = Path::new("/home/u")
            .join(config_dir_name())
            .join("agent")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            resolve_agent_dir("/work/project", "/home/u", None),
            expected
        );
    }

    #[test]
    fn an_env_override_wins_and_expands_tilde() {
        let expected = Path::new("/home/u")
            .join("custom")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            resolve_agent_dir("/work", "/home/u", Some("~/custom")),
            expected
        );
        assert_eq!(
            resolve_agent_dir("/work", "/home/u", Some("/abs/dir")),
            "/abs/dir"
        );
    }

    #[test]
    fn a_project_omo_agent_dir_does_not_replace_the_home_agent_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let project = tmp.path().join("proj");
        std::fs::create_dir_all(project.join(config_dir_name()).join("agent")).expect("mkdir");
        std::fs::create_dir_all(project.join("nested").join("deep")).expect("mkdir");
        std::fs::create_dir_all(&home).expect("mkdir");
        let resolved = resolve_agent_dir(
            &project.join("nested").join("deep").to_string_lossy(),
            &home.to_string_lossy(),
            None,
        );
        assert_eq!(
            resolved,
            home.join(config_dir_name()).join("agent").to_string_lossy()
        );
    }

    #[cfg(unix)]
    #[test]
    fn ensure_agent_dir_creates_missing_ancestors_0700_and_keeps_existing_mode() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().expect("tempdir");
        let agent = tmp.path().join("config").join("agent");
        ensure_agent_dir(agent.to_str().expect("utf8")).expect("ensure");
        for dir in [tmp.path().join("config"), agent.clone()] {
            assert_eq!(
                std::fs::metadata(&dir)
                    .expect("metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o700,
                "{}",
                dir.display()
            );
        }
        // 이미 있는 디렉터리는 다시 모드하지 않는다.
        let loose = tmp.path().join("loose");
        std::fs::create_dir(&loose).expect("mkdir");
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        ensure_agent_dir(loose.to_str().expect("utf8")).expect("ensure existing");
        assert_eq!(
            std::fs::metadata(&loose)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
    }

    #[test]
    fn ensure_agent_dir_accepts_relative_paths_without_creating_the_empty_ancestor() {
        // 상대 경로는 프로세스 cwd를 바꿔야 검증할 수 있는데, 테스트는 병렬 실행이라 전역 cwd를 건드리면
        // 다른 테스트가 흔들린다. 이 테스트 바이너리를 cwd를 가진 자식으로 다시 띄워 검증한다.
        // (serial_test 패턴이 repo에 없어 자식 프로세스 방식을 택했다.)
        const CHILD_ENV: &str = "MAHO_CORE_TEST_RELATIVE_AGENT_DIR";
        if std::env::var_os(CHILD_ENV).is_some() {
            ensure_agent_dir("agent").expect("relative single component");
            assert!(Path::new("agent").is_dir());
            ensure_agent_dir("a/b").expect("relative nested");
            assert!(Path::new("a/b").is_dir());
            // 자식이 실제로 이 본문을 탔다는 증거를 남긴다(0개 테스트 실행 시 침묵 통과 방지).
            std::fs::write(Path::new("agent").join("child-marker"), "ran")
                .expect("write child marker");
            println!("relative-agent-dir-child-ran");
            std::process::exit(0);
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = std::fs::canonicalize(tmp.path()).expect("canonicalize");
        let test_exe = std::env::current_exe().expect("test binary");
        let output = std::process::Command::new(test_exe)
            .env(CHILD_ENV, "1")
            // --exact는 전체 경로가 필요하므로 모듈 경로를 붙인다. fn 이름만으론 0개가 실행된다.
            .args([
                "config::tests::ensure_agent_dir_accepts_relative_paths_without_creating_the_empty_ancestor",
                "--exact",
                "--nocapture",
            ])
            .current_dir(&root)
            .output()
            .expect("run relative agent dir child");
        assert!(
            output.status.success(),
            "child: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        // 자식이 실제로 본문을 탔는지(마커·stdout) 먼저 고정한다.
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("relative-agent-dir-child-ran"),
            "child did not run the body: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(root.join("agent").join("child-marker").is_file());
        assert!(root.join("agent").is_dir());
        assert!(root.join("a/b").is_dir());
    }

    #[test]
    fn ensure_agent_dir_rejects_a_non_directory_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("agent-file");
        std::fs::write(&file, "not a dir").expect("write");
        let error = ensure_agent_dir(file.to_str().expect("utf8")).expect_err("file is not a dir");
        assert_eq!(error.kind(), std::io::ErrorKind::NotADirectory);
    }

    #[cfg(unix)]
    #[test]
    fn ensure_agent_dir_follows_a_symlink_to_a_directory_and_refuses_a_symlink_to_a_file() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().expect("tempdir");
        let real_dir = tmp.path().join("real-agent");
        std::fs::create_dir(&real_dir).expect("mkdir");
        let dir_link = tmp.path().join("agent-link-dir");
        symlink(&real_dir, &dir_link).expect("symlink dir");
        ensure_agent_dir(dir_link.to_str().expect("utf8")).expect("link to a directory");
        let real_file = tmp.path().join("real-file");
        std::fs::write(&real_file, "not a dir").expect("write");
        let file_link = tmp.path().join("agent-link-file");
        symlink(&real_file, &file_link).expect("symlink file");
        let error = ensure_agent_dir(file_link.to_str().expect("utf8"))
            .expect_err("link to a file is not a directory");
        assert_eq!(error.kind(), std::io::ErrorKind::NotADirectory);
    }

    #[test]
    fn agent_dir_label_follows_the_layout() {
        assert_eq!(agent_dir_label(), "~/.omo/agent");
    }

    #[test]
    fn without_a_relocation_the_brand_home_is_the_config_dir_under_home() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("qa-user");
        let home_text = home.to_string_lossy().into_owned();
        let unrelocated = home.join(config_dir_name()).to_string_lossy().into_owned();
        assert_eq!(
            brand_home_dir_with(&home_text, &HashMap::new()),
            unrelocated
        );
        let blank = HashMap::from([(env_home_var(), "   ".to_owned())]);
        assert_eq!(brand_home_dir_with(&home_text, &blank), unrelocated);
        assert!(!has_relocated_brand_home_with(&HashMap::new()));
        assert!(!has_relocated_brand_home_with(&blank));
    }

    #[test]
    fn a_relocated_brand_home_moves_the_agent_dir_default_into_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let brand = tmp.path().join("app-home");
        let env = HashMap::from([(env_home_var(), brand.to_string_lossy().into_owned())]);
        assert_eq!(
            brand_home_dir_with(&home.to_string_lossy(), &env),
            brand.to_string_lossy().into_owned()
        );
        assert!(has_relocated_brand_home_with(&env));
        let cwd = tmp.path().join("cwd-without-project");
        assert_eq!(
            get_agent_dir_with(&cwd.to_string_lossy(), &home.to_string_lossy(), &env),
            brand.join("agent").to_string_lossy().into_owned()
        );
    }

    #[test]
    fn only_the_active_prefix_home_relocates_the_brand_home() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let home_text = home.to_string_lossy().into_owned();
        let unrelocated = home.join(config_dir_name()).to_string_lossy().into_owned();
        // Ambient legacy prefixes are not the active brand's own `_HOME` and must not relocate it.
        for legacy in ["SENPI_HOME", "PI_HOME", "OMO_HOME"]
            .into_iter()
            .filter(|name| *name != env_home_var())
        {
            let env = HashMap::from([(
                legacy.to_owned(),
                tmp.path().join("legacy").to_string_lossy().into_owned(),
            )]);
            assert_eq!(
                brand_home_dir_with(&home_text, &env),
                unrelocated,
                "{legacy}"
            );
            assert!(!has_relocated_brand_home_with(&env), "{legacy}");
        }
        // The active prefix is the one the brand profile names.
        let active = HashMap::from([(
            env_home_var(),
            tmp.path().join("active").to_string_lossy().into_owned(),
        )]);
        assert!(has_relocated_brand_home_with(&active));
    }

    #[test]
    fn assert_agent_dir_allowed_in_tests_blocks_brand_config_dir_when_guarded() {
        let mut env = HashMap::new();
        env.insert("SENPI_TEST_AGENT_DIR_GUARD".to_owned(), "1".to_owned());
        if let Some(home) = real_home_dir() {
            let forbidden = home.join(".senpi").join("agent");
            let result =
                assert_agent_dir_allowed_in_tests(&forbidden.to_string_lossy(), ".senpi", &env);
            assert!(result.is_err());

            // Opt in allows it
            env.insert("SENPI_TEST_USE_REAL_AGENT_DIR".to_owned(), "1".to_owned());
            let result =
                assert_agent_dir_allowed_in_tests(&forbidden.to_string_lossy(), ".senpi", &env);
            assert!(result.is_ok());
        }
    }

    #[test]
    fn a_guarded_test_run_may_not_write_a_settings_file_in_the_real_config_dir() {
        let mut env = HashMap::new();
        env.insert("SENPI_TEST_AGENT_DIR_GUARD".to_owned(), "1".to_owned());
        let Some(home) = real_home_dir() else {
            return;
        };
        let real = home.join(config_dir_name()).join("settings.json");
        let refused = assert_settings_write_allowed_in_tests(&real.to_string_lossy(), &env)
            .expect_err("the real settings file is refused");
        assert_eq!(refused.what, "settings file");
        assert!(
            refused
                .to_string()
                .starts_with("Refusing to use the real settings file ")
        );

        let tmp = tempfile::tempdir().expect("tempdir");
        let fixture = tmp.path().join(config_dir_name()).join("settings.json");
        assert!(assert_settings_write_allowed_in_tests(&fixture.to_string_lossy(), &env).is_ok());

        env.insert("SENPI_TEST_USE_REAL_AGENT_DIR".to_owned(), "1".to_owned());
        assert!(assert_settings_write_allowed_in_tests(&real.to_string_lossy(), &env).is_ok());
        env.remove("SENPI_TEST_USE_REAL_AGENT_DIR");
        env.remove("SENPI_TEST_AGENT_DIR_GUARD");
        assert!(assert_settings_write_allowed_in_tests(&real.to_string_lossy(), &env).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn a_settings_path_through_a_symlink_to_the_real_home_is_refused_before_it_exists() {
        let mut env = HashMap::new();
        env.insert("SENPI_TEST_AGENT_DIR_GUARD".to_owned(), "1".to_owned());
        let Some(home) = real_home_dir() else {
            return;
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        let link = tmp.path().join("home-link");
        std::os::unix::fs::symlink(&home, &link).expect("symlink");
        // Nothing below the link needs to exist: its deepest existing ancestor resolves into the real home.
        let through_link = link
            .join(config_dir_name())
            .join("not-written-yet")
            .join("settings.json");
        let refused = assert_settings_write_allowed_in_tests(&through_link.to_string_lossy(), &env)
            .expect_err("a symlinked parent does not hide the real config dir");
        assert_eq!(refused.what, "settings file");
        let outside = link.join("not-a-config-dir").join("settings.json");
        assert!(assert_settings_write_allowed_in_tests(&outside.to_string_lossy(), &env).is_ok());
    }

    #[test]
    fn an_empty_injected_home_falls_back_to_the_real_home() {
        let mut env = HashMap::new();
        env.insert("SENPI_TEST_AGENT_DIR_GUARD".to_owned(), "1".to_owned());
        let tmp = tempfile::tempdir().expect("tempdir");
        let agent = tmp.path().join("agent");
        let real_home = real_home_dir().expect("real home");
        let forbidden = real_home.join(".senpi/agent");
        let result = assert_agent_dir_allowed_in_tests_with_home(
            &forbidden.to_string_lossy(),
            ".senpi",
            &env,
            Some("   "),
        );
        assert!(result.is_err());
        let ok = assert_agent_dir_allowed_in_tests_with_home(
            &agent.to_string_lossy(),
            ".senpi",
            &env,
            Some("   "),
        );
        assert!(ok.is_ok());
    }

    // senpi#8526: a case variant of the real config directory is the same directory where the file system folds
    // case, so the guard refuses it even when the variant's tail does not exist and canonicalization keeps it as
    // written.
    #[test]
    fn a_case_variant_of_the_config_dir_is_refused_where_the_file_system_folds_case() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).expect("home");
        // Only the missing tail changes case: upper-casing the existing home too would miss the real prefix on
        // a case-sensitive macOS volume, where canonicalization cannot resolve a wrong-case ancestor.
        let variant = home.join(".SENPI").join("settings.json");
        let folded = cfg!(any(target_os = "windows", target_os = "macos"));
        assert_eq!(
            is_in_config_dir_of(&home, &variant.to_string_lossy(), ".senpi"),
            folded,
            "a case variant is the same directory only where the file system folds case"
        );
        let exact = home.join(".senpi").join("settings.json");
        assert!(is_in_config_dir_of(
            &home,
            &exact.to_string_lossy(),
            ".senpi"
        ));
        let project = home.join("project").join("settings.json");
        assert!(!is_in_config_dir_of(
            &home,
            &project.to_string_lossy(),
            ".senpi"
        ));
    }

    #[test]
    fn the_agent_dir_guard_folds_case_where_the_file_system_does() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).expect("home");
        let mut env = HashMap::new();
        env.insert("SENPI_TEST_AGENT_DIR_GUARD".to_owned(), "1".to_owned());
        let variant = home.join(".SENPI").join("agent");
        let result = assert_agent_dir_allowed_in_tests_with_home(
            &variant.to_string_lossy(),
            ".senpi",
            &env,
            Some(&home.to_string_lossy()),
        );
        assert_eq!(
            result.is_err(),
            cfg!(any(target_os = "windows", target_os = "macos"))
        );
    }

    #[test]
    fn assert_agent_dir_allowed_in_tests_accepts_an_injected_home() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home-account");
        std::fs::create_dir_all(&home).expect("home");
        let forbidden = home.join(".senpi/agent");
        let mut env = HashMap::new();
        env.insert("SENPI_TEST_AGENT_DIR_GUARD".to_owned(), "1".to_owned());
        let result = assert_agent_dir_allowed_in_tests_with_home(
            &forbidden.to_string_lossy(),
            ".senpi",
            &env,
            Some(&home.to_string_lossy()),
        );
        assert!(result.is_err());
        let allowed = tmp.path().join("elsewhere/agent");
        let result = assert_agent_dir_allowed_in_tests_with_home(
            &allowed.to_string_lossy(),
            ".senpi",
            &env,
            Some(&home.to_string_lossy()),
        );
        assert!(result.is_ok());
    }
}
