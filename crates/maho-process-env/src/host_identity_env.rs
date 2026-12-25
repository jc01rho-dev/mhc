//! One owner for the host hand-off environment names (senpi#5635, senpi#7034).
//!
//! A host process marks its session children with `SENPI_RPC_*` variables that only the host may
//! read: the watchdog binding, the hand-off generation and instance, the credential channel, and
//! the socket secret. Every path that starts a session command - the shell environment, a PTY,
//! the tool child, the eval kernel - filters through this module, so a name added here cannot be
//! forgotten by one of them.
//!
//! Upstream keeps the owner module import-free; this copy depends only on `std` and the neutral
//! [`EnvMap`](crate::env_scrub::EnvMap) trait so it can live in the dependency-free process-env
//! crate and be reached from both `maho-core` and `maho-rpc`.

use crate::env_scrub::EnvMap;

pub const HOST_GENERATION_ENV: &str = "SENPI_RPC_HOST_GENERATION";
pub const HOST_INSTANCE_ID_ENV: &str = "SENPI_RPC_HOST_INSTANCE_ID";
pub const HOST_DAEMON_DIR_ENV: &str = "SENPI_RPC_HOST_DAEMON_DIR";
pub const HOST_STARTUP_EVENTS_ENV: &str = "SENPI_RPC_HOST_STARTUP_EVENTS";
pub const HOST_EXPECTED_RUNTIME_BUILD_ID_ENV: &str = "SENPI_RPC_HOST_EXPECTED_RUNTIME_BUILD_ID";
pub const INTERNAL_KEY_FD_ENV: &str = "SENPI_RPC_INTERNAL_KEY_FD";
pub const INTERNAL_KEY_ENV_PREFIX: &str = "SENPI_RPC_INTERNAL_KEY";
pub const RPC_CLIENT_CAPABILITIES_ENV: &str = "SENPI_RPC_CLIENT_CAPABILITIES";
pub const ORIGIN_HOST_INSTANCE_ENV: &str = "SENPI_RPC_ORIGIN_HOST_INSTANCE";
pub const SOCKET_SECRET_FILE_ENV: &str = "SENPI_RPC_SOCKET_SECRET_FILE";
pub const HOST_WATCH_LIFETIME_FIFO_ENV: &str = "SENPI_RPC_HOST_LIFETIME_FIFO";
pub const HOST_WATCH_FD_ENV: &str = "SENPI_RPC_HOST_WATCH_FD";
pub const HOST_WATCH_PPID_ENV: &str = "SENPI_RPC_HOST_WATCH_PPID";
pub const HOST_WATCH_PSTART_ENV: &str = "SENPI_RPC_HOST_WATCH_PSTART";
pub const HOST_WATCH_PSTART_TICKS_ENV: &str = "SENPI_RPC_HOST_WATCH_PSTART_TICKS";
pub const HOST_SCRATCH_DIR_ENV: &str = "SENPI_RPC_HOST_SCRATCH_DIR";
pub const HOST_PUBLIC_SOCKET_ENV: &str = "SENPI_RPC_HOST_PUBLIC_SOCKET";
pub const HOST_CLEANUP_PATHS_ENV: &str = "SENPI_RPC_HOST_CLEANUP_PATHS";

/// The binding variables a host watchdog removes from a consumed host process (senpi#5635).
pub const HOST_WATCH_ENV_NAMES: [&str; 8] = [
    HOST_WATCH_FD_ENV,
    HOST_WATCH_PPID_ENV,
    HOST_WATCH_PSTART_ENV,
    HOST_WATCH_PSTART_TICKS_ENV,
    HOST_WATCH_LIFETIME_FIFO_ENV,
    HOST_SCRATCH_DIR_ENV,
    HOST_PUBLIC_SOCKET_ENV,
    HOST_CLEANUP_PATHS_ENV,
];

