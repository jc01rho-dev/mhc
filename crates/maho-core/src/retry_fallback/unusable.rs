//! Port of senpi packages/coding-agent/src/core/retry-fallback/unusable.ts.

use std::collections::HashMap;

use maho_ai::types::{Model, UsageLimitScope};

use super::chains::format_selector;
use super::circuit_probes::is_health_exhaustion_failure;
use super::cooldown::{SelectorCooldowns, SelectorFailure};
use super::upstream::{failure_upstream, model_upstream};
use super::usage_limit::usage_limit_scope_text;

/// Chain entries this session has seen refuse to serve for a reason retrying cannot fix within the
/// cooldown: an account-wide usage limit or billing failure (every model on that provider is out) or a
/// model-scoped limit/exhaustion (that entry is out). Backed by the session's selector cooldowns under
/// namespaced keys, so it is runtime-only and expires on the same injected clock.
///
/// An account-scoped failure that names an upstream vendor, on a provider whose models come from several
/// vendors (a gateway), holds only that provider's models of that vendor (senpi#4577).
pub struct UnusableEntries<'a> {
    cooldowns: &'a mut SelectorCooldowns,
    account_errors: &'a mut HashMap<String, String>,
    upstream_errors: &'a mut HashMap<String, String>,
}

impl<'a> UnusableEntries<'a> {
    pub fn new(
        cooldowns: &'a mut SelectorCooldowns,
        account_errors: &'a mut HashMap<String, String>,
        upstream_errors: &'a mut HashMap<String, String>,
    ) -> Self {
        Self {
            cooldowns,
            account_errors,
            upstream_errors,
        }
    }

    /// Who `error_message` binds on `model`: the model for a model-scoped limit and for an upstream hold on
    /// a gateway (its other upstreams still serve), the account for a provider-wide hold, `None` when it is
    /// no usage limit. `models` is the registry the gateway test reads.
    pub fn scope(
        &self,
        model: &Model,
        error_message: Option<&str>,
        models: &[Model],
    ) -> Option<UsageLimitScope> {
        let scope = usage_limit_scope_text(error_message);
        if scope == Some(UsageLimitScope::Account)
            && upstream_of(model, error_message, models).is_some()
        {
            return Some(UsageLimitScope::Model);
        }
        scope
    }

    pub fn note(&mut self, model: &Model, failure: SelectorFailure<'_>, models: &[Model]) {
        let scope = usage_limit_scope_text(failure.error_message);
        if scope == Some(UsageLimitScope::Account)
            && let Some(upstream) = upstream_of(model, failure.error_message, models)
        {
            let key = upstream_key(&model.provider, upstream);
            self.cooldowns.note(&key, failure);
            if let Some(message) = failure.error_message.filter(|message| !message.is_empty()) {
                self.upstream_errors.insert(key, message.to_owned());
            }
            return;
        }
        match scope {
            Some(UsageLimitScope::Account) => {
                self.cooldowns.note(&account_key(&model.provider), failure);
                if let Some(message) = failure.error_message.filter(|message| !message.is_empty()) {
                    self.account_errors
                        .insert(model.provider.clone(), message.to_owned());
                }
            }
            Some(UsageLimitScope::Model) => self.cooldowns.note(&entry_key(model), failure),
            None if is_health_exhaustion_failure(failure.error_message) => {
                self.cooldowns.note(&entry_key(model), failure);
            }
            None => {}
        }
    }

    pub fn is_provider_spent(&mut self, provider: &str) -> bool {
        self.cooldowns.is_suppressed(&account_key(provider))
    }

    pub fn account_error(&mut self, provider: &str) -> Option<String> {
        if self.is_provider_spent(provider) {
            self.account_errors.get(provider).cloned()
        } else {
            None
        }
    }

    /// The account or the gateway upstream serving `model` is held (senpi#4577).
    pub fn is_spent(&mut self, model: &Model) -> bool {
        self.spent_key(model).is_some()
    }

