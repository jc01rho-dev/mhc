use super::{
    candidates::rung_selector,
    chains::*,
    controller_types::FallbackBoundary,
    cooldown::{SelectorCooldowns, SelectorFailure},
    expansion::FallbackAuthTiers,
    settings::{FallbackRevertPolicy, ResolvedRetryFallbackSettings},
    transient_network::is_pure_network_transient,
};
use maho_ai::types::{Model, ModelThinkingLevel};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Outage classes only: a provider policy refusal never falls back (senpi#7989), so it is no reason to.
pub enum FallbackReason {
    Transient,
    HardError,
    Billing,
}
/// `Turn`: the fallback ends with its turn. `Session`: a staying revert policy keeps it across turns (senpi#7989).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackScope {
    Turn,
    Session,
}

impl FallbackScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Turn => "turn",
            Self::Session => "session",
        }
    }
}
#[derive(Debug, Clone)]
pub struct ActiveFallbackState {
    pub chain_key: String,
    pub original_selector: String,
    pub original_thinking_level: Option<ModelThinkingLevel>,
    pub last_applied_thinking_level: Option<ModelThinkingLevel>,
    pub pinned_by_billing: bool,
    pub pinned: bool,
}

fn available_auth_providers(
    models: &[Model],
    is_auth_available: &dyn Fn(&str) -> bool,
) -> HashSet<String> {
    let mut providers: Vec<String> = models.iter().map(|model| model.provider.clone()).collect();
    providers.sort();
    providers.dedup();
    providers
        .into_iter()
        .filter(|provider| is_auth_available(provider))
        .collect()
}

/// senpi `compactionFallbackCandidates` over one chain's entries: skips the current model, duplicates,
/// unknown models, providers without available auth and unusable entries, up to `max_candidates`.
fn compaction_candidates_from_entries(
    entries: &[String],
    models: &[Model],
    current: &Model,
    max_candidates: usize,
    auth_available: &HashSet<String>,
    is_unusable: &mut dyn FnMut(&Model) -> bool,
) -> Vec<Model> {
    let current_base = format!("{}/{}", current.provider, current.id);
    let mut seen: HashSet<String> = HashSet::from([current_base]);
    let mut out = Vec::new();
    for entry in entries {
        let Some(selector) = parse_fallback_selector(entry, models) else {
            continue;
        };
        let base = base_selector(&selector);
        if !seen.insert(base) {
            continue;
        }
        let Some(model) = models
            .iter()
            .find(|model| model.provider == selector.provider && model.id == selector.id)
            .cloned()
        else {
            continue;
        };
        if !auth_available.contains(&model.provider) {
            continue;
        }
        if is_unusable(&model) {
            continue;
        }
        out.push(model);
        if out.len() >= max_candidates {
            break;
        }
    }
    out
}

