//! Port of senpi packages/coding-agent/src/core/credential-pool/session-slot.ts.

use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use indexmap::IndexMap;
use maho_ai::auth::pool::select::NamedSlot;

use crate::credential_pool::failover::{
    CredentialFailoverError, RunSlot, attempt_candidates, no_slots_error,
};
use crate::credential_pool::rotation_stream::RotationSlot;
use crate::credential_pool::selection_order::{
    AccountStrategy, HeadroomPreference, order_accounts, prefer_headroom,
};
use crate::credential_pool::state_store::CredentialSlotRepository;

/// The pool's user account order, applied after the pin (senpi#3591).
pub type AccountOrder = Vec<String>;

/// What one pick reads (senpi `SlotPickPolicy`).
#[derive(Debug, Clone, Default)]
pub struct SlotPickPolicy {
    pub affinity_key: String,
    pub use_affinity: bool,
    pub order: Option<AccountOrder>,
    /// The configured account strategy; cache-affine when absent.
    pub strategy: Option<AccountStrategy>,
    /// This session's round-robin start.
    pub round_robin_offset: usize,
    /// Reported usage the pick prefers headroom from (omo#9234); a preference, never a block.
    pub headroom: Option<HeadroomPreference>,
}

/// Sessions one repository remembers a headroom move for; the least recently moved one is forgotten first.
pub const MAX_HEADROOM_SESSIONS: usize = 256;

type HeadroomMemory = Arc<Mutex<IndexMap<String, IndexMap<String, String>>>>;

fn headroom_memory() -> &'static HeadroomMemory {
    static MEMORY: LazyLock<HeadroomMemory> =
        LazyLock::new(|| Arc::new(Mutex::new(IndexMap::new())));
    &MEMORY
}

fn memory_scope(repository: &CredentialSlotRepository) -> String {
    repository.path().to_owned()
}

/// The account a headroom skip moved this session to, so the stream and auxiliary requests read the same one.
pub fn remembered_headroom_account(
    repository: &CredentialSlotRepository,
    provider_id: &str,
    affinity_key: &str,
) -> Option<String> {
    let memory = headroom_memory()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    memory
        .get(&memory_scope(repository))
        .and_then(|provider| provider.get(&headroom_session_key(provider_id, affinity_key)))
        .cloned()
}

/// Remembers the account a headroom skip moved this session to. Only headroom-induced moves are remembered:
/// ordinary HRW membership changes keep their existing behavior.
pub fn remember_headroom_account(
    repository: &CredentialSlotRepository,
    provider_id: &str,
    affinity_key: &str,
    account: &str,
) {
    let mut memory = headroom_memory()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let sessions = memory.entry(memory_scope(repository)).or_default();
    let key = headroom_session_key(provider_id, affinity_key);
    sessions.shift_remove(&key);
    sessions.insert(key, account.to_owned());
    while sessions.len() > MAX_HEADROOM_SESSIONS {
        sessions.shift_remove_index(0);
    }
}

fn headroom_session_key(provider_id: &str, affinity_key: &str) -> String {
    format!("{provider_id}\0{affinity_key}")
}

impl NamedSlot for RotationSlot {
    fn slot_name(&self) -> &str {
        &self.slot.name
    }
}

/// The strategy's order with the user's order applied, before the pin and before any headroom preference.
pub fn order_rotation_slots(
    candidates: &[RotationSlot],
    policy: &SlotPickPolicy,
) -> Vec<RotationSlot> {
    let ranked = ranked_slots(candidates, policy);
    order_accounts(
        candidates,
        &ranked,
        policy.order.as_deref(),
        policy.strategy.unwrap_or_default(),
        policy.round_robin_offset,
    )
}

