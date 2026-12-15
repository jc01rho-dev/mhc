//! Port of senpi packages/coding-agent/src/core/credential-pool/failover.ts.
#![allow(async_fn_in_trait)]

use crate::credential_pool::classify::{
    ClassifyContext, CredentialAction, CredentialBlock, classify_credential_failure,
};
use serde_json::Value;

/// Re-exported for the lanes that still recognize the marker (the Claude SDK lane stamps it because
/// tools execute mid-stream there); the generic pool never stamps it.
pub use maho_ai::utils::provider_failure_description::TURN_RETRY_SUPPRESSION_PREFIX;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunSlot {
    pub name: String,
    pub blocked_until: Option<u64>,
    pub block_reason: Option<String>,
    /// senpi#7221: the server refused this slot's refresh grant, so only a new sign-in makes it available.
    pub refused_grant: bool,
    pub failure_count: Option<u32>,
    pub lease: Option<SlotLeaseRef>,
    pub pinned: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotLeaseRef {
    pub id: String,
    pub expires_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialFailoverEvent {
    pub slot_name: String,
    pub block: CredentialBlock,
    pub attempt: usize,
    pub committed_output: bool,
}

/// Thrown when an attempt failed by throwing and the pool has nothing left to try.
#[derive(Debug, Clone, PartialEq)]
pub struct CredentialFailoverError {
    pub action: CredentialAction,
    pub detail: String,
    pub retry_at: Option<u64>,
}

impl std::fmt::Display for CredentialFailoverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for CredentialFailoverError {}

pub fn is_available(slot: &RunSlot, now: u64) -> bool {
    if slot.refused_grant
        || matches!(
            slot.block_reason.as_deref(),
            Some("auth_error") | Some("account_disabled")
        )
    {
        return false;
    }
    if let Some(blocked_until) = slot.blocked_until
        && blocked_until > now
    {
        return false;
    }
    true
}

/// How far away a rate-limit block may end and still get the all-cooling probe (senpi#5963). A per-minute cooldown is
/// worth one request to learn it lifted; a reset hours away (a weekly or 5-hour limit) is not, or a loop that restarts
/// processes would send one request per restart (senpi#3131).
pub const COOLING_PROBE_HORIZON_MS: u64 = 60 * 60_000;

fn soonest_cooling(slots: &[RunSlot], within: u64) -> Option<&RunSlot> {
    slots
        .iter()
        .filter(|slot| slot.block_reason.as_deref() == Some("rate_limit"))
        .filter(|slot| slot.blocked_until.is_some_and(|until| until <= within))
        .min_by_key(|slot| slot.blocked_until.unwrap_or(u64::MAX))
}

/// A time as the reader's local clock shows it (`Dec 12, 2026, 4:05 PM UTC`).
fn local_time(epoch_ms: u64) -> String {
    i64::try_from(epoch_ms)
        .ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|date| {
            date.with_timezone(&chrono::Local)
                .format("%b %-d, %Y, %-I:%M %p %Z")
                .to_string()
        })
        .unwrap_or_else(|| epoch_ms.to_string())
}

/// A slot's due-back time as the reader's local clock shows it, followed by the ISO instant that the goal
/// provider-retry scan and turn-end liveness read from this text (senpi#4329).
fn due_back(epoch_ms: u64) -> String {
    let iso = i64::try_from(epoch_ms)
        .ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|date| date.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_else(|| epoch_ms.to_string());
    format!("{} ({iso})", local_time(epoch_ms))
}

fn early_lift_step(slots: &[RunSlot], now: u64, provider_id: Option<&str>) -> String {
    let (Some(provider_id), Some(withheld)) = (provider_id, soonest_cooling(slots, u64::MAX))
    else {
        return String::new();
    };
    match withheld.blocked_until {
        Some(until) if until > now + COOLING_PROBE_HORIZON_MS => format!(
            " If the limit was lifted early, run /account {provider_id} reset {} to try that account now.",
            withheld.name
        ),
        _ => String::new(),
    }
}

/// Why the request had nowhere to go: each slot it could not use, with its reason and the time it is due back, so a
/// refusal is never a bare "no slots" that only a re-login seemed to fix (senpi#2081). It ends with the one step that
/// works: wait for the first slot due back, or reconnect when none is due back on its own (senpi#4329), plus the
/// explicit reset when a far-off limit was not probed (senpi#5963).
pub fn no_slots_message(slots: &[RunSlot], now: u64, provider_id: Option<&str>) -> String {
    let blocked: Vec<String> = slots
        .iter()
        .map(|slot| {
            let reason = slot.block_reason.as_deref().unwrap_or("blocked");
            match slot.blocked_until.filter(|until| *until > now) {
                Some(until) => format!("{} ({reason} until {})", slot.name, due_back(until)),
                None if reason == "account_disabled" => {
                    format!("{} (account_disabled until re-login)", slot.name)
                }
                None => format!("{} ({reason})", slot.name),
            }
        })
        .collect();
    let step = match soonest_retry_at(slots, now) {
        None => "Sign in again or add a new API key for this provider, or choose another model."
            .to_owned(),
        Some(first_back) => format!(
            "Wait until {}, or choose another model.{}",
            local_time(first_back),
            early_lift_step(slots, now, provider_id)
        ),
    };
    if blocked.is_empty() {
        format!("No credential slots available. {step}")
    } else {
        format!(
            "No credential slots available: {}. {step}",
            blocked.join(", ")
        )
    }
}

pub fn soonest_retry_at(slots: &[RunSlot], now: u64) -> Option<u64> {
    slots
        .iter()
        .filter_map(|slot| slot.blocked_until)
        .filter(|until| *until > now)
        .min()
}

pub trait FailoverHost {
    type Event: Clone;
    /// One running attempt, settled explicitly before a replacement starts.
    type Attempt;

    /// Re-read before every distinct-credential attempt so a newly added slot participates.
    async fn list_slots(&mut self) -> Vec<RunSlot>;
    fn select(&self, candidates: &[RunSlot]) -> Option<RunSlot>;
    /// Starts one attempt; an `Err` is the attempt failing by throwing before any event.
    async fn run_attempt(&mut self, slot: &RunSlot) -> Result<Self::Attempt, Value>;
    /// The attempt's next event: `None` once it ended, `Err` once it failed by throwing.
    async fn next_event(
        &mut self,
        attempt: &mut Self::Attempt,
    ) -> Option<Result<Self::Event, Value>>;
    async fn settle_attempt(&mut self, attempt: &mut Self::Attempt) -> Result<(), String>;
    fn is_cancelled(&self) -> bool {
        false
    }
    /// REQUIRED and default-DENY by contract: false only for pre-commit bookkeeping.
    fn is_committed_output(&self, event: &Self::Event) -> bool;
    /// Identifies the stream-start announcement.
    fn is_stream_start(&self, _event: &Self::Event) -> bool {
        false
    }
    /// Extracts the failure carried by a terminal error EVENT.
    fn error_from_event(&self, _event: &Self::Event) -> Option<Value> {
        None
    }
    fn classify(&self, error: &Value, failure_count: u32) -> CredentialAction {
        classify_credential_failure(
            error,
            &ClassifyContext {
                failure_count: Some(failure_count),
                ..ClassifyContext::default()
            },
        )
    }
    /// Persisted BEFORE a replacement slot is selected so a crash never forgets a block.
    async fn persist_block(
        &mut self,
        slot: &RunSlot,
        block: &CredentialBlock,
    ) -> Result<(), String>;
    async fn on_rotate(&mut self, _event: CredentialFailoverEvent) {}
    async fn on_success(&mut self, _slot: &RunSlot) -> Result<(), String> {
        Ok(())
    }
    fn now(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis() as u64)
            .unwrap_or(0)
    }
    fn provider_id(&self) -> Option<&str> {
        None
    }
    fn rotation_consented(&self) -> bool {
        self.provider_id()
            .is_none_or(crate::provider_consent::rotation_consented)
    }
    /// Marks the terminal event forwarded when every slot is limited with the time the first one is due back, so the
    /// session and goal read a rate limit with its reset instead of one slot's bare error (senpi#3975).
    fn with_pool_retry_at(&self, event: Self::Event, _retry_at: u64) -> Self::Event {
        event
    }
    /// Called once when the pool is exhausted and waits only on rate limits, with the soonest reset (senpi#3975).
    fn pool_limited(&mut self, _retry_at: u64) {}
    /// Hands back what a listing reserved for a slot the request did not select, such as a half-open probe lease: a
    /// slot this request never tries must not stay reserved (senpi#5894).
    async fn release_slot(&mut self, _slot: &RunSlot) {}
    /// Delivers one event to the caller.
    fn emit(&mut self, event: Self::Event);
}

