//! Secret scrubbing for the environment of model-run subprocesses (bash tool, eval kernel).
//!
//! SAFETY-DIVERGENCE(senpi tools/bash.ts): senpi hands the full host environment to every model-run
//! command. maho removes secret-looking variables from the FINAL model-visible environment, right
//! before spawn (see divergence SD-2). `SSH_AUTH_SOCK` is deliberately kept (git needs it): an
//! accepted risk. Host-side credential use (providers, MCP servers) is unaffected.

use std::collections::BTreeMap;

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

/// Every name a launch declared engine-only, registered once at startup by the engine. The scrub applies
/// them centrally, so every model-run child that goes through it withholds them - the bash tool, the eval
/// kernel, the PTY-backed shell and the tool child - not only the SDK's own `BashToolOptions`
/// (senpi#7901 review: a child spawned outside the SDK leaked the name).
static ENGINE_ONLY_NAMES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();

/// Records the launch's engine-only names for every later scrub. The first call wins: an extension that
/// edits the environment later can neither shorten the list nor drop it.
pub fn set_engine_only_names(names: Vec<String>) {
    let _ = ENGINE_ONLY_NAMES.set(names);
}

/// The engine-only names this process withholds.
pub fn engine_only_names() -> &'static [String] {
    ENGINE_ONLY_NAMES.get().map(Vec::as_slice).unwrap_or(&[])
}

/// Remove secret-looking variables from `env`, keeping the `passthrough` names, and always withhold
/// the launch's engine-only names (senpi#7901) even when the caller passes no passthrough list.
pub fn scrub_secrets(env: &mut BTreeMap<String, String>, passthrough: &[String]) {
    env.retain(|key, _| !is_secret_key(key, passthrough));
    withhold_registered(env);
}

/// Withholds the centrally registered engine-only names. Safe to call unconditionally; a no-op when no
/// launch registered names.
pub fn withhold_registered(env: &mut BTreeMap<String, String>) {
    withhold_names(env, engine_only_names());
}

/// The names a launch declared engine-only, removed from a child environment (senpi#7901). The caller reads
/// them once from `<BRAND>_ENGINE_ONLY_ENV` (`maho_core::engine_only_env`) and passes them here, so a child
/// the agent can reach never inherits a name only the engine and its extensions may read. The list
/// variables themselves are withheld too, so a child cannot learn what to look for.
///
/// On Windows a name is matched ASCII case-insensitively, because that is how the OS matches an
/// environment name: a declared `OMO_SOCKET` must also remove an inherited `Omo_Socket`.
pub fn withhold_names(env: &mut BTreeMap<String, String>, names: &[String]) {
    withhold_names_on(env, names, cfg!(windows));
}

/// [`withhold_names`] with the platform comparison made explicit, so a test can exercise the Windows rule
/// on any host.
pub fn withhold_names_on(env: &mut BTreeMap<String, String>, names: &[String], windows: bool) {
    if names.is_empty() {
        return;
    }
    let matches = |key: &str| {
        names.iter().any(|name| {
            if windows {
                name.eq_ignore_ascii_case(key)
            } else {
                name == key
            }
        })
    };
    env.retain(|key, _| !matches(key));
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

    /// senpi#7901 review (HIGH): the spawn path's own function must match a Windows environment name the
    /// way the OS does - ASCII case-insensitively - so a declared `OMO_SOCKET` also removes an inherited
    /// `Omo_Socket`. The case-insensitive helper used elsewhere is not this function.
    #[test]
    fn withhold_names_matches_case_insensitively_on_windows() {
        let names = vec!["OMO_SOCKET".to_owned()];
        let mut windows = env(&["Omo_Socket", "PATH"]);
        withhold_names_on(&mut windows, &names, true);
        assert!(!windows.contains_key("Omo_Socket"), "{windows:?}");
        assert_eq!(windows.get("PATH"), Some(&"v".to_owned()));

        let mut unix = env(&["Omo_Socket", "OMO_SOCKET", "PATH"]);
        withhold_names_on(&mut unix, &names, false);
        assert!(
            unix.contains_key("Omo_Socket"),
            "a case-sensitive platform keeps the differently-cased name: {unix:?}"
        );
        assert!(!unix.contains_key("OMO_SOCKET"));
    }
}