fn ranked_slots(candidates: &[RotationSlot], policy: &SlotPickPolicy) -> Vec<RotationSlot> {
    if !policy.use_affinity {
        return candidates.to_vec();
    }
    let names: Vec<String> = candidates
        .iter()
        .map(|slot| slot.slot.name.clone())
        .collect();
    let ranked = crate::credential_pool::slots::rendezvous_order(
        &names,
        &policy.affinity_key,
        crate::credential_pool::rotation_stream::sha256_slot_hasher,
    );
    ranked
        .iter()
        .filter_map(|name| {
            candidates
                .iter()
                .find(|slot| &slot.slot.name == name)
                .cloned()
        })
        .collect()
}

/// The pin when present, else the first account of the strategy's order with the user's order applied, preferring an
/// account with headroom when the policy carries limit readings.
pub fn pick_rotation_slot(
    candidates: &[RotationSlot],
    policy: &SlotPickPolicy,
) -> Option<RotationSlot> {
    if let Some(pinned) = candidates.iter().find(|slot| slot.slot.pinned) {
        return Some(pinned.clone());
    }
    let ordered = order_rotation_slots(candidates, policy);
    let preference = match &policy.headroom {
        Some(headroom) => headroom.clone(),
        None => return ordered.into_iter().next(),
    };
    prefer_headroom(&ordered, &preference).into_iter().next()
}

