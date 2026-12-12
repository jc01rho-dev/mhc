//! Writes and rollback for a CLI-owned login, scoped to the exact account dir.

use crate::{
    accounts::{AccountSlot, AccountSource, AccountStore, ClaudeCliAccountProfile},
    claude_cli_auth_status::ClaudeCliProfile,
};
use maho_ai::auth::types::OAuthCredential;
use serde_json::Value;

pub(crate) fn signed_in_slot(
    previous: Option<&AccountSlot>,
    name: String,
    dir_id: String,
    profile: ClaudeCliProfile,
) -> AccountSlot {
    let at = serde_json::Number::from(maho_ai::utils::diagnostics::now_ms());
    AccountSlot {
        name,
        display_name: previous.and_then(|slot| slot.display_name.clone()),
        source: AccountSource::Login,
        store: Some(AccountStore::ClaudeCli),
        dir_id: Some(dir_id),
        signed_in_at: Some(at.clone()),
        profile: Some(ClaudeCliAccountProfile {
            email: profile.email,
            org_id: profile.org_id,
            org_name: profile.org_name,
            subscription_type: profile.subscription_type,
            checked_at: Some(at),
        }),
        model_blocks: previous.and_then(|slot| slot.model_blocks.clone()),
        ..Default::default()
    }
}

/// The same Claude account: one email (case-insensitive) in one organization, by id when both have it.
fn same_claude_account(held: &ClaudeCliAccountProfile, signed_in: &ClaudeCliProfile) -> bool {
    let (Some(held_email), Some(email)) = (held.email.as_deref(), signed_in.email.as_deref())
    else {
        return false;
    };
    if held_email.to_lowercase() != email.to_lowercase() {
        return false;
    }
    match (held.org_id.as_deref(), signed_in.org_id.as_deref()) {
        (Some(held_org), Some(org)) => held_org == org,
        _ => held.org_name == signed_in.org_name,
    }
}

/// The name of another slot that already holds the account a login under `name` signed in as (senpi#3928). A
/// slot without a known email never matches, so an unproven identity never refuses a login.
pub(crate) fn connected_as(
    accounts: &[AccountSlot],
    name: &str,
    profile: &ClaudeCliProfile,
) -> Option<String> {
    accounts
        .iter()
        .find(|slot| {
            slot.name != name
                && matches!(slot.store, Some(AccountStore::ClaudeCli))
                && slot
                    .profile
                    .as_ref()
                    .is_some_and(|held| same_claude_account(held, profile))
        })
        .map(|slot| slot.name.clone())
}

pub(crate) fn with_slot(
    credential: OAuthCredential,
    slot: &AccountSlot,
) -> anyhow::Result<OAuthCredential> {
    let mut accounts = crate::accounts::stored_slots(&credential)?;
    match accounts
        .iter_mut()
        .find(|candidate| candidate.name == slot.name)
    {
        Some(candidate) => *candidate = slot.clone(),
        None => accounts.push(slot.clone()),
    }
    Ok(credential.with_extra("accounts", serde_json::to_value(accounts)?))
}

pub(crate) fn with_check(
    credential: OAuthCredential,
    slot: &AccountSlot,
    check: Value,
    profile: Option<ClaudeCliAccountProfile>,
) -> anyhow::Result<OAuthCredential> {
    let mut accounts = crate::accounts::stored_slots(&credential)?;
    if let Some(candidate) = accounts
        .iter_mut()
        .find(|candidate| same_login(candidate, slot))
    {
        candidate.check = Some(check);
        if let Some(mut profile) = profile
            && crate::claude_cli_token_source::profile_changed(candidate.profile.as_ref(), &profile)
        {
            profile.checked_at = Some(maho_ai::utils::diagnostics::now_ms().into());
            candidate.profile = Some(profile);
        }
    }
    Ok(credential.with_extra("accounts", serde_json::to_value(accounts)?))
}

fn same_login(current: &AccountSlot, written: &AccountSlot) -> bool {
    current.name == written.name && current.is_claude_cli() && current.dir_id == written.dir_id
}

