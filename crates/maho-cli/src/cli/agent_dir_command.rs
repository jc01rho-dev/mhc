//! Port of senpi `packages/coding-agent/src/cli/agent-dir-command.ts` (v2026.10.27-2).
//!
//! A metadata command, answered before settings, migrations, extensions or hosts. The directory is
//! the very same `get_agent_dir()` every session uses; the remaining fields describe that decision
//! rather than choosing another directory.

use std::collections::HashMap;

use serde_json::json;

/// One versioned JSON record and the exit code for `config agent-dir ...`; `None` for any other argv.
pub fn agent_directory_command_output(
    args: &[String],
    env: &HashMap<String, String>,
    home_dir: &str,
) -> Option<(String, i32)> {
    if args.first().map(String::as_str) != Some("config")
        || args.get(1).map(String::as_str) != Some("agent-dir")
    {
        return None;
    }
    if args.len() != 3 || args[2] != "--json" {
        let record = json!({
            "version": 1,
            "ok": false,
            "code": "invalid_arguments",
            "message": format!("Usage: {} config agent-dir --json", maho_core::config::app_name()),
        });
        return Some((format!("{record}\n"), 2));
    }
    // `get_agent_dir()` panics on the test guard; resolve and check here so the failure is a record,
    // never a panic message on stderr.
    let cwd = std::env::current_dir()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".to_owned());
    let env_override = maho_core::brand::env_value("CODING_AGENT_DIR", env);
    let dir =
        maho_core::config::resolve_agent_dir_with(&cwd, home_dir, env_override.as_deref(), env);
    if let Err(error) = maho_core::config::assert_agent_dir_allowed_in_tests(
        &dir,
        &maho_core::config::config_dir_name(),
        env,
    ) {
        let record = json!({
            "version": 1,
            "ok": false,
            "code": "selection_failed",
            "message": error.to_string(),
        });
        return Some((format!("{record}\n"), 1));
    }
    Some((format!("{}\n", describe_selection(&dir, env, home_dir)), 0))
}

