//! Port of senpi `anthropic-subscription/limit-recheck.ts`.

use std::{
    collections::{HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, PoisonError},
};

use maho_ai::types::{Context, Message};
use maho_core::subscription_limits::limit_store::subscription_limits;
use maho_core::subscription_limits::usage_capacity::account_windows_since;

use crate::{accounts::AccountSlot, auth_lane::PROVIDER_ID};

pub type RecheckedAccounts = Arc<Mutex<HashSet<String>>>;

struct SessionTurn {
    agent_dir: PathBuf,
    session: String,
    message: (usize, i64),
    accounts: RecheckedAccounts,
}

const MAX_SESSIONS: usize = 256;
static TURNS: LazyLock<Mutex<VecDeque<SessionTurn>>> = LazyLock::new(Default::default);

/// Native main requests do not carry the host's person-turn identity. Use the latest user
/// message's ordinal and timestamp, stable over tool continuations and retries of that message.
pub(crate) fn accounts_for_turn(
    agent_dir: &Path,
    session: Option<&str>,
    context: &Context,
) -> Option<RecheckedAccounts> {
    let session = session?;
    let users = context.messages.iter().filter_map(|message| match message {
        Message::User(user) => Some(user.timestamp),
        _ => None,
    });
    let message = users.enumerate().last()?;
    let mut turns = TURNS.lock().unwrap_or_else(PoisonError::into_inner);
    let existing = turns
        .iter()
        .position(|turn| turn.agent_dir == agent_dir && turn.session == session)
        .and_then(|index| turns.remove(index))
        .filter(|turn| turn.message == message);
    let turn = existing.unwrap_or_else(|| SessionTurn {
        agent_dir: agent_dir.to_owned(),
        session: session.to_owned(),
        message,
        accounts: RecheckedAccounts::default(),
    });
    let accounts = turn.accounts.clone();
    turns.push_back(turn);
    if turns.len() > MAX_SESSIONS {
        turns.pop_front();
    }
    Some(accounts)
}

/// Only an account-wide rate-limit block with no newer successful usage reading can be rechecked.
pub(crate) fn recheck_selection(
    accounts: &[AccountSlot],
    attempted: &HashSet<String>,
    now: f64,
) -> Vec<AccountSlot> {
    let evidence = subscription_limits().snapshot();
    accounts
        .iter()
        .cloned()
        .map(|mut account| {
            let newer_usage = account.blocked_at.is_some_and(|blocked_at| {
                evidence.iter().any(|entry| {
                    entry.provider == PROVIDER_ID
                        && entry.account == account.name
                        && !account_windows_since(entry, blocked_at).is_empty()
                })
            });
            if !attempted.contains(&account.name)
                && account.block_reason.as_deref() == Some("rate_limit")
                && account.blocked_until.is_some_and(|until| until > now)
                && !newer_usage
            {
                account.block_reason = None;
                account.blocked_until = None;
                account.blocked_at = None;
            }
            account
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_core::subscription_limits::limit_windows::LimitWindow;

    fn slot(name: &str, blocked_at: f64) -> AccountSlot {
        AccountSlot {
            name: name.into(),
            blocked_until: Some(blocked_at + 3_600_000.0),
            block_reason: Some("rate_limit".into()),
            blocked_at: Some(blocked_at),
            ..Default::default()
        }
    }

    /// senpi#9060: a reading newer than the hold but only about a model window does not make the
    /// account hold stale, so the half-open recheck still runs.
    #[test]
    fn a_model_only_newer_reading_does_not_hold_an_account_block() {
        let now = 1_793_000_000_000_i64;
        let account = slot("recheck-9074-model-only", now as f64);
        let entry_at = chrono::DateTime::from_timestamp_millis(now + 1).unwrap();
        subscription_limits().record(
            PROVIDER_ID,
            &account.name,
            &[LimitWindow {
                id: "claude:7d_fable".into(),
                label: "7d fable".into(),
                window_minutes: Some(10080),
                used_percent: 100.0,
                resets_at: Some("2026-12-25T00:00:00.000Z".into()),
            }],
            entry_at,
        );
        let rechecked = recheck_selection(
            std::slice::from_ref(&account),
            &HashSet::new(),
            now as f64 + 2.0,
        );
        assert_eq!(rechecked[0].block_reason, None);

        let account = slot("recheck-9074-account", now as f64);
        subscription_limits().record(
            PROVIDER_ID,
            &account.name,
            &[LimitWindow {
                id: "claude:5h".into(),
                label: "5h".into(),
                window_minutes: Some(300),
                used_percent: 20.0,
                resets_at: None,
            }],
            entry_at,
        );
        let kept = recheck_selection(&[account], &HashSet::new(), now as f64 + 2.0);
        assert_eq!(kept[0].block_reason.as_deref(), Some("rate_limit"));
    }
}
