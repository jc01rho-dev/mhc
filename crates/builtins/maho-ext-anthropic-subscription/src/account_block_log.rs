//! Port of senpi `anthropic-subscription/account-block-log.ts`.

use std::path::Path;

use serde_json::{Map, json};

use crate::accounts::AccountSlot;

const MAX_DETAIL_CHARS: usize = 200;

pub(crate) struct AccountFailoverRecord<'a> {
    pub from: &'a str,
    pub to: &'a str,
    pub reason: &'a str,
    pub detail: &'a str,
}

/// Writes one `account_failover` line to session.log for every switch to another account, with the classified
/// reason and the start of the error, so a switch whose kind has no block (a login this process could not read)
/// still has a recorded cause (senpi#8570). Accounts are named by seat digest only.
pub(crate) fn log_account_failover(agent_dir: &Path, record: AccountFailoverRecord<'_>) {
    let error: String = record.detail.chars().take(MAX_DETAIL_CHARS).collect();
    let data = Map::from_iter([
        (
            "from".into(),
            json!(crate::seat_digest::seat_digest(
                record.from,
                Some(agent_dir)
            )),
        ),
        (
            "to".into(),
            json!(crate::seat_digest::seat_digest(record.to, Some(agent_dir))),
        ),
        ("reason".into(), json!(record.reason)),
        ("error".into(), json!(error)),
    ]);
    maho_core::session_log::SessionLogger::create(
        Some(&agent_dir.to_string_lossy()),
        Default::default(),
    )
    .info("account_failover", Some(&data));
}

pub(crate) fn log_account_blocked(
    agent_dir: &Path,
    account: &AccountSlot,
    until: Option<f64>,
    shared: bool,
) {
    // Use the native session logger's allowlisted keys. Never pass raw provider errors: they
    // can contain account identities or credentials in arbitrary formats.
    let mut data = Map::from_iter([
        (
            "actor".into(),
            json!(crate::seat_digest::seat_digest(
                &account.name,
                Some(agent_dir)
            )),
        ),
        (
            "reason".into(),
            json!(account.block_reason.as_deref().unwrap_or("model_limit")),
        ),
        (
            "source".into(),
            json!(if shared { "shared" } else { "session" }),
        ),
    ]);
    if let Some(until) = until {
        data.insert("to".into(), json!(crate::model_blocks::iso_ms(until)));
    }
    maho_core::session_log::SessionLogger::create(
        Some(&agent_dir.to_string_lossy()),
        Default::default(),
    )
    .info("account_blocked", Some(&data));
}