fn is_rate_limit_block(action: &CredentialAction) -> bool {
    matches!(
        action,
        CredentialAction::Failover {
            block: CredentialBlock::RateLimit { .. }
        }
    )
}

/// Blocks that need the user (a new login, a re-enabled or topped-up account), not a wait.
const OUT_OF_POOL_REASONS: [&str; 2] = ["auth_error", "account_disabled"];

/// The soonest rate-limit reset when the pool waits only on rate limits, else `None` (senpi#3975). Slots out for auth
/// or a disabled account are not counted; every other slot must be rate-limited, so a slot with an unknown block or
/// none keeps the refusal unclassified, and a disabled slot's re-probe time is never the pool's reset.
fn limited_until(slots: &[RunSlot], now: u64) -> Option<u64> {
    let mut resets = Vec::new();
    for slot in slots {
        let reason = slot.block_reason.as_deref();
        if reason.is_some_and(|reason| OUT_OF_POOL_REASONS.contains(&reason)) {
            continue;
        }
        match (reason, slot.blocked_until) {
            (Some("rate_limit"), Some(until)) if until > now => resets.push(until),
            _ => return None,
        }
    }
    resets.into_iter().min()
}

/// When every slot is cooling and this request has tried none, the rate-limited slot due back first still gets the
/// request if its block ends within [`COOLING_PROBE_HORIZON_MS`] (senpi#3771): a provider can lift a limit before its
/// predicted expiry. A block ending further away is not probed; a limit lifted early is redeemed by the user's explicit
/// `/account <provider> reset <id>`, which the refusal names.
pub fn cooling_probe(slots: &[RunSlot], attempted: &[String], now: u64) -> Vec<RunSlot> {
    if !attempted.is_empty() {
        return Vec::new();
    }
    soonest_cooling(slots, now + COOLING_PROBE_HORIZON_MS)
        .cloned()
        .into_iter()
        .collect()
}

/// The slots a request's next attempt may pick from: the untried, unblocked ones, else the cooling probe. Empty means
/// the request is refused. Shared by the rotation stream and by auxiliary callers that resolve the session's
/// account outside it (senpi#3924), so both treat an all-blocked pool alike.
pub fn attempt_candidates(slots: &[RunSlot], attempted: &[String], now: u64) -> Vec<RunSlot> {
    let available: Vec<RunSlot> = slots
        .iter()
        .filter(|slot| !attempted.contains(&slot.name) && is_available(slot, now))
        .cloned()
        .collect();
    if available.is_empty() {
        return cooling_probe(slots, attempted, now);
    }
    available
}