pub(crate) fn without_this_login(
    credential: OAuthCredential,
    written: &AccountSlot,
    previous: Option<&AccountSlot>,
) -> anyhow::Result<OAuthCredential> {
    let mut accounts = crate::accounts::stored_slots(&credential)?;
    let Some(index) = accounts
        .iter()
        .position(|candidate| same_login(candidate, written))
    else {
        return Ok(credential);
    };
    if let Some(previous) = previous {
        const LOGIN_FIELDS: &[&str] =
            &["dirId", "signedInAt", "profile", "check", "signInRequired"];
        let mut current = serde_json::to_value(&accounts[index])?;
        let ours = serde_json::to_value(written)?;
        let before = serde_json::to_value(previous)?;
        let (Value::Object(restored), Value::Object(ours), Value::Object(before)) =
            (&mut current, ours, before)
        else {
            anyhow::bail!("Claude account slot was not serialized as an object");
        };
        for key in ours
            .keys()
            .chain(before.keys())
            .map(String::as_str)
            .chain(LOGIN_FIELDS.iter().copied())
        {
            if LOGIN_FIELDS.contains(&key) || restored.get(key) == ours.get(key) {
                if let Some(value) = before.get(key) {
                    restored.insert(key.to_owned(), value.clone());
                } else {
                    restored.remove(key);
                }
            }
        }
        accounts[index] = serde_json::from_value(current)?;
    } else {
        accounts.remove(index);
    }
    Ok(credential.with_extra("accounts", serde_json::to_value(accounts)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::{empty_credential, stored_slots};

    #[test]
    fn rollback_restores_login_bound_fields_but_preserves_concurrent_account_changes() {
        let old = AccountSlot {
            name: "work".into(),
            store: Some(AccountStore::ClaudeCli),
            dir_id: Some("old".into()),
            profile: Some(ClaudeCliAccountProfile {
                subscription_type: Some("old plan".into()),
                ..Default::default()
            }),
            check: Some(serde_json::json!({"outcome":"ok"})),
            ..Default::default()
        };
        let written = signed_in_slot(
            Some(&old),
            "work".into(),
            "fresh".into(),
            ClaudeCliProfile::default(),
        );
        let mut concurrent = written.clone();
        concurrent.display_name = Some("Renamed while signing in".into());
        concurrent.blocked_until = Some(200.0);
        concurrent.block_reason = Some("rate_limit".into());
        concurrent.check = Some(serde_json::json!({"outcome":"failed"}));
        let pool = with_slot(empty_credential(), &concurrent).expect("concurrent write");
        let restored = without_this_login(pool, &written, Some(&old)).expect("rollback");
        let slots = stored_slots(&restored).expect("slots");
        let slot = &slots[0];
        assert_eq!(slot.dir_id, old.dir_id);
        assert_eq!(slot.profile, old.profile);
        assert_eq!(slot.check, old.check);
        assert_eq!(slot.display_name, concurrent.display_name);
        assert_eq!(slot.blocked_until, concurrent.blocked_until);
        assert_eq!(slot.block_reason, concurrent.block_reason);
    }

    fn cli_slot(name: &str, email: &str, org_id: Option<&str>, org_name: &str) -> AccountSlot {
        AccountSlot {
            name: name.into(),
            store: Some(AccountStore::ClaudeCli),
            profile: Some(ClaudeCliAccountProfile {
                email: Some(email.into()),
                org_id: org_id.map(str::to_owned),
                org_name: Some(org_name.into()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn signed_in_as(email: Option<&str>, org_id: Option<&str>, org_name: &str) -> ClaudeCliProfile {
        ClaudeCliProfile {
            email: email.map(str::to_owned),
            org_id: org_id.map(str::to_owned),
            org_name: Some(org_name.into()),
            subscription_type: None,
        }
    }

    // senpi 4436-login-via-cli.test.ts "senpi#3928 adding an account that is already connected".
    #[test]
    fn a_login_as_an_account_another_slot_holds_names_that_slot() {
        let accounts = [cli_slot(
            "default",
            "User@Example.com",
            Some("org-fixture"),
            "Fixture Org",
        )];
        let same = signed_in_as(Some("user@example.com"), Some("org-fixture"), "Fixture Org");
        assert_eq!(
            connected_as(&accounts, "account-2", &same).as_deref(),
            Some("default")
        );
        assert_eq!(connected_as(&accounts, "default", &same), None);
        let other_org = signed_in_as(Some("user@example.com"), Some("org-other"), "Other Org");
        assert_eq!(connected_as(&accounts, "account-2", &other_org), None);
        let unknown = signed_in_as(None, Some("org-fixture"), "Fixture Org");
        assert_eq!(connected_as(&accounts, "account-2", &unknown), None);
        let by_name = [cli_slot("default", "user@example.com", None, "Fixture Org")];
        assert_eq!(
            connected_as(&by_name, "account-2", &same).as_deref(),
            Some("default")
        );
    }

    #[test]
    fn stale_rollback_and_probe_cannot_change_a_replacement_login() {
        let losing = signed_in_slot(
            None,
            "work".into(),
            "losing".into(),
            ClaudeCliProfile::default(),
        );
        let winner = signed_in_slot(
            None,
            "work".into(),
            "winner".into(),
            ClaudeCliProfile::default(),
        );
        let pool = with_slot(empty_credential(), &winner).expect("winner");
        let stale_check = serde_json::json!({"outcome":"failed"});
        assert_eq!(
            with_check(pool.clone(), &losing, stale_check, None).expect("stale check"),
            pool,
        );
        assert_eq!(
            without_this_login(pool.clone(), &losing, None).expect("stale rollback"),
            pool,
        );
    }
}
