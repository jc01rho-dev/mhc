//! Port of senpi packages/ai/src/provider-diagnostic-account-pool.ts (senpi#8286).
//!
//! A pool refusal's per-account detail: every blocked account (name, reason, until when) plus the typed
//! next step. Bounded on its own so the flat diagnostic keeps its byte budget; a detail that fails any
//! check drops the whole pool detail rather than reaching a terminal or a log half-validated.

use serde::{Deserialize, Serialize};

/// One account of a pool that refused a request locally: its name, why it is out, and until when
/// (absent: until someone acts).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountPoolBlockedAccount {
    pub name: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_until: Option<i64>,
}

/// What the user can do about a refused pool (senpi#8286), in this precedence: wait until the soonest
/// account that comes back on its own is available again; sign in again when every block is a failed
/// login; otherwise unblock or reset the named account, which nothing brings back by itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum AccountPoolNextStep {
    Wait { resets_at: i64 },
    Relogin { accounts: Vec<String> },
    Unblock { account: String },
}

/// The per-account detail a pool refusal's diagnostic carries beside its pool-level category and code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountPoolDiagnostic {
    pub accounts: Vec<AccountPoolBlockedAccount>,
    pub next_step: AccountPoolNextStep,
}

/// Whether `code` is one a pool refusal is minted with; only those may carry `accountPool`.
pub fn is_account_pool_code(code: &str) -> bool {
    matches!(
        code,
        "account_pool_blocked" | "account_pool_auth_blocked" | "account_pool_unavailable"
    )
}

const MAX_ACCOUNTS: usize = 16;
const MAX_NAME_CHARACTERS: usize = 64;
const AUTH_REASON: &str = "auth_error";

fn valid_reason(reason: &str) -> bool {
    let mut chars = reason.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() => {}
        _ => return false,
    }
    reason.len() <= 32 && chars.all(|c| c.is_ascii_lowercase() || c == '_')
}

/// Account names are local labels; a control character in one never reaches a terminal or a log.
fn valid_account_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= MAX_NAME_CHARACTERS
        && !name
            .chars()
            .any(|c| (c as u32) < 0x20 || (c as u32) == 0x7f)
}

fn valid_resets_at(value: i64) -> bool {
    value > 946_684_800_000 && value < 4_102_444_800_000
}

/// The next step for `accounts`; `resets_at` is the soonest time an account comes back on its own, when
/// one does. A refusal that names no account has no next step.
pub fn account_pool_next_step(
    accounts: &[AccountPoolBlockedAccount],
    resets_at: Option<i64>,
) -> Option<AccountPoolNextStep> {
    let first = accounts.first()?;
    if let Some(resets_at) = resets_at {
        return Some(AccountPoolNextStep::Wait { resets_at });
    }
    if accounts.iter().all(|a| a.reason == AUTH_REASON) {
        return Some(AccountPoolNextStep::Relogin {
            accounts: accounts.iter().map(|a| a.name.clone()).collect(),
        });
    }
    let manual = accounts
        .iter()
        .find(|a| a.reason != AUTH_REASON && a.blocked_until.is_none())
        .or_else(|| accounts.iter().find(|a| a.reason != AUTH_REASON))
        .unwrap_or(first);
    Some(AccountPoolNextStep::Unblock {
        account: manual.name.clone(),
    })
}

/// The pool detail a refusal carries: none when it names no account, or when the pool is larger than the bound
/// [`parse_account_pool_diagnostic`] keeps, so an oversized pool still carries its flat category, code and reset.
pub fn account_pool_detail(
    accounts: Vec<AccountPoolBlockedAccount>,
    resets_at: Option<i64>,
) -> Option<AccountPoolDiagnostic> {
    if accounts.len() > MAX_ACCOUNTS {
        return None;
    }
    let next_step = account_pool_next_step(&accounts, resets_at)?;
    Some(AccountPoolDiagnostic {
        accounts,
        next_step,
    })
}

fn parse_account(value: &serde_json::Value) -> Option<AccountPoolBlockedAccount> {
    let object = value.as_object()?;
    let name = object.get("name")?.as_str()?;
    let reason = object.get("reason")?.as_str()?;
    if !valid_account_name(name) || !valid_reason(reason) {
        return None;
    }
    let blocked_until = match object.get("blockedUntil") {
        None | Some(serde_json::Value::Null) => None,
        Some(until) => {
            let until = until.as_i64()?;
            if !valid_resets_at(until) {
                return None;
            }
            Some(until)
        }
    };
    Some(AccountPoolBlockedAccount {
        name: name.to_owned(),
        reason: reason.to_owned(),
        blocked_until,
    })
}