/// The refusal a request gets when [`attempt_candidates`] held nothing before any attempt ran. A pool waiting only on
/// rate limits names its reset as the retry-after marker the session's retry reads (senpi#5963, as senpi#6727).
pub fn no_slots_error(
    slots: &[RunSlot],
    now: u64,
    provider_id: Option<&str>,
) -> CredentialFailoverError {
    let message = no_slots_message(slots, now, provider_id);
    let detail = match limited_until(slots, now) {
        Some(limited) => {
            maho_ai::utils::retry_hint::append_retry_after_ms_marker(&message, limited - now)
        }
        None => message,
    };
    CredentialFailoverError {
        action: CredentialAction::FailRequest,
        detail,
        retry_at: soonest_retry_at(slots, now),
    }
}

/// What the failover has listed and what became of each slot's reserved lease, so every way out of the request hands
/// back the leases of slots it never tried (senpi#5894).
#[derive(Default)]
struct LeaseLedger {
    /// The latest listing; a re-listing reserves afresh, so it also clears `released`.
    listed: Vec<RunSlot>,
    released: Vec<String>,
    /// Slots whose attempt failed over; each is tried once per request.
    tried: Vec<String>,
    /// The slot being attempted now: it is not "never tried", whatever its attempt ends in.
    current: Option<String>,
}

impl LeaseLedger {
    /// Hands back the lease of every listed slot this request has not tried and not already given back.
    async fn release_untried<H: FailoverHost>(&mut self, host: &mut H) {
        let pending: Vec<RunSlot> = self
            .listed
            .iter()
            .filter(|listed| {
                !self.tried.contains(&listed.name)
                    && self.current.as_deref() != Some(listed.name.as_str())
                    && !self.released.contains(&listed.name)
            })
            .cloned()
            .collect();
        for listed in pending {
            host.release_slot(&listed).await;
            self.released.push(listed.name);
        }
    }

    /// A listing reserves every slot it returns, one this request already attempted included. When no candidate is
    /// left none of them is used, so every reservation of the latest listing goes back (senpi#5894).
    async fn release_listed<H: FailoverHost>(&mut self, host: &mut H) {
        let pending: Vec<RunSlot> = self
            .listed
            .iter()
            .filter(|listed| !self.released.contains(&listed.name))
            .cloned()
            .collect();
        for listed in pending {
            host.release_slot(&listed).await;
            self.released.push(listed.name);
        }
    }
}

/// Generic in-lane credential failover. Runs at most one failover attempt per slot per request,
/// retries provider-scoped faults on the SAME slot up to the classifier's bound without blocking it,
/// and rotates only while no committed output has reached the caller. However the request ends - served, failed,
/// cancelled, refused or out of slots - the leases of the slots it listed but never tried are handed back once.
pub async fn run_credential_failover<H: FailoverHost>(
    host: &mut H,
) -> Result<(), CredentialFailoverError> {
    let mut leases = LeaseLedger::default();
    let outcome = drive_credential_failover(host, &mut leases).await;
    leases.release_untried(host).await;
    outcome
}