/// Every host hand-off name a session command must not inherit (senpi#7034).
///
/// `HOST_STARTUP_EVENTS_ENV` is intentionally not in this list: upstream defines it as a host
/// variable that its producer consumes at load, so it stays out of the child filter.
/// `ORIGIN_HOST_INSTANCE_ENV` is not in the list either: it is what a child gets instead.
pub const HOST_HANDOFF_ENV_NAMES: [&str; 15] = [
    HOST_WATCH_FD_ENV,
    HOST_WATCH_PPID_ENV,
    HOST_WATCH_PSTART_ENV,
    HOST_WATCH_PSTART_TICKS_ENV,
    HOST_WATCH_LIFETIME_FIFO_ENV,
    HOST_SCRATCH_DIR_ENV,
    HOST_PUBLIC_SOCKET_ENV,
    HOST_CLEANUP_PATHS_ENV,
    INTERNAL_KEY_FD_ENV,
    SOCKET_SECRET_FILE_ENV,
    HOST_DAEMON_DIR_ENV,
    HOST_INSTANCE_ID_ENV,
    HOST_GENERATION_ENV,
    HOST_EXPECTED_RUNTIME_BUILD_ID_ENV,
    RPC_CLIENT_CAPABILITIES_ENV,
];

/// `name` without its `SENPI_` or `MAHO_` brand prefix, upper-cased when `windows`.
fn brand_suffix(name: &str, windows: bool) -> Option<String> {
    let name = if windows {
        name.to_ascii_uppercase()
    } else {
        name.to_owned()
    };
    name.strip_prefix("SENPI_")
        .or_else(|| name.strip_prefix("MAHO_"))
        .map(str::to_owned)
}

/// Whether `name` is a host hand-off variable that a session command must not inherit.
///
/// Matches every canonical name, its `MAHO_` brand alias and the whole `SENPI_RPC_INTERNAL_KEY*`
/// namespace; exactly on POSIX and case-insensitively on Windows, where `PATH` and `Path` are one
/// variable.
pub fn is_host_handoff_env_name(name: &str, windows: bool) -> bool {
    brand_suffix(name, windows).is_some_and(|suffix| {
        suffix.starts_with("RPC_INTERNAL_KEY")
            || HOST_HANDOFF_ENV_NAMES
                .iter()
                .any(|canonical| canonical.strip_prefix("SENPI_") == Some(suffix.as_str()))
    })
}

/// The host hand-off names in `present_names`, each once.
///
/// A native PTY starts its child from the real process environment and lays its override map on top,
/// so a name that is only missing from the map comes back: a PTY launch unsets these explicitly.
pub fn present_host_handoff_env_names<I>(present_names: I, windows: bool) -> Vec<String>
where
    I: IntoIterator<Item = String>,
{
    let names: std::collections::BTreeSet<String> = present_names
        .into_iter()
        .filter(|name| is_host_handoff_env_name(name, windows))
        .collect();
    names.into_iter().collect()
}

/// senpi `childEnvironmentOf`: the environment a session command may inherit.
///
/// Removes every host hand-off name, and - when the host published a non-blank instance id - sets
/// `SENPI_RPC_ORIGIN_HOST_INSTANCE` so the child still knows which host started it. An existing
/// origin value survives when no instance id is present, because origin is not a hand-off name.
pub fn child_environment_of<M: EnvMap>(env: &mut M) {
    child_environment_of_on(env, cfg!(windows));
}