    /// Whether the gateway upstream serving `provider/id` is held (senpi#4577). A provider-wide account
    /// hold is not this check: the candidate walk leaves an account-limited provider's rungs to the
    /// existing provider checks (mhc's next_candidate keeps its pre-existing behaviour there).
    pub fn is_upstream_held(&mut self, provider: &str, id: &str) -> bool {
        let Some(upstream) = model_upstream(id) else {
            return false;
        };
        let key = upstream_key(provider, upstream);
        self.cooldowns.is_suppressed(&key)
    }

    /// The failure text of the account or upstream hold that rules `model` out, if one does.
    pub fn spent_error(&mut self, model: &Model) -> Option<String> {
        let key = self.spent_key(model)?;
        if key == account_key(&model.provider) {
            self.account_errors.get(&model.provider).cloned()
        } else {
            self.upstream_errors.get(&key).cloned()
        }
    }

    fn spent_key(&mut self, model: &Model) -> Option<String> {
        let account = account_key(&model.provider);
        if self.cooldowns.is_suppressed(&account) {
            return Some(account);
        }
        let key = upstream_key(&model.provider, model_upstream(&model.id)?);
        self.cooldowns.is_suppressed(&key).then_some(key)
    }

    pub fn is_unusable(&mut self, model: &Model) -> bool {
        self.is_spent(model) || self.cooldowns.is_suppressed(&entry_key(model))
    }

    /// The clock this snapshot's deadlines are on.
    pub fn now(&self) -> f64 {
        self.cooldowns.now()
    }

    /// Every account noted spent, with the deadline its cooldown lifts at and the raw error that spent it.
    /// An account-scoped note always carries a non-empty error, so `account_errors` names every spent account.
    pub fn spent_accounts(&self) -> SpentAccounts {
        SpentAccounts {
            by_provider: self
                .account_errors
                .iter()
                .filter_map(|(provider, error)| {
                    self.cooldowns
                        .expires_at(&account_key(provider))
                        .map(|expires_at| (provider.clone(), (expires_at, error.clone())))
                })
                .collect(),
            by_upstream: self
                .upstream_errors
                .iter()
                .filter_map(|(key, error)| {
                    self.cooldowns
                        .expires_at(key)
                        .map(|expires_at| (key.clone(), (expires_at, error.clone())))
                })
                .collect(),
            stated_reset_by_provider: self
                .account_errors
                .keys()
                .filter_map(|provider| {
                    self.cooldowns
                        .stated_reset_at(&account_key(provider))
                        .map(|at| (provider.clone(), at))
                })
                .collect(),
        }
    }

    /// senpi `noteServed` release half (senpi#3467, senpi#4577): a response the session got from `model`
    /// succeeded, so the entry, its account hold and the gateway upstream hold serving it are released.
    pub fn note_served(&mut self, model: &Model) {
        self.cooldowns.clear(&entry_key(model));
        self.cooldowns.clear(&account_key(&model.provider));
        self.account_errors.remove(&model.provider);
        if let Some(upstream) = model_upstream(&model.id) {
            let key = upstream_key(&model.provider, upstream);
            self.cooldowns.clear(&key);
            self.upstream_errors.remove(&key);
        }
    }

    /// A deliberate model selection allows the user to probe after reauth/reset.
    pub fn clear(&mut self, model: &Model) {
        self.cooldowns.clear(&entry_key(model));
        self.cooldowns.clear(&account_key(&model.provider));
        self.account_errors.remove(&model.provider);
        let prefix = upstream_key(&model.provider, "");
        let held: Vec<String> = self
            .upstream_errors
            .keys()
            .filter(|key| key.starts_with(&prefix))
            .cloned()
            .collect();
        for key in held {
            self.cooldowns.clear(&key);
            self.upstream_errors.remove(&key);
        }
    }
}