fn parse_next_step(
    value: &serde_json::Value,
    names: &std::collections::HashSet<String>,
) -> Option<AccountPoolNextStep> {
    let object = value.as_object()?;
    match object.get("kind")?.as_str()? {
        "wait" => {
            let resets_at = object.get("resetsAt")?.as_i64()?;
            valid_resets_at(resets_at).then_some(AccountPoolNextStep::Wait { resets_at })
        }
        "relogin" => {
            let listed = object.get("accounts")?.as_array()?;
            // Bounded like the account list itself, with no duplicates: a crafted array must not force
            // unbounded allocation while being validated (senpi#8286 review LOW 1).
            if listed.is_empty() || listed.len() > MAX_ACCOUNTS {
                return None;
            }
            let mut seen = std::collections::HashSet::new();
            let mut accounts = Vec::with_capacity(listed.len());
            for entry in listed {
                let name = entry.as_str()?;
                if !names.contains(name) || !seen.insert(name.to_owned()) {
                    return None;
                }
                accounts.push(name.to_owned());
            }
            Some(AccountPoolNextStep::Relogin { accounts })
        }
        "unblock" => {
            let account = object.get("account")?.as_str()?;
            names
                .contains(account)
                .then(|| AccountPoolNextStep::Unblock {
                    account: account.to_owned(),
                })
        }
        _ => None,
    }
}

