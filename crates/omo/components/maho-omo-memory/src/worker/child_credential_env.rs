//! Credentials that let a process act on the person's repositories or code-hosting account.
//!
//! A reflection or dream child edits only its memory worktree and the parent commits for it
//! (omo #16172), so none of these may reach it. Model provider keys stay: the child needs them
//! to run its model.

use std::collections::BTreeMap;

const REPOSITORY_CREDENTIAL_NAMES: [&str; 7] = [
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
    "GITLAB_TOKEN",
    "SSH_AUTH_SOCK",
    "SSH_ASKPASS",
];

/// Remove every repository credential and every `GIT_*` variable (in any case) from `env`.
pub fn without_repository_credentials(env: BTreeMap<String, String>) -> BTreeMap<String, String> {
    env.into_iter()
        .filter(|(name, _)| {
            let upper = name.to_uppercase();
            !(upper.starts_with("GIT_") || REPOSITORY_CREDENTIAL_NAMES.contains(&upper.as_str()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repository_credentials_and_git_variables_are_removed_and_model_keys_kept() {
        let env = [
            ("GH_TOKEN", "a"),
            ("github_token", "b"),
            ("GIT_ASKPASS", "c"),
            ("git_config_parameters", "d"),
            ("SSH_AUTH_SOCK", "e"),
            ("ANTHROPIC_API_KEY", "f"),
            ("PATH", "g"),
            ("MY_GIT_HOME", "h"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
        let scrubbed = without_repository_credentials(env);
        for name in ["ANTHROPIC_API_KEY", "PATH", "MY_GIT_HOME"] {
            assert!(scrubbed.contains_key(name), "{name}");
        }
        for name in [
            "GH_TOKEN",
            "github_token",
            "GIT_ASKPASS",
            "git_config_parameters",
            "SSH_AUTH_SOCK",
        ] {
            assert!(!scrubbed.contains_key(name), "{name}");
        }
    }
}
