use super::hint_policy::HintPolicySettings;
use super::session_reasons::SessionRetryReason;
use indexmap::IndexMap;
use serde_json::Value;

pub type FallbackChains = IndexMap<String, Vec<String>>;
pub const DEFAULT_HINTED_WAIT_CAP_MS: f64 = 300_000.0;
pub const DEFAULT_PROBE_BACK_MAX_MS: f64 = 3_600_000.0;

/// When a fallback ends. `Turn` (default): with its turn, so the next turn starts on the chosen model
/// (senpi#7989). `CooldownExpiry` and `Never` opt into staying: until the primary's cooldown expires
/// (billing pins hold), or until the user changes models.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FallbackRevertPolicy {
    #[default]
    Turn,
    CooldownExpiry,
    Never,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedRetryFallbackSettings {
    pub model_fallback: bool,
    pub chains: FallbackChains,
    pub revert_policy: FallbackRevertPolicy,
    /// senpi `retry.modelConfigFallback` (default off): let a model configuration error, a route that does not
    /// serve the model, hop to the next rung on another provider or model id, skipping the failing model's other
    /// thinking levels (senpi#8557).
    pub model_config_fallback: bool,
    /// senpi `retry.retryReasons` (senpi#9073) of a session policy: when present, only the listed failure reasons may switch models.
    /// An empty list disallows every switch.
    pub retry_reasons: Option<Vec<SessionRetryReason>>,
    /// senpi#4673/#6175: true when the chains came from a session-only policy profile
    /// (`open_session.retryFallback`, `set_retry_fallback`, `apply_overrides`), so they are the session's whole
    /// policy and the shipped defaults are not merged back under them.
    pub session_policy: bool,
}

pub fn default_fallback_chains() -> FallbackChains {
    let anthropic_opus = ["claude-opus-5-6", "claude-opus-5-5", "claude-opus-5"];
    // Opus 5.6 and 5.5 are the chains that leave Anthropic, by the owner's order (senpi#6699).
    let opus = ["claude-fable-5-2:medium", "kimi-k3.1-pro:max"];
    // A spent OpenAI account ended every GPT Astra turn with no fallback at all (senpi#8758). The older Astra on
    // the same account is skipped once that account is known spent, so the chain still reaches another vendor.
    let astra_63 = ["gpt-6.2-astra", "claude-opus-5-6", "claude-opus-5-5"];
    let astra_62 = ["claude-opus-5-6", "claude-opus-5-5"];
    [
        ("claude-fable-5-2", anthropic_opus.as_slice()),
        ("claude-fable-5-1", anthropic_opus.as_slice()),
        ("claude-fable-5", anthropic_opus.as_slice()),
        ("claude-opus-5-6", opus.as_slice()),
        ("claude-opus-5-5", opus.as_slice()),
        ("gpt-6.3-astra", astra_63.as_slice()),
        ("gpt-6.2-astra", astra_62.as_slice()),
    ]
    .into_iter()
    .map(|(key, values)| {
        (
            key.to_owned(),
            values.iter().map(|s| (*s).to_owned()).collect(),
        )
    })
    .collect()
}

pub fn resolve_retry_fallback_settings(settings: Option<&Value>) -> ResolvedRetryFallbackSettings {
    resolve_retry_fallback_settings_with_policy(settings, false)
}

