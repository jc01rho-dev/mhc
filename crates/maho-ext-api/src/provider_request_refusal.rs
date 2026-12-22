//! Port of senpi core/extensions/provider-request-refusal.ts: a `before_provider_request` handler that must hold
//! every provider call to a policy refuses one at the final dispatch point (omo#10378's delegation allowlist,
//! senpi#8465).
//!
//! The runner rethrows a refusal instead of reporting the throw and sending the request anyway, so the request never
//! leaves and the call fails with this error. It is recognized by its `name` (here `ExtensionFailure::class`), so an
//! extension carrying its own copy refuses the same way.

use crate::types::ExtensionFailure;
use std::fmt;

/// The name a refusal carries (senpi `ProviderRequestRefusedError.name`).
pub const PROVIDER_REQUEST_REFUSED_CLASS: &str = "ProviderRequestRefusedError";

/// Capability an extension checks at registration before it relies on refusal: an engine that exports this value
/// runs `before_provider_request` for every provider request it sends (main turns, fallback, compaction and branch
/// summaries, probe-back, title, keepalive, `look_at`, `/btw`, widget authoring, the Claude subscription and Devin
/// lanes) and stops a request whose handler throws a refusal. An engine without it may send a refused request, so a
/// policy that must hold should refuse to start instead (senpi#8465).
pub const PROVIDER_REQUEST_REFUSAL_CAPABILITY: &str = "before-provider-request-refusal/v1";

/// Thrown by a `before_provider_request` handler to refuse the request (senpi `ProviderRequestRefusedError`): the
/// request is not sent and the turn ends with this error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderRequestRefusedError {
    pub message: String,
}

impl ProviderRequestRefusedError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ProviderRequestRefusedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ProviderRequestRefusedError {}

impl From<ProviderRequestRefusedError> for ExtensionFailure {
    fn from(error: ProviderRequestRefusedError) -> Self {
        ExtensionFailure::classified(
            error.message,
            Some(PROVIDER_REQUEST_REFUSED_CLASS.to_owned()),
            None,
        )
    }
}

/// Matches on the class name alone, so a refusal from an extension that bundles its own copy of the error (or a
/// failure built by hand with that class) refuses the same way.
pub fn is_provider_request_refusal(failure: &ExtensionFailure) -> bool {
    failure.class.as_deref() == Some(PROVIDER_REQUEST_REFUSED_CLASS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_carries_the_name_and_is_recognized_through_the_failure() {
        let failure: ExtensionFailure =
            ProviderRequestRefusedError::new("provider not allowed").into();
        assert_eq!(failure.message, "provider not allowed");
        assert!(is_provider_request_refusal(&failure));
    }

    #[test]
    fn a_foreign_refusal_with_the_same_name_fails_closed_and_other_errors_do_not() {
        // An extension bundled with its own copy of the error builds the same class name.
        let foreign = ExtensionFailure::classified(
            "provider blocked",
            Some(PROVIDER_REQUEST_REFUSED_CLASS.to_owned()),
            None,
        );
        assert!(is_provider_request_refusal(&foreign));
        assert!(!is_provider_request_refusal(&ExtensionFailure::new(
            "an ordinary handler failure"
        )));
        let mut plain = ExtensionFailure::new("provider not allowed");
        plain.class = Some("Error".to_owned());
        assert!(!is_provider_request_refusal(&plain));
    }

    #[test]
    fn the_capability_names_the_contract() {
        assert_eq!(
            PROVIDER_REQUEST_REFUSAL_CAPABILITY,
            "before-provider-request-refusal/v1"
        );
    }
}
