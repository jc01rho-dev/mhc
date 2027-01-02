//! The permission rule vocabulary (`Action`, `Rule`, `Ruleset`) from `permission-system/types.ts`.
//! It lives in `maho-core` beside the store that persists it; `maho_ext_permission_system::types`
//! re-exports it.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Action {
    Allow,
    Deny,
    Ask,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub permission: String,
    pub pattern: String,
    pub action: Action,
    /// True only for a rule produced by a preset builder (senpi `isPresetRule`, a `WeakSet` of rule objects);
    /// provenance, not value identity, so a user's identical rule is never a preset rule.
    #[serde(default, skip_deserializing, skip_serializing_if = "is_false")]
    pub preset: bool,
    /// True only for an untrusted project's own rule, which may narrow the layers before it but never widen them
    /// (senpi `narrowOnlyRules`, senpi#8333). Set by the settings loader, never by a rule's source text.
    /// Unlike `preset`, it round-trips through serde: `true` is the restrictive value, so dropping it on the way back
    /// in would lift the narrowing an untrusted project's rules are held to.
    #[serde(default, skip_serializing_if = "is_false")]
    pub narrow_only: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}
pub type Ruleset = Vec<Rule>;
