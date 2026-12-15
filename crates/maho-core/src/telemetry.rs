//! Port of senpi packages/coding-agent/src/core/telemetry.ts.

use crate::brand::{brand_env_names, brand_profile, env_value};
use crate::config::current_env;
use crate::settings_manager::SettingsManager;

fn is_truthy_env_flag(value: Option<&str>) -> bool {
    match value {
        None => false,
        Some(value) => {
            value == "1" || value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("yes")
        }
    }
}

/// senpi#7434 (oh-my-openagent#14920): the machine-wide opt-outs every product honors. `DO_NOT_TRACK`
/// and the brand's `DISABLE_TELEMETRY` (so `OMO_DISABLE_TELEMETRY`, whatever the brand prefix) stop
/// the install ping and the provider attribution headers before the setting is consulted.
fn machine_wide_opt_out(env: &std::collections::HashMap<String, String>) -> bool {
    if is_truthy_env_flag(env.get("DO_NOT_TRACK").map(String::as_str)) {
        return true;
    }
    brand_env_names("DISABLE_TELEMETRY", Some(&brand_profile()))
        .iter()
        .any(|name| is_truthy_env_flag(env.get(name).map(String::as_str)))
}

/// Resolves install telemetry: a machine-wide opt-out wins, then an explicit value (or the brand
/// TELEMETRY env var), else the enableInstallTelemetry setting, which defaults to false. `env` is the
/// process environment (`None`) or a caller-supplied one, and both the opt-out and TELEMETRY read it.
pub fn is_install_telemetry_enabled(
    settings_manager: &SettingsManager,
    telemetry_env: Option<&str>,
    env: Option<&std::collections::HashMap<String, String>>,
) -> bool {
    let ambient;
    let env = match env {
        Some(env) => env,
        None => {
            ambient = current_env();
            &ambient
        }
    };
    if machine_wide_opt_out(env) {
        return false;
    }
    let value = match telemetry_env {
        Some(value) => Some(value.to_owned()),
        None => env_value("TELEMETRY", env),
    };
    match value {
        Some(value) => is_truthy_env_flag(Some(&value)),
        // SAFETY-DIVERGENCE(senpi packages/coding-agent/src/core/telemetry.ts): enableInstallTelemetry defaults to true; mhc defaults to false (opt-in).
        None => settings_manager
            .get_bool("enableInstallTelemetry")
            .unwrap_or(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truthy_flags_are_recognized() {
        assert!(is_truthy_env_flag(Some("1")));
        assert!(is_truthy_env_flag(Some("TRUE")));
        assert!(is_truthy_env_flag(Some("Yes")));
        assert!(!is_truthy_env_flag(Some("0")));
        assert!(!is_truthy_env_flag(Some("")));
        assert!(!is_truthy_env_flag(None));
    }

    fn settings() -> SettingsManager {
        SettingsManager::from_storage(
            Box::new(crate::settings_manager::InMemorySettingsStorage::default()),
            true,
        )
    }

    fn env(pairs: &[(&str, &str)]) -> std::collections::HashMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn opted_in_settings() -> SettingsManager {
        let mut settings = settings();
        settings
            .set(
                crate::settings_manager::SettingsScope::Global,
                &crate::settings_manager::Settings::from_iter([(
                    "enableInstallTelemetry".to_owned(),
                    serde_json::Value::Bool(true),
                )]),
            )
            .expect("enable install telemetry");
        settings
    }

    #[test]
    fn an_explicit_env_value_overrides_the_setting() {
        let settings = settings();
        let env = env(&[]);
        assert!(!is_install_telemetry_enabled(
            &settings,
            Some("0"),
            Some(&env)
        ));
        assert!(is_install_telemetry_enabled(
            &settings,
            Some("true"),
            Some(&env)
        ));
    }

    #[test]
    fn the_setting_defaults_to_disabled_when_no_env_is_set() {
        assert!(!is_install_telemetry_enabled(
            &settings(),
            None,
            Some(&env(&[]))
        ));
    }

    #[test]
    fn the_setting_respects_explicit_opt_in() {
        assert!(is_install_telemetry_enabled(
            &opted_in_settings(),
            None,
            Some(&env(&[]))
        ));
    }

    /// senpi test `telemetry.test.ts` (senpi#7434): one machine-wide opt-out stops the install ping and
    /// the attribution headers whatever the setting says.
    #[test]
    fn a_machine_wide_opt_out_disables_install_telemetry_even_when_the_setting_is_on() {
        let settings = opted_in_settings();
        assert!(!is_install_telemetry_enabled(
            &settings,
            None,
            Some(&env(&[("DO_NOT_TRACK", "1")]))
        ));
        assert!(!is_install_telemetry_enabled(
            &settings,
            None,
            Some(&env(&[("OMO_DISABLE_TELEMETRY", "1")]))
        ));
        assert!(!is_install_telemetry_enabled(
            &settings,
            None,
            Some(&env(&[("SENPI_DISABLE_TELEMETRY", "true")]))
        ));
        // Every brand prefix this machine may already carry keeps working, the newest one included.
        assert!(!is_install_telemetry_enabled(
            &settings,
            None,
            Some(&env(&[("MAHO_DISABLE_TELEMETRY", "yes")]))
        ));
        assert!(!is_install_telemetry_enabled(
            &settings,
            None,
            Some(&env(&[("PI_DISABLE_TELEMETRY", "1")]))
        ));
    }

    #[test]
    fn a_falsey_opt_out_leaves_the_setting_in_charge() {
        assert!(is_install_telemetry_enabled(
            &opted_in_settings(),
            None,
            Some(&env(&[("DO_NOT_TRACK", "0")]))
        ));
        assert!(!is_install_telemetry_enabled(
            &settings(),
            None,
            Some(&env(&[("DO_NOT_TRACK", "0")]))
        ));
        assert!(is_install_telemetry_enabled(
            &opted_in_settings(),
            None,
            Some(&env(&[("OMO_DISABLE_TELEMETRY", "false")]))
        ));
    }

    #[test]
    fn the_brand_telemetry_env_value_still_wins_over_the_setting() {
        let env = env(&[]);
        assert!(!is_install_telemetry_enabled(
            &opted_in_settings(),
            Some("0"),
            Some(&env)
        ));
        assert!(is_install_telemetry_enabled(
            &settings(),
            Some("1"),
            Some(&env)
        ));
    }
}
