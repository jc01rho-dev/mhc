//! Port of senpi `packages/coding-agent/src/core/engine-only-env.ts` (senpi#7901).
//!
//! Engine-only environment: names an embedding app hands the engine (its extensions) and that no child
//! the agent can reach - a shell, a PTY session, an eval kernel, the tool child - may inherit, such as a
//! socket whose peers are admitted by pid. The launch lists them, comma-separated, in
//! `<BRAND>_ENGINE_ONLY_ENV` (`OMO_ENGINE_ONLY_ENV`, `SENPI_ENGINE_ONLY_ENV`); the list variables
//! themselves are engine-only too.
//!
//! Removing a name from the process environment cannot do this: a child spawned by a shell wrapper or a
//! PTY backend reads the real environment, so each withheld name is set in the *child's* map instead -
//! `child_environment` with the names absent, over every value the engine inherited.

use std::collections::HashMap;

use crate::brand::{brand_env_names, env_value};

const ENGINE_ONLY_ENV_SUFFIX: &str = "ENGINE_ONLY_ENV";

/// A POSIX-shaped name: a letter or underscore, then letters, digits or underscores.
fn is_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The names `env` lists in its brand's `ENGINE_ONLY_ENV`, trimmed, with empty and invalid entries ignored.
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
    let mut names: Vec<String> =
        brand_env_names(ENGINE_ONLY_ENV_SUFFIX, Some(&crate::brand::brand_profile()));
    for name in listed_engine_only_names(env) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// Whether the launch listed at least one valid name: only then does anything need withholding.
pub fn engine_only_env_active(env: &HashMap<String, String>) -> bool {
    !listed_engine_only_names(env).is_empty()
}

/// `env` without every name in `names`: the withheld names are absent, including over a value the engine
/// inherited. `windows` matches names case-insensitively, as a Windows environment does.
pub fn without_engine_only_env(
    env: &HashMap<String, String>,
    names: &[String],
    windows: bool,
) -> HashMap<String, String> {
    let key_of = |name: &str| {
        if windows {
            name.to_ascii_uppercase()
        } else {
            name.to_owned()
        }
    };
    let withheld: Vec<String> = names.iter().map(|name| key_of(name)).collect();
    env.iter()
        .filter(|(key, _)| !withheld.contains(&key_of(key)))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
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

    /// senpi test `engine-only-env.test.ts` (senpi#7901): only valid names are listed, and the list
    /// variables are engine-only even when the list is empty.
    #[test]
    fn the_list_is_trimmed_to_valid_names_and_always_includes_its_own_variable() {
        let declared = env(&[(
            "MAHO_ENGINE_ONLY_ENV",
            " OMO_SOCKET , bad-name, 1BAD, , GOOD_2 ",
        )]);
        let names = engine_only_env_names(&declared);
        assert!(names.contains(&"OMO_SOCKET".to_owned()), "{names:?}");
        assert!(names.contains(&"GOOD_2".to_owned()), "{names:?}");
        assert!(!names.contains(&"bad-name".to_owned()), "{names:?}");
        assert!(!names.contains(&"1BAD".to_owned()), "{names:?}");
        assert!(!names.contains(&"".to_owned()), "{names:?}");
        assert!(
            names.contains(&"MAHO_ENGINE_ONLY_ENV".to_owned()),
            "the list variable is engine-only too: {names:?}"
        );
    }

    #[test]
    fn an_empty_list_is_inactive_but_the_list_variables_stay_engine_only() {
        let empty = env(&[]);
        assert!(!engine_only_env_active(&empty));
        assert!(
            !engine_only_env_names(&empty).is_empty(),
            "the brand list variables are engine-only even with no entries"
        );

        let listed = env(&[("MAHO_ENGINE_ONLY_ENV", "OMO_SOCKET")]);
        assert!(engine_only_env_active(&listed));
    }

    /// senpi test: a namesake the engine inherited is withheld from the child, not merely deleted from a
    /// copy that a spawner would rebuild from the real environment.
    #[test]
    fn a_withheld_name_is_absent_from_the_child_environment() {
        let inherited = env(&[
            ("OMO_SOCKET", "/run/omo.sock"),
            ("PATH", "/usr/bin"),
            ("MAHO_ENGINE_ONLY_ENV", "OMO_SOCKET"),
        ]);
        let names = engine_only_env_names(&inherited);
        let child = without_engine_only_env(&inherited, &names, false);
        assert!(!child.contains_key("OMO_SOCKET"), "{child:?}");
        assert!(
            !child.contains_key("MAHO_ENGINE_ONLY_ENV"),
            "the child cannot learn the list: {child:?}"
        );
        assert_eq!(child.get("PATH"), Some(&"/usr/bin".to_owned()));
    }

    #[test]
    fn windows_matches_names_case_insensitively() {
        let inherited = env(&[("Omo_Socket", "x"), ("MAHO_ENGINE_ONLY_ENV", "OMO_SOCKET")]);
        let child = without_engine_only_env(&inherited, &engine_only_env_names(&inherited), true);
        assert!(child.is_empty(), "{child:?}");
    }
}