/// [`child_environment_of`] with the platform comparison made explicit.
pub fn child_environment_of_on<M: EnvMap>(env: &mut M, windows: bool) {
    let mut canonical = None;
    let mut alias = None;
    for name in env.env_names() {
        if !is_host_handoff_env_name(&name, windows) {
            continue;
        }
        if brand_suffix(&name, windows).as_deref() == Some("RPC_HOST_INSTANCE_ID") {
            let slot = if name.to_ascii_uppercase().starts_with("SENPI_") {
                &mut canonical
            } else {
                &mut alias
            };
            // A blank value is no instance id: it must not hide the other brand's.
            if let Some(value) = env.env_get(&name).filter(|value| !value.trim().is_empty()) {
                *slot = Some(value);
            }
        }
        env.env_remove(&name);
    }
    if let Some(instance) = canonical.or(alias) {
        // Windows reads names case-insensitively, so an earlier origin under another casing would stay beside it.
        if windows {
            for name in env.env_names() {
                if name.eq_ignore_ascii_case(ORIGIN_HOST_INSTANCE_ENV) {
                    env.env_remove(&name);
                }
            }
        }
        env.env_set(ORIGIN_HOST_INSTANCE_ENV, instance.trim().to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    /// senpi `7034-agent-child-host-env.test.ts`: host-only names are removed, unrelated session
    /// state and the host idle-exit setting are kept.
    #[test]
    fn child_environment_removes_host_only_names_and_keeps_the_rest() {
        let mut vars = env(&[
            ("SENPI_RPC_HOST_GENERATION", "7"),
            ("SENPI_RPC_HOST_INSTANCE_ID", "host-instance"),
            ("SENPI_RPC_HOST_DAEMON_DIR", "/daemon"),
            ("SENPI_RPC_HOST_EXPECTED_RUNTIME_BUILD_ID", "build-id"),
            ("SENPI_RPC_CLIENT_CAPABILITIES", "{}"),
            ("SENPI_RPC_INTERNAL_KEY_FD", "5"),
            ("SENPI_RPC_INTERNAL_KEY_WORKER", "6"),
            ("SENPI_RPC_HOST_WATCH_FD", "9"),
            ("PI_SESSION_ID", "session"),
            ("SENPI_RPC_HOST_IDLE_EXIT_MS", "1000"),
            ("OMO_RPC_SOCKET_PATH", "/socket"),
            ("ISSUE_7034_UNRELATED", "keep"),
        ]);
        child_environment_of_on(&mut vars, false);
        for removed in [
            "SENPI_RPC_HOST_GENERATION",
            "SENPI_RPC_HOST_INSTANCE_ID",
            "SENPI_RPC_HOST_DAEMON_DIR",
            "SENPI_RPC_HOST_EXPECTED_RUNTIME_BUILD_ID",
            "SENPI_RPC_CLIENT_CAPABILITIES",
            "SENPI_RPC_INTERNAL_KEY_FD",
            "SENPI_RPC_INTERNAL_KEY_WORKER",
            "SENPI_RPC_HOST_WATCH_FD",
        ] {
            assert!(!vars.contains_key(removed), "{removed} must be withheld");
        }
        assert_eq!(
            vars.get("PI_SESSION_ID").map(String::as_str),
            Some("session")
        );
        assert_eq!(
            vars.get("SENPI_RPC_HOST_IDLE_EXIT_MS").map(String::as_str),
            Some("1000")
        );
        assert_eq!(
            vars.get("OMO_RPC_SOCKET_PATH").map(String::as_str),
            Some("/socket")
        );
        assert_eq!(
            vars.get("ISSUE_7034_UNRELATED").map(String::as_str),
            Some("keep")
        );
        assert_eq!(
            vars.get(ORIGIN_HOST_INSTANCE_ENV).map(String::as_str),
            Some("host-instance")
        );
    }

    #[test]
    fn existing_origin_survives_and_blank_instance_does_not_replace_it() {
        let mut vars = env(&[
            ("SENPI_RPC_HOST_INSTANCE_ID", "   "),
            (ORIGIN_HOST_INSTANCE_ENV, "earlier-host"),
        ]);
        child_environment_of_on(&mut vars, false);
        assert_eq!(
            vars.get(ORIGIN_HOST_INSTANCE_ENV).map(String::as_str),
            Some("earlier-host")
        );
        let mut vars = env(&[("SENPI_RPC_HOST_INSTANCE_ID", "  next-host  ")]);
        child_environment_of_on(&mut vars, false);
        assert_eq!(
            vars.get(ORIGIN_HOST_INSTANCE_ENV).map(String::as_str),
            Some("next-host")
        );
    }

    #[test]
    fn maho_brand_aliases_and_internal_key_names_are_withheld_too() {
        let mut vars = env(&[
            ("MAHO_RPC_HOST_GENERATION", "7"),
            ("MAHO_RPC_INTERNAL_KEY_FD", "5"),
            ("SENPI_RPC_INTERNAL_KEY_EXTRA", "8"),
            ("MAHO_RPC_HOST_IDLE_EXIT_MS", "kept"),
        ]);
        child_environment_of_on(&mut vars, false);
        assert_eq!(vars.len(), 1);
        assert!(vars.contains_key("MAHO_RPC_HOST_IDLE_EXIT_MS"));
    }

    #[test]
    fn windows_matching_is_case_insensitive_and_platform_explicit() {
        let mut windows = env(&[
            ("senpi_rpc_host_generation", "7"),
            ("sEnPi_RpC_iNtErNaL_kEy_WoRkEr", "6"),
            ("KEEP", "yes"),
        ]);
        child_environment_of_on(&mut windows, true);
        assert_eq!(windows.len(), 1);
        assert!(windows.contains_key("KEEP"));

        let mut aliases = env(&[
            ("maho_rpc_host_generation", "7"),
            ("sEnPi_RpC_iNtErNaL_kEy_WoRkEr", "6"),
            ("KEEP", "yes"),
        ]);
        child_environment_of_on(&mut aliases, true);
        assert_eq!(aliases.len(), 1);
        assert!(aliases.contains_key("KEEP"));

        let mut posix = env(&[("senpi_rpc_host_generation", "7")]);
        child_environment_of_on(&mut posix, false);
        assert!(posix.contains_key("senpi_rpc_host_generation"));
    }

    #[test]
    fn watchdog_names_are_all_handoff_names_and_startup_events_is_not() {
        for name in HOST_WATCH_ENV_NAMES {
            assert!(HOST_HANDOFF_ENV_NAMES.contains(&name), "{name}");
        }
        assert!(!is_host_handoff_env_name(HOST_STARTUP_EVENTS_ENV, false));
        assert_eq!(HOST_HANDOFF_ENV_NAMES.len(), 15);
    }

    #[test]
    fn present_handoff_names_are_listed_once_and_unrelated_names_are_not() {
        let present = [
            "SENPI_RPC_INTERNAL_KEY_DYNAMIC",
            "MAHO_RPC_HOST_GENERATION",
            "MAHO_RPC_HOST_GENERATION",
            "UNRELATED",
        ]
        .map(str::to_owned);
        assert_eq!(
            present_host_handoff_env_names(present, false),
            ["MAHO_RPC_HOST_GENERATION", "SENPI_RPC_INTERNAL_KEY_DYNAMIC"]
        );
    }

    #[test]
    fn a_blank_instance_id_does_not_hide_the_brand_alias() {
        let mut vars = env(&[
            ("SENPI_RPC_HOST_INSTANCE_ID", "   "),
            ("MAHO_RPC_HOST_INSTANCE_ID", "alias-host"),
        ]);
        child_environment_of_on(&mut vars, false);
        assert_eq!(vars, env(&[(ORIGIN_HOST_INSTANCE_ENV, "alias-host")]));
    }

    #[test]
    fn a_windows_origin_under_another_casing_is_replaced_not_duplicated() {
        let mut vars = env(&[
            ("senpi_rpc_origin_host_instance", "earlier-host"),
            ("SENPI_RPC_HOST_INSTANCE_ID", "host-instance"),
        ]);
        child_environment_of_on(&mut vars, true);
        assert_eq!(vars, env(&[(ORIGIN_HOST_INSTANCE_ENV, "host-instance")]));
    }
}
