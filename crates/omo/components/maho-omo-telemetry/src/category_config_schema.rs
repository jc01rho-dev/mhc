pub const CATEGORY_CONFIG_SOURCES: &[&str] = &["startup", "reload", "new", "resume", "fork"];

pub fn category_property_name(name: &str) -> String {
    format!("cat_{}", name.replace('-', "_"))
}
pub static CATEGORY_CONFIG_PROPERTY_NAMES: std::sync::LazyLock<Vec<String>> =
    std::sync::LazyLock::new(|| {
        crate::product_identity::builtin_category_names()
            .into_iter()
            .map(category_property_name)
            .collect()
    });
pub static CATEGORY_CONFIG_SCHEMA: std::sync::LazyLock<serde_json::Value> =
    std::sync::LazyLock::new(|| {
        serde_json::json!({
            "$session_id": {"type":"string"},
            "builtin_overridden_count": {"type":"number"},
            "cat_architect": {"type":"string"},
            "cat_artistry": {"type":"string"},
            "cat_deep": {"type":"string"},
            // Retired with the deep split (#16620): no longer emitted, kept so stored snapshots still validate.
            "cat_deep_high": {"type":"string"},
            "cat_deep_low": {"type":"string"},
            // Retired with the category retirement: no longer emitted, kept so stored snapshots still validate.
            "cat_git": {"type":"string"},
            "cat_quick": {"type":"string"},
            "cat_ultrabrain": {"type":"string"},
            "cat_unspecified_high": {"type":"string"},
            "cat_unspecified_low": {"type":"string"},
            "cat_visual_engineering": {"type":"string"},
            "cat_writing": {"type":"string"},
            "combo_fingerprint": {"type":"string"},
            "config_generation": {"type":"number"},
            "source": {"type":"string", "values": CATEGORY_CONFIG_SOURCES},
            "user_category_count": {"type":"number"}
        })
    });

#[cfg(test)]
mod deep_category_tests {
    use super::{CATEGORY_CONFIG_PROPERTY_NAMES, CATEGORY_CONFIG_SCHEMA};
    use crate::event_schemas::{
        RETIRED_CATEGORY_NAMES, builtin_category_names, telemetry_category_names,
    };
    use crate::otlp_projection::project_otlp_event;
    use serde_json::{Map, Value, json};

    #[test]
    fn deep_is_builtin_and_the_split_names_are_accepted_but_not_builtin() {
        let builtin = builtin_category_names();
        let telemetry = telemetry_category_names();
        assert!(builtin.contains(&"deep"), "{builtin:?}");
        for retired in RETIRED_CATEGORY_NAMES {
            assert!(!builtin.contains(retired), "{retired} in {builtin:?}");
            assert!(
                telemetry.contains(retired),
                "{retired} not in {telemetry:?}"
            );
        }
        assert_eq!(&telemetry[..builtin.len()], builtin.as_slice());
        assert_eq!(
            telemetry.len(),
            builtin.len() + RETIRED_CATEGORY_NAMES.len()
        );
    }

    #[test]
    fn telemetry_category_vocabulary_matches_builtins_and_retired_aliases() {
        assert_eq!(
            builtin_category_names(),
            vec![
                "visual-engineering",
                "deep",
                "quick",
                "unspecified-low",
                "unspecified-high",
                "architect"
            ]
        );
        let aliases: Vec<&str> = omo_config_core::LEGACY_CATEGORY_NAME_ALIASES
            .iter()
            .map(|(legacy, _)| *legacy)
            .collect();
        assert_eq!(RETIRED_CATEGORY_NAMES, aliases.as_slice());
    }

    #[test]
    fn new_snapshots_emit_cat_deep_and_stored_retired_keys_still_validate_and_project() {
        assert!(
            CATEGORY_CONFIG_PROPERTY_NAMES
                .iter()
                .any(|name| name == "cat_deep"),
            "{:?}",
            *CATEGORY_CONFIG_PROPERTY_NAMES
        );
        for retired in [
            "artistry",
            "deep-low",
            "deep-high",
            "git",
            "ultrabrain",
            "writing",
        ] {
            let key = super::category_property_name(retired);
            assert!(
                !CATEGORY_CONFIG_PROPERTY_NAMES
                    .iter()
                    .any(|name| *name == key),
                "{key} is still emitted"
            );
        }
        for key in [
            "cat_deep",
            "cat_artistry",
            "cat_deep_low",
            "cat_deep_high",
            "cat_git",
            "cat_ultrabrain",
            "cat_writing",
        ] {
            assert_eq!(
                CATEGORY_CONFIG_SCHEMA[key],
                json!({"type": "string"}),
                "{key}"
            );
            let mut properties = Map::new();
            properties.insert(key.to_string(), Value::from("openai/gpt-6.2-astra"));
            let wire = project_otlp_event("category_config", &properties);
            assert!(wire.contains_key(&format!("omo.{key}")), "{key}: {wire:?}");
        }
    }
}
