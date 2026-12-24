//! Port of the environment helper of senpi `packages/coding-agent/src/utils/shell.ts`.

use std::collections::BTreeMap;

/// The environment agent-spawned shells get: the user's shell environment plus the kill guard's
/// runtime layer (senpi#5349).
pub fn get_shell_env() -> BTreeMap<String, String> {
    crate::kill_guard::runtime::with_kill_guard_runtime(get_user_shell_env())
}

/// `getShellEnv()` for a command the user typed (`!cmd`): the process environment (including
/// extension `process.env` writes) with declared credentials withheld (senpi#6820) and the agent
/// bin dir prepended to PATH, without the kill guard runtime layer, which judges only what the
/// agent runs (senpi#5349).
///
/// senpi#7901: the launch's engine-only names are withheld here, so every shell child built from this
/// map - the bash tool, the PTY bash tool, a user `!` command - never inherits one.
pub fn get_user_shell_env() -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> =
        maho_tools::credential_proxy_holds::with_credential_proxy(maho_ext_api::process_env::vars());
    // senpi#5635: a session command never inherits the host's hand-off variables; a published
    // host instance remains visible through ORIGIN_HOST_INSTANCE.
    maho_tools::env_scrub::child_environment_of(&mut env);
    maho_tools::env_scrub::withhold_registered(&mut env);
    let key = env
        .keys()
        .find(|key| key.eq_ignore_ascii_case("path"))
        .cloned()
        .unwrap_or_else(|| "PATH".to_owned());
    let current = env.get(&key).cloned().unwrap_or_default();
    let bin = crate::config::get_bin_dir();
    let delimiter = if cfg!(windows) { ';' } else { ':' };
    if !current.split(delimiter).any(|entry| entry == bin) {
        env.insert(
            key,
            if current.is_empty() {
                bin
            } else {
                format!("{bin}{delimiter}{current}")
            },
        );
    }
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_env_puts_the_agent_bin_dir_on_path_once() {
        let env = get_shell_env();
        let key = env
            .keys()
            .find(|key| key.eq_ignore_ascii_case("path"))
            .expect("path key");
        let bin = crate::config::get_bin_dir();
        let delimiter = if cfg!(windows) { ';' } else { ':' };
        assert_eq!(
            env[key]
                .split(delimiter)
                .filter(|entry| *entry == bin)
                .count(),
            1
        );
    }
}
