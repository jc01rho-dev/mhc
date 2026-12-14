//! Port of senpi `packages/coding-agent/src/core/engine-only-env.ts` (senpi#7901).
//!
//! An embedding app hands the engine names only the engine and its extensions may read, listed
//! comma-separated in `<BRAND>_ENGINE_ONLY_ENV` (`OMO_ENGINE_ONLY_ENV`, `SENPI_ENGINE_ONLY_ENV`), such as a
//! socket whose peers are admitted by pid. No child the agent can reach - the bash tool, a PTY session, a
//! user `!` command, an eval kernel, the tool child - may inherit one of them or the list itself. The
//! engine's own environment keeps both.
//!
//! Deleting a name from the process environment cannot do this: a PTY backend builds its child from the
//! real environment, so every spawn path withholds the names from the map it hands the child (and tells the
//! PTY backends to unset them). The list is read once, when the engine starts, by
//! `maho_process_env::env_scrub::set_engine_only_names`, so an extension that edits the environment later
//! can neither shorten the list nor drop the list variable to let a name through.

use std::collections::HashMap;

use crate::brand::{brand_env_names, brand_profile, env_value};

const ENGINE_ONLY_ENV_SUFFIX: &str = "ENGINE_ONLY_ENV";

/// A POSIX-shaped name: a letter or underscore first, then letters, digits or underscores.
fn is_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|character| character.is_ascii_alphanumeric() || character == '_')
}

/// The names `env` lists in its brand's `ENGINE_ONLY_ENV`: trimmed, with empty and invalid entries ignored.
pub fn listed_engine_only_names(env: &HashMap<String, String>) -> Vec<String> {
    env_value(ENGINE_ONLY_ENV_SUFFIX, env)
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|name| is_env_name(name))
        .map(str::to_owned)
        .collect()
}

/// The names `env` declares engine-only: every valid entry of the list, plus the list variable names
/// themselves, so a child cannot learn the list and then read what it names.
pub fn engine_only_env_names(env: &HashMap<String, String>) -> Vec<String> {
    let mut names: Vec<String> = brand_env_names(ENGINE_ONLY_ENV_SUFFIX, Some(&brand_profile()));
    for name in listed_engine_only_names(env) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// Whether the launch listed at least one valid name. Only then does a child withhold anything.
pub fn engine_only_env_active(env: &HashMap<String, String>) -> bool {
    !listed_engine_only_names(env).is_empty()
}

/// The engine-only names this process withholds, read from the launch environment when the engine starts,
/// and whether the launch listed any valid name.
///
/// A process that never registers (a library embedder, a test) withholds nothing and is never active; the
/// engine's own CLI registers both once (`crates/maho-cli/src/cli/runtime.rs`).
pub fn launch_engine_only_env() -> (Vec<String>, bool) {
    let launch: HashMap<String, String> = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .collect();
    (
        engine_only_env_names(&launch),
        engine_only_env_active(&launch),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    /// senpi test `engine-only-env.test.ts` "keeps trimmed valid names, ignores invalid and empty entries,
    /// and always lists the list variable" (senpi#7901).
    #[test]
    fn the_list_is_trimmed_to_valid_names_and_always_includes_the_list_variables() {
        let declared = env(&[("SENPI_ENGINE_ONLY_ENV", " A_SOCKET , bad-name,9X,,_b2 ")]);
        let names = engine_only_env_names(&declared);
        assert!(names.contains(&"A_SOCKET".to_owned()), "{names:?}");
        assert!(names.contains(&"_b2".to_owned()), "{names:?}");
        assert!(!names.contains(&"bad-name".to_owned()), "{names:?}");
        assert!(!names.contains(&"9X".to_owned()), "{names:?}");
        assert!(!names.contains(&"".to_owned()), "{names:?}");
        for variable in [
            "SENPI_ENGINE_ONLY_ENV",
            "OMO_ENGINE_ONLY_ENV",
            "MAHO_ENGINE_ONLY_ENV",
        ] {
            assert!(
                names.contains(&variable.to_owned()),
                "the list variables are engine-only too: {names:?}"
            );
        }
    }

    /// senpi test "without the list variable, withholds nothing a child would otherwise see".
    #[test]
    fn an_empty_list_is_inactive_and_lists_only_the_list_variables() {
        let empty = env(&[("PATH", "/bin"), ("HOME", "/home/someone")]);
        assert!(!engine_only_env_active(&empty));
        assert!(listed_engine_only_names(&empty).is_empty());
        assert_eq!(
            engine_only_env_names(&empty),
            brand_env_names(ENGINE_ONLY_ENV_SUFFIX, Some(&brand_profile()))
        );

        assert!(engine_only_env_active(&env(&[(
            "OMO_ENGINE_ONLY_ENV",
            "X_SECRET_SOCKET"
        )])));
    }

    /// An invalid entry is not a name a child could read anyway: `not-a-name` cannot be exported, so the
    /// list keeps it out and the environment keeps the variable.
    #[test]
    fn invalid_entries_neither_count_as_active_nor_name_a_withheld_variable() {
        let declared = env(&[("SENPI_ENGINE_ONLY_ENV", "not-a-name, ,")]);
        assert!(!engine_only_env_active(&declared));
        assert!(!engine_only_env_names(&declared).contains(&"not-a-name".to_owned()));
    }

    /// The brand's own prefix wins over a legacy prefix, and `OMO`/`SENPI` are read before `PI`/`MAHO`.
    #[test]
    fn the_brand_prefix_is_read_first_and_a_legacy_prefix_still_works() {
        let listed = env(&[("OMO_ENGINE_ONLY_ENV", "FROM_OMO")]);
        assert_eq!(listed_engine_only_names(&listed), ["FROM_OMO"]);
        let listed = env(&[("PI_ENGINE_ONLY_ENV", "FROM_PI")]);
        assert_eq!(listed_engine_only_names(&listed), ["FROM_PI"]);
    }
}
