//! Port of senpi packages/ai/src/utils/config-reference-error.ts.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConfigReferenceReason {
    Malformed,
    Forbidden,
    Unset,
    Empty,
    Missing,
    Unreadable,
    Oversize,
    InvalidUtf8,
    NonRegular,
    UnsafeOwner,
    UnsafePermissions,
    Changed,
}

impl ConfigReferenceReason {
    pub fn from_name(value: &str) -> Option<Self> {
        serde_json::from_value(Value::String(value.to_owned())).ok()
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Malformed => "malformed",
            Self::Forbidden => "forbidden",
            Self::Unset => "unset",
            Self::Empty => "empty",
            Self::Missing => "missing",
            Self::Unreadable => "unreadable",
            Self::Oversize => "oversize",
            Self::InvalidUtf8 => "invalid-utf8",
            Self::NonRegular => "non-regular",
            Self::UnsafeOwner => "unsafe-owner",
            Self::UnsafePermissions => "unsafe-permissions",
            Self::Changed => "changed",
        }
    }
}

impl std::fmt::Display for ConfigReferenceReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Contains the declaration, never resolved credential bytes.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{field}: configuration reference {reason}")]
pub struct ConfigReferenceError {
    pub field: String,
    pub reference: Value,
    pub reason: ConfigReferenceReason,
}

impl ConfigReferenceError {
    pub const NAME: &'static str = "ConfigReferenceError";

    pub fn new(field: impl Into<String>, reference: Value, reason: ConfigReferenceReason) -> Self {
        Self {
            field: field.into(),
            reference,
            reason,
        }
    }
}

/// The reason a config reference was refused with, however many errors auth resolution and failover
/// wrapped around it (senpi#9465).
pub fn config_reference_reason_of(
    error: &(dyn std::error::Error + 'static),
) -> Option<ConfigReferenceReason> {
    let mut seen: Vec<*const (dyn std::error::Error + 'static)> = Vec::new();
    let mut current = Some(error);
    while let Some(error) = current {
        let pointer: *const (dyn std::error::Error + 'static) = error;
        if seen.iter().any(|seen| std::ptr::eq(*seen, pointer)) {
            break;
        }
        if let Some(reference) = error.downcast_ref::<ConfigReferenceError>() {
            return Some(reference.reason);
        }
        seen.push(pointer);
        current = error.source();
    }
    None
}

/// `config_reference_reason_of` over an `anyhow::Error` chain.
pub fn config_reference_reason_of_anyhow(error: &anyhow::Error) -> Option<ConfigReferenceReason> {
    error.chain().find_map(config_reference_reason_of)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[derive(Debug)]
    struct Wrapper(Box<dyn std::error::Error + Send + Sync>);

    impl std::fmt::Display for Wrapper {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            std::fmt::Display::fmt(&self.0, f)
        }
    }

    impl std::error::Error for Wrapper {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(self.0.as_ref())
        }
    }

    #[derive(Debug)]
    struct Cyclic;

    impl std::fmt::Display for Cyclic {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("cyclic")
        }
    }

    impl std::error::Error for Cyclic {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(self)
        }
    }

    #[test]
    fn the_reason_is_found_at_any_depth_and_a_cycle_is_bounded() {
        let refusal = ConfigReferenceError::new(
            "fixture.key",
            json!({ "$file": "key" }),
            ConfigReferenceReason::Missing,
        );
        let wrapped = Wrapper(Box::new(refusal.clone()));
        assert_eq!(
            config_reference_reason_of(&wrapped),
            Some(ConfigReferenceReason::Missing)
        );
        let outer = anyhow::Error::new(wrapped).context("auth");
        assert_eq!(
            config_reference_reason_of_anyhow(&outer),
            Some(ConfigReferenceReason::Missing)
        );
        assert_eq!(config_reference_reason_of(&Cyclic), None);
    }
}