/// A fresh, bounded copy of a pool detail that crossed a boundary, or `None` when any part is invalid.
pub fn parse_account_pool_diagnostic(value: &serde_json::Value) -> Option<AccountPoolDiagnostic> {
    let object = value.as_object()?;
    let raw_accounts = object.get("accounts")?.as_array()?;
    if raw_accounts.is_empty() || raw_accounts.len() > MAX_ACCOUNTS {
        return None;
    }
    let mut accounts = Vec::with_capacity(raw_accounts.len());
    let mut names: std::collections::HashSet<String> = std::collections::HashSet::new();
    for raw in raw_accounts {
        let account = parse_account(raw)?;
        if !names.insert(account.name.clone()) {
            return None;
        }
        accounts.push(account);
    }
    let next_step = parse_next_step(object.get("nextStep")?, &names)?;
    Some(AccountPoolDiagnostic {
        accounts,
        next_step,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const UNTIL: i64 = 1_795_359_840_000;

    fn sample_accounts() -> Vec<AccountPoolBlockedAccount> {
        vec![
            AccountPoolBlockedAccount {
                name: "t".into(),
                reason: "rate_limit".into(),
                blocked_until: Some(UNTIL),
            },
            AccountPoolBlockedAccount {
                name: "l".into(),
                reason: "auth_error".into(),
                blocked_until: None,
            },
        ]
    }

    #[test]
    fn serialize_then_parse_round_trips_through_the_wire_names() {
        // HIGH regression: `next_step` must serialize as `nextStep` or the re-parse in
        // `finish_provider_diagnostic` drops every pool diagnostic.
        let pool = AccountPoolDiagnostic {
            accounts: sample_accounts(),
            next_step: AccountPoolNextStep::Wait { resets_at: UNTIL },
        };
        let wire = serde_json::to_value(&pool).expect("serialize");
        assert_eq!(wire["nextStep"]["kind"], json!("wait"));
        assert_eq!(wire["nextStep"]["resetsAt"], json!(UNTIL));
        assert!(wire.get("next_step").is_none());
        let reparsed = parse_account_pool_diagnostic(&wire).expect("reparse");
        assert_eq!(reparsed, pool);
        // And through the full diagnostic sanitizer, which re-parses via `finish_provider_diagnostic`.
        let diagnostic =
            crate::types::sanitize_provider_diagnostic(&crate::types::ProviderDiagnostic {
                category: crate::types::ProviderDiagnosticCategory::RateLimit,
                http_status: None,
                code: Some("account_pool_blocked".into()),
                evidence: crate::types::ProviderDiagnosticEvidence::StructuredCode,
                resets_at: Some(UNTIL),
                account_pool: Some(pool.clone()),
            })
            .expect("pool diagnostic survives sanitize");
        assert_eq!(diagnostic.account_pool, Some(pool));
    }

    #[test]
    fn parse_bounds_the_relogin_list_and_rejects_duplicate_names() {
        let many = (0..17).map(|i| json!(format!("a{i}"))).collect::<Vec<_>>();
        let accounts = (0..17)
            .map(|i| json!({"name": format!("a{i}"), "reason": "auth_error"}))
            .collect::<Vec<_>>();
        // 17 accounts is already over the account cap; a relogin list longer than the cap is rejected too.
        let oversized =
            json!({"accounts": accounts, "nextStep": {"kind": "relogin", "accounts": many}});
        assert!(parse_account_pool_diagnostic(&oversized).is_none());
        let dup_accounts = json!({
            "accounts": [
                {"name": "a", "reason": "auth_error"},
                {"name": "a", "reason": "auth_error"}
            ],
            "nextStep": {"kind": "relogin", "accounts": ["a"]}
        });
        assert!(parse_account_pool_diagnostic(&dup_accounts).is_none());
        let dup_relogin = json!({
            "accounts": [{"name": "a", "reason": "auth_error"}],
            "nextStep": {"kind": "relogin", "accounts": ["a", "a"]}
        });
        assert!(parse_account_pool_diagnostic(&dup_relogin).is_none());
    }

    #[test]
    fn next_step_precedence_waits_relogs_then_unblocks() {
        assert_eq!(
            account_pool_next_step(&sample_accounts(), Some(UNTIL)),
            Some(AccountPoolNextStep::Wait { resets_at: UNTIL })
        );
        let logins = vec![
            AccountPoolBlockedAccount {
                name: "l".into(),
                reason: "auth_error".into(),
                blocked_until: None,
            },
            AccountPoolBlockedAccount {
                name: "m".into(),
                reason: "auth_error".into(),
                blocked_until: None,
            },
        ];
        assert_eq!(
            account_pool_next_step(&logins, None),
            Some(AccountPoolNextStep::Relogin {
                accounts: vec!["l".into(), "m".into()]
            })
        );
        let billing = AccountPoolBlockedAccount {
            name: "b".into(),
            reason: "billing".into(),
            blocked_until: None,
        };
        assert_eq!(
            account_pool_next_step(&[logins[0].clone(), billing], None),
            Some(AccountPoolNextStep::Unblock {
                account: "b".into()
            })
        );
        assert_eq!(account_pool_next_step(&[], Some(UNTIL)), None);
    }

    #[test]
    fn parse_rejects_control_names_bad_reasons_and_strangers() {
        let good = json!({
            "accounts": [
                {"name": "work", "reason": "rate_limit", "blockedUntil": UNTIL},
                {"name": "home", "reason": "auth_error"}
            ],
            "nextStep": {"kind": "wait", "resetsAt": UNTIL}
        });
        assert!(parse_account_pool_diagnostic(&good).is_some());
        let stranger = json!({
            "accounts": [{"name": "work", "reason": "rate_limit", "blockedUntil": UNTIL}],
            "nextStep": {"kind": "unblock", "account": "stranger"}
        });
        assert!(parse_account_pool_diagnostic(&stranger).is_none());
        let control = json!({
            "accounts": [{"name": "a\u{001b}[31m", "reason": "rate_limit"}],
            "nextStep": {"kind": "unblock", "account": "a"}
        });
        assert!(parse_account_pool_diagnostic(&control).is_none());
        let bad_reason = json!({
            "accounts": [{"name": "a", "reason": "Rate Limit!"}],
            "nextStep": {"kind": "unblock", "account": "a"}
        });
        assert!(parse_account_pool_diagnostic(&bad_reason).is_none());
        let empty = json!({"accounts": [], "nextStep": {"kind": "wait", "resetsAt": UNTIL}});
        assert!(parse_account_pool_diagnostic(&empty).is_none());
    }

    /// senpi#8286 review: a pool larger than the detail bound carries no detail, so its flat diagnostic survives.
    #[test]
    fn the_pool_detail_is_omitted_past_the_account_bound_and_without_accounts() {
        let detail = account_pool_detail(sample_accounts(), Some(UNTIL)).expect("pool detail");
        assert_eq!(detail.accounts, sample_accounts());
        assert_eq!(
            detail.next_step,
            AccountPoolNextStep::Wait { resets_at: UNTIL }
        );
        assert_eq!(account_pool_detail(Vec::new(), Some(UNTIL)), None);
        let oversized = (0..=MAX_ACCOUNTS)
            .map(|index| AccountPoolBlockedAccount {
                name: format!("acct-{index}"),
                reason: "rate_limit".into(),
                blocked_until: Some(UNTIL),
            })
            .collect();
        assert_eq!(account_pool_detail(oversized, Some(UNTIL)), None);
    }
}