/// senpi `compactionFallbackCandidates` computed without a controller, for synchronous readers while the
/// controller lock is held (senpi#9308): the canonical chains of `settings` and the session model's own chain.
#[allow(clippy::too_many_arguments)]
pub fn compaction_fallback_candidates_without_controller(
    settings: &ResolvedRetryFallbackSettings,
    models: &[Model],
    tiers: &FallbackAuthTiers<'_>,
    current: &Model,
    thinking_level: Option<ModelThinkingLevel>,
    max_candidates: usize,
    is_auth_available: &dyn Fn(&str) -> bool,
    is_unusable: &mut dyn FnMut(&Model) -> bool,
) -> Vec<Model> {
    if !settings.model_fallback {
        return Vec::new();
    }
    let chains = canonicalize_fallback_chains(&settings.chains, models, tiers);
    let Some(chain_key) = resolve_chain_key(current, thinking_level, &chains) else {
        return Vec::new();
    };
    let Some(entries) = chains.get(&chain_key) else {
        return Vec::new();
    };
    let auth_available = available_auth_providers(models, is_auth_available);
    compaction_candidates_from_entries(
        entries,
        models,
        current,
        max_candidates,
        &auth_available,
        is_unusable,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Deps {
        models: Vec<Model>,
        current: (Model, Option<ModelThinkingLevel>),
        chains: FallbackChains,
        events: Vec<FallbackEvent>,
        revert_policy: FallbackRevertPolicy,
        model_config_fallback: bool,
        retry_reasons: Option<Vec<super::super::session_reasons::SessionRetryReason>>,
        /// `(level, event, selector)` for every decision line the controller wrote.
        logs: Vec<(FallbackLogLevel, String, Option<String>)>,
        pause_switch: Option<tokio::sync::oneshot::Sender<()>>,
        unauthenticated: Vec<String>,
    }
    impl RetryFallbackDeps for Deps {
        fn settings(&self) -> ResolvedRetryFallbackSettings {
            ResolvedRetryFallbackSettings {
                model_fallback: true,
                chains: self.chains.clone(),
                revert_policy: self.revert_policy,
                model_config_fallback: self.model_config_fallback,
                retry_reasons: self.retry_reasons.clone(),
                session_policy: false,
            }
        }
        fn models(&self) -> Vec<Model> {
            self.models.clone()
        }
        fn current(&self) -> Option<(Model, Option<ModelThinkingLevel>)> {
            Some(self.current.clone())
        }
        fn is_auth_available(&self, provider: &str) -> bool {
            !self
                .unauthenticated
                .iter()
                .any(|missing| missing == provider)
        }
        fn switch_model<'a>(
            &'a mut self,
            model: Model,
            thinking: ModelThinkingLevel,
            _: bool,
        ) -> maho_ai::types::BoxFuture<'a, Result<(), String>> {
            let pause = self.pause_switch.take();
            Box::pin(async move {
                if let Some(entered) = pause {
                    let _ = entered.send(());
                    std::future::pending::<()>().await;
                }
                self.current = (model, Some(thinking));
                Ok(())
            })
        }
        fn emit(&mut self, event: FallbackEvent) {
            self.events.push(event);
        }
        fn log(&mut self, level: FallbackLogLevel, event: &str, data: &[(&str, Option<&str>)]) {
            let selector = data
                .iter()
                .find_map(|(key, value)| (*key == "selector").then_some(*value))
                .flatten()
                .map(str::to_owned);
            self.logs.push((level, event.to_owned(), selector));
        }
    }
    fn controller() -> RetryFallbackController<Deps> {
        controller_with(FallbackRevertPolicy::Turn)
    }
    fn staying_controller() -> RetryFallbackController<Deps> {
        controller_with(FallbackRevertPolicy::CooldownExpiry)
    }
    fn controller_with(policy: FallbackRevertPolicy) -> RetryFallbackController<Deps> {
        let mut a = maho_ai::providers::all::get_builtin_models("openai").remove(0);
        a.provider = "p".into();
        a.id = "a".into();
        let mut b = a.clone();
        b.id = "b".into();
        let deps = Deps {
            models: vec![a.clone(), b],
            current: (a, Some(ModelThinkingLevel::Off)),
            chains: FallbackChains::from([("p/a".into(), vec!["p/b".into()])]),
            events: Vec::new(),
            revert_policy: policy,
            model_config_fallback: false,
            retry_reasons: None,
            logs: Vec::new(),
            pause_switch: None,
            unauthenticated: Vec::new(),
        };
        RetryFallbackController::new(
            deps,
            SelectorCooldowns::new(|| 0.0, || 0.0).expect("cooldowns"),
        )
    }
    /// senpi#7989 removed the refusal pin and its release on compaction: a staying policy still holds a
    /// billing pin across a compaction, and there is no refusal contribution left to clear.
    #[tokio::test]
    async fn billing_pin_holds_across_a_compaction_under_a_staying_policy() {
        let mut controller = staying_controller();
        assert!(
            controller
                .try_fallback(FallbackReason::Billing, Default::default())
                .await
                .expect("fallback")
        );
        assert!(controller.state.as_ref().expect("state").pinned_by_billing);
        controller.cooldowns.clear_all();
        assert!(
            !controller
                .maybe_restore_primary(FallbackBoundary::Turn)
                .await
                .expect("restore")
        );
    }
    /// senpi#8758: the walk stops at a debug-only `no_chain` when nothing governs the model, so an operator needs
    /// the warn line this note writes to `logs/fallback.log`.
    #[test]
    fn a_limit_on_a_model_no_chain_governs_writes_a_warn_line() {
        let mut controller = controller_with(FallbackRevertPolicy::Turn);
        controller.deps.chains = FallbackChains::new();
        assert!(!controller.has_configured_chain());
        controller.note_unavailable("p/a");
        assert_eq!(
            controller.deps.logs,
            vec![(
                FallbackLogLevel::Warn,
                "no_fallback_for_limit".to_owned(),
                Some("p/a".to_owned())
            )]
        );
    }
    /// senpi `compactionFallbackCandidates` (senpi#9308): the chain's usable models in order, without the
    /// current model, repeats, unknown, unauthenticated or held entries, up to the limit.
    #[tokio::test]
    async fn compaction_candidates_follow_the_active_chain_and_skip_unusable_entries() {
        let mut controller = controller();
        let a = controller.deps.models[0].clone();
        for (provider, id) in [("p", "c"), ("p", "d"), ("q", "e")] {
            let mut model = a.clone();
            model.provider = provider.into();
            model.id = id.into();
            controller.deps.models.push(model);
        }
        controller.deps.chains = FallbackChains::from([
            (
                "p/a".to_owned(),
                ["p/a", "p/b", "p/b:high", "p/missing", "q/e", "p/c", "p/d"]
                    .map(str::to_owned)
                    .to_vec(),
            ),
            ("p/b".to_owned(), vec!["p/d".to_owned()]),
        ]);
        controller.deps.unauthenticated = vec!["q".to_owned()];
        let ids = |models: Vec<Model>| models.into_iter().map(|model| model.id).collect::<Vec<_>>();
        assert_eq!(
            ids(controller.compaction_fallback_candidates(&a, None, 4)),
            ["b", "c", "d"]
        );
        assert_eq!(
            ids(controller.compaction_fallback_candidates(&a, None, 2)),
            ["b", "c"]
        );
        let held = controller.deps.models[2].clone();
        controller.note_unusable(
            &held,
            SelectorFailure {
                retry_after_ms: None,
                error_message: Some("You've hit your weekly limit for premium models"),
            },
        );
        assert_eq!(
            ids(controller.compaction_fallback_candidates(&a, None, 4)),
            ["b", "d"]
        );
        // Outside an episode `p/b` has its own chain; inside one the chain the walk started on governs.
        let b = controller.deps.models[1].clone();
        assert_eq!(
            ids(controller.compaction_fallback_candidates(&b, None, 4)),
            ["d"]
        );
        assert!(
            controller
                .try_fallback(FallbackReason::Transient, Default::default())
                .await
                .expect("fallback")
        );
        assert_eq!(
            ids(controller.compaction_fallback_candidates(&b, None, 4)),
            ["a", "d"]
        );
    }
    #[tokio::test]
    async fn exhausted_candidates_do_not_repeat_within_turn() {
        let mut controller = controller();
        assert!(controller.can_try_fallback());
        assert!(
            controller
                .try_fallback(FallbackReason::Transient, Default::default())
                .await
                .expect("fallback")
        );
        assert!(!controller.can_try_fallback());
        assert_eq!(controller.exhausted_chain_key.as_deref(), Some("p/a"));
    }
    /// senpi#3709 x #3302: a head that blipped earlier this turn shows no recovery, so an exhausted ladder
    /// never wraps back to it, not even once the blip's own hold is gone.
    #[tokio::test]
    async fn an_exhausted_ladder_never_wraps_to_a_head_that_blipped_this_turn() {
        let mut controller = controller();
        // The ladder starts at the running head (`p/a:off`), steps to `p/b`, and names the head again at
        // its tail: the walk from `p/b` can reach `p/a` (the fork's wrap back to the head).
        controller.deps.chains = FallbackChains::from([(
            "p/a".to_owned(),
            vec!["p/a:off".to_owned(), "p/b".to_owned(), "p/a".to_owned()],
        )]);
        assert!(
            controller
                .try_fallback(
                    FallbackReason::Transient,
                    SelectorFailure {
                        retry_after_ms: None,
                        error_message: Some("Request timed out"),
                    },
                )
                .await
                .expect("fallback")
        );
        assert_eq!(controller.deps.current.0.id, "b");
        // The blip's own cooldown is gone; only the turn's blip record keeps the ladder off `p/a`.
        controller.cooldowns.clear_all();
        assert!(
            !controller
                .try_fallback(
                    FallbackReason::Transient,
                    SelectorFailure {
                        retry_after_ms: None,
                        error_message: Some("503 service unavailable"),
                    },
                )
                .await
                .expect("exhausted ladder")
        );
        assert_eq!(controller.deps.current.0.id, "b");
        assert_eq!(controller.exhausted_chain_key.as_deref(), Some("p/a"));
        // The record lives for its turn only: the next turn finds the head again.
        controller.reset_turn();
        assert!(
            controller
                .try_fallback(
                    FallbackReason::Transient,
                    SelectorFailure {
                        retry_after_ms: None,
                        error_message: Some("503 service unavailable"),
                    },
                )
                .await
                .expect("fallback")
        );
        assert_eq!(controller.deps.current.0.id, "a");
    }
    /// senpi#3302: an exhausted chain wraps back to the original head once it has recovered (its cooldown
    /// lifted), returning to the primary through a revert instead of a second fallback switch.
    #[tokio::test]
    async fn an_exhausted_chain_wraps_back_to_the_original_head_once_it_recovered() {
        let mut controller = staying_controller();
        assert!(
            controller
                .try_fallback(FallbackReason::Transient, Default::default())
                .await
                .expect("fallback")
        );
        assert_eq!(controller.deps.current.0.id, "b");
        controller.cooldowns.clear_all();
        assert!(
            controller
                .try_fallback(FallbackReason::Transient, Default::default())
                .await
                .expect("wrap")
        );
        assert_eq!(controller.deps.current.0.id, "a");
        assert!(controller.state.is_none());
        assert!(matches!(
            controller.deps.events.last(),
            Some(FallbackEvent::Reverted { from, to, stranded })
                if from == "p/b" && to == "p/a" && !stranded
        ));
    }
    /// senpi#3302 review: the wrap holds the policy: a pin or a deliberate "never" selection keeps the
    /// fallback, and a head the session still knows spent is never wrapped to.
    #[tokio::test]
    async fn a_pinned_or_never_fallback_never_wraps_back_to_the_original_head() {
        let mut never = controller_with(FallbackRevertPolicy::Never);
        assert!(
            never
                .try_fallback(FallbackReason::Transient, Default::default())
                .await
                .expect("fallback")
        );
        never.cooldowns.clear_all();
        assert!(
            !never
                .try_fallback(FallbackReason::Transient, Default::default())
                .await
                .expect("exhausted")
        );
        assert_eq!(never.deps.current.0.id, "b");
        assert_eq!(never.exhausted_chain_key.as_deref(), Some("p/a"));

        let mut pinned = staying_controller();
        assert!(
            pinned
                .try_fallback(FallbackReason::Billing, Default::default())
                .await
                .expect("fallback")
        );
        assert!(
            pinned.state.as_ref().is_some_and(|state| state.pinned),
            "billing on the original pins"
        );
        pinned.cooldowns.clear_all();
        assert!(
            !pinned
                .try_fallback(FallbackReason::Transient, Default::default())
                .await
                .expect("exhausted")
        );
        assert_eq!(pinned.deps.current.0.id, "b");
        assert!(pinned.exhausted_chain_key.as_deref().is_some());
    }
    #[tokio::test]
    async fn a_spent_original_head_is_not_wrapped_to() {
        let mut controller = staying_controller();
        assert!(
            controller
                .try_fallback(FallbackReason::Transient, Default::default())
                .await
                .expect("fallback")
        );
        controller.cooldowns.clear_all();
        let a = controller.deps.models[0].clone();
        controller.note_unusable(
            &a,
            SelectorFailure {
                retry_after_ms: None,
                error_message: Some("You have hit your session limit"),
            },
        );
        assert!(controller.is_provider_spent("p"));
        assert!(
            !controller
                .try_fallback(FallbackReason::Transient, Default::default())
                .await
                .expect("no wrap onto a spent head")
        );
        assert_eq!(controller.deps.current.0.id, "b");
        assert!(controller.exhausted_chain_key.as_deref().is_some());
    }
    /// senpi#3302/#3131 `tryFallback(reason, failure, false)`: routing around a remembered failure charges
    /// no cooldown to the failing model, the way a wake's own preparation must not extend the hold.
    #[tokio::test]
    async fn an_unobserved_fallback_does_not_note_a_cooldown_on_the_failing_model() {
        let mut controller = staying_controller();
        assert!(
            controller
                .try_fallback_unobserved(
                    FallbackReason::Transient,
                    SelectorFailure {
                        retry_after_ms: None,
                        error_message: Some("overloaded_error"),
                    },
                )
                .await
                .expect("fallback")
        );
        assert_eq!(controller.deps.current.0.id, "b");
        assert!(!controller.cooldowns.is_suppressed("p/a"));
        assert!(
            !controller
                .deps
                .logs
                .iter()
                .any(|(_, event, _)| event == "cooldown_noted")
        );
    }
    /// senpi controller.ts `applyCandidate`/`maybeRestorePrimary`: a usage-limited switch names who the limit binds, and a
    /// fallback that is itself unusable while the original is not returns early as `fallback-unusable` (senpi#2376).
    #[tokio::test]
    async fn a_limit_rides_the_applied_event_and_a_stranded_fallback_reverts_early() {
        let mut controller = controller_with(FallbackRevertPolicy::Never);
        assert!(
            controller
                .try_fallback(
                    FallbackReason::Transient,
                    SelectorFailure {
                        retry_after_ms: None,
                        error_message: Some("You have hit your session limit")
                    }
                )
                .await
                .expect("fallback")
        );
        assert!(matches!(
            controller.deps.events.last(),
            Some(FallbackEvent::Applied {
                limit: Some(maho_ai::types::UsageLimitScope::Account),
                scope: FallbackScope::Session,
                ..
            })
        ));
        // Not stranded and the policy holds the fallback.
        assert!(
            !controller
                .maybe_restore_primary(FallbackBoundary::Turn)
                .await
                .expect("restore")
        );
        // The primary's transient cooldown lifts; only the fallback's own model limit stands.
        controller.cooldowns.clear_all();
        let fallback = controller.deps.current.0.clone();
        assert_eq!(fallback.id, "b");
        controller.note_unusable(
            &fallback,
            SelectorFailure {
                retry_after_ms: None,
                error_message: Some("You've hit your weekly limit for premium models"),
            },
        );
        assert!(
            controller
                .maybe_restore_primary(FallbackBoundary::Turn)
                .await
                .expect("restore")
        );
        assert!(matches!(
            controller.deps.events.last(),
            Some(FallbackEvent::Reverted { stranded: true, .. })
        ));
        assert_eq!(controller.deps.current.0.id, "a");
    }
    /// senpi 7989-policy-refusal-turn-scoped-fallback.test.ts "keeps a transient fallback for its turn only, then
    /// starts the next turn on the chosen model": the applied event says `turn` and the turn boundary reverts.
    #[tokio::test]
    async fn the_turn_policy_applies_with_turn_scope_and_reverts_at_the_boundary() {
        let mut controller = controller();
        assert!(
            controller
                .try_fallback(
                    FallbackReason::Transient,
                    SelectorFailure {
                        retry_after_ms: None,
                        error_message: Some("overloaded_error")
                    }
                )
                .await
                .expect("fallback")
        );
        assert!(matches!(
            controller.deps.events.last(),
            Some(FallbackEvent::Applied {
                scope: FallbackScope::Turn,
                ..
            })
        ));
        // The cooldown still runs: the turn-policy revert does not wait for it.
        assert!(
            controller
                .maybe_restore_primary(FallbackBoundary::Turn)
                .await
                .expect("restore")
        );
        assert_eq!(controller.deps.current.0.id, "a");
        assert!(matches!(
            controller.deps.events.last(),
            Some(FallbackEvent::Reverted {
                stranded: false,
                ..
            })
        ));
    }
    /// senpi#7989: under the `turn` policy a continuation inside the turn is not a boundary, so it
    /// must not revert: the session stays on the fallback model until the turn ends.
    #[tokio::test]
    async fn the_turn_policy_keeps_the_fallback_at_a_continuation_boundary() {
        let mut controller = controller();
        assert!(
            controller
                .try_fallback(
                    FallbackReason::Transient,
                    SelectorFailure {
                        retry_after_ms: None,
                        error_message: Some("overloaded_error")
                    }
                )
                .await
                .expect("fallback")
        );
        assert_eq!(controller.deps.current.0.id, "b");
        assert!(
            !controller
                .maybe_restore_primary(FallbackBoundary::Continuation)
                .await
                .expect("continuation")
        );
        assert_eq!(controller.deps.current.0.id, "b");
        assert!(
            controller
                .maybe_restore_primary(FallbackBoundary::Turn)
                .await
                .expect("restore")
        );
        assert_eq!(controller.deps.current.0.id, "a");
    }
    /// senpi test/suite/regressions/2491-request-refused.test.ts: a refused provider's candidates are skipped
    /// for the rest of the turn.
    #[test]
    fn a_refused_provider_is_skipped_until_the_turn_resets() {
        let mut controller = controller();
        assert!(!controller.can_try_fallback_refused(Some("p")));
        controller.note_refused_provider("p");
        assert!(!controller.can_try_fallback());
        controller.reset_turn();
        assert!(controller.can_try_fallback());
    }
    /// omo#10832 / senpi#8557: `retry.modelConfigFallback` is the opt-in for hopping past a model configuration
    /// error, and the failing model's other thinking levels are excluded for the whole walk.
    #[tokio::test]
    async fn a_model_config_error_hops_only_with_the_setting_on_and_onto_another_model() {
        let mut controller = controller();
        assert!(!controller.can_hop_model_config_failure(None));
        controller.deps.model_config_fallback = true;
        assert!(controller.can_hop_model_config_failure(None));
        controller.deps.chains = FallbackChains::from([("p/a".into(), vec!["p/a:high".into()])]);
        assert!(!controller.can_hop_model_config_failure(None));
        assert!(
            !controller
                .try_fallback_model_config(FallbackReason::HardError, Default::default())
                .await
                .expect("no hop onto the failing model")
        );
        // A rung of another model behind the failing model's other level is still reached, and the exclusion does
        // not outlive the walk.
        controller.deps.chains =
            FallbackChains::from([("p/a".into(), vec!["p/a:high".into(), "p/b".into()])]);
        assert!(controller.can_hop_model_config_failure(None));
        assert!(
            controller
                .try_fallback_model_config(FallbackReason::HardError, Default::default())
                .await
                .expect("the model config walk")
        );
        assert_eq!(controller.deps.current.0.id, "b");
        let model_a = controller.deps.models[0].clone();
        controller.clear_for_manual_model_change(&model_a);
        controller.deps.chains = FallbackChains::from([("p/b".into(), vec!["p/a".into()])]);
        assert!(controller.can_try_fallback());
    }
    /// Dropping `try_fallback_model_config` mid-`switch_model` must never leave the failing model
    /// excluded on subsequent fallback walks.
    #[tokio::test]
    async fn cancelling_a_model_config_walk_does_not_leak_the_model_exclusion() {
        let mut controller = controller();
        controller.deps.model_config_fallback = true;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        controller.deps.pause_switch = Some(entered_tx);
        {
            let walk =
                controller.try_fallback_model_config(FallbackReason::HardError, Default::default());
            tokio::pin!(walk);
            tokio::select! {
                _ = &mut walk => panic!("switch_model was expected to stay pending"),
                res = entered_rx => res.expect("switch_model entered"),
            }
        }
        let model_a = controller.deps.models[0].clone();
        let model_b = controller.deps.models[1].clone();
        controller.reset_turn();
        controller.clear_for_manual_model_change(&model_a);
        controller.deps.current = (model_b, Some(ModelThinkingLevel::Off));
        controller.deps.chains = FallbackChains::from([("p/b".into(), vec!["p/a".into()])]);
        assert!(controller.can_try_fallback());
    }
    /// senpi test/suite/regressions/3131-spent-account.test.ts "allows a deliberate manual model selection to
    /// probe an account again": an account limit spends the provider until a manual selection clears it.
    #[test]
    fn an_account_limit_spends_the_provider_until_a_manual_selection() {
        let mut controller = controller();
        let model = controller.deps.current.0.clone();
        controller.note_unusable(
            &model,
            SelectorFailure {
                retry_after_ms: None,
                error_message: Some("You have hit your session limit"),
            },
        );
        assert!(controller.is_provider_spent("p"));
        assert_eq!(
            controller.account_error("p").as_deref(),
            Some("You have hit your session limit")
        );
        controller.note_unusable(
            &model,
            SelectorFailure {
                retry_after_ms: None,
                error_message: Some("429 rate limit exceeded"),
            },
        );
        controller.clear_for_manual_model_change(&model);
        assert!(!controller.is_provider_spent("p"));
        assert_eq!(controller.account_error("p"), None);
    }
    /// senpi 4577-gateway-upstream-hold.test.ts "holds only the failing upstream on a multi-upstream gateway": a
    /// vendor-named billing failure on a gateway reports a model-scoped limit and leaves the provider usable.
    #[tokio::test]
    async fn a_vendor_named_billing_failure_on_a_gateway_holds_only_that_upstream() {
        let mut opus = maho_ai::providers::all::get_builtin_models("openai").remove(0);
        opus.provider = "gw".into();
        opus.id = "anthropic/claude-opus-5-5".into();
        let mut sol = opus.clone();
        sol.id = "gpt-6.1-sol".into();
        let deps = Deps {
            models: vec![opus.clone(), sol.clone()],
            current: (opus.clone(), Some(ModelThinkingLevel::Off)),
            chains: FallbackChains::from([(
                "gw/anthropic/claude-opus-5-5".into(),
                vec!["gw/gpt-6.1-sol".into()],
            )]),
            events: Vec::new(),
            revert_policy: FallbackRevertPolicy::Turn,
            model_config_fallback: false,
            retry_reasons: None,
            logs: Vec::new(),
            pause_switch: None,
            unauthenticated: Vec::new(),
        };
        let mut controller = RetryFallbackController::new(
            deps,
            SelectorCooldowns::new(|| 0.0, || 0.0).expect("cooldowns"),
        );
        let billing = "400 Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits.";
        let failure = SelectorFailure {
            retry_after_ms: None,
            error_message: Some(billing),
        };
        controller.note_unusable(&opus, failure);
        assert!(
            controller
                .try_fallback(FallbackReason::Billing, failure)
                .await
                .expect("switch")
        );
        assert_eq!(controller.deps.current.0.id, "gpt-6.1-sol");
        assert!(!controller.is_provider_spent("gw"));
        assert!(controller.is_spent(&opus));
        assert!(!controller.is_spent(&sol));
        assert!(matches!(
            controller.deps.events.as_slice(),
            [FallbackEvent::Applied {
                limit: Some(maho_ai::types::UsageLimitScope::Model),
                ..
            }]
        ));
    }
    /// senpi 4577-gateway-upstream-hold.test.ts: the walk skips a rung on the held upstream, picks the gateway's
    /// other upstream, and a response from the held upstream releases its hold while another upstream's does not.
    #[tokio::test]
    async fn a_held_upstream_is_skipped_by_the_walk_and_a_served_response_releases_it() {
        let mut opus = maho_ai::providers::all::get_builtin_models("openai").remove(0);
        opus.provider = "gw".into();
        opus.id = "anthropic/claude-opus-5-5".into();
        let mut sonnet = opus.clone();
        sonnet.id = "anthropic/claude-sonnet-5".into();
        let mut sol = opus.clone();
        sol.id = "gpt-6.1-sol".into();
        let deps = Deps {
            models: vec![opus.clone(), sonnet.clone(), sol.clone()],
            current: (opus.clone(), Some(ModelThinkingLevel::Off)),
            chains: FallbackChains::from([(
                "gw/anthropic/claude-opus-5-5".into(),
                vec![
                    "gw/anthropic/claude-sonnet-5".into(),
                    "gw/gpt-6.1-sol".into(),
                ],
            )]),
            events: Vec::new(),
            revert_policy: FallbackRevertPolicy::Turn,
            model_config_fallback: false,
            retry_reasons: None,
            logs: Vec::new(),
            pause_switch: None,
            unauthenticated: Vec::new(),
        };
        let mut controller = RetryFallbackController::new(
            deps,
            SelectorCooldowns::new(|| 0.0, || 0.0).expect("cooldowns"),
        );
        let billing = "400 Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits.";
        let failure = SelectorFailure {
            retry_after_ms: None,
            error_message: Some(billing),
        };
        controller.note_unusable(&opus, failure);
        assert!(
            controller
                .try_fallback(FallbackReason::Billing, failure)
                .await
                .expect("switch")
        );
        assert_eq!(controller.deps.current.0.id, "gpt-6.1-sol");
        controller.note_served(&sol);
        assert!(controller.is_spent(&opus));
        controller.note_served(&opus);
        assert!(!controller.is_spent(&opus));
    }
}
#[derive(Debug, Clone)]
pub enum FallbackEvent {
    Applied {
        from: String,
        to: String,
        chain_key: String,
        reason: FallbackReason,
        /// `turn`: the fallback ends with this turn; `session`: an opted-in revert policy keeps it (senpi#7989).
        scope: FallbackScope,
        limit: Option<maho_ai::types::UsageLimitScope>,
    },
    /// `stranded`: the fallback itself could not serve (billing or an account limit) while the original could, so
    /// the session returned early (senpi `cause: "fallback-unusable"`).
    Reverted {
        from: String,
        to: String,
        stranded: bool,
    },
}
pub trait RetryFallbackDeps {
    fn settings(&self) -> ResolvedRetryFallbackSettings;
    fn models(&self) -> Vec<Model>;
    fn current(&self) -> Option<(Model, Option<ModelThinkingLevel>)>;
    fn is_auth_available(&self, provider: &str) -> bool;
    fn is_using_oauth(&self, _model: &Model) -> bool {
        false
    }
    fn is_fallback_eligible(&self, _model: &Model) -> bool {
        true
    }
    /// senpi `registry.hasConfiguredAuth`: ranks configured-key providers ahead of unconfigured ones.
    fn has_configured_auth(&self, _model: &Model) -> bool {
        false
    }
    fn switch_model<'a>(
        &'a mut self,
        model: Model,
        thinking: ModelThinkingLevel,
        revert: bool,
    ) -> maho_ai::types::BoxFuture<'a, Result<(), String>>;
    fn emit(&mut self, event: FallbackEvent);
    /// senpi `deps.logger`: the fallback decision trail in `logs/fallback.log`.
    fn log(&mut self, _level: FallbackLogLevel, _event: &str, _data: &[(&str, Option<&str>)]) {}
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackLogLevel {
    Debug,
    Info,
    Warn,
}
pub struct RetryFallbackController<D> {
    pub deps: D,
    pub cooldowns: SelectorCooldowns,
    pub state: Option<ActiveFallbackState>,
    pub exhausted_chain_key: Option<String>,
    tried: HashSet<String>,
    /// senpi `turnBlips`: the bases that failed on a pure network blip this turn. A blip leaves no hold to
    /// clear, so none of them has "recovered" (senpi#3709).
    turn_blips: HashSet<String>,
    cache: Option<(FallbackChains, FallbackChains)>,
    /// Conservatively skip the refused provider for this turn: this synchronous scan cannot resolve
    /// asynchronously prepared request credentials, including per-model endpoints or keys (senpi#2491).
    refused_providers: HashSet<String>,
    /// senpi `UnusableEntries.accountErrors`: the raw provider error that spent each account.
    account_errors: HashMap<String, String>,
    /// senpi `UnusableEntries.upstreamErrors`: the failure text behind each gateway upstream hold (senpi#4577).
    upstream_errors: HashMap<String, String>,
}
impl<D: RetryFallbackDeps> RetryFallbackController<D> {
    pub fn new(deps: D, cooldowns: SelectorCooldowns) -> Self {
        Self {
            deps,
            cooldowns,
            state: None,
            exhausted_chain_key: None,
            tried: HashSet::new(),
            turn_blips: HashSet::new(),
            cache: None,
            refused_providers: HashSet::new(),
            account_errors: HashMap::new(),
            upstream_errors: HashMap::new(),
        }
    }
    pub fn reset_turn(&mut self) {
        self.tried.clear();
        self.turn_blips.clear();
        self.refused_providers.clear();
        self.exhausted_chain_key = None;
    }
    pub fn clear(&mut self) {
        self.state = None;
        self.cache = None;
        self.reset_turn();
    }
    fn canonical_chains(&mut self) -> FallbackChains {
        let chains = self.deps.settings().chains;
        if let Some((key, value)) = &self.cache
            && key == &chains
        {
            return value.clone();
        }
        let models = self.deps.models();
        let oauth = |m: &Model| self.deps.is_using_oauth(m);
        let eligible = |m: &Model| self.deps.is_fallback_eligible(m);
        let configured = |m: &Model| self.deps.has_configured_auth(m);
        let canonical = canonicalize_fallback_chains(
            &chains,
            &models,
            &FallbackAuthTiers {
                is_using_oauth: &oauth,
                has_configured_auth: Some(&configured),
                is_fallback_eligible: Some(&eligible),
            },
        );
        self.cache = Some((chains, canonical.clone()));
        canonical
    }
    /// senpi `managedChainKey` (senpi#9308): the chain governing `current`, when fallback is enabled. An
    /// active episode's chain wins over the rung's own chain, so a walk continues down the chain it started
    /// on; outside an episode the model's own chain governs.
    fn managed_chain_key(
        &mut self,
        current: &Model,
        thinking_level: Option<ModelThinkingLevel>,
    ) -> Option<String> {
        if !self.deps.settings().model_fallback {
            return None;
        }
        let chains = self.canonical_chains();
        if let Some(active) = self.state.as_ref().map(|state| state.chain_key.clone())
            && chains.contains_key(&active)
        {
            return Some(active);
        }
        resolve_chain_key(current, thinking_level, &chains).filter(|key| chains.contains_key(key))
    }
    /// senpi `compactionFallbackCandidates` (senpi#9308): ordered usable fallback models for `current` when a
    /// request outside the turns fails - a compaction, a branch summary or a session title. Read-only: never
    /// mutates the active fallback episode or session model.
    pub fn compaction_fallback_candidates(
        &mut self,
        current: &Model,
        thinking_level: Option<ModelThinkingLevel>,
        max_candidates: usize,
    ) -> Vec<Model> {
        let Some(chain_key) = self.managed_chain_key(current, thinking_level) else {
            return Vec::new();
        };
        let chains = self.canonical_chains();
        let Some(entries) = chains.get(&chain_key) else {
            return Vec::new();
        };
        let models = self.deps.models();
        let auth_providers =
            available_auth_providers(&models, &|provider| self.deps.is_auth_available(provider));
        compaction_candidates_from_entries(
            entries,
            &models,
            current,
            max_candidates,
            &auth_providers,
            &mut |model| self.unusable().is_unusable(model),
        )
    }
    /// Every model the chain governing `current` names, whether or not it can serve right now: a rung that is
    /// cooling down or signed out still belongs to the session's designated chain.
    pub fn compaction_chain_members(
        &mut self,
        current: &Model,
        thinking_level: Option<ModelThinkingLevel>,
    ) -> Vec<Model> {
        let Some(chain_key) = self.managed_chain_key(current, thinking_level) else {
            return Vec::new();
        };
        let chains = self.canonical_chains();
        let Some(entries) = chains.get(&chain_key) else {
            return Vec::new();
        };
        let models = self.deps.models();
        let every_provider = available_auth_providers(&models, &|_| true);
        compaction_candidates_from_entries(
            entries,
            &models,
            current,
            usize::MAX,
            &every_provider,
            &mut |_| false,
        )
    }
    /// senpi `nextCandidate(reserve, logDecision)`: `canTryFallback` is silent, `tryFallback` logs.
    /// `config_failed_model` is scoped to the current model-config walk so a cancelled async walk can
    /// never leak an exclusion into a later turn.
    fn next_candidate(
        &mut self,
        log_decision: bool,
        refused_provider: Option<&str>,
        config_failed_model: Option<&str>,
    ) -> Option<(String, FallbackSelector, Model)> {
        if !self.deps.settings().model_fallback {
            return None;
        }
        let (current, thinking) = self.deps.current()?;
        let chains = self.canonical_chains();
        let Some((key, entries)) = self
            .state
            .as_ref()
            .map(|s| s.chain_key.clone())
            .filter(|key| chains.contains_key(key))
            .or_else(|| resolve_chain_key(&current, thinking, &chains))
            .and_then(|key| chains.get(&key).cloned().map(|entries| (key, entries)))
        else {
            if log_decision {
                let selector = format_selector(&current, None);
                self.deps.log(
                    FallbackLogLevel::Debug,
                    "no_chain",
                    &[("selector", Some(selector.as_str()))],
                );
            }
            return None;
        };
        let models = self.deps.models();
        for raw in candidates_after(&entries, &format_selector(&current, thinking)) {
            let Some(selector) = parse_fallback_selector(raw, &models) else {
                self.skip(raw, "unknown");
                continue;
            };
            if selector.provider == current.provider && selector.id == current.id {
                self.skip(raw, "self");
                continue;
            }
            if maho_ai::model_execution_gate::execution_refusal(&selector.provider, &selector.id)
                .is_some()
            {
                self.skip(raw, "execution-gate");
                continue;
            }
            // The account or the gateway upstream serving the entry is held (senpi#4577).
            if self
                .unusable()
                .is_spent_selector(&selector.provider, &selector.id)
            {
                self.skip(raw, "account-limit");
                continue;
            }
            if refused_provider == Some(selector.provider.as_str())
                || self.refused_providers.contains(&selector.provider)
            {
                self.skip(raw, "request-refused");
                continue;
            }
            let base = base_selector(&selector);
            if config_failed_model == Some(base.as_str()) {
                self.skip(raw, "model-config");
                continue;
            }
            // A model that blipped earlier this turn shows no recovery: wrapping an exhausted ladder
            // back to it would skip the outage backoff (senpi#3709).
            if self.turn_blips.contains(&base) {
                self.skip(raw, "network-blip");
                continue;
            }
            if self.tried.contains(&base) {
                self.skip(raw, "tried");
                continue;
            }
            if self.cooldowns.is_suppressed(&base) {
                self.skip(raw, "suppressed");
                continue;
            }
            if !self.deps.is_auth_available(&selector.provider) {
                self.skip(raw, "unauthenticated");
                continue;
            }
            let Some(model) = models
                .iter()
                .find(|m| m.provider == selector.provider && m.id == selector.id)
            else {
                self.skip(raw, "unknown");
                continue;
            };
            return Some((key, selector, model.clone()));
        }
        if let Some(state) = self.state.clone()
            && let Some(candidate) = self.wrap_candidate(
                &key,
                &state,
                &current,
                refused_provider,
                config_failed_model,
            )
        {
            return Some(candidate);
        }
        self.exhausted_chain_key = Some(key.clone());
        if log_decision {
            self.deps.log(
                FallbackLogLevel::Info,
                "candidates_exhausted",
                &[("chainKey", Some(key.as_str()))],
            );
        }
        None
    }
    /// senpi `nextCandidate`'s wrap (senpi#3302): with the chain exhausted, the original head may still be
    /// taken back once per turn, and only once it has actually recovered: spent accounts and entries its
    /// cooldown still holds never wrap, and a pin or a deliberate "never" selection keeps the fallback.
    fn wrap_candidate(
        &mut self,
        key: &str,
        state: &ActiveFallbackState,
        current: &Model,
        refused_provider: Option<&str>,
        config_failed_model: Option<&str>,
    ) -> Option<(String, FallbackSelector, Model)> {
        let hold_primary =
            state.pinned || self.deps.settings().revert_policy == FallbackRevertPolicy::Never;
        if hold_primary {
            return None;
        }
        let models = self.deps.models();
        let original = parse_fallback_selector(&state.original_selector, &models)?;
        let model = models
            .iter()
            .find(|m| m.provider == original.provider && m.id == original.id)?
            .clone();
        if self.unusable().is_unusable(&model) {
            return None;
        }
        let raw = rung_selector(
            &original.provider,
            &original.id,
            state.original_thinking_level,
        );
        let selector = parse_fallback_selector(&raw, &models)?;
        if selector.provider == current.provider && selector.id == current.id {
            self.skip(&raw, "self");
            return None;
        }
        if maho_ai::model_execution_gate::execution_refusal(&selector.provider, &selector.id)
            .is_some()
        {
            self.skip(&raw, "execution-gate");
            return None;
        }
        if refused_provider == Some(selector.provider.as_str())
            || self.refused_providers.contains(&selector.provider)
        {
            self.skip(&raw, "request-refused");
            return None;
        }
        let base = base_selector(&selector);
        if config_failed_model == Some(base.as_str()) {
            self.skip(&raw, "model-config");
            return None;
        }
        if self.turn_blips.contains(&base) {
            self.skip(&raw, "network-blip");
            return None;
        }
        if self.tried.contains(&base) {
            self.skip(&raw, "tried");
            return None;
        }
        if self.cooldowns.is_suppressed(&base) {
            self.skip(&raw, "suppressed");
            return None;
        }
        if !self.deps.is_auth_available(&selector.provider) {
            self.skip(&raw, "unauthenticated");
            return None;
        }
        Some((key.to_owned(), selector, model))
    }
    fn skip(&mut self, candidate: &str, skip_reason: &str) {
        self.deps.log(
            FallbackLogLevel::Debug,
            "candidate_skipped",
            &[
                ("candidate", Some(candidate)),
                ("skipReason", Some(skip_reason)),
            ],
        );
    }
    /// senpi `permitsFallback(errorMessage)`: whether the session's own list of reasons, if it has one, lets a
    /// request that failed this way change models (senpi#9073).
    pub fn permits_fallback(&self, error_message: Option<&str>) -> bool {
        self.deps.settings().retry_reasons.is_none_or(|reasons| {
            super::session_reasons::permits_session_fallback(&reasons, error_message)
        })
    }
    pub fn can_try_fallback(&mut self) -> bool {
        self.next_candidate(false, None, None).is_some()
    }
    /// senpi `canTryFallback(refusedProvider)`: the provider whose request-level refusal is being decided,
    /// before the walk records it.
    pub fn can_try_fallback_refused(&mut self, refused_provider: Option<&str>) -> bool {
        self.next_candidate(false, refused_provider, None).is_some()
    }
    /// senpi `canHopModelConfigFailure(refusedProvider)`: a model configuration error hops only with
    /// `retry.modelConfigFallback` on, and only onto a rung that is another provider or another model id. The same
    /// model at another thinking level would fail the same way, so this scans with the exclusion the
    /// `try_fallback_model_config` walk applies to all of it (omo#10832).
    pub fn can_hop_model_config_failure(&mut self, refused_provider: Option<&str>) -> bool {
        let settings = self.deps.settings();
        if !settings.model_config_fallback || settings.retry_reasons.is_some() {
            return false;
        }
        let Some((current, _)) = self.deps.current() else {
            return false;
        };
        let failed = format_selector(&current, None);
        self.next_candidate(false, refused_provider, Some(failed.as_str()))
            .is_some()
    }
    /// senpi `tryFallback(.., {refusedProvider})`: records the refused provider for the rest of the turn.
    pub fn note_refused_provider(&mut self, provider: &str) {
        self.refused_providers.insert(provider.to_owned());
    }
    /// senpi `noteUnavailable(selector)`: a usage limit ended a turn on a model no chain governs, so an
    /// operator must hear it, not only a debug line (senpi#8758).
    pub fn note_unavailable(&mut self, selector: &str) {
        self.deps.log(
            FallbackLogLevel::Warn,
            "no_fallback_for_limit",
            &[("selector", Some(selector))],
        );
    }
    pub fn has_configured_chain(&mut self) -> bool {
        let Some((model, thinking)) = self.deps.current() else {
            return false;
        };
        resolve_chain_key(&model, thinking, &self.canonical_chains()).is_some()
    }
    pub async fn try_fallback(
        &mut self,
        reason: FallbackReason,
        failure: SelectorFailure<'_>,
    ) -> Result<bool, String> {
        self.try_fallback_for(reason, failure, false, true).await
    }
    /// senpi `tryFallback(reason, failure, false)`: the call routes around a remembered failure instead of one
    /// this walk observed, so it charges no cooldown to the failing model (senpi#3131, senpi#3302).
    pub async fn try_fallback_unobserved(
        &mut self,
        reason: FallbackReason,
        failure: SelectorFailure<'_>,
    ) -> Result<bool, String> {
        self.try_fallback_for(reason, failure, false, false).await
    }
    /// senpi `tryFallback(reason, { ...failure, modelConfig: true })`: a model configuration error's walk, which
    /// excludes every rung of the failing model (senpi#8557).
    pub async fn try_fallback_model_config(
        &mut self,
        reason: FallbackReason,
        failure: SelectorFailure<'_>,
    ) -> Result<bool, String> {
        self.try_fallback_for(reason, failure, true, true).await
    }
    async fn try_fallback_for(
        &mut self,
        reason: FallbackReason,
        failure: SelectorFailure<'_>,
        model_config: bool,
        failure_observed: bool,
    ) -> Result<bool, String> {
        // senpi controller.ts `tryFallback` (senpi#9073): a session's fallback reasons narrow which failures
        // may change models. Billing and model configuration hops are never admitted by a reasons list.
        let never_admitted = reason == FallbackReason::Billing || model_config;
        if (never_admitted && self.deps.settings().retry_reasons.is_some())
            || !self.permits_fallback(failure.error_message)
        {
            return Ok(false);
        }
        let config_failed_model = model_config
            .then(|| {
                self.deps
                    .current()
                    .map(|(model, _)| format_selector(&model, None))
            })
            .flatten();
        self.try_fallback_walk(
            reason,
            failure,
            config_failed_model.as_deref(),
            failure_observed,
        )
        .await
    }
    async fn try_fallback_walk(
        &mut self,
        reason: FallbackReason,
        failure: SelectorFailure<'_>,
        config_failed_model: Option<&str>,
        failure_observed: bool,
    ) -> Result<bool, String> {
        let Some((current, current_thinking)) = self.deps.current() else {
            return Ok(false);
        };
        // senpi `tryFallback`: a pure network blip names the model it failed on for the rest of the turn.
        if reason == FallbackReason::Transient && is_pure_network_transient(failure.error_message) {
            self.turn_blips.insert(format_selector(&current, None));
        }
        let Some((key, selector, model)) = self.next_candidate(true, None, config_failed_model)
        else {
            return Ok(false);
        };
        let from = format_selector(&current, None);
        let to = format_selector(&model, None);
        // senpi `unusable.scope(current.model, failure.errorMessage)`: who the limit that caused the switch
        // binds; an upstream hold on a gateway binds only that model's upstream (senpi#4577).
        let models = self.deps.models();
        let limit = self
            .unusable()
            .scope(&current, failure.error_message, &models);
        if failure_observed
            && matches!(
                reason,
                FallbackReason::Transient | FallbackReason::HardError | FallbackReason::Billing
            )
        {
            self.cooldowns.note(&from, failure);
            self.deps.log(
                FallbackLogLevel::Info,
                "cooldown_noted",
                &[
                    ("selector", Some(from.as_str())),
                    ("errorMessage", failure.error_message),
                ],
            );
        }
        let prior_state = self.state.clone();
        let hold_primary = prior_state.as_ref().is_some_and(|state| {
            state.pinned || self.deps.settings().revert_policy == FallbackRevertPolicy::Never
        });
        if let Some(prior) = prior_state.as_ref()
            && !hold_primary
            && base_selector(&selector) == prior.original_selector
            && (selector.thinking_level.is_none()
                || selector.thinking_level == prior.original_thinking_level)
        {
            // senpi controller.ts `applyCandidate` (senpi#3302): an exhausted tail that leads back to the
            // original head is a revert to the primary, not another fallback switch; the fallback window ends.
            let stranded =
                self.unusable().is_unusable(&current) && !self.unusable().is_unusable(&model);
            self.tried.insert(base_selector(&selector));
            return self.revert_to(model, prior, stranded).await;
        }
        let thinking = maho_ai::models::clamp_thinking_level(
            &model,
            selector
                .thinking_level
                .or(current_thinking)
                .unwrap_or(ModelThinkingLevel::Off),
        );
        self.deps.switch_model(model, thinking, false).await?;
        self.tried.insert(base_selector(&selector));
        let prior = self.state.take();
        let revert_policy = self.deps.settings().revert_policy;
        let pin = super::pin::pin_after_switch(
            prior
                .as_ref()
                .map(|s| super::pin::PinProvenance {
                    original_selector: s.original_selector.clone(),
                    pinned_by_billing: s.pinned_by_billing,
                    pinned: s.pinned,
                })
                .as_ref(),
            &super::pin::FallbackSwitch {
                from: &from,
                from_provider: &current.provider,
                reason,
                limit,
                revert_policy,
            },
        );
        self.state = Some(ActiveFallbackState {
            chain_key: key.clone(),
            original_selector: pin.original_selector.clone(),
            original_thinking_level: prior
                .as_ref()
                .and_then(|s| s.original_thinking_level)
                .or(current_thinking),
            last_applied_thinking_level: Some(thinking),
            pinned_by_billing: pin.pinned_by_billing,
            pinned: pin.pinned,
        });
        let reason_name = reason.as_str();
        let scope = if revert_policy == FallbackRevertPolicy::Turn {
            FallbackScope::Turn
        } else {
            FallbackScope::Session
        };
        let mut data = vec![
            ("from", Some(from.as_str())),
            ("to", Some(to.as_str())),
            ("chainKey", Some(key.as_str())),
            ("reason", Some(reason_name)),
            ("scope", Some(scope.as_str())),
        ];
        if let Some(limit) = limit {
            data.push(("limit", Some(limit.as_str())));
        }
        self.deps
            .log(FallbackLogLevel::Info, "fallback_applied", &data);
        self.deps.emit(FallbackEvent::Applied {
            from,
            to,
            chain_key: key,
            reason,
            scope,
            limit,
        });
        Ok(true)
    }
    fn unusable(&mut self) -> super::unusable::UnusableEntries<'_> {
        super::unusable::UnusableEntries::new(
            &mut self.cooldowns,
            &mut self.account_errors,
            &mut self.upstream_errors,
        )
    }
    /// senpi `noteHealthFailure` (unusable half): an account limit spends the whole provider, a model limit
    /// or billing/quota exhaustion parks that entry, on the session's own cooldown clock.
    pub fn note_unusable(&mut self, model: &Model, failure: SelectorFailure<'_>) {
        let models = self.deps.models();
        self.unusable().note(model, failure, &models);
    }
    /// senpi `noteServed` (senpi#3467, senpi#4577): a response the session got from `model` succeeded, so the
    /// entry serves it again and the usage-limit holds that response disproves are released.
    pub fn note_served(&mut self, model: &Model) {
        self.unusable().note_served(model);
    }
    /// senpi `noteHealthFailure` (unusable half, senpi#9308): an account limit spends the whole provider, a
    /// model limit or billing/quota exhaustion parks that entry on the session's own cooldown clock. The
    /// shared circuit and probe halves are not part of this port.
    pub fn note_health_failure(&mut self, model: &Model, error_message: Option<&str>) {
        self.note_unusable(
            model,
            SelectorFailure {
                retry_after_ms: None,
                error_message,
            },
        );
    }
    /// senpi `isProviderSpent`: the provider's account hit a usage limit that has not yet reset.
    pub fn is_provider_spent(&mut self, provider: &str) -> bool {
        self.unusable().is_provider_spent(provider)
    }
    /// senpi `accountError`: the raw error that spent a still-spent provider.
    pub fn account_error(&mut self, provider: &str) -> Option<String> {
        self.unusable().account_error(provider)
    }
    /// senpi `accountResetAt`: the wall-clock instant the provider said its account limit resets;
    /// `None` when the hold's length was a guessed default (senpi#7870).
    pub fn account_reset_at(&mut self, provider: &str) -> Option<f64> {
        let now = self.unusable().now();
        self.unusable()
            .spent_accounts()
            .account_reset_at(provider, now)
    }
    /// senpi `isSpent`: whether `model`'s account, or the upstream serving it, is held (senpi#4577).
    pub fn is_spent(&mut self, model: &Model) -> bool {
        self.unusable().is_spent(model)
    }
    /// senpi `spentError`: the failure text of the account or upstream hold that rules `model` out.
    pub fn spent_error(&mut self, model: &Model) -> Option<String> {
        self.unusable().spent_error(model)
    }
    /// The spent accounts as of now, for readers that cannot await this controller.
    pub fn spent_accounts(&mut self) -> super::unusable::SpentAccounts {
        self.unusable().spent_accounts()
    }
    pub fn note_manual_thinking_level(&mut self) {
        if let Some(state) = &mut self.state {
            state.last_applied_thinking_level = None;
        }
    }
    pub fn clear_for_manual_model_change(&mut self, model: &Model) {
        let selector = format_selector(model, None);
        if self.state.is_some() {
            self.deps.log(
                FallbackLogLevel::Info,
                "fallback_cleared_manual",
                &[("selector", Some(selector.as_str()))],
            );
        }
        self.state = None;
        self.cooldowns.clear(&selector);
        self.unusable().clear(model);
    }
    pub async fn maybe_restore_primary(
        &mut self,
        boundary: FallbackBoundary,
    ) -> Result<bool, String> {
        let revert_policy = self.deps.settings().revert_policy;
        let Some(state) = self.state.clone() else {
            return Ok(false);
        };
        let models = self.deps.models();
        let Some(selector) = parse_fallback_selector(&state.original_selector, &models) else {
            return Ok(false);
        };
        // senpi#7989: under `turn` every turn boundary returns to the original whatever its cooldown, while a
        // continuation inside the turn keeps the fallback.
        if revert_policy == FallbackRevertPolicy::Turn {
            if boundary != FallbackBoundary::Turn
                || !self.deps.is_auth_available(&selector.provider)
            {
                return Ok(false);
            }
            let Some(model) = models
                .into_iter()
                .find(|m| m.provider == selector.provider && m.id == selector.id)
            else {
                return Ok(false);
            };
            return self.revert_to(model, &state, false).await;
        }
        if state.pinned {
            return Ok(false);
        }
        if !self.deps.is_auth_available(&selector.provider) {
            return Ok(false);
        }
        let Some(model) = models
            .into_iter()
            .find(|m| m.provider == selector.provider && m.id == selector.id)
        else {
            return Ok(false);
        };
        // senpi#2376: a fallback that is itself known unusable while the original is not is never where the session
        // rests; that outranks both the cooldown and the policy.
        let Some((current, _)) = self.deps.current() else {
            return Ok(false);
        };
        let stranded =
            self.unusable().is_unusable(&current) && !self.unusable().is_unusable(&model);
        if !stranded
            && (revert_policy != FallbackRevertPolicy::CooldownExpiry
                || self.cooldowns.is_suppressed(&state.original_selector))
        {
            return Ok(false);
        }
        self.revert_to(model, &state, stranded).await
    }

    /// senpi controller.ts `revertTo`: the user's own thinking level wins over the one the fallback applied.
    async fn revert_to(
        &mut self,
        model: Model,
        state: &ActiveFallbackState,
        stranded: bool,
    ) -> Result<bool, String> {
        let Some((current, level)) = self.deps.current() else {
            return Ok(false);
        };
        let thinking = if level == state.last_applied_thinking_level {
            state.original_thinking_level.or(level)
        } else {
            level
        }
        .unwrap_or(ModelThinkingLevel::Off);
        self.deps.switch_model(model, thinking, true).await?;
        let from = format_selector(&current, None);
        self.state = None;
        self.deps.log(
            FallbackLogLevel::Info,
            "fallback_reverted",
            &[
                ("from", Some(from.as_str())),
                ("to", Some(state.original_selector.as_str())),
            ],
        );
        self.deps.emit(FallbackEvent::Reverted {
            from,
            to: state.original_selector.clone(),
            stranded,
        });
        Ok(true)
    }
}
