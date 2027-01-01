//! Secret scrubbing for the environment of model-run subprocesses (bash tool, eval kernel), and the
//! withholding of the names a launch declared engine-only (senpi#7901).
//!
//! SAFETY-DIVERGENCE(senpi tools/bash.ts): senpi hands the full host environment to every model-run
//! command. maho removes secret-looking variables from the FINAL model-visible environment, right
//! before spawn (see divergence SD-2). `SSH_AUTH_SOCK` is deliberately kept (git needs it): an
//! accepted risk. Host-side credential use (providers, MCP servers) is unaffected.

use std::collections::BTreeMap;
use std::ffi::OsString;

/// The variables one session owns: the eval kernels and the host daemon both drop an inherited
/// value of another session, so a name added to one list only would leak the value of another
/// session.
pub const SESSION_ENV: [&str; 9] = [
    "PI_SESSION_ID",
    "PI_SESSION_FILE",
    "PI_SESSION_CWD",
    "PI_GOAL_STORE_FILE",
    "PI_PROVIDER",
    "PI_MODEL",
    "PI_REASONING_LEVEL",
    "OMO_BROWSER_ENGINE",
    "SENPI_KERNEL_BASH",
];

const SUFFIXES: [&str; 11] = [
    "_TOKEN",
    "_SECRET",
    "_SECRET_KEY",
    "_API_KEY",
    "_APIKEY",
    "_ACCESS_KEY",
    "_PRIVATE_KEY",
    "_PASSWORD",
    "_PASSWD",
    "_CREDENTIALS",
    "_AUTH",
];
const EXACT: [&str; 9] = [
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "NPM_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
];
const PREFIXES: [&str; 1] = ["AWS_SECRET"];
const NEVER: [&str; 3] = ["SSH_AUTH_SOCK", "PATH", "HOME"];

fn numbered_oauth_token(upper: &str) -> bool {
    upper
        .strip_prefix("CLAUDE_CODE_OAUTH_TOKEN_")
        .and_then(|n| n.parse::<u8>().ok())
        .is_some_and(|n| (2..=16).contains(&n))
}

/// Whether `key` names a secret that must not reach a model-run subprocess. Keys in `passthrough`
/// (exact, case-sensitive) are never secret.
pub fn is_secret_key(key: &str, passthrough: &[String]) -> bool {
    if passthrough.iter().any(|kept| kept == key) {
        return false;
    }
    let upper = key.to_ascii_uppercase();
    if NEVER.contains(&upper.as_str()) {
        return false;
    }
    SUFFIXES.iter().any(|suffix| upper.ends_with(suffix))
        || EXACT.contains(&upper.as_str())
        || upper == "DATABASE_URL"
        || PREFIXES.iter().any(|prefix| upper.starts_with(prefix))
        || numbered_oauth_token(&upper)
}

/// Remove secret-looking variables from `env`, keeping the `passthrough` names, and always withhold
/// the launch's engine-only names (senpi#7901), whether or not the caller asked for secret scrubbing.
pub fn scrub_secrets(env: &mut BTreeMap<String, String>, passthrough: &[String]) {
    env.retain(|key, _| !is_secret_key(key, passthrough));
    withhold_registered(env);
}

/// The inherited variables whose value is not UTF-8, by the rule of [`scrub_secrets`]; `None` scrubs
/// nothing. A text map cannot hold them, so the command gets them beside its map. A session name, a
/// host hand-off name and a launch's engine-only name (senpi#7901) are always withheld, whether or not
/// the caller asked for scrubbing.
pub fn non_utf8_env(passthrough: Option<&[String]>) -> Vec<(String, OsString)> {
    let engine_only = engine_only_names();
    let windows = cfg!(windows);
    maho_support::non_utf8_env(|name| keep_non_utf8_name(name, passthrough, &engine_only, windows))
}

/// Whether a non-UTF-8 variable of this process reaches a child: the rule [`non_utf8_env`] filters with.
fn keep_non_utf8_name(
    name: &str,
    passthrough: Option<&[String]>,
    engine_only: &[String],
    windows: bool,
) -> bool {
    let same = |left: &str, right: &str| maho_support::env::same_name_on(left, right, windows);
    !SESSION_ENV.iter().any(|session| same(*session, name))
        && !crate::host_identity_env::is_host_handoff_env_name(name, windows)
        && !engine_only
            .iter()
            .any(|withheld| same(withheld.as_str(), name))
        && passthrough.is_none_or(|passthrough| !is_secret_key(name, passthrough))
}