/// The success record for an already selected `dir`.
pub fn describe_selection(
    dir: &str,
    env: &HashMap<String, String>,
    home_dir: &str,
) -> serde_json::Value {
    let profile = maho_core::brand::brand_profile();
    let selector = maho_core::brand::brand_env_names("CODING_AGENT_DIR", Some(&profile))
        .into_iter()
        .find(|name| env.contains_key(name));
    let explicit = selector.filter(|name| env.get(name).is_some_and(|value| !value.is_empty()));
    let config_dir = maho_core::config::config_dir_name();
    let default_root = if maho_core::config::has_relocated_brand_home_with(env) {
        std::path::PathBuf::from(maho_core::config::brand_home_dir_with(home_dir, env))
    } else if env
        .get(maho_core::config::OMO_HOME_ENV)
        .is_some_and(|value| !value.trim().is_empty())
    {
        std::path::PathBuf::from(maho_core::config::omo_home_dir_in(home_dir, env))
    } else {
        std::path::Path::new(home_dir).join(&config_dir)
    };
    let home_default = if maho_core::config::config_flat_layout() {
        default_root
    } else {
        default_root.join("agent")
    };
    let rule = if explicit.is_some() {
        "environment"
    } else if std::path::Path::new(dir) == home_default {
        "home-default"
    } else {
        "project-local"
    };
    let source = explicit.unwrap_or_else(|| {
        if rule == "project-local" {
            "project-local".to_owned()
        } else {
            "default".to_owned()
        }
    });
    json!({
        "version": 1,
        "ok": true,
        "dir": dir,
        "source": source,
        "rule": rule,
        "brandedPrefix": profile.env_prefix,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn other_commands_are_not_answered() {
        assert!(
            agent_directory_command_output(&argv(&["config"]), &HashMap::new(), "/h").is_none()
        );
        assert!(
            agent_directory_command_output(&argv(&["install", "agent-dir"]), &HashMap::new(), "/h")
                .is_none()
        );
    }

    #[test]
    fn malformed_arguments_are_one_typed_record_with_exit_two() {
        for extra in [
            &[][..],
            &["--help"][..],
            &["--json", "extra"][..],
            &["--json", "--help"][..],
            &["--json", "--json"][..],
            &["--bad", "--json"][..],
        ] {
            let mut args = argv(&["config", "agent-dir"]);
            args.extend(extra.iter().map(|item| (*item).to_owned()));
            let (text, code) =
                agent_directory_command_output(&args, &HashMap::new(), "/h").expect("answered");
            assert_eq!(code, 2);
            assert_eq!(text.trim().lines().count(), 1);
            let record: serde_json::Value = serde_json::from_str(&text).expect("json");
            assert_eq!(record["ok"], false);
            assert_eq!(record["version"], 1);
            assert_eq!(record["code"], "invalid_arguments");
            assert!(record["message"].is_string());
        }
    }

    #[test]
    fn an_explicit_selector_reports_the_environment_rule() {
        let profile = maho_core::brand::brand_profile();
        let name = format!("{}_CODING_AGENT_DIR", profile.env_prefix);
        let env = HashMap::from([(name.clone(), "/store".to_owned())]);
        let record = describe_selection("/store", &env, "/home/u");
        assert_eq!(record["rule"], "environment");
        assert_eq!(record["source"], name);
        assert_eq!(record["brandedPrefix"], profile.env_prefix);
    }

    #[test]
    fn the_home_default_and_project_local_rules() {
        let config_dir = maho_core::config::config_dir_name();
        let home_default = if maho_core::config::config_flat_layout() {
            format!("/home/u/{config_dir}")
        } else {
            format!("/home/u/{config_dir}/agent")
        };
        let record = describe_selection(&home_default, &HashMap::new(), "/home/u");
        assert_eq!(record["rule"], "home-default");
        assert_eq!(record["source"], "default");
        let record = describe_selection("/home/u/p/.x/agent", &HashMap::new(), "/home/u");
        assert_eq!(record["rule"], "project-local");
        assert_eq!(record["source"], "project-local");
    }

    #[test]
    fn a_relocated_brand_home_is_the_only_home_default() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("user");
        let brand = tmp.path().join("app-home");
        let env = HashMap::from([(
            maho_core::config::env_home_var(),
            brand.to_string_lossy().into_owned(),
        )]);
        let default = if maho_core::config::config_flat_layout() {
            brand.clone()
        } else {
            brand.join("agent")
        };
        assert_eq!(
            describe_selection(&default.to_string_lossy(), &env, &home.to_string_lossy())["rule"],
            "home-default"
        );
        let user_default = home
            .join(maho_core::config::config_dir_name())
            .join("agent");
        assert_eq!(
            describe_selection(
                &user_default.to_string_lossy(),
                &env,
                &home.to_string_lossy()
            )["rule"],
            "project-local"
        );
    }

    #[test]
    fn the_command_output_resolves_the_brand_home_from_its_env() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("user");
        let brand = tmp.path().join("app-home");
        let env = HashMap::from([(
            maho_core::config::env_home_var(),
            brand.to_string_lossy().into_owned(),
        )]);
        let (text, code) = agent_directory_command_output(
            &argv(&["config", "agent-dir", "--json"]),
            &env,
            &home.to_string_lossy(),
        )
        .expect("answered");
        assert_eq!(code, 0);
        let record: serde_json::Value = serde_json::from_str(&text).expect("json");
        let expected = if maho_core::config::config_flat_layout() {
            brand.clone()
        } else {
            brand.join("agent")
        };
        assert_eq!(record["rule"], "home-default");
        assert_eq!(record["dir"], expected.to_string_lossy().into_owned());
        // The same command with no `_HOME` still resolves the user's own brand dir.
        let (text, code) = agent_directory_command_output(
            &argv(&["config", "agent-dir", "--json"]),
            &HashMap::new(),
            &home.to_string_lossy(),
        )
        .expect("answered");
        assert_eq!(code, 0);
        let record: serde_json::Value = serde_json::from_str(&text).expect("json");
        let user_dir = if maho_core::config::config_flat_layout() {
            home.join(maho_core::config::config_dir_name())
        } else {
            home.join(maho_core::config::config_dir_name())
                .join("agent")
        };
        assert_eq!(record["dir"], user_dir.to_string_lossy().into_owned());
    }

    #[test]
    fn omo_home_reports_home_default_rule() {
        // OMO_HOME must be an absolute path on the platform under test: `/app/omo` is relative on Windows.
        let omo_home = std::env::temp_dir()
            .join("agent-dir-omo-home")
            .to_string_lossy()
            .into_owned();
        let env = HashMap::from([(maho_core::config::OMO_HOME_ENV.to_owned(), omo_home.clone())]);
        let expected = if maho_core::config::config_flat_layout() {
            omo_home.clone()
        } else {
            std::path::Path::new(&omo_home)
                .join("agent")
                .to_string_lossy()
                .into_owned()
        };
        let record = describe_selection(&expected, &env, "/home/u");
        assert_eq!(record["rule"], "home-default");
        assert_eq!(record["source"], "default");
    }
}