/// The upstream an account-scoped failure binds on a multi-upstream provider, or `None` for the whole
/// account. Only a model positively identified as another vendor's proves a gateway; an unrecognized id may
/// share the failing account (senpi#4577).
fn upstream_of(
    model: &Model,
    error_message: Option<&str>,
    models: &[Model],
) -> Option<&'static str> {
    let named = failure_upstream(error_message?)?;
    if model_upstream(&model.id) != Some(named) {
        return None;
    }
    models
        .iter()
        .any(|entry| {
            entry.provider == model.provider
                && model_upstream(&entry.id).is_some_and(|upstream| upstream != named)
        })
        .then_some(named)
}

/// A copy of the spent accounts taken where the controller records or clears them, so a reader that cannot
/// await the controller lock still sees every spent account. Deadlines are on the session's cooldown clock.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SpentAccounts {
    by_provider: HashMap<String, (f64, String)>,
    by_upstream: HashMap<String, (f64, String)>,
    /// senpi `statedResetAt` per account: the wall-clock instant the provider said its limit resets,
    /// present only for a hold whose length the provider stated.
    stated_reset_by_provider: HashMap<String, f64>,
}

impl SpentAccounts {
    /// senpi `isProviderSpent` at `now`.
    pub fn is_spent(&self, provider: &str, now: f64) -> bool {
        self.by_provider
            .get(provider)
            .is_some_and(|(expires_at, _)| now < *expires_at)
    }

    /// senpi `accountError` at `now`: the raw error that spent a still-spent provider.
    pub fn account_error(&self, provider: &str, now: f64) -> Option<String> {
        self.by_provider
            .get(provider)
            .filter(|(expires_at, _)| now < *expires_at)
            .map(|(_, error)| error.clone())
    }

    /// senpi `accountResetAt`: the wall-clock instant the provider said its account limit resets;
    /// `None` when the hold's length was a guessed default.
    pub fn account_reset_at(&self, provider: &str, now: f64) -> Option<f64> {
        self.is_spent(provider, now)
            .then(|| self.stated_reset_by_provider.get(provider).copied())
            .flatten()
    }

    fn upstream_hold(&self, model: &Model, now: f64) -> Option<&(f64, String)> {
        let key = upstream_key(&model.provider, model_upstream(&model.id)?);
        self.by_upstream
            .get(&key)
            .filter(|(expires_at, _)| now < *expires_at)
    }

    /// senpi `isSpent` at `now`: `model`'s account, or the gateway upstream serving it, is held (senpi#4577).
    pub fn is_model_spent(&self, model: &Model, now: f64) -> bool {
        self.is_spent(&model.provider, now) || self.upstream_hold(model, now).is_some()
    }

    /// senpi `spentError` at `now`: the raw error of the hold that rules `model` out.
    pub fn spent_error(&self, model: &Model, now: f64) -> Option<String> {
        self.account_error(&model.provider, now).or_else(|| {
            self.upstream_hold(model, now)
                .map(|(_, error)| error.clone())
        })
    }
}

/// A provider-name approximation, not resolved credential/account identity.
fn account_key(provider: &str) -> String {
    format!("account:{provider}")
}

fn upstream_key(provider: &str, upstream: &str) -> String {
    format!("upstream:{provider}:{upstream}")
}

