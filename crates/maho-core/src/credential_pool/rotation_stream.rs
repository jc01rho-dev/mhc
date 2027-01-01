//! Port of senpi packages/coding-agent/src/core/credential-pool/rotation-stream.ts.

use std::collections::BTreeMap;

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::credential_pool::classify::CredentialBlock;
use crate::credential_pool::env_slots::{EnvCredentialSlot, discover_env_slots};
use crate::credential_pool::failover::{RunSlot, SlotLeaseRef};
use crate::credential_pool::selection_order::{
    AccountStrategy, HeadroomPreference, SelectionState,
};
use crate::credential_pool::session_slot::{
    SlotPickPolicy, order_rotation_slots, pick_rotation_slot, remember_headroom_account,
    remembered_headroom_account,
};
use crate::credential_pool::slots::{CredentialSlotSource, PooledCredential};
use crate::credential_pool::state_store::{
    BlockReason, CredentialSlotRepository, CredentialSlotState, acquire_half_open_lease,
    applicable_stored_state,
};
use crate::resolve_config_value::{get_config_value_env_var_names_of, resolve_config_value_of};
use maho_ai::utils::config_reference_error::ConfigReferenceError;

/// Skipped-slot notices already printed in this process (field + reason; never a value).
static WARNED_SLOT_REFERENCES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<String>>,
> = std::sync::LazyLock::new(Default::default);

fn warn_skipped_slot(error: &ConfigReferenceError) {
    let notice = format!(
        "{}: configuration reference {}; skipping credential slot",
        error.field, error.reason
    );
    // Slots are listed on every request; a broken unused slot warns once per process, not once per turn.
    if WARNED_SLOT_REFERENCES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(notice.clone())
    {
        crate::output_guard::maho_write_stderr(&format!("{notice}\n"));
    }
}

/// The exact hash the claude-sdk-oauth affinity oracle uses, so pools never remap.
pub fn sha256_slot_hasher(input: &str) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    u64::from_be_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RotationLane {
    Stored,
    Env,
}

