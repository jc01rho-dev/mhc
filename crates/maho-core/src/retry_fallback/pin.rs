//! Port of senpi `packages/coding-agent/src/core/retry-fallback/pin.ts`.

use maho_ai::types::UsageLimitScope;

use super::controller::FallbackReason;
use super::settings::FallbackRevertPolicy;

/// `Pick<ActiveFallbackState, "originalSelector" | "pinnedByRefusal" | "pinnedByBilling" | "pinned">`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinProvenance {
    pub original_selector: String,
    pub pinned_by_refusal: bool,
    pub pinned_by_billing: bool,
    pub pinned: bool,
}

pub struct FallbackSwitch<'a> {
    pub from: &'a str,
    pub from_provider: &'a str,
    pub reason: FallbackReason,
    pub limit: Option<UsageLimitScope>,
    pub revert_policy: FallbackRevertPolicy,
}

/// Pin provenance after one fallback switch away from `from`. Under the default `turn` policy nothing pins: every
/// fallback ends with its turn (senpi#7989). Under a staying policy a refusal pins (the same context refuses
/// again) and billing pins only when the ORIGINAL cannot recover: the failure hit that model, or the whole account
/// the original lives on. Billing on a fallback target from another account says nothing about the original, which
/// failed for a different reason, so it must not hold the session there (senpi#2376).
pub fn pin_after_switch(
    prior: Option<&PinProvenance>,
    switch: &FallbackSwitch<'_>,
) -> PinProvenance {
    let original_selector =
        prior.map_or_else(|| switch.from.to_owned(), |p| p.original_selector.clone());
    let staying = switch.revert_policy != FallbackRevertPolicy::Turn;
    let billing_hits_original = staying
        && switch.reason == FallbackReason::Billing
        && (switch.from == original_selector
            || (switch.limit == Some(UsageLimitScope::Account)
                && original_selector.starts_with(&format!("{}/", switch.from_provider))));
    let pinned_by_refusal = staying
        && (prior.is_some_and(|p| p.pinned_by_refusal) || switch.reason == FallbackReason::Refusal);
    let pinned_by_billing = prior.is_some_and(|p| p.pinned_by_billing) || billing_hits_original;
    PinProvenance {
        original_selector,
        pinned_by_refusal,
        pinned_by_billing,
        pinned: pinned_by_refusal || pinned_by_billing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn switch(
        from: &str,
        reason: FallbackReason,
        limit: Option<UsageLimitScope>,
    ) -> FallbackSwitch<'_> {
        staying(from, reason, limit, FallbackRevertPolicy::CooldownExpiry)
    }

    fn staying(
        from: &str,
        reason: FallbackReason,
        limit: Option<UsageLimitScope>,
        revert_policy: FallbackRevertPolicy,
    ) -> FallbackSwitch<'_> {
        FallbackSwitch {
            from,
            from_provider: from.split('/').next().unwrap_or_default(),
            reason,
            limit,
            revert_policy,
        }
    }

    #[test]
    fn billing_on_the_original_pins() {
        let pin = pin_after_switch(None, &switch("a/m1", FallbackReason::Billing, None));
        assert!(pin.pinned_by_billing && pin.pinned);
        assert_eq!(pin.original_selector, "a/m1");
    }

    #[test]
    fn billing_on_a_fallback_from_another_account_does_not_pin() {
        let prior = pin_after_switch(None, &switch("a/m1", FallbackReason::Transient, None));
        assert!(!prior.pinned);
        let next = pin_after_switch(
            Some(&prior),
            &switch(
                "b/m2",
                FallbackReason::Billing,
                Some(UsageLimitScope::Account),
            ),
        );
        assert!(!next.pinned_by_billing && !next.pinned);
        assert_eq!(next.original_selector, "a/m1");
    }

    #[test]
    fn account_billing_on_the_original_provider_pins() {
        let prior = pin_after_switch(None, &switch("a/m1", FallbackReason::Transient, None));
        let next = pin_after_switch(
            Some(&prior),
            &switch(
                "a/m2",
                FallbackReason::Billing,
                Some(UsageLimitScope::Account),
            ),
        );
        assert!(next.pinned_by_billing);
        let model_only = pin_after_switch(
            Some(&prior),
            &switch(
                "a/m2",
                FallbackReason::Billing,
                Some(UsageLimitScope::Model),
            ),
        );
        assert!(!model_only.pinned_by_billing);
    }

    /// senpi 7989-policy-refusal-turn-scoped-fallback.test.ts: "ends a billing failure fallback with its turn by
    /// default" - under the `turn` policy a billing switch pins nothing, so the next turn-boundary revert runs.
    #[test]
    fn the_turn_policy_never_pins_a_billing_switch() {
        let pin = pin_after_switch(
            None,
            &staying(
                "a/m1",
                FallbackReason::Billing,
                Some(UsageLimitScope::Account),
                FallbackRevertPolicy::Turn,
            ),
        );
        assert!(!pin.pinned_by_billing);
        assert!(!pin.pinned);
        assert_eq!(pin.original_selector, "a/m1");
    }

    /// senpi#7989: under the default `turn` policy a refusal pins nothing either, so every turn starts on the
    /// chosen model; a staying policy keeps the refusal pin it had - and keeps it through a later switch
    /// for an unrelated reason, a hard error on the fallback ringing on.
    #[test]
    fn a_refusal_pins_only_under_a_staying_policy() {
        let turn = pin_after_switch(
            None,
            &staying(
                "a/m1",
                FallbackReason::Refusal,
                None,
                FallbackRevertPolicy::Turn,
            ),
        );
        assert!(!turn.pinned_by_refusal && !turn.pinned);
        let staying_pin = pin_after_switch(None, &switch("a/m1", FallbackReason::Refusal, None));
        assert!(staying_pin.pinned_by_refusal && staying_pin.pinned);
        let after_hard_error = pin_after_switch(
            Some(&staying_pin),
            &switch("a/m2", FallbackReason::HardError, None),
        );
        assert!(after_hard_error.pinned_by_refusal && after_hard_error.pinned);
        assert_eq!(after_hard_error.original_selector, "a/m1");
    }
}
