//! Port of senpi `packages/coding-agent/src/core/project-executable-settings.ts` (senpi#6362, #7595,
//! #7638, #7636).
//!
//! Settings that name an executable or a command line - or that enable a provider which runs one a
//! project can choose - are honoured only from global settings or from a project the person trusted.
//! From any other project they are dropped and reported as ignored, naming the file by its path
//! relative to the project (`.maho/settings.json`), never its absolute path.
//!
//! The gate is applied on every load, so a key stays ignored from an untrusted project after a reload
//! or after the project trust is set again (#7636): trust does not default to true, and a saved
//! decision is what makes it true.

use std::path::{Path, PathBuf};

/// The executable-naming settings, as the dotted paths a project's settings may set.
pub const EXECUTABLE_SETTING_PATHS: [&str; 6] = [
    "shellPath",
    "shellCommandPrefix",
    "npmCommand",
    "externalEditor",
    "cursorCliOauthProvider.enabled",
    "cursorCliOauthProvider.executablePath",
];

/// Where the saved per-project trust decisions live (`agentDir/trust.json`).
pub fn project_trust_file_path(agent_dir: &Path) -> PathBuf {
    agent_dir.join("trust.json")
}

/// The executable-naming key `path` names, in dotted form, when `settings` sets it.
fn sets(settings: &serde_json::Value, path: &str) -> bool {
    let mut current = settings;
    for key in path.split('.') {
        match current.get(key) {
            Some(next) => current = next,
            None => return false,
        }
    }
    true
}

/// The executable-naming keys a project's already-loaded settings set.
pub fn executable_setting_paths_in(settings: &serde_json::Value) -> Vec<&'static str> {
    EXECUTABLE_SETTING_PATHS
        .into_iter()
        .filter(|path| sets(settings, path))
        .collect()
}

/// `settings` without the given dotted paths; a parent object the removal empties is removed too.
pub fn without_setting_paths(settings: &serde_json::Value, paths: &[&str]) -> serde_json::Value {
    let mut copy = settings.clone();
    for path in paths {
        let keys: Vec<&str> = path.split('.').collect();
        let Some((last, parents)) = keys.split_last() else {
            continue;
        };
        let mut node = &mut copy;
        let mut reached = true;
        for key in parents {
            match node.get_mut(*key) {
                Some(next) => node = next,
                None => {
                    reached = false;
                    break;
                }
            }
        }
        if !reached {
            continue;
        }
        if let Some(object) = node.as_object_mut() {
            object.remove(*last);
            if object.is_empty() && !parents.is_empty() {
                // The parent is emptied by this removal: drop it from its own parent.
                let mut node = &mut copy;
                for key in &parents[..parents.len() - 1] {
                    match node.get_mut(*key) {
                        Some(next) => node = next,
                        None => break,
                    }
                }
                if let Some(object) = node.as_object_mut() {
                    object.remove(parents[parents.len() - 1]);
                }
            }
        }
    }
    copy
}

/// The notice for a project scope an untrusted project's settings were dropped from.
///
/// `settings_path` is the file the project scope was loaded from; it is named relative to `project`,
/// so the notice reads `.maho/settings.json` rather than an absolute path (#7638).
pub fn ignored_project_settings_notice(
    project: &Path,
    settings_path: &Path,
    keys: &[&str],
) -> Option<String> {
    if keys.is_empty() {
        return None;
    }
    let named = settings_path
        .strip_prefix(project)
        .unwrap_or(settings_path)
        .display()
        .to_string();
    Some(format!(
        "Ignoring project settings that name an executable or a command line ({}) from the untrusted project {}: trust the project to honour them.",
        keys.join(", "),
        named
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_the_executable_naming_keys_are_found() {
        let settings = json!({
            "shellPath": "/bin/zsh",
            "npmCommand": ["npm", "ci"],
            "cursorCliOauthProvider": {"enabled": true, "executablePath": "/usr/bin/cursor"},
            "theme": "dark",
            "model": "gpt-5",
        });
        assert_eq!(
            executable_setting_paths_in(&settings),
            [
                "shellPath",
                "npmCommand",
                "cursorCliOauthProvider.enabled",
                "cursorCliOauthProvider.executablePath",
            ]
        );
    }

    /// senpi test `project-executable-settings.test.ts`: the removed keys leave everything else, and an
    /// emptied parent object goes with them.
    #[test]
    fn removing_the_executable_keys_keeps_every_other_setting() {
        let settings = json!({
            "shellPath": "/bin/zsh",
            "theme": "dark",
            "cursorCliOauthProvider": {"enabled": true},
        });
        let stripped =
            without_setting_paths(&settings, &["shellPath", "cursorCliOauthProvider.enabled"]);
        assert_eq!(stripped, json!({"theme": "dark"}));
        assert_eq!(
            settings["shellPath"],
            json!("/bin/zsh"),
            "the input is untouched"
        );
    }

    /// senpi#7638: the notice names the file relative to the project, never its absolute path.
    #[test]
    fn the_notice_names_the_file_relative_to_the_project() {
        let notice = ignored_project_settings_notice(
            Path::new("/work/app"),
            Path::new("/work/app/.maho/settings.json"),
            &["shellPath"],
        )
        .expect("a notice for ignored keys");
        assert!(notice.contains(".maho/settings.json"), "{notice}");
        assert!(!notice.contains("/work/app"), "{notice}");
        assert!(notice.contains("shellPath"), "{notice}");
    }

    #[test]
    fn no_keys_means_no_notice() {
        assert!(
            ignored_project_settings_notice(
                Path::new("/work/app"),
                Path::new("/work/app/.maho/settings.json"),
                &[]
            )
            .is_none()
        );
    }

    #[test]
    fn the_trust_file_lives_in_the_agent_dir() {
        assert_eq!(
            project_trust_file_path(Path::new("/home/me/.maho/agent")),
            PathBuf::from("/home/me/.maho/agent/trust.json")
        );
    }
}