/// The account a session's next streamed request starts on, for callers that send a resolved key outside the rotation
/// stream (compaction, /btw, look-at, cache keepalive). It is the stream's own first pick: the same candidates
/// (unblocked accounts, else the rate-limited one due back first within the probe horizon) and the same order. When
/// the stream would refuse, this returns the stream's refusal, so an auxiliary request never authenticates as an
/// account the stream would not use.
pub fn select_session_slot(
    slots: &[RotationSlot],
    policy: &SlotPickPolicy,
    now: u64,
    provider_id: Option<&str>,
) -> Result<Option<RotationSlot>, CredentialFailoverError> {
    if slots.is_empty() {
        return Ok(None);
    }
    let run_slots: Vec<RunSlot> = slots.iter().map(|slot| slot.slot.clone()).collect();
    let candidates = attempt_candidates(&run_slots, &[], now);
    if candidates.is_empty() {
        return Err(no_slots_error(&run_slots, now, provider_id));
    }
    let pool: Vec<RotationSlot> = candidates
        .iter()
        .filter_map(|candidate| {
            slots
                .iter()
                .find(|slot| slot.slot.name == candidate.name)
                .cloned()
        })
        .collect();
    Ok(pick_rotation_slot(&pool, policy))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credential_pool::rotation_stream::RotationLane;

    const NOW: u64 = 1_793_318_400_000;

    fn slot(name: &str) -> RotationSlot {
        RotationSlot {
            slot: RunSlot {
                name: name.to_owned(),
                ..RunSlot::default()
            },
            lane: RotationLane::Stored,
            env_key: None,
            env_var_name: None,
            stored_revision: None,
            material_revision: None,
        }
    }

    fn blocked(name: &str, until: u64) -> RotationSlot {
        RotationSlot {
            slot: RunSlot {
                name: name.to_owned(),
                blocked_until: Some(until),
                block_reason: Some("rate_limit".into()),
                ..RunSlot::default()
            },
            ..slot(name)
        }
    }

    fn policy() -> SlotPickPolicy {
        SlotPickPolicy {
            affinity_key: "session".into(),
            use_affinity: true,
            ..SlotPickPolicy::default()
        }
    }

    fn picked(slots: &[RotationSlot], policy: &SlotPickPolicy) -> Option<String> {
        pick_rotation_slot(slots, policy).map(|slot| slot.slot.name)
    }

    #[test]
    fn a_pin_wins_then_fill_first_then_the_rendezvous_winner() {
        let mut pinned = slot("gamma");
        pinned.slot.pinned = true;
        let pool = vec![slot("alpha"), slot("beta"), slot("gamma")];
        assert_eq!(
            picked(&[slot("alpha"), pinned.clone()], &policy()).as_deref(),
            Some("gamma")
        );
        let fill_first = SlotPickPolicy {
            strategy: Some(AccountStrategy::FillFirst),
            ..policy()
        };
        assert_eq!(picked(&pool, &fill_first).as_deref(), Some("alpha"));
        let order = vec!["beta".to_owned()];
        let ordered = SlotPickPolicy {
            order: Some(order),
            strategy: Some(AccountStrategy::FillFirst),
            ..policy()
        };
        assert_eq!(picked(&pool, &ordered).as_deref(), Some("beta"));
        assert!(pick_rotation_slot(&[], &policy()).is_none());
        let no_affinity = SlotPickPolicy {
            use_affinity: false,
            ..SlotPickPolicy::default()
        };
        assert_eq!(picked(&pool, &no_affinity).as_deref(), Some("alpha"));
    }

    #[test]
    fn a_session_slot_skips_a_blocked_account_and_refuses_an_all_blocked_pool() {
        let pool = vec![slot("alpha"), blocked("beta", NOW + 3_600_000)];
        let fill_first = SlotPickPolicy {
            strategy: Some(AccountStrategy::FillFirst),
            ..policy()
        };
        assert_eq!(
            select_session_slot(&pool, &fill_first, NOW, Some("p"))
                .expect("session slot")
                .map(|slot| slot.slot.name)
                .as_deref(),
            Some("alpha")
        );
        let all_blocked = vec![
            blocked("alpha", NOW + 7_200_000),
            blocked("beta", NOW + 14_400_000),
        ];
        let refused = select_session_slot(&all_blocked, &fill_first, NOW, Some("p"))
            .expect_err("no slot can serve");
        assert!(
            refused.detail.contains("No credential slots available"),
            "{}",
            refused.detail
        );
        assert_eq!(refused.retry_at, Some(NOW + 7_200_000));
        assert!(
            select_session_slot(&[], &fill_first, NOW, Some("p"))
                .expect("empty pool")
                .is_none()
        );
    }

    #[test]
    fn a_near_limit_reset_still_probes_its_slot_for_a_session() {
        let pool = vec![
            blocked("alpha", NOW + 60_000),
            blocked("beta", NOW + 7_200_000),
        ];
        let fill_first = SlotPickPolicy {
            strategy: Some(AccountStrategy::FillFirst),
            ..policy()
        };
        assert_eq!(
            select_session_slot(&pool, &fill_first, NOW, Some("p"))
                .expect("cooling probe")
                .map(|slot| slot.slot.name)
                .as_deref(),
            Some("alpha")
        );
    }

    #[test]
    fn headroom_moves_the_pick_and_the_memory_is_read_back_per_repository() {
        use crate::subscription_limits::limit_store::AccountLimits;
        use crate::subscription_limits::limit_windows::LimitWindow;
        let headroom = HeadroomPreference {
            provider: "p".into(),
            limits: vec![AccountLimits {
                provider: "p".into(),
                account: "alpha".into(),
                windows: vec![LimitWindow {
                    id: "quota".into(),
                    label: "5h".into(),
                    window_minutes: None,
                    used_percent: 99.0,
                    resets_at: None,
                }],
                reported_at: "2026-10-30T00:00:00.000Z".into(),
                plan: None,
                error: None,
            }],
            now: NOW as i64,
            ..HeadroomPreference::default()
        };
        let pool = vec![slot("alpha"), slot("beta")];
        let with_headroom = SlotPickPolicy {
            headroom: Some(headroom),
            strategy: Some(AccountStrategy::FillFirst),
            ..policy()
        };
        assert_eq!(picked(&pool, &with_headroom).as_deref(), Some("beta"));
        assert_eq!(order_rotation_slots(&pool, &with_headroom).len(), 2);

        let directory = tempfile::tempdir().expect("tempdir");
        let repository =
            CredentialSlotRepository::new(&directory.path().join("pool.json").to_string_lossy());
        remember_headroom_account(&repository, "p", "session", "beta");
        assert_eq!(
            remembered_headroom_account(&repository, "p", "session").as_deref(),
            Some("beta")
        );
        assert_eq!(remembered_headroom_account(&repository, "p", "other"), None);
    }
}
