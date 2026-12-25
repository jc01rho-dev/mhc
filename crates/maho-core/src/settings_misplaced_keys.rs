//! Port of senpi packages/coding-agent/src/core/settings-misplaced-keys.ts.

use crate::settings_manager::Settings;

/// Every `retry` key, marked true when a copy at the top level of a settings file can only be a misplaced `retry` key
/// (senpi#6673). Nothing reads `retry` keys at the top level, so a misplaced one silently left the shipped default in
/// force. Generic names (`enabled`, `provider`) and names a top-level setting already owns (`providers`) stay false: a
/// "did you mean" there would point at the wrong section.
const RETRY_KEY_HINTS: [(&str, bool); 15] = [
    ("enabled", false),
    ("maxRetries", true),
    ("baseDelayMs", true),
    ("maxAgentDelayMs", true),
    ("maxSameModelWaitMs", true),
    ("provider", false),
    ("providers", false),
    ("modelFallback", true),
    ("fallbackChains", true),
    ("fallbackRevertPolicy", true),
    ("modelConfigFallback", true),
    ("retryReasons", false),
    ("abortServerSideFallback", true),
    ("hintedWaitCapMs", true),
    ("probeBackMaxMs", true),
];

fn is_misplaced_retry_key(key: &str) -> bool {
    RETRY_KEY_HINTS
        .iter()
        .any(|(name, hint)| *hint && *name == key)
}

/// One warning per top-level key of a parsed settings scope that belongs under `retry`. The key stays ignored.
pub fn misplaced_settings_key_warnings(settings: &Settings) -> Vec<String> {
    settings
        .keys()
        .filter(|key| is_misplaced_retry_key(key))
        .map(|key| {
            format!(
                "Top-level setting \"{key}\" is ignored: it is read only under \"retry\". Did you mean \"retry.{key}\"?"
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn settings(value: serde_json::Value) -> Settings {
        value.as_object().expect("object").clone()
    }

    #[test]
    fn a_retry_key_at_the_top_level_is_named_with_its_retry_path() {
        let warnings = misplaced_settings_key_warnings(&settings(
            json!({"maxRetries": 5, "theme": "dark", "retry": {"maxRetries": 2}}),
        ));
        assert_eq!(
            warnings,
            vec![
                "Top-level setting \"maxRetries\" is ignored: it is read only under \"retry\". Did you mean \"retry.maxRetries\"?"
                    .to_owned()
            ]
        );
    }

    /// senpi#8557: the new `retry` key is listed for the misplaced-key warning.
    #[test]
    fn a_misplaced_model_config_fallback_is_named() {
        let warnings = misplaced_settings_key_warnings(&settings(
            json!({"modelConfigFallback": true, "retry": {"modelConfigFallback": true}}),
        ));
        assert_eq!(
            warnings,
            vec![
                "Top-level setting \"modelConfigFallback\" is ignored: it is read only under \"retry\". Did you mean \"retry.modelConfigFallback\"?"
                    .to_owned()
            ]
        );
    }

    /// senpi#9073: `retryReasons` is session-policy only, so a top-level copy is not a misplaced `retry` key.
    #[test]
    fn a_top_level_retry_reasons_is_not_reported_as_misplaced_retry() {
        let warnings = misplaced_settings_key_warnings(&settings(
            json!({"retryReasons": ["rate_limit"], "retry": {"retryReasons": ["overloaded"]}}),
        ));
        assert!(warnings.is_empty());
    }

    #[test]
    fn generic_and_owned_names_are_not_reported() {
        let warnings = misplaced_settings_key_warnings(&settings(
            json!({"enabled": true, "provider": "x", "providers": {}}),
        ));
        assert!(warnings.is_empty());
    }
}
