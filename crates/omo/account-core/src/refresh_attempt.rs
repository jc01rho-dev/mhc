//! omo `packages/account-core/src/refresh-attempt.ts`: the refresh journal a writer-protocol-2
//! credential carries while a token refresh is in flight, and the check that decides whether
//! a journaled attempt may be resent.

use std::sync::LazyLock;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

use crate::credential_owner::CredentialOwner;
use crate::recovery_clock::{MAX_SAFE_INTEGER, RecoveryClockReading};

/// `requestApi` allows 30 seconds for transport; another 5 seconds are reserved for
/// arrival/clock error.
pub const REFRESH_SEND_BUDGET_MS: i64 = 60_000 - 30_000 - 5_000;
/// A lookup never rotates: its shorter transport bound leaves time after a full rotation timeout.
pub const LOOKUP_TIMEOUT_MS: i64 = 10_000;
pub const LOOKUP_BUDGET_MS: i64 = 60_000 - LOOKUP_TIMEOUT_MS - 5_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefreshAttemptState {
    Ready,
    SentUnknown,
    SuccessorReceivedUncommitted,
    Exhausted,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefreshAttempt {
    pub writer_protocol: u8,
    pub origin: String,
    pub owner: CredentialOwner,
    pub refresh_token_hash: String,
    pub idempotency_key: String,
    pub first_send: RecoveryClockReading,
    pub deadline: i64,
    pub state: RefreshAttemptState,
}

impl RefreshAttempt {
    /// `refreshAttemptSchema` beyond what serde already enforces.
    fn is_valid(&self) -> bool {
        static HASH: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^[a-f0-9]{64}$").expect("static regex"));
        static KEY: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{43}$").expect("static regex"));
        self.writer_protocol == 2
            && Url::parse(&self.origin).is_ok()
            && self.owner.validate().is_ok()
            && HASH.is_match(&self.refresh_token_hash)
            && KEY.is_match(&self.idempotency_key)
            && self.first_send.is_valid()
            && (0..=MAX_SAFE_INTEGER).contains(&self.deadline)
    }
}

fn refresh_token_hash(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `randomBytes(32).toString("base64url")`: 43 characters, no padding.
pub fn new_idempotency_key() -> Result<String, getrandom::Error> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

pub fn new_refresh_attempt(
    origin: &str,
    owner: &CredentialOwner,
    token: &str,
    reading: &RecoveryClockReading,
    idempotency_key: String,
) -> RefreshAttempt {
    RefreshAttempt {
        writer_protocol: 2,
        origin: origin.to_owned(),
        owner: owner.clone(),
        refresh_token_hash: refresh_token_hash(token),
        idempotency_key,
        first_send: reading.clone(),
        deadline: reading.wall_time_ms + REFRESH_SEND_BUDGET_MS,
        state: RefreshAttemptState::Ready,
    }
}

fn within_budget(
    current: &RecoveryClockReading,
    first_send: &RecoveryClockReading,
    budget: i64,
) -> bool {
    let wall_elapsed = (current.wall_time_ms - first_send.wall_time_ms) as f64;
    let continuous_elapsed = current.continuous_time_ms - first_send.continuous_time_ms;
    // The continuous clock is the authority (desktop#8613) and a wall step forward never ends
    // recovery by itself, but a wall clock that went backwards cannot be proof of elapsed time:
    // within one boot wall time is monotonic, so a rollback fails closed.
    continuous_elapsed >= 0.0
        && wall_elapsed >= 0.0
        && wall_elapsed.max(continuous_elapsed) < budget as f64
}

/// The journaled attempt when it may still be resent under the same idempotency key: same
/// origin, owner (generation included) and token, same boot, an untampered deadline, and still
/// inside the send budget. Within one boot the continuous clock is the authority (desktop#8613):
/// a wall step after wake (NTP, either way) moves only the wall clock, so it never ends recovery
/// by itself; the larger elapsed time is judged, so neither clock running behind can hide a
/// sleep past the budget.
pub fn eligible_attempt(
    raw: &serde_json::Value,
    origin: &str,
    owner: &CredentialOwner,
    token: &str,
    reading: Option<&RecoveryClockReading>,
) -> Option<RefreshAttempt> {
    let attempt: RefreshAttempt = serde_json::from_value(raw.clone()).ok()?;
    let current = reading.filter(|r| r.is_valid())?;
    if !attempt.is_valid() || attempt.state == RefreshAttemptState::Exhausted {
        return None;
    }
    if attempt.origin != origin
        || !attempt.owner.same_stable_owner(owner)
        || attempt.owner.generation != owner.generation
        || attempt.refresh_token_hash != refresh_token_hash(token)
        || attempt.first_send.boot_id != current.boot_id
        || attempt.deadline != attempt.first_send.wall_time_ms + REFRESH_SEND_BUDGET_MS
    {
        return None;
    }
    if !within_budget(current, &attempt.first_send, REFRESH_SEND_BUDGET_MS) {
        return None;
    }
    Some(attempt)
}

/// The writer-protocol-1 journal of a credential that has a device but no owner yet.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyAttempt {
    writer_protocol: u8,
    state: RefreshAttemptState,
    device_id: String,
    origin: String,
    refresh_token_hash: String,
    idempotency_key: String,
    first_send: RecoveryClockReading,
    deadline: i64,
}

/// Whether a journaled writer-protocol-1 attempt may still be looked up.
pub fn eligible_legacy_attempt(
    raw: &serde_json::Value,
    origin: &str,
    device_id: &str,
    token: &str,
    reading: Option<&RecoveryClockReading>,
) -> bool {
    let Ok(attempt) = serde_json::from_value::<LegacyAttempt>(raw.clone()) else {
        return false;
    };
    let Some(current) = reading.filter(|r| r.is_valid()) else {
        return false;
    };
    attempt.writer_protocol == 1
        && attempt.state == RefreshAttemptState::SentUnknown
        && attempt.device_id == device_id
        && attempt.idempotency_key.len() == 43
        && attempt
            .idempotency_key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        && attempt.first_send.is_valid()
        && attempt.origin == origin
        && attempt.refresh_token_hash == refresh_token_hash(token)
        && attempt.first_send.boot_id == current.boot_id
        && attempt.deadline == attempt.first_send.wall_time_ms + LOOKUP_BUDGET_MS
        && within_budget(current, &attempt.first_send, LOOKUP_BUDGET_MS)
}