async fn drive_credential_failover<H: FailoverHost>(
    host: &mut H,
    leases: &mut LeaseLedger,
) -> Result<(), CredentialFailoverError> {
    let mut retries_by_slot: std::collections::HashMap<String, u32> =
        std::collections::HashMap::new();
    let mut last_error: Option<CredentialFailoverError> = None;
    let mut last_original: Option<Value> = None;
    let mut last_terminal_event: Option<H::Event> = None;
    let mut start_announced = false;

    loop {
        if host.is_cancelled() {
            return Ok(());
        }
        let slots = host.list_slots().await;
        leases.listed = slots.clone();
        leases.released.clear();
        if host.is_cancelled() {
            return Ok(());
        }
        let now = host.now();
        let rotation_consented = host.rotation_consented();
        let pinned_or_first = if slots.len() > 1 && !rotation_consented {
            slots
                .iter()
                .find(|slot| slot.pinned)
                .or_else(|| slots.first())
                .map(|slot| slot.name.clone())
        } else {
            None
        };
        let available: Vec<RunSlot> = slots
            .iter()
            .filter(|slot| {
                !leases.tried.contains(&slot.name)
                    && is_available(slot, now)
                    && pinned_or_first.as_ref().is_none_or(|p| &slot.name == p)
            })
            .cloned()
            .collect();
        let candidates: Vec<RunSlot> = if available.is_empty() {
            let probe = cooling_probe(&slots, &leases.tried, now);
            if let Some(ref p) = pinned_or_first {
                probe.into_iter().filter(|slot| &slot.name == p).collect()
            } else {
                probe
            }
        } else {
            available
        };
        if candidates.is_empty() {
            leases.release_listed(host).await;
            // Only a refusal that is itself a limit is the pool's rate limit: a probe refused for auth, billing or a
            // missing model keeps its own classification, which the goal's auth block reads (senpi#3975).
            let limited_retry_at = if last_error
                .as_ref()
                .is_none_or(|error| is_rate_limit_block(&error.action))
            {
                limited_until(&slots, now)
            } else {
                None
            };
            if let Some(terminal) = last_terminal_event.take() {
                let terminal = match limited_retry_at {
                    Some(retry_at) => host.with_pool_retry_at(terminal, retry_at),
                    None => terminal,
                };
                host.emit(terminal);
                return Ok(());
            }
            if let Some(retry_at) = limited_retry_at {
                host.pool_limited(retry_at);
            }
            let retry_at = soonest_retry_at(&slots, now);
            let (action, detail) = match (last_error, last_original) {
                (Some(error), _) => (error.action, error.detail),
                (None, Some(original)) => (CredentialAction::FailRequest, original.to_string()),
                (None, None) => {
                    // A pool waiting only on rate limits names its reset as the retry-after marker the session's retry
                    // reads, so a reset hours away ends the turn or falls back at once (senpi#5963, as senpi#6727).
                    let message = no_slots_message(&slots, now, host.provider_id());
                    let message = match limited_until(&slots, now) {
                        Some(limited) => maho_ai::utils::retry_hint::append_retry_after_ms_marker(
                            &message,
                            limited - now,
                        ),
                        None => message,
                    };
                    (CredentialAction::FailRequest, message)
                }
            };
            return Err(CredentialFailoverError {
                action,
                detail,
                retry_at,
            });
        }
        let Some(slot) = host.select(&candidates) else {
            return Err(CredentialFailoverError {
                action: CredentialAction::FailRequest,
                detail: "credential rotation selected from an empty candidate set".to_owned(),
                retry_at: None,
            });
        };

        leases.current = Some(slot.name.clone());
        let mut committed_output = false;
        let mut terminal_event: Option<H::Event> = None;
        let failure = match host.run_attempt(&slot).await {
            Err(failure) => Some(failure),
            Ok(mut attempt) => {
                let failure = loop {
                    match host.next_event(&mut attempt).await {
                        None => break None,
                        Some(Err(failure)) => break Some(failure),
                        Some(Ok(event)) => {
                            if let Some(failure) = host.error_from_event(&event) {
                                terminal_event = Some(event);
                                break Some(failure);
                            }
                            if host.is_stream_start(&event) {
                                if start_announced {
                                    continue;
                                }
                                start_announced = true;
                            }
                            committed_output = committed_output || host.is_committed_output(&event);
                            host.emit(event);
                        }
                    }
                };
                host.settle_attempt(&mut attempt).await.map_err(|detail| {
                    CredentialFailoverError {
                        action: CredentialAction::FailRequest,
                        detail,
                        retry_at: None,
                    }
                })?;
                failure
            }
        };
        // senpi#5894, deferred: release only now that this attempt's outcome is settled, for the slots the
        // request will not try next. The next candidate keeps its probe lease until the failover reaches it; every
        // other way out of the request ends in the sweep in `run_credential_failover`. `candidates` still holds the
        // current slot, so the next-candidate probe runs over the untried remainder, never over the whole list.
        let untried: Vec<RunSlot> = candidates
            .iter()
            .filter(|candidate| {
                candidate.name != slot.name && !leases.tried.contains(&candidate.name)
            })
            .cloned()
            .collect();
        if failure.is_none() || host.select(&untried).is_none() {
            leases.release_untried(host).await;
        }
        let Some(failure) = failure else {
            if host.is_cancelled() {
                return Ok(());
            }
            return host
                .on_success(&slot)
                .await
                .map_err(|detail| CredentialFailoverError {
                    action: CredentialAction::FailRequest,
                    detail,
                    retry_at: None,
                });
        };
        if host.is_cancelled() {
            return Ok(());
        }
        last_original = Some(failure.clone());
        last_terminal_event = terminal_event.clone();

        let failure_count =
            slot.failure_count.unwrap_or(0) + retries_by_slot.get(&slot.name).copied().unwrap_or(0);
        let action = host.classify(&failure, failure_count);

        if matches!(action, CredentialAction::RetrySame { .. }) && !committed_output {
            let used = retries_by_slot.get(&slot.name).copied().unwrap_or(0) + 1;
            retries_by_slot.insert(slot.name.clone(), used);
            if used < crate::credential_pool::classify::RETRY_SAME_MAX_ATTEMPTS {
                continue;
            }
            if let Some(terminal) = terminal_event {
                host.emit(terminal);
                return Ok(());
            }
            return Err(CredentialFailoverError {
                action,
                detail: failure.to_string(),
                retry_at: None,
            });
        }
        let CredentialAction::Failover { block } = action.clone() else {
            if let Some(terminal) = terminal_event {
                host.emit(terminal);
                return Ok(());
            }
            return Err(CredentialFailoverError {
                action,
                detail: failure.to_string(),
                retry_at: None,
            });
        };

        host.persist_block(&slot, &block)
            .await
            .map_err(|detail| CredentialFailoverError {
                action: CredentialAction::FailRequest,
                detail,
                retry_at: None,
            })?;
        if host.is_cancelled() {
            return Ok(());
        }
        leases.tried.push(slot.name.clone());

        // SAFETY-DIVERGENCE(packages/coding-agent/src/core/credential-pool/failover.ts): upstream rotates across credential slots on rate limits without consent; mhc gates automatic rotation behind providerRiskConsent.<provider>:rotation.
        let is_rate_limit = matches!(block, CredentialBlock::RateLimit { .. });
        if slots.len() > 1 && !rotation_consented {
            let error = CredentialFailoverError {
                action,
                detail: if is_rate_limit {
                    let provider = host.provider_id().unwrap_or("unknown");
                    let mut detail_value = failure.clone();
                    if let Some(msg) = detail_value.get("message").and_then(Value::as_str) {
                        let appended = crate::provider_consent::append_rotation_notice(
                            msg,
                            provider,
                            slots.len(),
                        );
                        if let Some(obj) = detail_value.as_object_mut() {
                            obj.insert("message".to_string(), Value::String(appended));
                        }
                    } else if let Some(s) = detail_value.as_str() {
                        detail_value =
                            Value::String(crate::provider_consent::append_rotation_notice(
                                s,
                                provider,
                                slots.len(),
                            ));
                    } else {
                        detail_value =
                            Value::String(crate::provider_consent::append_rotation_notice(
                                &detail_value.to_string(),
                                provider,
                                slots.len(),
                            ));
                    }
                    detail_value.to_string()
                } else {
                    failure.to_string()
                },
                retry_at: None,
            };
            if let Some(terminal) = terminal_event {
                host.emit(terminal);
                return Ok(());
            }
            return Err(error);
        }

        let error = CredentialFailoverError {
            action,
            detail: failure.to_string(),
            retry_at: None,
        };
        last_error = Some(error.clone());
        host.on_rotate(CredentialFailoverEvent {
            slot_name: slot.name.clone(),
            block,
            attempt: leases.tried.len(),
            committed_output,
        })
        .await;
        if committed_output {
            if let Some(terminal) = terminal_event {
                host.emit(terminal);
                return Ok(());
            }
            return Err(error);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credential_pool::classify::{CredentialBlock, RETRY_SAME_MAX_ATTEMPTS};
    use serde_json::json;

    #[derive(Default)]
    struct FakeHost {
        slots: Vec<RunSlot>,
        attempts: Vec<Vec<Result<Vec<&'static str>, Value>>>,
        attempt_index: usize,
        emitted: Vec<&'static str>,
        blocked: Vec<(String, CredentialBlock)>,
        rotations: usize,
        successes: Vec<String>,
        settlements: usize,
        attempt_settlement_counts: Vec<usize>,
        now: u64,
        provider_id: Option<String>,
        attempted_slots: Vec<String>,
        consented: Option<bool>,
        pool_retry_at: std::cell::Cell<Option<u64>>,
        pool_limited: Option<u64>,
        released: Vec<String>,
    }

    impl FailoverHost for FakeHost {
        type Event = &'static str;
        type Attempt = std::collections::VecDeque<Result<&'static str, Value>>;

        async fn list_slots(&mut self) -> Vec<RunSlot> {
            self.slots.clone()
        }

        fn select(&self, candidates: &[RunSlot]) -> Option<RunSlot> {
            candidates.first().cloned()
        }

        async fn run_attempt(&mut self, slot: &RunSlot) -> Result<Self::Attempt, Value> {
            self.attempted_slots.push(slot.name.clone());
            self.attempt_settlement_counts.push(self.settlements);
            let scripted = self
                .attempts
                .get(self.attempt_index)
                .cloned()
                .unwrap_or_default();
            self.attempt_index += 1;
            let mut attempt = std::collections::VecDeque::new();
            for step in scripted {
                match step {
                    Ok(events) => attempt.extend(events.into_iter().map(Ok)),
                    Err(failure) => {
                        attempt.push_back(Err(failure));
                        break;
                    }
                }
            }
            Ok(attempt)
        }

        async fn next_event(
            &mut self,
            attempt: &mut Self::Attempt,
        ) -> Option<Result<Self::Event, Value>> {
            attempt.pop_front()
        }

        async fn settle_attempt(&mut self, _attempt: &mut Self::Attempt) -> Result<(), String> {
            self.settlements += 1;
            Ok(())
        }

        fn is_committed_output(&self, event: &Self::Event) -> bool {
            *event == "delta"
        }

        async fn persist_block(
            &mut self,
            slot: &RunSlot,
            block: &CredentialBlock,
        ) -> Result<(), String> {
            self.blocked.push((slot.name.clone(), block.clone()));
            Ok(())
        }

        async fn on_rotate(&mut self, _event: CredentialFailoverEvent) {
            self.rotations += 1;
        }

        async fn release_slot(&mut self, slot: &RunSlot) {
            self.released.push(slot.name.clone());
        }

        async fn on_success(&mut self, slot: &RunSlot) -> Result<(), String> {
            self.successes.push(slot.name.clone());
            Ok(())
        }

        fn now(&self) -> u64 {
            self.now
        }

        fn provider_id(&self) -> Option<&str> {
            self.provider_id.as_deref()
        }

        fn rotation_consented(&self) -> bool {
            if let Some(c) = self.consented {
                return c;
            }
            self.provider_id
                .as_deref()
                .is_none_or(crate::provider_consent::rotation_consented)
        }

        fn error_from_event(&self, event: &Self::Event) -> Option<Value> {
            (*event == "limited-error")
                .then(|| json!({ "status": 429, "message": "rate limit reached" }))
        }

        fn with_pool_retry_at(&self, event: Self::Event, retry_at: u64) -> Self::Event {
            self.pool_retry_at.set(Some(retry_at));
            event
        }

        fn pool_limited(&mut self, retry_at: u64) {
            self.pool_limited = Some(retry_at);
        }

        fn emit(&mut self, event: Self::Event) {
            self.emitted.push(event);
        }
    }

    fn slot(name: &str) -> RunSlot {
        RunSlot {
            name: name.to_owned(),
            ..RunSlot::default()
        }
    }

    fn out_until(name: &str, reason: Option<&str>, until: u64) -> RunSlot {
        RunSlot {
            name: name.to_owned(),
            blocked_until: Some(until),
            block_reason: reason.map(str::to_owned),
            ..RunSlot::default()
        }
    }

    fn ok(events: Vec<&'static str>) -> Result<Vec<&'static str>, Value> {
        Ok(events)
    }

    fn failed(error: Value) -> Result<Vec<&'static str>, Value> {
        Err(error)
    }

    #[tokio::test]
    async fn replacement_starts_after_attempt_settlement() {
        let mut host = FakeHost {
            slots: vec![slot("a"), slot("b")],
            attempts: vec![
                vec![failed(json!({"status":401,"message":"invalid api key"}))],
                vec![ok(vec!["delta"])],
            ],
            ..Default::default()
        };
        run_credential_failover(&mut host).await.expect("failover");
        assert_eq!(host.attempt_settlement_counts, vec![0, 1]);
        assert_eq!(host.settlements, 2);
    }

    #[tokio::test]
    async fn rotates_to_the_next_slot_after_an_auth_failure() {
        let mut host = FakeHost {
            slots: vec![slot("a"), slot("b")],
            attempts: vec![
                vec![
                    ok(vec!["start"]),
                    failed(json!({ "status": 401, "message": "invalid api key" })),
                ],
                vec![ok(vec!["delta"])],
            ],
            ..FakeHost::default()
        };
        run_credential_failover(&mut host).await.expect("failover");
        assert_eq!(host.emitted, vec!["start", "delta"]);
        assert_eq!(
            host.blocked,
            vec![(
                "a".to_owned(),
                CredentialBlock::AuthError {
                    refused_grant: false
                }
            )]
        );
        assert_eq!(host.rotations, 1);
        assert_eq!(host.successes, vec!["b".to_owned()]);
    }

    #[tokio::test]
    async fn retries_the_same_slot_for_a_provider_fault_then_succeeds() {
        let mut host = FakeHost {
            slots: vec![slot("a")],
            attempts: vec![
                vec![
                    ok(vec!["start"]),
                    failed(json!({ "status": 503, "message": "overloaded" })),
                ],
                vec![ok(vec!["delta"])],
            ],
            ..FakeHost::default()
        };
        run_credential_failover(&mut host).await.expect("failover");
        assert_eq!(host.emitted, vec!["start", "delta"]);
        assert!(host.blocked.is_empty());
        assert_eq!(host.rotations, 0);
    }

    #[tokio::test]
    async fn committed_output_bars_rotation_and_reports_the_failure() {
        let mut host = FakeHost {
            slots: vec![slot("a"), slot("b")],
            attempts: vec![vec![
                ok(vec!["start", "delta"]),
                failed(json!({ "status": 401, "message": "invalid api key" })),
            ]],
            ..FakeHost::default()
        };
        let error = run_credential_failover(&mut host).await.expect_err("error");
        assert_eq!(
            error.action,
            CredentialAction::Failover {
                block: CredentialBlock::AuthError {
                    refused_grant: false
                }
            }
        );
        assert_eq!(host.emitted, vec!["start", "delta"]);
        assert_eq!(host.rotations, 1);
        assert_eq!(host.blocked.len(), 1);
        assert_eq!(host.successes, Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_provider_fault_after_committed_output_is_not_retried() {
        let mut host = FakeHost {
            slots: vec![slot("a")],
            attempts: vec![vec![
                ok(vec!["start", "delta"]),
                failed(json!({ "status": 503, "message": "overloaded" })),
            ]],
            ..FakeHost::default()
        };
        let error = run_credential_failover(&mut host).await.expect_err("error");
        assert_eq!(
            error.action,
            CredentialAction::RetrySame {
                max_attempts: RETRY_SAME_MAX_ATTEMPTS
            }
        );
        assert_eq!(host.emitted, vec!["start", "delta"]);
        assert_eq!(host.attempt_index, 1);
    }

    #[tokio::test]
    async fn a_blocked_slot_is_skipped_and_an_empty_pool_reports_the_soonest_retry() {
        let mut blocked = slot("a");
        blocked.blocked_until = Some(500);
        let mut host = FakeHost {
            slots: vec![blocked],
            now: 100,
            ..FakeHost::default()
        };
        let error = run_credential_failover(&mut host).await.expect_err("error");
        assert_eq!(error.retry_at, Some(500));
        assert!(
            error
                .detail
                .starts_with("No credential slots available: a (blocked until "),
            "{}",
            error.detail
        );
        assert!(error.detail.contains("(1970-01-01T00:00:00.500Z)"));
        assert!(error.detail.contains(", or choose another model."));
    }

    #[tokio::test]
    async fn rotation_consent_gates_generic_failover_loop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let agent_dir = dir.path().to_string_lossy().into_owned();
        let mut settings = crate::settings_manager::SettingsManager::create(
            &agent_dir, &agent_dir, &agent_dir, false,
        );
        let provider = "chatgpt-subscription";

        // (1) Two accounts and no consent -> exact attempt sequence [a1] and error text with notice
        let mut host_no_consent = FakeHost {
            provider_id: Some(provider.to_owned()),
            consented: Some(false),
            slots: vec![slot("a1"), slot("a2")],
            attempts: vec![
                vec![failed(
                    json!({ "status": 429, "message": "rate limit reached" }),
                )],
                vec![ok(vec!["delta"])],
            ],
            ..FakeHost::default()
        };
        let error = run_credential_failover(&mut host_no_consent)
            .await
            .expect_err("failover gated");
        assert_eq!(host_no_consent.attempted_slots, vec!["a1"]);
        assert!(error.detail.contains("Automatic rotation across 2 accounts is off. Enable it with `mhc auth consent chatgpt-subscription --rotation`."));

        // (2) With consent -> exact attempt sequence [a1, a2]
        crate::provider_consent::record_rotation_consent(&mut settings, provider).expect("consent");
        let mut host_with_consent = FakeHost {
            provider_id: Some(provider.to_owned()),
            consented: Some(true),
            slots: vec![slot("a1"), slot("a2")],
            attempts: vec![
                vec![failed(
                    json!({ "status": 429, "message": "rate limit reached" }),
                )],
                vec![ok(vec!["delta"])],
            ],
            ..FakeHost::default()
        };
        run_credential_failover(&mut host_with_consent)
            .await
            .expect("failover succeeded");
        assert_eq!(host_with_consent.attempted_slots, vec!["a1", "a2"]);
        assert_eq!(host_with_consent.successes, vec!["a2"]);

        // (3) After --revoke -> exact attempt sequence [a1] and error text with notice
        crate::provider_consent::revoke_rotation_consent(&mut settings, provider).expect("revoke");
        let mut host_after_revoke = FakeHost {
            provider_id: Some(provider.to_owned()),
            consented: Some(false),
            slots: vec![slot("a1"), slot("a2")],
            attempts: vec![
                vec![failed(
                    json!({ "status": 429, "message": "rate limit reached" }),
                )],
                vec![ok(vec!["delta"])],
            ],
            ..FakeHost::default()
        };
        let error_revoked = run_credential_failover(&mut host_after_revoke)
            .await
            .expect_err("failover gated after revoke");
        assert_eq!(host_after_revoke.attempted_slots, vec!["a1"]);
        assert!(error_revoked.detail.contains("Automatic rotation across 2 accounts is off. Enable it with `mhc auth consent chatgpt-subscription --rotation`."));
    }

    #[test]
    fn the_pool_reset_counts_only_slots_that_wait_on_a_rate_limit() {
        let limited = |until| out_until("limited", Some("rate_limit"), until);
        assert_eq!(limited_until(&[limited(500), limited(300)], 100), Some(300));
        assert_eq!(
            limited_until(
                &[limited(500), out_until("auth", Some("auth_error"), 150)],
                100
            ),
            Some(500)
        );
        assert_eq!(
            limited_until(
                &[
                    limited(500),
                    out_until("off", Some("account_disabled"), 200)
                ],
                100
            ),
            Some(500)
        );
        assert_eq!(
            limited_until(&[limited(500), out_until("unknown", None, 300)], 100),
            None
        );
        assert_eq!(limited_until(&[limited(500), slot("healthy")], 100), None);
        assert_eq!(limited_until(&[limited(50)], 100), None);
        assert_eq!(
            limited_until(&[out_until("auth", Some("auth_error"), 150)], 100),
            None
        );
        assert_eq!(limited_until(&[], 100), None);
    }

    #[tokio::test]
    async fn a_pool_waiting_only_on_rate_limits_forwards_its_terminal_event_with_the_soonest_reset()
    {
        let mut host = FakeHost {
            slots: vec![out_until("a", Some("rate_limit"), 500)],
            attempts: vec![vec![ok(vec!["start", "limited-error"])]],
            now: 100,
            ..FakeHost::default()
        };
        run_credential_failover(&mut host)
            .await
            .expect("the terminal event is forwarded");
        assert_eq!(host.emitted, vec!["start", "limited-error"]);
        assert_eq!(host.pool_retry_at.get(), Some(500));
        assert_eq!(host.pool_limited, None);
    }

    #[tokio::test]
    async fn a_pool_waiting_only_on_rate_limits_refuses_with_the_soonest_reset() {
        let limited = json!({ "status": 429, "message": "rate limit reached" });
        let mut host = FakeHost {
            slots: vec![
                out_until("a", Some("rate_limit"), 500),
                out_until("b", Some("rate_limit"), 300),
            ],
            attempts: vec![vec![failed(limited.clone())], vec![failed(limited)]],
            now: 100,
            ..FakeHost::default()
        };
        let error = run_credential_failover(&mut host)
            .await
            .expect_err("refused");
        assert_eq!(host.pool_limited, Some(300));
        assert_eq!(error.retry_at, Some(300));
    }

    #[tokio::test]
    async fn the_pool_never_parks_on_a_slot_out_for_auth_that_is_due_back_sooner() {
        let limited = json!({ "status": 429, "message": "rate limit reached" });
        let mut host = FakeHost {
            slots: vec![
                out_until("auth", Some("auth_error"), 150),
                out_until("limited", Some("rate_limit"), 500),
            ],
            attempts: vec![vec![failed(limited)]],
            now: 100,
            ..FakeHost::default()
        };
        let error = run_credential_failover(&mut host)
            .await
            .expect_err("refused");
        assert_eq!(host.pool_limited, Some(500));
        assert_eq!(error.retry_at, Some(150));
    }

    #[tokio::test]
    async fn a_pool_with_an_unknown_block_or_a_non_limit_refusal_stays_unclassified() {
        let limited = json!({ "status": 429, "message": "rate limit reached" });
        let mut unknown = FakeHost {
            slots: vec![
                out_until("a", Some("rate_limit"), 500),
                out_until("b", None, 300),
            ],
            attempts: vec![vec![failed(limited)]],
            now: 100,
            ..FakeHost::default()
        };
        run_credential_failover(&mut unknown)
            .await
            .expect_err("refused");
        assert_eq!(unknown.pool_limited, None);

        let mut rejected = FakeHost {
            slots: vec![out_until("a", Some("rate_limit"), 500)],
            attempts: vec![vec![failed(
                json!({ "status": 401, "message": "invalid api key" }),
            )]],
            now: 100,
            ..FakeHost::default()
        };
        run_credential_failover(&mut rejected)
            .await
            .expect_err("refused");
        assert_eq!(rejected.pool_limited, None);
    }

    const HOUR_MS: u64 = 60 * 60_000;

    /// senpi#5963: the all-cooling probe reaches only a rate-limited slot whose block ends within an hour.
    #[tokio::test]
    async fn the_cooling_probe_reaches_a_near_reset_and_refuses_a_far_one() {
        let limited = json!({ "status": 429, "message": "rate limit reached" });
        let mut near = FakeHost {
            slots: vec![out_until("a", Some("rate_limit"), 100 + HOUR_MS)],
            attempts: vec![vec![failed(limited)]],
            now: 100,
            ..FakeHost::default()
        };
        run_credential_failover(&mut near)
            .await
            .expect_err("refused");
        assert_eq!(near.attempted_slots, vec!["a"]);

        let mut far = FakeHost {
            slots: vec![
                out_until("weekly", Some("rate_limit"), 100 + 5 * HOUR_MS),
                out_until("later", Some("rate_limit"), 100 + 9 * HOUR_MS),
            ],
            now: 100,
            provider_id: Some("chatgpt-subscription".into()),
            ..FakeHost::default()
        };
        let error = run_credential_failover(&mut far)
            .await
            .expect_err("refused");
        assert!(far.attempted_slots.is_empty());
        assert!(
            error.detail.contains(
                "run /account chatgpt-subscription reset weekly to try that account now."
            ),
            "{}",
            error.detail
        );
        assert!(
            error
                .detail
                .ends_with(&format!("(retry-after-ms: {})", 5 * HOUR_MS)),
            "{}",
            error.detail
        );
        assert_eq!(error.retry_at, Some(100 + 5 * HOUR_MS));
    }

    /// senpi#5894: a pass that finds no candidate hands back every reservation of its listing, a slot this request
    /// already attempted included, which the end-of-request sweep for never-tried slots leaves to expire.
    #[tokio::test]
    async fn every_listed_slot_is_released_when_a_later_pass_finds_no_candidate() {
        let mut single = FakeHost {
            slots: vec![slot("a")],
            attempts: vec![vec![failed(
                json!({ "status": 429, "message": "rate limit reached" }),
            )]],
            ..FakeHost::default()
        };
        run_credential_failover(&mut single)
            .await
            .expect_err("no slot left");
        assert_eq!(single.attempted_slots, vec!["a"]);
        assert_eq!(single.released, vec!["a"]);

        let mut pair = FakeHost {
            slots: vec![slot("a"), slot("b")],
            attempts: vec![
                vec![failed(
                    json!({ "status": 401, "message": "invalid api key" }),
                )],
                vec![failed(
                    json!({ "status": 401, "message": "invalid api key" }),
                )],
            ],
            ..FakeHost::default()
        };
        run_credential_failover(&mut pair)
            .await
            .expect_err("no slot left");
        assert_eq!(pair.attempted_slots, vec!["a", "b"]);
        assert_eq!(pair.released, vec!["a", "b"]);
    }

    /// senpi#5894: a slot a listing reserved but the request did not select is handed back.
    #[tokio::test]
    async fn listed_slots_the_request_did_not_select_are_released() {
        let mut host = FakeHost {
            slots: vec![slot("a"), slot("b"), slot("c")],
            attempts: vec![vec![ok(vec!["start", "delta"])]],
            ..FakeHost::default()
        };
        run_credential_failover(&mut host).await.expect("served");
        assert_eq!(host.attempted_slots, vec!["a"]);
        assert_eq!(host.released, vec!["b", "c"]);
    }

    /// A failed first attempt must not release the next candidate's lease before the failover reaches it:
    /// release happens after the attempt outcome settles, and only for slots never tried.
    #[tokio::test]
    async fn a_failed_first_attempt_keeps_the_next_candidates_lease_until_the_failover() {
        let mut host = FakeHost {
            slots: vec![slot("a"), slot("b"), slot("c")],
            attempts: vec![
                vec![failed(
                    json!({ "status": 401, "message": "invalid api key" }),
                )],
                vec![ok(vec!["start", "delta"])],
            ],
            ..FakeHost::default()
        };
        run_credential_failover(&mut host)
            .await
            .expect("second candidate serves");
        assert_eq!(host.attempted_slots, vec!["a", "b"]);
        // "c" was released only after b was attempted; "b" itself was never released before its attempt.
        assert_eq!(host.released, vec!["c"]);
    }

    /// A failure that ends the request after output was committed never reaches the next candidate: the leases the
    /// listing reserved for the slots it never tried go back exactly once, not at lease expiry.
    #[tokio::test]
    async fn a_request_that_ends_on_committed_output_hands_back_the_untried_leases_once() {
        let mut host = FakeHost {
            slots: vec![slot("a"), slot("b"), slot("c")],
            attempts: vec![vec![
                ok(vec!["start", "delta"]),
                failed(json!({ "status": 401, "message": "invalid api key" })),
            ]],
            ..FakeHost::default()
        };
        run_credential_failover(&mut host)
            .await
            .expect_err("committed output ends the request");
        assert_eq!(host.attempted_slots, vec!["a"]);
        assert_eq!(host.released, vec!["b", "c"]);
    }
    #[tokio::test]
    async fn availability_follows_permanent_blocks_and_deadlines() {
        let mut permanent = slot("a");
        permanent.block_reason = Some("auth_error".to_owned());
        assert!(!is_available(&permanent, 0));
        let mut cooling = slot("b");
        cooling.blocked_until = Some(100);
        assert!(!is_available(&cooling, 50));
        assert!(is_available(&cooling, 100));
        assert_eq!(soonest_retry_at(&[permanent, cooling], 10), Some(100));
    }
}