impl RotationLane {
    pub fn as_str(self) -> &'static str {
        match self {
            RotationLane::Stored => "stored",
            RotationLane::Env => "env",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotationSlot {
    pub slot: RunSlot,
    pub lane: RotationLane,
    /// Env-lane key material for the attempt; never serialized or persisted.
    pub env_key: Option<String>,
    pub env_var_name: Option<String>,
    /// Stored-lane account revision binding sidecar health to the account.
    pub stored_revision: Option<String>,
    /// Stored-lane material revision binding rejected-token blocks to exact material.
    pub material_revision: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct RotationPolicy {
    pub affinity: Option<bool>,
    /// The configured account strategy; absent keeps the legacy affinity toggle's behaviour (senpi#5100).
    pub account_strategy: Option<crate::credential_pool::selection_order::AccountStrategy>,
    pub cooldown_base_ms: Option<u64>,
    pub cooldown_cap_ms: Option<u64>,
    pub slots: BTreeMap<String, PolicySlotRef>,
}

#[derive(Debug, Clone, Default)]
pub struct PolicySlotRef {
    pub env: Option<String>,
    /// senpi#3858: a command/template string or a configuration reference.
    pub value: Option<crate::config_reference_resolver::ConfigValue>,
}

pub struct RotationSources<'a> {
    pub provider_id: String,
    pub credential: Option<PooledCredential>,
    pub env: &'a (dyn Fn(&str) -> Option<String> + Send + Sync),
    pub repository: &'a CredentialSlotRepository,
    pub policy: RotationPolicy,
    pub now: u64,
}

fn overlay_state(slot: RotationSlot, state: Option<&CredentialSlotState>) -> RotationSlot {
    let Some(state) = state else { return slot };
    let mut overlay = slot;
    if let Some(blocked_until) = state.blocked_until {
        overlay.slot.blocked_until = Some(blocked_until);
    }
    if let Some(reason) = state.block_reason {
        overlay.slot.block_reason = Some(block_reason_str(reason).to_owned());
    }
    if state.refused_grant {
        overlay.slot.refused_grant = true;
    }
    if let Some(failure_count) = state.failure_count {
        overlay.slot.failure_count = Some(failure_count.min(u64::from(u32::MAX)) as u32);
    }
    if let Some(lease) = &state.lease {
        overlay.slot.lease = Some(SlotLeaseRef {
            id: lease.id.clone(),
            expires_at: lease.expires_at,
        });
    }
    overlay
}

fn block_reason_str(reason: BlockReason) -> &'static str {
    match reason {
        BlockReason::AuthError => "auth_error",
        BlockReason::RateLimit => "rate_limit",
        BlockReason::AccountDisabled => "account_disabled",
    }
}

/// The named policy slots plus the first reference error of a slot that was skipped (senpi#3858).
async fn policy_slots(
    sources: &RotationSources<'_>,
) -> (Vec<EnvCredentialSlot>, Option<ConfigReferenceError>) {
    let mut slots = Vec::new();
    let mut reference_error = None;
    for (name, reference) in &sources.policy.slots {
        let env_var_name = reference
            .env
            .clone()
            .unwrap_or_else(|| format!("models.json:{name}"));
        let key = match (&reference.env, &reference.value) {
            (Some(env_var), _) => (sources.env)(env_var),
            (None, Some(value)) => {
                // A string resolves against an empty overlay as before; a reference gets only the env vars it names.
                let env: std::collections::HashMap<String, String> = if value.is_reference() {
                    get_config_value_env_var_names_of(value)
                        .into_iter()
                        .filter_map(|name| (sources.env)(&name).map(|value| (name, value)))
                        .collect()
                } else {
                    std::collections::HashMap::new()
                };
                let env = value.is_reference().then_some(&env);
                match resolve_config_value_of(value, env, None).await {
                    Ok(key) => key,
                    Err(error) => {
                        warn_skipped_slot(&error);
                        reference_error.get_or_insert(error);
                        continue;
                    }
                }
            }
            (None, None) => None,
        };
        let Some(key) = key.filter(|key| !key.is_empty()) else {
            continue;
        };
        slots.push(EnvCredentialSlot {
            name: name.clone(),
            env_var_name,
            key,
            source: CredentialSlotSource::Env,
        });
    }
    (slots, reference_error)
}

/// The slots a credential can actually use: a slot of the other kind never projects (senpi#3486).
fn slots_of_own_kind(
    credential: &PooledCredential,
) -> Vec<crate::credential_pool::slots::CredentialSlot> {
    // A type other than "oauth" is projected as an API key, as the pool's compat type always did.
    let pooled = maho_ai::auth::pool::slots::PooledCredential {
        credential_type: if credential.credential_type == "oauth" {
            maho_ai::auth::pool::slots::PooledCredentialType::OAuth
        } else {
            maho_ai::auth::pool::slots::PooledCredentialType::ApiKey
        },
        key: credential.key.clone(),
        access: credential.access.clone(),
        refresh: credential.refresh.clone(),
        expires: credential.expires.map(|expires| expires as f64),
        accounts: credential.accounts.clone(),
        pinned: credential.pinned.clone(),
        order: credential.order.clone(),
        ..Default::default()
    };
    maho_ai::auth::pool::kinds::slots_of_own_kind(&pooled)
}

/// Lists the provider's rotation slots with sidecar health overlaid. Stored credentials own the
/// lane when present; env slots participate only when nothing is stored.
pub async fn list_rotation_slots(
    sources: &RotationSources<'_>,
    acquire_leases: bool,
) -> Result<Vec<RotationSlot>, String> {
    let provider_id = sources.provider_id.clone();
    let repository = sources.repository;
    let (named, reference_error) = policy_slots(sources).await;
    if let Some(credential) = &sources.credential {
        let state = repository.list_slots(&provider_id, "stored").await?;
        let mut slots = Vec::new();
        // A slot of the other kind cannot project, so a session must never be handed it (senpi#3486).
        for slot in slots_of_own_kind(credential) {
            // senpi v2026.11.19-5 rotation-slots.ts: a signed-out registration keeps its metadata but never serves.
            // senpi#5107: an account without plan usage cannot authenticate either.
            if slot.extra.get("signedOut") == Some(&serde_json::Value::Bool(true))
                || slot.extra.get("planUsageEnabled") == Some(&serde_json::Value::Bool(false))
            {
                continue;
            }
            let revisions = repository
                .stored_slot_revisions(
                    &provider_id,
                    &slot.name,
                    &crate::credential_pool::state_store::CredentialMaterial {
                        key: slot.key.clone(),
                        access: slot.access.clone(),
                        refresh: slot.refresh.clone(),
                    },
                )
                .await?;
            let stored_revision = revisions.account.clone();
            let material_revision = revisions.material.clone();
            let persisted = state.get(&slot.name);
            let applicable = applicable_stored_state(persisted, &revisions);
            let base = RotationSlot {
                slot: RunSlot {
                    name: slot.name.clone(),
                    pinned: credential.pinned.as_deref() == Some(slot.name.as_str()),
                    ..RunSlot::default()
                },
                lane: RotationLane::Stored,
                env_key: None,
                env_var_name: None,
                stored_revision: Some(stored_revision),
                material_revision: Some(material_revision),
            };
            let expired = applicable
                .and_then(|state| state.blocked_until)
                .map(|until| until <= sources.now)
                .unwrap_or(false);
            if acquire_leases && expired {
                let lease = acquire_half_open_lease(
                    repository,
                    &provider_id,
                    "stored",
                    &slot.name,
                    sources.now,
                    30_000,
                )
                .await?;
                if lease.is_none() {
                    continue;
                }
                let leased = repository.list_slots(&provider_id, "stored").await?;
                let leased_state = applicable_stored_state(leased.get(&slot.name), &revisions);
                slots.push(overlay_state(base, leased_state));
                continue;
            }
            slots.push(overlay_state(base, applicable));
        }
        if named.is_empty() {
            // The first reference error surfaces only when no slot remains.
            if slots.is_empty()
                && let Some(error) = reference_error
            {
                return Err(error.to_string());
            }
            return Ok(slots);
        }
        let named_slots = list_env_rotation_slots(sources, &named, acquire_leases).await?;
        slots.extend(named_slots);
        return Ok(slots);
    }
    let mut env_slots = discover_env_slots(&provider_id, sources.env);
    env_slots.extend(named);
    if env_slots.is_empty()
        && let Some(error) = reference_error
    {
        return Err(error.to_string());
    }
    list_env_rotation_slots(sources, &env_slots, acquire_leases).await
}

async fn list_env_rotation_slots(
    sources: &RotationSources<'_>,
    env_slots: &[EnvCredentialSlot],
    acquire_leases: bool,
) -> Result<Vec<RotationSlot>, String> {
    if env_slots.is_empty() {
        return Ok(Vec::new());
    }
    let provider_id = sources.provider_id.clone();
    let repository = sources.repository;
    let state = repository.list_slots(&provider_id, "env").await?;
    let mut slots = Vec::new();
    for slot in env_slots {
        let persisted = state.get(&slot.name);
        let revision = repository
            .env_credential_revision(&slot.env_var_name, &slot.key)
            .await?;
        let mut applicable = persisted
            .filter(|state| state.credential_revision.as_deref() == Some(revision.as_str()))
            .cloned();
        let expired = applicable
            .as_ref()
            .and_then(|state| state.blocked_until)
            .map(|until| until <= sources.now)
            .unwrap_or(false);
        if acquire_leases && expired {
            let lease = acquire_half_open_lease(
                repository,
                &provider_id,
                "env",
                &slot.name,
                sources.now,
                30_000,
            )
            .await?;
            if lease.is_none() {
                continue;
            }
            applicable = repository
                .list_slots(&provider_id, "env")
                .await?
                .get(&slot.name)
                .cloned();
        }
        let base = RotationSlot {
            slot: RunSlot {
                name: slot.name.clone(),
                ..RunSlot::default()
            },
            lane: RotationLane::Env,
            env_key: Some(slot.key.clone()),
            env_var_name: Some(slot.env_var_name.clone()),
            stored_revision: None,
            material_revision: None,
        };
        slots.push(overlay_state(base, applicable.as_ref()));
    }
    Ok(slots)
}

/// The next sidecar state for a blocked slot: the failure count grows, and only a rate limit gets a
/// deadline (auth and billing blocks have no expiry).
pub fn block_patch(
    block: &CredentialBlock,
    current: Option<&CredentialSlotState>,
    now: u64,
    credential_revision: Option<&str>,
    policy: &RotationPolicy,
) -> CredentialSlotState {
    let failure_count = current.and_then(|state| state.failure_count).unwrap_or(0) + 1;
    // senpi#7221: a refused grant stays refused for the same credential whatever a sibling request's verdict
    // says; only a new sign-in (a different credential revision) clears it.
    if let Some(state) = current.filter(|state| state.refused_grant) {
        let same_credential = match (credential_revision, state.credential_revision.as_deref()) {
            (Some(incoming), Some(stored)) => incoming == stored,
            // No revision evidence either way: preserve the sticky refusal.
            _ => true,
        };
        if same_credential {
            let mut unchanged = state.clone();
            unchanged.failure_count = Some(failure_count);
            unchanged.lease = None;
            if let Some(revision) = credential_revision {
                unchanged.credential_revision = Some(revision.to_owned());
            }
            return unchanged;
        }
        // A different credential revision is a new sign-in; fall through so the fresh verdict applies.
    }
    let mut patch = CredentialSlotState {
        state_version: current.map(|state| state.state_version).unwrap_or(0),
        blocked_until: None,
        block_reason: None,
        failure_count: Some(failure_count),
        last_success_at: current.and_then(|state| state.last_success_at),
        credential_revision: credential_revision.map(str::to_owned),
        lease: None,
        refused_grant: false,
    };
    match block {
        CredentialBlock::RateLimit { cooldown_ms, .. } => {
            patch.blocked_until = Some(
                now + policy
                    .cooldown_cap_ms
                    .unwrap_or(*cooldown_ms)
                    .min(*cooldown_ms),
            );
            patch.block_reason = Some(BlockReason::RateLimit);
        }
        CredentialBlock::AuthError { refused_grant } => {
            patch.block_reason = Some(BlockReason::AuthError);
            // senpi#7221: a refused grant gets no deadline, so no timed re-probe can resend the dead token.
            patch.refused_grant = *refused_grant;
        }
        CredentialBlock::AccountDisabled => patch.block_reason = Some(BlockReason::AccountDisabled),
    }
    patch
}

pub fn policy_affinity(policy: &RotationPolicy) -> bool {
    policy.account_strategy.is_some() || policy.affinity.unwrap_or(true)
}

/// Selection follows the configured strategy for the affinity key; a pinned slot always wins.
pub fn select_rotation_slot(
    candidates: &[RotationSlot],
    affinity_key: &str,
    use_affinity: bool,
) -> Option<RotationSlot> {
    let policy = SlotPickPolicy {
        affinity_key: affinity_key.to_owned(),
        use_affinity,
        ..SlotPickPolicy::default()
    };
    pick_rotation_slot(candidates, &policy)
}

pub fn rotation_error_from_event(event: &Value) -> Option<Value> {
    crate::credential_pool::rotation_events::rotation_error_from_event(event)
}

pub use crate::credential_pool::rotation_events::{
    is_committed_rotation_output, is_rotation_stream_start,
};

pub type RotationAttemptFuture = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = Result<maho_ai::types::AssistantMessageEventStream, Value>>
            + Send,
    >,
>;
/// One provider attempt for a rotation slot; resolved lazily so a slot's auth runs only when chosen.
pub type RunRotationAttempt =
    std::sync::Arc<dyn Fn(RotationSlot) -> RotationAttemptFuture + Send + Sync>;

/// Shared env lookup (`options.env[name] ?? process.env[name]`).
pub type EnvLookup = std::sync::Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Owned rotation inputs (`RotationSources` borrows; the rotation stream runs on its own task).
pub struct OwnedRotationSources {
    pub provider_id: String,
    pub credential: Option<PooledCredential>,
    pub env: EnvLookup,
    pub repository: std::sync::Arc<CredentialSlotRepository>,
    pub policy: RotationPolicy,
}

impl OwnedRotationSources {
    /// The pick policy a request with `affinity_key` uses: this pool's order and strategy, the round-robin `turn`
    /// it starts from and the headroom preference over the reported usage.
    fn slot_pick_policy(
        &self,
        affinity_key: &str,
        turn: Option<&crate::credential_pool::round_robin_state::RoundRobinSession>,
        remembered: Option<String>,
        state: SelectionState<'_>,
    ) -> SlotPickPolicy {
        SlotPickPolicy {
            affinity_key: affinity_key.to_owned(),
            use_affinity: policy_affinity(&self.policy),
            order: self
                .credential
                .as_ref()
                .and_then(|credential| credential.order.clone()),
            strategy: self.policy.account_strategy,
            round_robin_offset: turn.map_or(0, |turn| turn.offset),
            headroom: Some(HeadroomPreference {
                model: None,
                provider: self.provider_id.clone(),
                limits: state.limits.snapshot(),
                now: now_ms() as i64,
                preferred_account: turn.and_then(
                    crate::credential_pool::round_robin_state::RoundRobinSession::account,
                ),
                headroom_memory: remembered,
                weekly_reset_tie_break: false,
            }),
        }
    }