/// senpi `resolveRetryFallbackSettings(settings, { sessionPolicy })` (senpi#4673, senpi#6175): a session
/// policy's chains are the whole policy, so the shipped defaults are not merged back under them.
pub fn resolve_retry_fallback_settings_with_policy(
    settings: Option<&Value>,
    session_policy: bool,
) -> ResolvedRetryFallbackSettings {
    let mut chains = if session_policy {
        FallbackChains::new()
    } else {
        default_fallback_chains()
    };
    if let Some(value) = settings.and_then(|v| v.get("fallbackChains"))
        && let Ok(overrides) = serde_json::from_value::<FallbackChains>(value.clone())
    {
        chains.extend(overrides);
    }
    ResolvedRetryFallbackSettings {
        model_fallback: settings
            .and_then(|s| s.get("modelFallback"))
            .and_then(Value::as_bool)
            .unwrap_or(true),
        chains,
        revert_policy: match settings
            .and_then(|s| s.get("fallbackRevertPolicy"))
            .and_then(Value::as_str)
        {
            Some("never") => FallbackRevertPolicy::Never,
            Some("cooldown-expiry") => FallbackRevertPolicy::CooldownExpiry,
            _ => FallbackRevertPolicy::Turn,
        },
        model_config_fallback: settings
            .and_then(|s| s.get("modelConfigFallback"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        // senpi#9073: only a session policy narrows switch reasons; omitted or null leaves the setting unset. An
        // empty array forbids every switch: one that names no known reason is a typo, not that choice.
        retry_reasons: settings
            .filter(|_| session_policy)
            .and_then(|s| s.get("retryReasons"))
            .and_then(Value::as_array)
            .and_then(|reasons| {
                let known: Vec<_> = reasons
                    .iter()
                    .filter_map(Value::as_str)
                    .filter_map(SessionRetryReason::parse)
                    .collect();
                (reasons.is_empty() || !known.is_empty()).then_some(known)
            }),
        session_policy,
    }
}

pub fn resolve_abort_server_side_fallback(settings: Option<&Value>) -> bool {
    settings
        .and_then(|s| s.get("abortServerSideFallback"))
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

pub fn resolve_hint_policy_settings(settings: Option<&Value>) -> HintPolicySettings {
    let hinted_wait_cap_ms = settings
        .and_then(|s| s.get("hintedWaitCapMs"))
        .and_then(Value::as_f64)
        .filter(|n| *n >= 0.0)
        .unwrap_or(DEFAULT_HINTED_WAIT_CAP_MS);
    let probe_back_max_ms = settings
        .and_then(|s| s.get("probeBackMaxMs"))
        .and_then(Value::as_f64)
        .filter(|n| *n >= 0.0)
        .unwrap_or(DEFAULT_PROBE_BACK_MAX_MS);
    if probe_back_max_ms <= hinted_wait_cap_ms {
        HintPolicySettings {
            hinted_wait_cap_ms: DEFAULT_HINTED_WAIT_CAP_MS,
            probe_back_max_ms: DEFAULT_PROBE_BACK_MAX_MS,
        }
    } else {
        HintPolicySettings {
            hinted_wait_cap_ms,
            probe_back_max_ms,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn a_session_policy_keeps_only_its_own_chains() {
        let settings = json!({"fallbackChains":{"faux/primary":[]}});
        let resolved = resolve_retry_fallback_settings_with_policy(Some(&settings), true);
        assert!(resolved.session_policy);
        assert_eq!(resolved.chains.len(), 1);
        assert_eq!(resolved.chains["faux/primary"], Vec::<String>::new());
        // Without the session policy the same value layers over the defaults.
        let layered = resolve_retry_fallback_settings_with_policy(Some(&settings), false);
        assert!(!layered.session_policy);
        assert_eq!(layered.chains.len(), default_fallback_chains().len() + 1);
    }
    #[test]
    fn malformed_chains_restore_all_defaults() {
        let settings = json!({"fallbackChains":{"custom":["a/b"],"invalid":[1]}});
        assert_eq!(
            resolve_retry_fallback_settings(Some(&settings)).chains,
            default_fallback_chains()
        );
    }
    #[test]
    fn unrelated_chain_preserves_defaults() {
        let settings = json!({"fallbackChains":{"a/b":["c/d"]}});
        let resolved = resolve_retry_fallback_settings(Some(&settings));
        assert_eq!(resolved.chains.len(), default_fallback_chains().len() + 1);
        assert_eq!(resolved.chains["a/b"], ["c/d"]);
    }
    /// senpi#8758: a spent OpenAI account ended every GPT Astra turn, because no shipped chain governed the model.
    /// Both Astra models step to another vendor, and the older one is a rung of the newer chain.
    #[test]
    fn both_astra_models_step_to_another_vendor() {
        let defaults = default_fallback_chains();
        assert_eq!(
            defaults["gpt-6.3-astra"],
            ["gpt-6.2-astra", "claude-opus-5-6", "claude-opus-5-5"]
        );
        assert_eq!(
            defaults["gpt-6.2-astra"],
            ["claude-opus-5-6", "claude-opus-5-5"]
        );
    }
    #[test]
    fn opus_56_and_opus_55_step_to_fable_52_then_kimi_k31_pro() {
        let defaults = default_fallback_chains();
        assert_eq!(
            defaults["claude-fable-5-2"],
            ["claude-opus-5-6", "claude-opus-5-5", "claude-opus-5"]
        );
        assert_eq!(
            defaults["claude-opus-5-6"],
            ["claude-fable-5-2:medium", "kimi-k3.1-pro:max"]
        );
        assert_eq!(
            defaults["claude-opus-5-5"],
            ["claude-fable-5-2:medium", "kimi-k3.1-pro:max"]
        );
    }
    #[test]
    fn empty_chain_is_a_tombstone() {
        let settings = json!({"fallbackChains":{"claude-fable-5":[]}});
        assert!(
            resolve_retry_fallback_settings(Some(&settings)).chains["claude-fable-5"].is_empty()
        );
    }
    /// senpi#8557: `retry.modelConfigFallback` is an opt-in; unset and any non-`true` value leave it off.
    #[test]
    fn the_model_config_hop_is_off_unless_switched_on() {
        let resolve = |value: Option<Value>| {
            resolve_retry_fallback_settings(value.as_ref()).model_config_fallback
        };
        assert!(!resolve(None));
        assert!(!resolve(Some(json!({}))));
        assert!(!resolve(Some(json!({"modelConfigFallback": false}))));
        assert!(!resolve(Some(json!({"modelConfigFallback": "yes"}))));
        assert!(resolve(Some(json!({"modelConfigFallback": true}))));
    }
    #[test]
    fn explicit_never_and_disabled_are_preserved() {
        let settings = json!({"modelFallback":false,"fallbackRevertPolicy":"never"});
        let resolved = resolve_retry_fallback_settings(Some(&settings));
        assert!(!resolved.model_fallback);
        assert_eq!(resolved.revert_policy, FallbackRevertPolicy::Never);
    }
    /// senpi settings.ts `resolveRetryFallbackSettings`: `turn` is the default, both staying policies remain
    /// opt-ins, and an unrecognized value falls back to the default (senpi#7989).
    #[test]
    fn the_revert_policy_defaults_to_turn_and_keeps_both_staying_opt_ins() {
        let resolve = |value: Value| {
            resolve_retry_fallback_settings(Some(&json!({"fallbackRevertPolicy":value})))
                .revert_policy
        };
        assert_eq!(
            resolve_retry_fallback_settings(None).revert_policy,
            FallbackRevertPolicy::Turn
        );
        assert_eq!(resolve(json!("turn")), FallbackRevertPolicy::Turn);
        assert_eq!(
            resolve(json!("cooldown-expiry")),
            FallbackRevertPolicy::CooldownExpiry
        );
        assert_eq!(resolve(json!("never")), FallbackRevertPolicy::Never);
        assert_eq!(resolve(json!("cooldo")), FallbackRevertPolicy::Turn);
    }
    #[test]
    fn invalid_hint_order_resets_both_thresholds() {
        let settings = json!({"hintedWaitCapMs":10000,"probeBackMaxMs":10000});
        let resolved = resolve_hint_policy_settings(Some(&settings));
        assert_eq!(resolved.hinted_wait_cap_ms, DEFAULT_HINTED_WAIT_CAP_MS);
        assert_eq!(resolved.probe_back_max_ms, DEFAULT_PROBE_BACK_MAX_MS);
    }
    #[test]
    fn zero_hint_cap_is_valid() {
        assert_eq!(
            resolve_hint_policy_settings(Some(&json!({"hintedWaitCapMs":0}))).hinted_wait_cap_ms,
            0.0
        );
    }
    #[test]
    fn server_abort_defaults_and_explicit_override() {
        assert!(resolve_abort_server_side_fallback(None));
        assert!(!resolve_abort_server_side_fallback(Some(
            &json!({"abortServerSideFallback":false})
        )));
        assert!(resolve_abort_server_side_fallback(Some(
            &json!({"abortServerSideFallback":"no"})
        )));
    }
    /// senpi#9073: `retryReasons` narrows which reasons a session may switch models for.
    #[test]
    fn retry_reasons_parse_known_reasons_and_ignore_an_absent_or_null_value() {
        let resolve =
            |settings: Option<&Value>| resolve_retry_fallback_settings_with_policy(settings, true);
        let listed = resolve(Some(&json!({
            "retryReasons": ["rate_limit", "overloaded", "server_error"]
        })));
        assert_eq!(
            listed.retry_reasons,
            Some(vec![
                SessionRetryReason::RateLimit,
                SessionRetryReason::Overloaded,
                SessionRetryReason::ServerError,
            ])
        );
        let empty = resolve(Some(&json!({"retryReasons": []})));
        assert_eq!(empty.retry_reasons, Some(Vec::new()));
        let mistyped = resolve(Some(&json!({"retryReasons": ["rate-limit"]})));
        assert_eq!(mistyped.retry_reasons, None);
        let partly_mistyped = resolve(Some(&json!({"retryReasons": ["rate-limit", "overloaded"]})));
        assert_eq!(
            partly_mistyped.retry_reasons,
            Some(vec![SessionRetryReason::Overloaded])
        );
        assert_eq!(
            resolve(Some(&json!({"retryReasons": null}))).retry_reasons,
            None
        );
        assert_eq!(resolve(None).retry_reasons, None);
        // A settings file's list is no session policy.
        assert_eq!(
            resolve_retry_fallback_settings(Some(&json!({"retryReasons": ["rate_limit"]})))
                .retry_reasons,
            None
        );
    }
}