/// Drop from a non-UTF-8 environment the names the text scrub removes: a secret key, an engine-only name
/// (senpi#7901) or a host hand-off name (see [`crate::host_identity_env::child_environment_of`]).
pub fn retain_child_names(
    non_utf8_env: &mut Vec<(String, OsString)>,
    passthrough: Option<&[String]>,
    engine_only: &[String],
) {
    let windows = cfg!(windows);
    non_utf8_env.retain(|(name, _)| {
        passthrough.is_none_or(|passthrough| !is_secret_key(name, passthrough))
            && !crate::host_identity_env::is_host_handoff_env_name(name, windows)
            && !engine_only.iter().any(|withheld| {
                if windows {
                    withheld.eq_ignore_ascii_case(name)
                } else {
                    withheld == name
                }
            })
    });
}

/// The engine-only names a launch declared, and whether it declared at least one valid name.
///
/// senpi reads `<BRAND>_ENGINE_ONLY_ENV` once, when the first engine copy loads, and shares the result
/// (`@code-yeongyu/senpi/engine-only-env/v1`): an extension that edits `process.env` later can neither
/// shorten the list nor drop the list variable to let a name through. maho registers it at CLI startup
/// (`crates/maho-cli/src/cli/runtime.rs`); a process that never registered withholds nothing.
static ENGINE_ONLY: std::sync::RwLock<Option<(Vec<String>, bool)>> = std::sync::RwLock::new(None);

fn engine_only() -> std::sync::RwLockReadGuard<'static, Option<(Vec<String>, bool)>> {
    ENGINE_ONLY
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn engine_only_mut() -> std::sync::RwLockWriteGuard<'static, Option<(Vec<String>, bool)>> {
    ENGINE_ONLY
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Records the launch's engine-only names for every later spawn path. The first call wins, as in senpi's
/// shared registry: a later write cannot shorten the list.
pub fn set_engine_only_env(names: Vec<String>, active: bool) {
    let mut registered = engine_only_mut();
    if registered.is_none() {
        *registered = Some((names, active));
    }
}

/// The engine-only names this process withholds; empty until the launch registered them.
pub fn engine_only_names() -> Vec<String> {
    engine_only()
        .as_ref()
        .map(|(names, _)| names.clone())
        .unwrap_or_default()
}

/// Whether the launch listed at least one valid engine-only name. An engine that withholds any listed
/// name must run an eval kernel in its own process: a worker or inline kernel shares this process, whose
/// launch environment (`/proc/self/environ`) still holds the names whatever its environment view says.
pub fn engine_only_env_is_active() -> bool {
    engine_only().as_ref().is_some_and(|(_, active)| *active)
}

/// Withhold the registered engine-only names from `env`; a no-op when the launch registered none.
pub fn withhold_registered<M: EnvMap>(env: &mut M) {
    withhold_names(env, &engine_only_names());
}

/// The map operations the withholding needs, so one rule serves a `BTreeMap` (the shell and bash paths)
/// and a `HashMap` (the tool child and the eval kernels): neither type can be spelled over the other.
pub trait EnvMap {
    /// Every name the map holds.
    fn env_names(&self) -> Vec<String>;
    /// Reads `name`, or `None` when absent.
    fn env_get(&self, name: &str) -> Option<String>;
    /// Sets `name` to `value`.
    fn env_set(&mut self, name: &str, value: String);
    /// Removes `name`; a name it does not hold is a no-op.
    fn env_remove(&mut self, name: &str);
}

impl EnvMap for BTreeMap<String, String> {
    fn env_names(&self) -> Vec<String> {
        self.keys().cloned().collect()
    }
    fn env_get(&self, name: &str) -> Option<String> {
        self.get(name).cloned()
    }
    fn env_set(&mut self, name: &str, value: String) {
        self.insert(name.to_owned(), value);
    }
    fn env_remove(&mut self, name: &str) {
        self.remove(name);
    }
}