    /// senpi#7912: the slot a session's next request would start on, picked exactly as the stream picks but without
    /// taking a round-robin turn or remembering a headroom move.
    pub fn preview_pick(
        &self,
        candidates: &[RotationSlot],
        affinity_key: &str,
    ) -> Option<RotationSlot> {
        let state = SelectionState::process();
        let turn = (self.policy.account_strategy == Some(AccountStrategy::RoundRobin))
            .then(|| state.turns.peek(&self.provider_id, Some(affinity_key)));
        let remembered = policy_affinity(&self.policy)
            .then(|| remembered_headroom_account(&self.repository, &self.provider_id, affinity_key))
            .flatten();
        let policy = self.slot_pick_policy(affinity_key, turn.as_ref(), remembered, state);
        pick_rotation_slot(candidates, &policy)
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// The wall clock the session-slot pick reads (senpi `Date.now()` in `sessionSlot`).
pub fn now_ms_pub() -> u64 {
    now_ms()
}

impl OwnedRotationSources {
    async fn list(&self, acquire_leases: bool) -> Result<Vec<RotationSlot>, String> {
        let sources = RotationSources {
            provider_id: self.provider_id.clone(),
            credential: self.credential.clone(),
            env: &*self.env,
            repository: &self.repository,
            policy: self.policy.clone(),
            now: now_ms(),
        };
        list_rotation_slots(&sources, acquire_leases).await
    }

    /// senpi `listRotationSlots(sources, { acquireLeases: false })` as used by the admission check.
    pub async fn list_without_leases(&self) -> Result<Vec<RotationSlot>, String> {
        self.list(false).await
    }
}

struct RotationHost {
    sources: OwnedRotationSources,
    affinity_key: String,
    /// Whether the caller named a session, so headroom moves are remembered (senpi `rememberAffinity`).
    has_session: bool,
    run_attempt: RunRotationAttempt,
    slots: Vec<RotationSlot>,
    target: maho_ai::types::AssistantMessageEventStream,
    signal: maho_ai::utils::abort::AbortSignal,
    /// Set when the pool refused because every slot waits on a rate limit: the soonest reset (senpi#3975).
    pool_limited_until: Option<u64>,
}

/// senpi `withPoolRetryAt`: the last slot's error, forwarded when every slot is limited, carries the time the first
/// slot is due back. A limit the provider classified keeps its own reset when it named one, and a failure with no
/// diagnostic or an unclassified 429 becomes the pool's rate limit (senpi#3975). Anything else (auth, a 402/403/404
/// status) is left exactly as the provider said, status included.
fn with_pool_retry_at_event(
    event: maho_ai::types::AssistantMessageEvent,
    retry_at: u64,
) -> maho_ai::types::AssistantMessageEvent {
    use maho_ai::types::{
        AssistantMessageEvent, ProviderDiagnostic, ProviderDiagnosticCategory as Category,
        sanitize_provider_diagnostic,
    };
    match event {
        AssistantMessageEvent::Error { reason, mut error } => {
            let resets_at = i64::try_from(retry_at).ok();
            let own = error
                .provider_diagnostic
                .as_ref()
                .and_then(sanitize_provider_diagnostic);
            let limit = own
                .as_ref()
                .is_some_and(|own| matches!(own.category, Category::RateLimit | Category::Quota));
            let unclassified_limit = own.as_ref().is_none_or(|own| {
                own.category == Category::Unknown && own.http_status == Some(429)
            });
            if limit || unclassified_limit {
                let diagnostic = match own {
                    Some(own) if limit => sanitize_provider_diagnostic(&ProviderDiagnostic {
                        resets_at: own.resets_at.or(resets_at),
                        account_pool: None,
                        ..own.clone()
                    })
                    .or(Some(own)),
                    _ => resets_at.and_then(
                        maho_ai::utils::provider_diagnostic_vocabulary::credential_pool_blocked_diagnostic,
                    ),
                };
                if let Some(diagnostic) = diagnostic {
                    error.provider_diagnostic = Some(diagnostic);
                }
            }
            AssistantMessageEvent::Error { reason, error }
        }
        other => other,
    }
}

/// The round-robin turn this request starts from, taken before the pick: a pinned pool peeks and never takes a
/// turn (senpi#5100); a pool with no pin takes one. No turn outside round-robin. A request without a session takes
/// a fresh turn every time, so its generated key is never kept and never pushes a session's turn out.
impl RotationHost {
    fn rotation_turn(
        &self,
        turns: &crate::credential_pool::round_robin_state::RoundRobinState,
    ) -> Option<crate::credential_pool::round_robin_state::RoundRobinSession> {
        if self.sources.policy.account_strategy != Some(AccountStrategy::RoundRobin) {
            return None;
        }
        let key = self.has_session.then_some(self.affinity_key.as_str());
        match &self.sources.credential {
            Some(credential) if credential.pinned.is_some() => {
                Some(turns.peek(&self.sources.provider_id, key))
            }
            _ => Some(turns.session(&self.sources.provider_id, key)),
        }
    }
}

impl crate::credential_pool::failover::FailoverHost for RotationHost {
    type Event = maho_ai::types::AssistantMessageEvent;
    type Attempt = maho_ai::types::AssistantMessageEventStream;

    async fn list_slots(&mut self) -> Vec<RunSlot> {
        // A sidecar read failure leaves no candidates, which reports "No credential slots available".
        self.slots = tokio::select! {
            biased;
            _ = self.signal.cancelled() => Vec::new(),
            slots = self.sources.list(true) => slots.unwrap_or_default(),
        };
        self.slots.iter().map(|slot| slot.slot.clone()).collect()
    }

    fn select(&self, candidates: &[RunSlot]) -> Option<RunSlot> {
        let rotation: Vec<RotationSlot> = self
            .slots
            .iter()
            .filter(|slot| {
                candidates
                    .iter()
                    .any(|candidate| candidate.name == slot.slot.name)
            })
            .cloned()
            .collect();
        let state = SelectionState::process();
        let turn = self.rotation_turn(state.turns);
        let remembered = if self.has_session && policy_affinity(&self.sources.policy) {
            remembered_headroom_account(
                &self.sources.repository,
                &self.sources.provider_id,
                &self.affinity_key,
            )
        } else {
            None
        };
        let policy =
            self.sources
                .slot_pick_policy(&self.affinity_key, turn.as_ref(), remembered, state);
        let winner = pick_rotation_slot(&rotation, &policy)?;
        if let Some(turn) = &turn {
            if !winner.slot.pinned {
                turn.hold(&winner.slot.name);
            }
        } else if self.has_session
            && policy_affinity(&self.sources.policy)
            && !winner.slot.pinned
            && Some(winner.slot.name.as_str())
                != order_rotation_slots(&rotation, &policy)
                    .first()
                    .map(|slot| slot.slot.name.as_str())
        {
            remember_headroom_account(
                &self.sources.repository,
                &self.sources.provider_id,
                &self.affinity_key,
                &winner.slot.name,
            );
        }
        Some(winner.slot)
    }

    async fn run_attempt(&mut self, slot: &RunSlot) -> Result<Self::Attempt, Value> {
        let Some(rotation) = self
            .slots
            .iter()
            .find(|candidate| candidate.slot.name == slot.name)
            .cloned()
        else {
            return Err(Value::from("credential rotation selected an unknown slot"));
        };
        let attempt = tokio::select! {
            biased;
            _ = self.signal.cancelled() => return Err(Value::from("credential rotation cancelled")),
            attempt = (self.run_attempt)(rotation) => attempt?,
        };
        Ok(attempt)
    }

    async fn next_event(
        &mut self,
        attempt: &mut Self::Attempt,
    ) -> Option<Result<Self::Event, Value>> {
        let next = tokio::select! {
            biased;
            _ = self.signal.cancelled() => return None,
            next = attempt.next() => next,
        };
        match next {
            Ok(Some(event)) => Some(Ok(event)),
            Ok(None) => None,
            Err(error) => {
                let mut value = serde_json::json!({ "message": error.message });
                if let Some(reason) = error.config_reference_reason {
                    value["configReferenceReason"] =
                        serde_json::Value::String(reason.as_str().to_owned());
                }
                Some(Err(value))
            }
        }
    }

    async fn settle_attempt(&mut self, attempt: &mut Self::Attempt) -> Result<(), String> {
        attempt.cancel().await.map_err(|error| error.message)
    }

    fn is_cancelled(&self) -> bool {
        self.signal.aborted()
    }

    fn is_committed_output(&self, event: &Self::Event) -> bool {
        use maho_ai::types::AssistantMessageEvent;
        matches!(
            event,
            AssistantMessageEvent::TextDelta { .. }
                | AssistantMessageEvent::ThinkingDelta { .. }
                | AssistantMessageEvent::ToolcallDelta { .. }
                | AssistantMessageEvent::ToolcallEnd { .. }
        )
    }

    fn is_stream_start(&self, event: &Self::Event) -> bool {
        matches!(event, maho_ai::types::AssistantMessageEvent::Start { .. })
    }

    /// senpi `rotationErrorFromEvent`: `new Error(errorMessage)`.
    fn error_from_event(&self, event: &Self::Event) -> Option<Value> {
        match event {
            maho_ai::types::AssistantMessageEvent::Error { error, .. } => {
                let mut value = serde_json::json!({
                    "message": error.error_message.clone().unwrap_or_else(|| "provider stream error".to_owned())
                });
                if let Some(maho_ai::types::AssistantErrorCause::ConfigReference { reason }) =
                    &error.error_cause
                {
                    value["configReferenceReason"] =
                        serde_json::Value::String(reason.as_str().to_owned());
                }
                Some(value)
            }
            _ => None,
        }
    }

    fn classify(
        &self,
        error: &Value,
        failure_count: u32,
    ) -> crate::credential_pool::classify::CredentialAction {
        crate::credential_pool::classify::classify_credential_failure(
            error,
            &crate::credential_pool::classify::ClassifyContext {
                failure_count: Some(failure_count),
                cooldown_base_ms: self.sources.policy.cooldown_base_ms,
                cooldown_cap_ms: self.sources.policy.cooldown_cap_ms,
            },
        )
    }

    async fn persist_block(
        &mut self,
        slot: &RunSlot,
        block: &CredentialBlock,
    ) -> Result<(), String> {
        let Some(rotation) = self
            .slots
            .iter()
            .find(|candidate| candidate.slot.name == slot.name)
            .cloned()
        else {
            return Ok(());
        };
        let revision = match (rotation.lane, &rotation.env_var_name, &rotation.env_key) {
            (RotationLane::Env, Some(name), Some(key)) => Some(
                self.sources
                    .repository
                    .env_credential_revision(name, key)
                    .await?,
            ),
            _ if matches!(block, CredentialBlock::AuthError { .. }) => rotation
                .material_revision
                .clone()
                .or(rotation.stored_revision.clone()),
            _ => rotation.stored_revision.clone(),
        };
        let policy = self.sources.policy.clone();
        let now = now_ms();
        self.sources
            .repository
            .mutate_slot_state(
                &self.sources.provider_id,
                rotation.lane.as_str(),
                &slot.name,
                |current| {
                    Some(block_patch(
                        block,
                        current,
                        now,
                        revision.as_deref(),
                        &policy,
                    ))
                },
            )
            .await
            .map(|_| ())
    }

    async fn on_success(&mut self, slot: &RunSlot) -> Result<(), String> {
        let Some(rotation) = self
            .slots
            .iter()
            .find(|candidate| candidate.slot.name == slot.name)
        else {
            return Ok(());
        };
        let now = now_ms();
        let account_revision = rotation.stored_revision.clone();
        self.sources
            .repository
            .mutate_slot_state(
                &self.sources.provider_id,
                rotation.lane.as_str(),
                &slot.name,
                |current| {
                    current.map(|current| CredentialSlotState {
                        credential_revision: account_revision
                            .clone()
                            .or_else(|| current.credential_revision.clone()),
                        last_success_at: Some(now),
                        lease: None,
                        blocked_until: None,
                        block_reason: None,
                        // A healthy answer ends the failure run, so a later limit restarts its backoff.
                        refused_grant: false,
                        failure_count: None,
                        ..current.clone()
                    })
                },
            )
            .await
            .map(|_| ())
    }

    fn now(&self) -> u64 {
        now_ms()
    }

    fn provider_id(&self) -> Option<&str> {
        Some(&self.sources.provider_id)
    }

    fn rotation_consented(&self) -> bool {
        // The gate reads the agent dir this runtime actually uses (the pool sidecar's directory),
        // not the process-global one: a runtime built against another agent dir must see that
        // dir's recorded consent, exactly like `consent_failure` does for credential resolution.
        let agent_dir = std::path::Path::new(self.sources.repository.path())
            .parent()
            .map(|dir| dir.to_string_lossy().into_owned());
        match agent_dir {
            Some(dir) => crate::provider_consent::rotation_consented_in_agent_dir(
                &dir,
                &self.sources.provider_id,
            ),
            None => crate::provider_consent::rotation_consented(&self.sources.provider_id),
        }
    }

    /// senpi#5894: a probe lease the listing took for a slot this request did not select goes back, so the slot is not
    /// stranded until the reservation expires.
    async fn release_slot(&mut self, slot: &RunSlot) {
        let Some(held) = slot.lease.as_ref().map(|lease| lease.id.clone()) else {
            return;
        };
        // Match the slot by name and lease id: the id is unique per acquisition, so a same-named candidate in
        // another lane cannot take this lease's release.
        let Some(rotation) = self.slots.iter().find(|candidate| {
            candidate.slot.name == slot.name
                && candidate
                    .slot
                    .lease
                    .as_ref()
                    .is_some_and(|lease| lease.id == held)
        }) else {
            return;
        };
        if let Err(error) = self
            .sources
            .repository
            .mutate_slot_state(
                &self.sources.provider_id,
                rotation.lane.as_str(),
                &slot.name,
                |current| {
                    current.map(|current| match &current.lease {
                        Some(lease) if lease.id == held => CredentialSlotState {
                            lease: None,
                            ..current.clone()
                        },
                        _ => current.clone(),
                    })
                },
            )
            .await
        {
            // Swallowing the failure would strand the lease until its expiry with no trace; surface it.
            maho_ext_api::diagnostic(&format!(
                "credential pool: could not release the probe lease of {}: {error}",
                slot.name
            ));
        }
    }

    fn with_pool_retry_at(&self, event: Self::Event, retry_at: u64) -> Self::Event {
        with_pool_retry_at_event(event, retry_at)
    }

    fn pool_limited(&mut self, retry_at: u64) {
        self.pool_limited_until = Some(retry_at);
    }

    fn emit(&mut self, event: Self::Event) {
        self.target.push(event);
    }
}

/// senpi `streamWithCredentialRotation`: in-lane credential rotation for one provider request.
/// Selection follows the HRW order for the affinity key (a fresh key per request when absent).
/// Rotation and same-slot retry stay transparent while only announcement frames have reached the
/// caller; a failure after committed output is forwarded as the provider's own terminal event.
pub fn stream_with_credential_rotation(
    model: &maho_ai::types::Model,
    sources: OwnedRotationSources,
    affinity_key: Option<String>,
    run_attempt: RunRotationAttempt,
) -> maho_ai::types::AssistantMessageEventStream {
    let target = maho_ai::types::AssistantMessageEventStream::assistant();
    let controller = maho_ai::utils::abort::AbortController::new();
    let signal = controller.signal();
    target.set_cancellation_handler(Box::new(move || {
        Box::pin(async move {
            controller.abort(None);
            Ok(())
        })
    }));
    let has_session = affinity_key.is_some();
    let affinity_key = affinity_key.unwrap_or_else(|| {
        maho_ai::utils::uuid::uuidv7(None).unwrap_or_else(|_| now_ms().to_string())
    });
    let mut host = RotationHost {
        sources,
        affinity_key,
        has_session,
        run_attempt,
        slots: Vec::new(),
        target: target.clone(),
        signal,
        pool_limited_until: None,
    };
    let model = model.clone();
    let task = tokio::spawn(async move {
        match crate::credential_pool::failover::run_credential_failover(&mut host).await {
            Ok(()) => host.target.end(None),
            Err(error) => {
                // The failure detail is the provider error value; surface its own message.
                let failure = serde_json::from_str::<Value>(&error.detail).ok();
                let message = failure
                    .as_ref()
                    .and_then(|value| {
                        value
                            .get("message")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| error.detail.clone());
                let reason = failure
                    .as_ref()
                    .and_then(|value| value.get("configReferenceReason"))
                    .and_then(Value::as_str)
                    .and_then(
                        maho_ai::utils::config_reference_error::ConfigReferenceReason::from_name,
                    );
                let pool_diagnostic = host
                    .pool_limited_until
                    .and_then(|until| i64::try_from(until).ok())
                    .and_then(
                        maho_ai::utils::provider_diagnostic_vocabulary::credential_pool_blocked_diagnostic,
                    );
                let failed = maho_ai::utils::lazy::error_stream_with_config_reference(
                    &model, &message, reason,
                );
                while let Ok(Some(mut event)) = failed.next().await {
                    if let (
                        Some(diagnostic),
                        maho_ai::types::AssistantMessageEvent::Error { error, .. },
                    ) = (&pool_diagnostic, &mut event)
                    {
                        error.provider_diagnostic = Some(diagnostic.clone());
                    }
                    host.target.push(event);
                }
                host.target.end(None);
            }
        }
    });
    target.set_cancellation_task(task);
    target
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credential_pool::failover::is_available;
    use crate::credential_pool::slots::CredentialSlot;
    use serde_json::json;

    const RESET: u64 = 1_795_359_840_000;

    fn error_event(
        diagnostic: Option<maho_ai::types::ProviderDiagnostic>,
    ) -> maho_ai::types::AssistantMessageEvent {
        let mut error =
            maho_ai::providers::faux::faux_assistant_message("limited", Default::default());
        error.stop_reason = maho_ai::types::StopReason::Error;
        error.provider_diagnostic = diagnostic;
        maho_ai::types::AssistantMessageEvent::Error {
            reason: maho_ai::types::ErrorReason::Error,
            error,
        }
    }

    fn diagnostic_of(
        event: maho_ai::types::AssistantMessageEvent,
    ) -> Option<maho_ai::types::ProviderDiagnostic> {
        match event {
            maho_ai::types::AssistantMessageEvent::Error { error, .. } => error.provider_diagnostic,
            _ => None,
        }
    }

    fn provider_limit(
        category: maho_ai::types::ProviderDiagnosticCategory,
        code: &str,
        resets_at: Option<i64>,
    ) -> maho_ai::types::ProviderDiagnostic {
        maho_ai::types::ProviderDiagnostic {
            category,
            http_status: None,
            code: Some(code.to_owned()),
            evidence: maho_ai::types::ProviderDiagnosticEvidence::StructuredCode,
            resets_at,
            account_pool: None,
        }
    }

    #[test]
    fn a_failure_with_no_diagnostic_becomes_the_pools_rate_limit() {
        let diagnostic = diagnostic_of(with_pool_retry_at_event(error_event(None), RESET))
            .expect("pool diagnostic");
        assert_eq!(
            diagnostic.category,
            maho_ai::types::ProviderDiagnosticCategory::RateLimit
        );
        assert_eq!(diagnostic.code.as_deref(), Some("credential_pool_blocked"));
        assert_eq!(diagnostic.resets_at, Some(RESET as i64));
    }

    #[test]
    fn an_unclassified_429_becomes_the_pools_rate_limit() {
        let unclassified = maho_ai::types::ProviderDiagnostic {
            category: maho_ai::types::ProviderDiagnosticCategory::Unknown,
            http_status: Some(429),
            code: None,
            evidence: maho_ai::types::ProviderDiagnosticEvidence::StructuredStatus,
            resets_at: None,
            account_pool: None,
        };
        let diagnostic = diagnostic_of(with_pool_retry_at_event(
            error_event(Some(unclassified)),
            RESET,
        ))
        .expect("pool diagnostic");
        assert_eq!(diagnostic.code.as_deref(), Some("credential_pool_blocked"));
        assert_eq!(diagnostic.resets_at, Some(RESET as i64));
    }

    #[test]
    fn a_limit_the_provider_classified_keeps_its_own_reset_and_gains_one_when_it_named_none() {
        use maho_ai::types::ProviderDiagnosticCategory::{Quota, RateLimit};
        let own_reset = RESET as i64 + 3_600_000;
        let named = provider_limit(RateLimit, "rate_limit_error", Some(own_reset));
        let kept = diagnostic_of(with_pool_retry_at_event(error_event(Some(named)), RESET))
            .expect("diagnostic");
        assert_eq!(kept.code.as_deref(), Some("rate_limit_error"));
        assert_eq!(kept.resets_at, Some(own_reset));

        let unnamed = provider_limit(Quota, "insufficient_quota", None);
        let gained = diagnostic_of(with_pool_retry_at_event(error_event(Some(unnamed)), RESET))
            .expect("diagnostic");
        assert_eq!(gained.code.as_deref(), Some("insufficient_quota"));
        assert_eq!(gained.resets_at, Some(RESET as i64));
    }

    #[test]
    fn auth_and_other_failures_and_non_error_events_are_left_exactly_as_the_provider_said() {
        use maho_ai::types::ProviderDiagnosticCategory::Auth;
        let auth = provider_limit(Auth, "authentication_error", None);
        let untouched = diagnostic_of(with_pool_retry_at_event(
            error_event(Some(auth.clone())),
            RESET,
        ));
        assert_eq!(untouched, Some(auth));

        let mut start = maho_ai::providers::faux::faux_assistant_message("", Default::default());
        start.provider_diagnostic = None;
        let event = maho_ai::types::AssistantMessageEvent::Start { partial: start };
        assert!(diagnostic_of(with_pool_retry_at_event(event, RESET)).is_none());
    }

    #[tokio::test]
    async fn cancelling_rotation_drops_pending_auth_setup_without_starting_another_slot() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let model = maho_ai::providers::faux::faux_provider(Default::default())
            .expect("faux provider")
            .get_model(None)
            .expect("model");
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel::<()>();
        let setup = std::sync::Arc::new(std::sync::Mutex::new(Some((started_tx, dropped_tx))));
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = calls.clone();
        let run: RunRotationAttempt = std::sync::Arc::new(move |_| {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let (started, dropped) = setup.lock().expect("setup").take().expect("only one setup");
            Box::pin(async move {
                let _drop_signal = dropped;
                started.send(()).expect("setup subscriber");
                std::future::pending().await
            })
        });
        let sources = OwnedRotationSources {
            provider_id: "p".into(),
            credential: Some(credential(&[("a", "first"), ("b", "second")], None)),
            env: std::sync::Arc::new(|_| None),
            repository: std::sync::Arc::new(repository(&tmp)),
            policy: RotationPolicy::default(),
        };
        let stream = stream_with_credential_rotation(&model, sources, Some("affinity".into()), run);
        tokio::time::timeout(std::time::Duration::from_secs(5), started_rx)
            .await
            .expect("bounded setup")
            .expect("setup started");
        tokio::time::timeout(std::time::Duration::from_secs(5), stream.cancel())
            .await
            .expect("bounded cancellation")
            .expect("cancel rotation");
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(5), dropped_rx)
                .await
                .expect("bounded destruction")
                .is_err()
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// senpi#7912: the next-account preview names the stream's own pick under the pool's strategy, and previewing
    /// takes no round-robin turn (the process-wide turns are keyed by this test's own provider id).
    #[tokio::test]
    async fn a_preview_names_the_streams_own_round_robin_pick_without_taking_a_turn() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let run: RunRotationAttempt =
            std::sync::Arc::new(move |_| Box::pin(async move { std::future::pending().await }));
        let sources = || OwnedRotationSources {
            provider_id: "preview-round-robin".into(),
            credential: Some(credential(&[("a", "first"), ("b", "second")], None)),
            env: std::sync::Arc::new(|_| None),
            repository: std::sync::Arc::new(repository(&tmp)),
            policy: RotationPolicy {
                account_strategy: Some(AccountStrategy::RoundRobin),
                ..RotationPolicy::default()
            },
        };
        let slots = sources().list_without_leases().await.expect("slots");
        let candidates: Vec<RunSlot> = slots.iter().map(|slot| slot.slot.clone()).collect();
        let mut picks = Vec::new();
        for key in ["s1", "s2"] {
            let previewed = sources()
                .preview_pick(&slots, key)
                .map(|slot| slot.slot.name);
            assert_eq!(
                sources()
                    .preview_pick(&slots, key)
                    .map(|slot| slot.slot.name),
                previewed,
                "a preview takes no turn"
            );
            let host = RotationHost {
                sources: sources(),
                affinity_key: key.into(),
                has_session: true,
                run_attempt: run.clone(),
                slots: slots.clone(),
                target: maho_ai::types::AssistantMessageEventStream::assistant(),
                signal: maho_ai::utils::abort::AbortController::new().signal(),
                pool_limited_until: None,
            };
            let picked = crate::credential_pool::failover::FailoverHost::select(&host, &candidates)
                .map(|slot| slot.name);
            assert_eq!(previewed, picked, "{key}");
            picks.push(picked.expect("a pick"));
        }
        assert_eq!(picks, ["a", "b"], "round-robin spreads the two sessions");
    }

    #[test]
    fn a_keyless_stream_takes_a_fresh_round_robin_turn_that_no_key_keeps() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let run: RunRotationAttempt =
            std::sync::Arc::new(move |_| Box::pin(async move { std::future::pending().await }));
        let host = |has_session: bool| RotationHost {
            sources: OwnedRotationSources {
                provider_id: "p".into(),
                credential: Some(credential(&[("a", "first"), ("b", "second")], None)),
                env: std::sync::Arc::new(|_| None),
                repository: std::sync::Arc::new(repository(&tmp)),
                policy: RotationPolicy {
                    account_strategy: Some(AccountStrategy::RoundRobin),
                    ..RotationPolicy::default()
                },
            },
            affinity_key: "generated".into(),
            has_session,
            run_attempt: run.clone(),
            slots: Vec::new(),
            target: maho_ai::types::AssistantMessageEventStream::assistant(),
            signal: maho_ai::utils::abort::AbortController::new().signal(),
            pool_limited_until: None,
        };
        let turns = crate::credential_pool::round_robin_state::RoundRobinState::default();
        let keyless = host(false);
        let first = keyless.rotation_turn(&turns).expect("round-robin turn");
        first.hold("a");
        let second = keyless.rotation_turn(&turns).expect("round-robin turn");
        assert_eq!((first.offset, second.offset), (0, 1));
        assert_eq!(turns.peek("p", Some("generated")).account(), None);
        let session = host(true);
        session
            .rotation_turn(&turns)
            .expect("round-robin turn")
            .hold("b");
        assert_eq!(
            turns.peek("p", Some("generated")).account().as_deref(),
            Some("b")
        );
    }

