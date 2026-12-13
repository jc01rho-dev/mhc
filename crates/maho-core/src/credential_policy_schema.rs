//! Port of senpi packages/coding-agent/src/core/credential-policy-schema.ts.
//!
//! Policy only: named slots REFERENCE env vars, command values or configuration references; key material
//! itself stays in auth.json or the environment, and unknown keys (for example a literal `apiKey`) are
//! rejected outright. Policy defaults are shared with the pool engine so schema and runtime cannot drift.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CredentialSlotRef {
    pub env: Option<String>,
    /// senpi#3858: a command/template string or a configuration reference (`NonemptyConfigValueSchema`).
    pub value: Option<crate::config_reference_resolver::ConfigValue>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelsJsonCredentialPolicy {
    pub rotation: Option<bool>,
    pub affinity: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::credential_pool::selection_order::deserialize_account_strategy"
    )]
    pub account_strategy: Option<crate::credential_pool::selection_order::AccountStrategy>,
    pub cooldown_base_ms: Option<f64>,
    pub cooldown_cap_ms: Option<f64>,
    pub slots: Option<IndexMap<String, CredentialSlotRef>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credential_pool::selection_order::AccountStrategy;

    #[test]
    fn each_strategy_loads_and_an_unknown_one_names_the_field() {
        for (raw, strategy) in [
            ("cache-affine", AccountStrategy::CacheAffine),
            ("fill-first", AccountStrategy::FillFirst),
            ("round-robin", AccountStrategy::RoundRobin),
        ] {
            let parsed: ModelsJsonCredentialPolicy =
                serde_json::from_value(serde_json::json!({ "accountStrategy": raw }))
                    .expect("named strategy");
            assert_eq!(parsed.account_strategy, Some(strategy));
        }
        let absent: ModelsJsonCredentialPolicy =
            serde_json::from_value(serde_json::json!({})).expect("no strategy");
        assert_eq!(absent.account_strategy, None);
        for invalid in [
            serde_json::json!({ "accountStrategy": "random" }),
            serde_json::json!({ "accountStrategy": null }),
            serde_json::json!({ "accountStrategy": 7 }),
        ] {
            let error = serde_json::from_value::<ModelsJsonCredentialPolicy>(invalid)
                .expect_err("unnamed strategy");
            assert!(error.to_string().contains("accountStrategy"), "{error}");
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct CredentialPolicyDefaults {
    pub rotation: bool,
    pub affinity: bool,
    pub cooldown_base_ms: f64,
    pub cooldown_cap_ms: f64,
}

pub const CREDENTIAL_POLICY_DEFAULTS: CredentialPolicyDefaults = CredentialPolicyDefaults {
    rotation: true,
    affinity: true,
    cooldown_base_ms: maho_ai::auth::pool::failover::DEFAULT_SLOT_BLOCK_MS,
    cooldown_cap_ms: maho_ai::auth::pool::failover::MAX_SLOT_BLOCK_MS,
};