fn entry_key(model: &Model) -> String {
    format!("exhausted:{}", format_selector(model, None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn model(provider: &str, id: &str) -> Model {
        let mut model = maho_ai::providers::all::get_builtin_models("openai").remove(0);
        model.provider = provider.into();
        model.id = id.into();
        model
    }

    fn failure(message: &str) -> SelectorFailure<'_> {
        SelectorFailure {
            retry_after_ms: None,
            error_message: Some(message),
        }
    }

    #[test]
    fn spends_the_whole_provider_on_an_account_limit_and_one_entry_on_a_model_limit() {
        let clock = Arc::new(AtomicU64::new(0));
        let now = clock.clone();
        let Ok(mut cooldowns) =
            SelectorCooldowns::new(move || now.load(Ordering::SeqCst) as f64, || 0.0)
        else {
            panic!("cooldowns")
        };
        let mut errors = HashMap::new();
        let mut upstream_errors = HashMap::new();
        let mut unusable = UnusableEntries::new(&mut cooldowns, &mut errors, &mut upstream_errors);
        let (a, b, other) = (model("p", "a"), model("p", "b"), model("q", "c"));
        unusable.note(&a, failure("You've hit your session limit"), &[]);
        assert!(unusable.is_unusable(&b));
        assert_eq!(
            unusable.account_error("p").as_deref(),
            Some("You've hit your session limit")
        );
        assert!(!unusable.is_unusable(&other));
        unusable.clear(&a);
        assert!(!unusable.is_unusable(&b));
        unusable.note(
            &other,
            failure("Premium models are not included: usage limit reached"),
            &[],
        );
        assert!(unusable.is_unusable(&other));
        assert!(!unusable.is_provider_spent("q"));
        unusable.note(&a, failure("429 rate limit exceeded"), &[]);
        assert!(!unusable.is_unusable(&a));
    }

    #[test]
    fn spent_accounts_snapshot_names_each_spent_account_until_its_cooldown_lifts() {
        let Ok(mut cooldowns) = SelectorCooldowns::new(|| 0.0, || 0.0) else {
            panic!("cooldowns")
        };
        let mut errors = HashMap::new();
        let mut upstream_errors = HashMap::new();
        let mut unusable = UnusableEntries::new(&mut cooldowns, &mut errors, &mut upstream_errors);
        let (a, other) = (model("p", "a"), model("q", "c"));
        unusable.note(&a, failure("You've hit your session limit"), &[]);
        unusable.note(
            &other,
            failure("Premium models are not included: usage limit reached"),
            &[],
        );
        let spent = unusable.spent_accounts();
        assert!(spent.is_spent("p", 0.0));
        assert_eq!(
            spent.account_error("p", 0.0).as_deref(),
            Some("You've hit your session limit")
        );
        assert!(!spent.is_spent("q", 0.0));
        assert!(!spent.is_spent("p", 1_800_000.0));
        assert_eq!(spent.account_error("p", 1_800_000.0), None);
        unusable.clear(&a);
        assert_eq!(unusable.spent_accounts(), SpentAccounts::default());
    }

    const UPSTREAM_BILLING: &str = "400 Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits.";
    const GATEWAY_BILLING: &str =
        "400 Your credit balance is too low. Please go to Plans & Billing to purchase credits.";

    /// senpi 4577-gateway-upstream-hold.test.ts "holds only the failing upstream on a multi-upstream gateway"
    /// (the hold half; the fork's chain walk does not consult these holds).
    #[test]
    fn a_vendor_named_failure_on_a_gateway_holds_only_that_upstream() {
        let Ok(mut cooldowns) = SelectorCooldowns::new(|| 0.0, || 0.0) else {
            panic!("cooldowns")
        };
        let (mut errors, mut upstream_errors) = (HashMap::new(), HashMap::new());
        let mut unusable = UnusableEntries::new(&mut cooldowns, &mut errors, &mut upstream_errors);
        let opus = model("gw", "anthropic/claude-opus-5-5");
        let sonnet = model("gw", "anthropic/claude-sonnet-5");
        let sol = model("gw", "gpt-6.1-sol");
        let gateway = [opus.clone(), sonnet.clone(), sol.clone()];
        assert_eq!(
            unusable.scope(&opus, Some(UPSTREAM_BILLING), &gateway),
            Some(UsageLimitScope::Model)
        );
        unusable.note(&opus, failure(UPSTREAM_BILLING), &gateway);
        assert!(!unusable.is_provider_spent("gw"));
        assert!(unusable.is_spent(&opus));
        assert!(unusable.is_spent(&sonnet));
        assert!(!unusable.is_spent(&sol));
        assert_eq!(
            unusable.spent_error(&sonnet).as_deref(),
            Some(UPSTREAM_BILLING)
        );
        let spent = unusable.spent_accounts();
        assert!(spent.is_model_spent(&sonnet, 0.0));
        assert!(!spent.is_model_spent(&sol, 0.0));
        assert_eq!(
            spent.spent_error(&opus, 0.0).as_deref(),
            Some(UPSTREAM_BILLING)
        );
        unusable.clear(&sol);
        assert!(!unusable.is_spent(&opus));
        assert_eq!(unusable.spent_accounts(), SpentAccounts::default());
    }

    /// senpi `noteServed` (senpi#3467, senpi#4577): a served response releases the entry, its account and the
    /// gateway upstream behind it, and no other provider's hold.
    #[test]
    fn a_served_response_releases_the_entry_account_and_upstream_holds() {
        let Ok(mut cooldowns) = SelectorCooldowns::new(|| 0.0, || 0.0) else {
            panic!("cooldowns")
        };
        let (mut errors, mut upstream_errors) = (HashMap::new(), HashMap::new());
        let mut unusable = UnusableEntries::new(&mut cooldowns, &mut errors, &mut upstream_errors);
        let (a, b, other) = (model("p", "a"), model("p", "b"), model("q", "c"));
        unusable.note(
            &a,
            failure("Premium models are not included: usage limit reached"),
            &[],
        );
        unusable.note(&a, failure("You've hit your session limit"), &[]);
        unusable.note(&other, failure("You've hit your session limit"), &[]);
        unusable.note_served(&a);
        assert!(!unusable.is_unusable(&a));
        assert!(!unusable.is_unusable(&b));
        assert_eq!(unusable.account_error("p"), None);
        assert!(unusable.is_unusable(&other));

        let opus = model("gw", "anthropic/claude-opus-5-5");
        let gateway = [opus.clone(), model("gw", "gpt-6.1-sol")];
        unusable.note(&opus, failure(UPSTREAM_BILLING), &gateway);
        assert!(unusable.is_spent(&opus));
        unusable.note_served(&opus);
        assert!(!unusable.is_spent(&opus));
        assert_eq!(unusable.spent_error(&opus), None);
    }

    /// senpi 4577: a failure naming no vendor holds the whole gateway account, as before.
    #[test]
    fn a_failure_naming_no_vendor_holds_the_whole_gateway() {
        let Ok(mut cooldowns) = SelectorCooldowns::new(|| 0.0, || 0.0) else {
            panic!("cooldowns")
        };
        let (mut errors, mut upstream_errors) = (HashMap::new(), HashMap::new());
        let mut unusable = UnusableEntries::new(&mut cooldowns, &mut errors, &mut upstream_errors);
        let opus = model("gw", "anthropic/claude-opus-5-5");
        let sol = model("gw", "gpt-6.1-sol");
        let gateway = [opus.clone(), sol.clone()];
        assert_eq!(
            unusable.scope(&opus, Some(GATEWAY_BILLING), &gateway),
            Some(UsageLimitScope::Account)
        );
        unusable.note(&opus, failure(GATEWAY_BILLING), &gateway);
        assert!(unusable.is_provider_spent("gw"));
        assert!(unusable.is_spent(&sol));
    }

    /// senpi 4577 (a02d1ef517) "keeps the account-wide hold for a vendor-named billing error when the provider's
    /// other models name no known vendor".
    #[test]
    fn an_unrecognized_sibling_model_does_not_prove_a_gateway() {
        let Ok(mut cooldowns) = SelectorCooldowns::new(|| 0.0, || 0.0) else {
            panic!("cooldowns")
        };
        let (mut errors, mut upstream_errors) = (HashMap::new(), HashMap::new());
        let mut unusable = UnusableEntries::new(&mut cooldowns, &mut errors, &mut upstream_errors);
        let opus = model("gw", "anthropic/claude-opus-5-5");
        let custom = model("gw", "custom-deployment");
        let models = [opus.clone(), custom.clone()];
        unusable.note(&opus, failure(UPSTREAM_BILLING), &models);
        assert!(unusable.is_provider_spent("gw"));
        assert!(unusable.is_spent(&custom));
    }
}