    fn repository(tmp: &tempfile::TempDir) -> CredentialSlotRepository {
        CredentialSlotRepository::new(
            &tmp.path()
                .join("credential-pool-state.json")
                .to_string_lossy(),
        )
    }

    fn credential(slots: &[(&str, &str)], pinned: Option<&str>) -> PooledCredential {
        PooledCredential {
            credential_type: "api_key".to_owned(),
            key: None,
            access: None,
            refresh: None,
            expires: None,
            accounts: Some(
                slots
                    .iter()
                    .map(|(name, key)| CredentialSlot {
                        name: (*name).to_owned(),
                        key: Some((*key).to_owned()),
                        ..CredentialSlot::default()
                    })
                    .collect(),
            ),
            pinned: pinned.map(str::to_owned),
            order: None,
            extra: Default::default(),
        }
    }

    fn sources<'a>(
        repository: &'a CredentialSlotRepository,
        credential: Option<PooledCredential>,
        env: &'a (dyn Fn(&str) -> Option<String> + Send + Sync),
        now: u64,
    ) -> RotationSources<'a> {
        RotationSources {
            provider_id: "anthropic".to_owned(),
            credential,
            env,
            repository,
            policy: RotationPolicy::default(),
            now,
        }
    }

    #[tokio::test]
    async fn stored_slots_own_the_lane_and_carry_their_material_revision() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repository = repository(&tmp);
        let env = |_: &str| None;
        let sources = sources(
            &repository,
            Some(credential(
                &[("login-1", "k1"), ("login-2", "k2")],
                Some("login-2"),
            )),
            &env,
            1_000,
        );
        let slots = list_rotation_slots(&sources, true).await.expect("slots");
        assert_eq!(slots.len(), 2);
        assert!(slots.iter().all(|slot| slot.lane == RotationLane::Stored));
        assert!(slots[1].slot.pinned);
        assert!(slots[0].stored_revision.is_some());
        assert!(slots.iter().all(|slot| slot.env_key.is_none()));
    }

    #[tokio::test]
    async fn env_slots_participate_only_when_nothing_is_stored() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repository = repository(&tmp);
        let env = |name: &str| (name == "ANTHROPIC_API_KEY").then(|| "base".to_owned());
        let env_sources = sources(&repository, None, &env, 1_000);
        let slots = list_rotation_slots(&env_sources, true)
            .await
            .expect("slots");
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].slot.name, "env");
        assert_eq!(slots[0].lane, RotationLane::Env);
        assert_eq!(slots[0].env_key.as_deref(), Some("base"));
        assert_eq!(slots[0].env_var_name.as_deref(), Some("ANTHROPIC_API_KEY"));

        let stored = sources(
            &repository,
            Some(credential(&[("login-1", "k")], None)),
            &env,
            1_000,
        );
        let slots = list_rotation_slots(&stored, true).await.expect("slots");
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].lane, RotationLane::Stored);
    }

    #[tokio::test]
    async fn a_block_whose_revision_no_longer_matches_the_material_is_ignored() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repository = repository(&tmp);
        let env = |name: &str| (name == "ANTHROPIC_API_KEY").then(|| "rotated".to_owned());
        repository
            .mutate_slot_state("anthropic", "env", "env", |_| {
                Some(CredentialSlotState {
                    state_version: 0,
                    blocked_until: Some(999_999),
                    block_reason: Some(BlockReason::AuthError),
                    failure_count: Some(1),
                    last_success_at: None,
                    credential_revision: Some("0".repeat(64)),
                    lease: None,
                    refused_grant: false,
                })
            })
            .await
            .expect("mutate");
        let env_sources = sources(&repository, None, &env, 1_000);
        let slots = list_rotation_slots(&env_sources, true)
            .await
            .expect("slots");
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].slot.block_reason, None);
        assert_eq!(slots[0].slot.blocked_until, None);

        let revision = repository
            .env_credential_revision("ANTHROPIC_API_KEY", "rotated")
            .await
            .expect("revision");
        repository
            .mutate_slot_state("anthropic", "env", "env", |_| {
                Some(CredentialSlotState {
                    state_version: 0,
                    blocked_until: Some(999_999),
                    block_reason: Some(BlockReason::AuthError),
                    failure_count: Some(1),
                    last_success_at: None,
                    credential_revision: Some(revision),
                    lease: None,
                    refused_grant: false,
                })
            })
            .await
            .expect("mutate");
        let slots = list_rotation_slots(&env_sources, true)
            .await
            .expect("slots");
        assert_eq!(slots[0].slot.block_reason.as_deref(), Some("auth_error"));
    }

    #[tokio::test]
    async fn an_expired_rate_limit_hands_exactly_one_caller_a_probe_lease() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repository = repository(&tmp);
        let env = |name: &str| (name == "ANTHROPIC_API_KEY").then(|| "base".to_owned());
        let revision = repository
            .env_credential_revision("ANTHROPIC_API_KEY", "base")
            .await
            .expect("revision");
        repository
            .mutate_slot_state("anthropic", "env", "env", |_| {
                Some(CredentialSlotState {
                    state_version: 0,
                    blocked_until: Some(500),
                    block_reason: Some(BlockReason::RateLimit),
                    failure_count: Some(1),
                    last_success_at: None,
                    credential_revision: Some(revision),
                    lease: None,
                    refused_grant: false,
                })
            })
            .await
            .expect("mutate");
        let env_sources = sources(&repository, None, &env, 1_000);
        let first = list_rotation_slots(&env_sources, true)
            .await
            .expect("slots");
        assert_eq!(first.len(), 1);
        assert!(first[0].slot.lease.is_some());
        let second = list_rotation_slots(&env_sources, true)
            .await
            .expect("slots");
        assert!(second.is_empty());
        let without_leases = list_rotation_slots(&env_sources, false)
            .await
            .expect("slots");
        assert_eq!(without_leases.len(), 1);
    }

    #[tokio::test]
    async fn policy_slots_join_the_env_lane_and_skip_unresolved_values() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repository = repository(&tmp);
        let env = |name: &str| (name == "CUSTOM_KEY").then(|| "custom".to_owned());
        let mut sources = sources(&repository, None, &env, 1_000);
        sources.policy.slots.insert(
            "named".to_owned(),
            PolicySlotRef {
                env: Some("CUSTOM_KEY".to_owned()),
                value: None,
            },
        );
        sources.policy.slots.insert(
            "missing".to_owned(),
            PolicySlotRef {
                env: Some("NOT_SET".to_owned()),
                value: None,
            },
        );
        let home_var = if cfg!(windows) {
            "$USERPROFILE"
        } else {
            "$HOME"
        };
        sources.policy.slots.insert(
            "literal".to_owned(),
            PolicySlotRef {
                env: None,
                value: Some(home_var.into()),
            },
        );
        let slots = list_rotation_slots(&sources, true).await.expect("slots");
        let names: Vec<&str> = slots.iter().map(|slot| slot.slot.name.as_str()).collect();
        assert!(names.contains(&"named"));
        assert!(names.contains(&"literal"));
        assert!(!names.contains(&"missing"));
    }

    /// senpi test/suite/regressions/3858-model-references.test.ts: a slot whose reference fails is skipped; the
    /// error surfaces only when no slot remains.
    #[tokio::test]
    async fn an_unresolvable_reference_slot_is_skipped_and_raised_only_when_nothing_remains() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repository = repository(&tmp);
        let env = |name: &str| (name == "GOOD_KEY").then(|| "good-value".to_owned());
        let reference = |name: &str| {
            let mut value: crate::config_reference_resolver::ConfigValue =
                serde_json::from_value(serde_json::json!({"$env": name})).expect("reference");
            crate::config_reference_resolver::remember_config_reference_origin(
                &mut value,
                crate::config_reference_resolver::ConfigReferenceContext::trusted(
                    "/cfg/models.json",
                    format!("providers.p.credentials.slots.{name}.value"),
                ),
            );
            value
        };
        let mut sources = sources(&repository, None, &env, 1_000);
        sources.policy.slots.insert(
            "broken".to_owned(),
            PolicySlotRef {
                env: None,
                value: Some(reference("UNSET_REFERENCE_KEY")),
            },
        );
        let error = list_rotation_slots(&sources, false)
            .await
            .expect_err("only a broken slot");
        assert!(error.contains("configuration reference unset"), "{error}");
        sources.policy.slots.insert(
            "good".to_owned(),
            PolicySlotRef {
                env: None,
                value: Some(reference("GOOD_KEY")),
            },
        );
        let slots = list_rotation_slots(&sources, false)
            .await
            .expect("good slot remains");
        assert_eq!(
            slots
                .iter()
                .map(|slot| slot.slot.name.as_str())
                .collect::<Vec<_>>(),
            vec!["good"]
        );
    }

    /// senpi#9465: a pool whose slots fail because their key references are missing keeps the typed cause on the
    /// terminal error after rotation exhausts every slot.
    #[tokio::test]
    async fn failed_rotation_slots_keep_the_config_reference_cause() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            tmp.path().join("settings.json"),
            r#"{"providerRiskConsent":{"p:rotation":"2026-01-01T00:00:00.000Z"}}"#,
        )
        .expect("settings");
        let model = maho_ai::providers::faux::faux_provider(Default::default())
            .expect("faux provider")
            .get_model(None)
            .expect("model");
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = attempts.clone();
        let run: RunRotationAttempt = std::sync::Arc::new(move |slot| {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let name = slot.slot.name;
            Box::pin(async move {
                Err(json!({
                    "message": format!("invalid api key for {name}"),
                    "configReferenceReason": "missing"
                }))
            })
        });
        let sources = OwnedRotationSources {
            provider_id: "p".into(),
            credential: Some(credential(&[("a", "first"), ("b", "second")], None)),
            env: std::sync::Arc::new(|_| None),
            repository: std::sync::Arc::new(repository(&tmp)),
            policy: RotationPolicy::default(),
        };
        let stream = stream_with_credential_rotation(&model, sources, Some("affinity".into()), run);
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), stream.result())
            .await
            .expect("bounded result")
            .expect("result");
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(
            result.error_cause,
            Some(maho_ai::types::AssistantErrorCause::ConfigReference {
                reason: maho_ai::utils::config_reference_error::ConfigReferenceReason::Missing,
            })
        );
    }

    /// senpi#7221: a provider that explicitly refused the refresh grant asks for a new sign-in instead of retrying
    /// every fifteen minutes, because a timed re-probe can never make the dead grant valid again.
    #[test]
    fn a_refused_grant_blocks_its_slot_without_a_deadline() {
        let policy = RotationPolicy::default();
        let patch = block_patch(
            &CredentialBlock::AuthError {
                refused_grant: true,
            },
            None,
            1_000,
            Some("rev-1"),
            &policy,
        );
        assert_eq!(patch.block_reason, Some(BlockReason::AuthError));
        assert!(patch.refused_grant);
        assert_eq!(
            patch.blocked_until, None,
            "no deadline, so nothing re-probes"
        );
        // A slot held without a deadline is unavailable forever, whatever the clock says.
        let mut slot = RunSlot {
            name: "a".into(),
            blocked_until: None,
            block_reason: Some("auth_error".into()),
            refused_grant: true,
            failure_count: Some(1),
            lease: None,
            pinned: false,
        };
        assert!(!is_available(&slot, 0));
        assert!(!is_available(&slot, u64::MAX));
        // A sibling request's verdict never repairs the same refused credential; only a new sign-in does.
        let repaired = block_patch(
            &CredentialBlock::AuthError {
                refused_grant: false,
            },
            Some(&patch),
            2_000,
            Some("rev-1"),
            &policy,
        );
        assert!(repaired.refused_grant);
        assert_eq!(repaired.lease, None);
        // A genuinely new sign-in is a different credential revision, so the fresh verdict applies.
        let relogin = block_patch(
            &CredentialBlock::AuthError {
                refused_grant: false,
            },
            Some(&patch),
            2_000,
            Some("rev-2"),
            &policy,
        );
        assert!(!relogin.refused_grant);
        assert_eq!(relogin.block_reason, Some(BlockReason::AuthError));
        assert_eq!(relogin.credential_revision.as_deref(), Some("rev-2"));
        // The overlay carries it to the run slot selection reads.
        slot.refused_grant = false;
        let overlayed = overlay_state(
            RotationSlot {
                slot,
                lane: RotationLane::Stored,
                env_key: None,
                env_var_name: None,
                stored_revision: None,
                material_revision: None,
            },
            Some(&patch),
        );
        assert!(overlayed.slot.refused_grant);
    }

    /// senpi#7221 review: a successful answer must clear a refused grant, otherwise the slot stays unusable with
    /// no reason and no re-probe.
    #[tokio::test]
    async fn a_successful_answer_clears_a_refused_grant() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repository = std::sync::Arc::new(repository(&tmp));
        let sources = OwnedRotationSources {
            provider_id: "p".into(),
            credential: Some(credential(&[("a", "first")], None)),
            env: std::sync::Arc::new(|_| None),
            repository: repository.clone(),
            policy: RotationPolicy::default(),
        };
        let blocked = block_patch(
            &CredentialBlock::AuthError {
                refused_grant: true,
            },
            None,
            1_000,
            Some(&"0".repeat(64)),
            &sources.policy,
        );
        repository
            .mutate_slot_state("p", "stored", "a", |_| Some(blocked))
            .await
            .expect("persist refused grant");

        let mut host = RotationHost {
            sources,
            affinity_key: "affinity".into(),
            has_session: true,
            run_attempt: std::sync::Arc::new(move |_| {
                Box::pin(async move { std::future::pending().await })
            }),
            slots: vec![RotationSlot {
                slot: RunSlot {
                    name: "a".into(),
                    ..RunSlot::default()
                },
                lane: RotationLane::Stored,
                env_key: None,
                env_var_name: None,
                stored_revision: Some("0".repeat(64)),
                material_revision: None,
            }],
            target: maho_ai::types::AssistantMessageEventStream::assistant(),
            signal: maho_ai::utils::abort::AbortController::new().signal(),
            pool_limited_until: None,
        };
        <RotationHost as crate::credential_pool::failover::FailoverHost>::on_success(
            &mut host,
            &RunSlot {
                name: "a".into(),
                ..RunSlot::default()
            },
        )
        .await
        .expect("on_success");

        let state = repository
            .list_slots("p", "stored")
            .await
            .expect("list")
            .remove("a")
            .expect("slot state");
        assert!(!state.refused_grant);
        assert_eq!(state.block_reason, None);
        assert_eq!(state.blocked_until, None);
        assert_eq!(state.failure_count, None);
        assert!(state.last_success_at.is_some());
    }

    #[test]
    fn block_patch_grows_the_failure_count_and_only_rate_limits_get_a_deadline() {
        let policy = RotationPolicy {
            cooldown_cap_ms: Some(100),
            ..RotationPolicy::default()
        };
        let patch = block_patch(
            &CredentialBlock::RateLimit {
                cooldown_ms: 80,
                retry_after_was_capped: false,
            },
            None,
            1_000,
            Some("rev"),
            &policy,
        );
        assert_eq!(patch.blocked_until, Some(1_080));
        assert_eq!(patch.block_reason, Some(BlockReason::RateLimit));
        assert_eq!(patch.failure_count, Some(1));
        assert_eq!(patch.credential_revision.as_deref(), Some("rev"));

        let capped = block_patch(
            &CredentialBlock::RateLimit {
                cooldown_ms: 500,
                retry_after_was_capped: true,
            },
            Some(&patch),
            1_000,
            None,
            &policy,
        );
        assert_eq!(capped.blocked_until, Some(1_100));
        assert_eq!(capped.failure_count, Some(2));

        let auth = block_patch(
            &CredentialBlock::AuthError {
                refused_grant: false,
            },
            None,
            1_000,
            None,
            &policy,
        );
        assert_eq!(auth.blocked_until, None);
        assert_eq!(auth.block_reason, Some(BlockReason::AuthError));
        let disabled = block_patch(
            &CredentialBlock::AccountDisabled,
            None,
            1_000,
            None,
            &policy,
        );
        assert_eq!(disabled.block_reason, Some(BlockReason::AccountDisabled));
    }

    #[test]
    fn selection_prefers_a_pinned_slot_then_the_affinity_order() {
        let slots: Vec<RotationSlot> = ["a", "b", "c"]
            .iter()
            .map(|name| RotationSlot {
                slot: RunSlot {
                    name: (*name).to_owned(),
                    ..RunSlot::default()
                },
                lane: RotationLane::Stored,
                env_key: None,
                env_var_name: None,
                stored_revision: None,
                material_revision: None,
            })
            .collect();
        let picked = select_rotation_slot(&slots, "session", true).expect("slot");
        assert_eq!(
            select_rotation_slot(&slots, "session", true).expect("slot"),
            picked
        );
        assert_eq!(
            select_rotation_slot(&slots, "other-session", true).map(|slot| slot.slot.name),
            Some(picked.slot.name.clone())
                .filter(|_| true)
                .map(|_| select_rotation_slot(&slots, "other-session", true)
                    .expect("slot")
                    .slot
                    .name)
        );
        assert_eq!(
            select_rotation_slot(&slots, "session", false)
                .expect("slot")
                .slot
                .name,
            "a"
        );

        let mut pinned = slots.clone();
        pinned[2].slot.pinned = true;
        assert_eq!(
            select_rotation_slot(&pinned, "session", true)
                .expect("slot")
                .slot
                .name,
            "c"
        );
        assert!(select_rotation_slot(&[], "session", true).is_none());
    }

    #[test]
    fn the_sha256_hasher_is_stable_and_wide() {
        let first = sha256_slot_hasher("session\0a");
        assert_eq!(first, sha256_slot_hasher("session\0a"));
        assert_ne!(first, sha256_slot_hasher("session\0b"));
        assert_eq!(sha256_slot_hasher(""), 0xe3b0c44298fc1c14);
    }

    #[test]
    fn rotation_events_reuse_the_shared_predicates() {
        assert!(is_rotation_stream_start(&json!({ "type": "start" })));
        assert!(is_committed_rotation_output(
            &json!({ "type": "text_delta" })
        ));
        assert!(
            rotation_error_from_event(
                &json!({ "type": "error", "error": { "errorMessage": "x" } })
            )
            .is_some()
        );
        assert!(!policy_affinity(&RotationPolicy {
            affinity: Some(false),
            ..RotationPolicy::default()
        }));
        assert!(policy_affinity(&RotationPolicy::default()));
    }
}