impl EnvMap for std::collections::HashMap<String, String> {
    fn env_names(&self) -> Vec<String> {
        self.keys().cloned().collect()
    }
    fn env_get(&self, name: &str) -> Option<String> {
        self.get(name).cloned()
    }
    fn env_set(&mut self, name: &str, value: String) {
        self.insert(name.to_owned(), value);
    }
    fn env_remove(&mut self, name: &str) {
        self.remove(name);
    }
}

/// Removes every name a launch declared engine-only from a child environment (senpi#7901), so a child the
/// agent can reach - a shell, a PTY session, an eval kernel, the tool child - never inherits a name only
/// the engine and its extensions may read. The list variables themselves are withheld too, so a child
/// cannot learn what to look for.
///
/// On Windows a name is matched ASCII case-insensitively, because that is how the OS matches an
/// environment name: a declared `OMO_SOCKET` must also remove an inherited `Omo_Socket`.
pub fn withhold_names<M: EnvMap>(env: &mut M, names: &[String]) {
    withhold_names_on(env, names, cfg!(windows));
}

/// [`withhold_names`] with the platform comparison made explicit, so a test can exercise the Windows
/// rule on any host.
pub fn withhold_names_on<M: EnvMap>(env: &mut M, names: &[String], windows: bool) {
    if names.is_empty() {
        return;
    }
    for key in env.env_names() {
        let withheld = names.iter().any(|name| {
            if windows {
                name.eq_ignore_ascii_case(&key)
            } else {
                *name == key
            }
        });
        if withheld {
            env.env_remove(&key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(keys: &[&str]) -> BTreeMap<String, String> {
        keys.iter()
            .map(|k| ((*k).to_owned(), "v".to_owned()))
            .collect()
    }

    #[test]
    fn removes_every_pattern_class() {
        for key in [
            "FOO_TOKEN",
            "FOO_SECRET",
            "FOO_SECRET_KEY",
            "FOO_API_KEY",
            "FOO_APIKEY",
            "FOO_ACCESS_KEY",
            "FOO_PRIVATE_KEY",
            "FOO_PASSWORD",
            "FOO_PASSWD",
            "FOO_CREDENTIALS",
            "FOO_AUTH",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "GITHUB_TOKEN",
            "GH_TOKEN",
            "NPM_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN_2",
            "CLAUDE_CODE_OAUTH_TOKEN_16",
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "DATABASE_URL",
            "AWS_SECRETFOO",
        ] {
            let mut vars = env(&[key, "KEEP_ME"]);
            scrub_secrets(&mut vars, &[]);
            assert!(!vars.contains_key(key), "{key} should be scrubbed");
            assert!(vars.contains_key("KEEP_ME"));
        }
    }

    #[test]
    fn matching_is_case_insensitive() {
        let mut vars = env(&["github_token", "My_Api_Key", "database_url"]);
        scrub_secrets(&mut vars, &[]);
        assert!(vars.is_empty());
    }

    #[test]
    fn passthrough_keeps_exact_case_sensitive_names() {
        let mut vars = env(&["GITHUB_TOKEN", "github_token", "NPM_TOKEN"]);
        scrub_secrets(&mut vars, &["GITHUB_TOKEN".to_owned()]);
        assert_eq!(vars.keys().collect::<Vec<_>>(), ["GITHUB_TOKEN"]);
    }

    #[test]
    fn never_removes_ssh_auth_sock_path_or_home() {
        let mut vars = env(&["SSH_AUTH_SOCK", "PATH", "HOME", "FOO"]);
        scrub_secrets(&mut vars, &[]);
        assert_eq!(vars.len(), 4);
    }

    #[test]
    fn unnumbered_lookalikes_survive() {
        let mut vars = env(&[
            "CLAUDE_CODE_OAUTH_TOKEN_1",
            "CLAUDE_CODE_OAUTH_TOKEN_17",
            "TOKEN_COUNT",
        ]);
        scrub_secrets(&mut vars, &[]);
        assert_eq!(vars.len(), 3);
    }

    /// senpi test `engine-only-env.test.ts` "matches names case-insensitively on win32 only" (senpi#7901).
    /// Windows matches an environment name ASCII case-insensitively, so a declared `X_SECRET_SOCKET` also
    /// removes an inherited `x_secret_socket`; a POSIX host keeps the differently-cased name.
    #[test]
    fn withhold_names_matches_case_insensitively_on_windows_only() {
        let names = vec!["X_SECRET_SOCKET".to_owned()];
        let mut windows = env(&["x_secret_socket", "PATH"]);
        withhold_names_on(&mut windows, &names, true);
        assert!(!windows.contains_key("x_secret_socket"), "{windows:?}");
        assert_eq!(windows.get("PATH"), Some(&"v".to_owned()));

        let mut posix = env(&["x_secret_socket", "X_SECRET_SOCKET"]);
        withhold_names_on(&mut posix, &names, false);
        assert!(posix.contains_key("x_secret_socket"), "{posix:?}");
        assert!(!posix.contains_key("X_SECRET_SOCKET"));
    }

    /// senpi test "the bash tool's command cannot read them": the withheld name is absent from the child's
    /// map however the engine inherited it, and everything else survives.
    #[test]
    fn a_withheld_name_and_the_list_variable_leave_the_child_environment() {
        let mut env = env(&[
            "X_SECRET_SOCKET",
            "SENPI_ENGINE_ONLY_ENV",
            "ENGINE_ONLY_KEEP",
        ]);
        withhold_names(
            &mut env,
            &[
                "X_SECRET_SOCKET".to_owned(),
                "SENPI_ENGINE_ONLY_ENV".to_owned(),
            ],
        );
        assert_eq!(
            env.keys().map(String::as_str).collect::<Vec<_>>(),
            ["ENGINE_ONLY_KEEP"]
        );
    }

    /// An empty name list (a process that never registered a launch's names) withholds nothing, so a child keeps
    /// every variable it would otherwise see.
    #[test]
    fn an_empty_name_list_withholds_nothing() {
        let original = env(&["PATH", "HOME", "X_SECRET_SOCKET"]);
        let mut env = original.clone();
        withhold_names(&mut env, &[]);
        assert_eq!(env, original);
    }

    /// senpi#7901 / senpi#5635: a non-UTF-8 variable follows the same withholding rules as the text map,
    /// and Windows matches their names without case.
    #[test]
    fn non_utf8_names_follow_the_withholding_rules_and_windows_matches_without_case() {
        let engine_only = ["X_SECRET_SOCKET".to_owned()];
        for windows in [false, true] {
            assert!(keep_non_utf8_name("DATA", None, &engine_only, windows));
            assert!(!keep_non_utf8_name(
                "SENPI_RPC_HOST_INSTANCE_ID",
                None,
                &engine_only,
                windows
            ));
            assert!(!keep_non_utf8_name(
                "PI_SESSION_ID",
                None,
                &engine_only,
                windows
            ));
            assert!(!keep_non_utf8_name(
                "X_SECRET_SOCKET",
                None,
                &engine_only,
                windows
            ));
            // `None` scrubs no secret; an empty passthrough scrubs every secret-shaped name.
            assert!(keep_non_utf8_name(
                "DB_PASSWORD",
                None,
                &engine_only,
                windows
            ));
            assert!(!keep_non_utf8_name(
                "DB_PASSWORD",
                Some(&[]),
                &engine_only,
                windows
            ));
            assert!(keep_non_utf8_name(
                "DB_PASSWORD",
                Some(&["DB_PASSWORD".to_owned()]),
                &engine_only,
                windows
            ));
        }
        assert!(!keep_non_utf8_name(
            "x_secret_socket",
            None,
            &engine_only,
            true
        ));
        assert!(keep_non_utf8_name(
            "x_secret_socket",
            None,
            &engine_only,
            false
        ));
        assert!(!keep_non_utf8_name(
            "senpi_rpc_host_instance_id",
            None,
            &engine_only,
            true
        ));
        assert!(keep_non_utf8_name(
            "senpi_rpc_host_instance_id",
            None,
            &engine_only,
            false
        ));
        assert!(!keep_non_utf8_name(
            "pi_session_id",
            None,
            &engine_only,
            true
        ));
        assert!(keep_non_utf8_name(
            "pi_session_id",
            None,
            &engine_only,
            false
        ));
    }
}
