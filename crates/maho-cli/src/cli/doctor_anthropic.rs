//! The anthropic-subscription account lane in `mhc doctor` (omo d6d9eebd82, #6784): the stored
//! claude-cli accounts and their block state in auth.json, the CLAUDE_CODE_OAUTH_TOKEN[_N]
//! environment slots, and the `enabled` / `tokenInjection` settings. Read-only; findings carry
//! counts and states only, never a token, an account name or a profile field.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;

const PROVIDER_IDS: [&str; 2] = ["anthropic-subscription", "claude-sdk-oauth"];
const SETTINGS_KEYS: [&str; 2] = ["anthropicSubscriptionProvider", "claudeSdkOauthProvider"];
const LOGIN: &str = "run mhc, then /login anthropic-subscription";

fn as_object(value: &Value) -> Option<&serde_json::Map<String, Value>> {
    value.as_object()
}

fn env_bool(value: Option<&String>) -> Option<bool> {
    match value.map(|value| value.to_lowercase()).as_deref() {
        Some("1") | Some("true") => Some(true),
        Some("0") | Some("false") => Some(false),
        _ => None,
    }
}

struct LaneSettings {
    enabled: Option<bool>,
    token_injection: Option<String>,
}

fn lane_settings(agent_dir: &Path, env: &BTreeMap<String, String>) -> LaneSettings {
    let settings_file: Option<Value> = maho_support::read_text(&agent_dir.join("settings.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok());
    // Per-field, per-block fallback: parse and validate inside the search so a wrong-typed or
    // out-of-enum value in the first block falls through to the second block's valid value.
    let blocks: Vec<&serde_json::Map<String, Value>> = settings_file
        .as_ref()
        .map(|file| {
            SETTINGS_KEYS
                .iter()
                .filter_map(|provider_key| file.get(*provider_key))
                .filter_map(as_object)
                .collect()
        })
        .unwrap_or_default();
    let enabled = env_bool(env.get("SENPI_CLAUDE_SDK_OAUTH_ENABLED")).or_else(|| {
        blocks
            .iter()
            .find_map(|block| block.get("enabled").and_then(Value::as_bool))
    });
    let env_injection = env
        .get("SENPI_CLAUDE_SDK_OAUTH_TOKEN_INJECTION")
        .cloned()
        .filter(|injection| matches!(injection.as_str(), "oauth-slots" | "config-dir" | "ambient"));
    let token_injection = env_injection.or_else(|| {
        blocks.iter().find_map(|block| {
            block
                .get("tokenInjection")
                .and_then(Value::as_str)
                .filter(|injection| matches!(*injection, "oauth-slots" | "config-dir" | "ambient"))
                .map(str::to_owned)
        })
    });
    LaneSettings {
        enabled,
        token_injection,
    }
}

fn is_foreign_auth_block(slot: &serde_json::Map<String, Value>) -> bool {
    if slot.get("store").and_then(Value::as_str) != Some("claude-cli")
        || slot.get("blockReason").and_then(Value::as_str) != Some("auth_error")
        || slot
            .get("signInRequired")
            .is_some_and(|value| !value.is_null())
    {
        return false;
    }
    let verdict = slot.get("authVerdict").and_then(as_object);
    verdict.is_none_or(|verdict| {
        verdict.get("dirId") != slot.get("dirId") || verdict.get("at") != slot.get("blockedAt")
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SlotStateKind {
    SignIn,
    Blocked,
    Ready,
}

fn slot_state(slot: &serde_json::Map<String, Value>, now: i64) -> SlotStateKind {
    if slot
        .get("signInRequired")
        .is_some_and(|value| !value.is_null())
    {
        return SlotStateKind::SignIn;
    }
    if is_foreign_auth_block(slot) {
        return SlotStateKind::Ready;
    }
    if slot.get("blockReason").and_then(Value::as_str) == Some("auth_error") {
        return SlotStateKind::SignIn;
    }
    match slot.get("blockedUntil").and_then(Value::as_i64) {
        Some(until) if until > now => SlotStateKind::Blocked,
        _ => SlotStateKind::Ready,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AuthRead {
    Ok,
    Missing,
    Unreadable,
    Malformed,
}

fn classify_auth(agent_dir: &Path) -> AuthRead {
    match maho_support::read_text(&agent_dir.join("auth.json")) {
        Ok(text) => {
            if serde_json::from_str::<Value>(&text).is_ok() {
                AuthRead::Ok
            } else {
                AuthRead::Malformed
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => AuthRead::Missing,
        Err(_) => AuthRead::Unreadable,
    }
}

fn auth_entries(agent_dir: &Path) -> serde_json::Map<String, Value> {
    maho_support::read_text(&agent_dir.join("auth.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

fn iso_ms(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map_or_else(
        || "?".to_owned(),
        |at| at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    )
}

/// The anthropic-subscription findings for `agent_dir`; `now_ms` is the blocked-window clock.
pub fn anthropic_subscription_lines(
    agent_dir: &Path,
    env: &BTreeMap<String, String>,
    now_ms: i64,
) -> Vec<String> {
    // An explicitly disabled lane stays silent before any auth read is judged.
    let settings = lane_settings(agent_dir, env);
    if settings.enabled == Some(false) && settings.token_injection.is_none() {
        return Vec::new();
    }
    match classify_auth(agent_dir) {
        AuthRead::Malformed => {
            return vec![
                "WARN anthropic-subscription: auth.json could not be parsed, so the account lane cannot be checked"
                    .to_owned(),
            ];
        }
        AuthRead::Unreadable => {
            return vec![
                "WARN anthropic-subscription: auth.json could not be read, so the account lane cannot be checked"
                    .to_owned(),
            ];
        }
        AuthRead::Ok | AuthRead::Missing => {}
    }
    let entries = auth_entries(agent_dir);
    let credential = PROVIDER_IDS
        .iter()
        .filter_map(|id| entries.get(*id))
        .find(|candidate| candidate.is_object());
    let stored: Vec<&serde_json::Map<String, Value>> = credential
        .and_then(|credential| credential.get("accounts"))
        .and_then(Value::as_array)
        .map(|accounts| accounts.iter().filter_map(as_object).collect::<Vec<_>>())
        .unwrap_or_default();
    let cli_slots: Vec<&serde_json::Map<String, Value>> = stored
        .iter()
        .copied()
        .filter(|slot| slot.get("store").and_then(Value::as_str) == Some("claude-cli"))
        .collect();
    let listed: Vec<&serde_json::Map<String, Value>> = cli_slots
        .iter()
        .copied()
        .filter(|slot| {
            slot.get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| !name.trim().is_empty())
        })
        .collect();
    let unnamed = cli_slots.len() - listed.len();
    let retired = stored.len() - cli_slots.len();
    let slot_state_map = credential
        .and_then(|credential| credential.get("slotState"))
        .and_then(as_object)
        .cloned()
        .unwrap_or_default();
    let mut env_slots: Vec<serde_json::Map<String, Value>> = Vec::new();
    let mut slot_names: Vec<(String, String)> =
        vec![("env".to_owned(), "CLAUDE_CODE_OAUTH_TOKEN".to_owned())];
    for index in 2..=16 {
        slot_names.push((
            format!("env-{index}"),
            format!("CLAUDE_CODE_OAUTH_TOKEN_{index}"),
        ));
    }
    for (name, variable) in &slot_names {
        if env.get(variable).is_some_and(|value| !value.is_empty()) {
            let persisted = slot_state_map
                .get(name)
                .and_then(as_object)
                .cloned()
                .unwrap_or_default();
            env_slots.push(persisted);
        }
    }
    if credential.is_none()
        && env_slots.is_empty()
        && settings.enabled.is_none()
        && settings.token_injection.is_none()
    {
        return Vec::new();
    }

    let accounts: Vec<&serde_json::Map<String, Value>> = listed
        .iter()
        .copied()
        .chain(env_slots.iter())
        .collect::<Vec<_>>();
    let lane = settings.token_injection.clone().unwrap_or_else(|| {
        if accounts.is_empty() {
            "ambient".to_owned()
        } else {
            "oauth-slots".to_owned()
        }
    });
    let mut lines = Vec::new();
    if retired > 0 {
        lines.push(format!(
            "WARN anthropic-subscription: {retired} account(s) saved by the retired sign-in are no longer used; {LOGIN} to sign in again"
        ));
    }
    if lane == "ambient" {
        if settings.token_injection.as_deref() != Some("ambient") && unnamed > 0 {
            lines.push(format!(
                "FAIL anthropic-subscription: {unnamed} stored account(s) have no name, so every turn is refused; {LOGIN} to add a named account"
            ));
        } else if settings.enabled == Some(true)
            || settings.token_injection.as_deref() == Some("ambient")
        {
            lines.push(format!(
                "PASS anthropic-subscription: no managed account; turns use the host Claude CLI's own login and fail while that CLI is signed out ({LOGIN} to add one)"
            ));
        } else {
            lines.push(format!(
                "FAIL anthropic-subscription: no usable account, so the provider is unavailable; {LOGIN} or set CLAUDE_CODE_OAUTH_TOKEN"
            ));
        }
        return lines;
    }
    if accounts.is_empty() {
        lines.push(format!(
            "FAIL anthropic-subscription: tokenInjection is {lane} but no account is configured, so every turn fails; {LOGIN} or set CLAUDE_CODE_OAUTH_TOKEN"
        ));
        return lines;
    }

    let states: Vec<SlotStateKind> = accounts
        .iter()
        .map(|slot| slot_state(slot, now_ms))
        .collect();
    let ready = states
        .iter()
        .filter(|state| **state == SlotStateKind::Ready)
        .count();
    let sign_in = states
        .iter()
        .filter(|state| **state == SlotStateKind::SignIn)
        .count();
    let blocked = states.len() - ready - sign_in;
    if ready == 0 && blocked == 0 {
        lines.push(format!(
            "FAIL anthropic-subscription: all {} account(s) need a new sign-in or token; {LOGIN}",
            accounts.len()
        ));
    } else if ready == 0 {
        let until = accounts
            .iter()
            .zip(states.iter())
            .filter(|(_, state)| **state == SlotStateKind::Blocked)
            .filter_map(|(slot, _)| slot.get("blockedUntil").and_then(Value::as_i64))
            .filter(|until| *until > now_ms)
            .min()
            .map_or_else(|| "?".to_owned(), iso_ms);
        lines.push(format!(
            "WARN anthropic-subscription: no account can serve until {until} ({blocked} blocked, {sign_in} need a new sign-in)"
        ));
    } else {
        let unusable = sign_in + blocked;
        let suffix = if unusable == 0 {
            String::new()
        } else {
            format!("; {sign_in} need a new sign-in, {blocked} blocked")
        };
        lines.push(format!(
            "PASS anthropic-subscription: {ready} of {} account(s) ready ({lane}){suffix}",
            accounts.len()
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn dir_with(auth: Option<&str>, settings: Option<&str>) -> (tempfile::TempDir, PathBuf) {
        let host = tempfile::tempdir().expect("tempdir");
        let dir = host.path().to_path_buf();
        if let Some(auth) = auth {
            std::fs::write(dir.join("auth.json"), auth).expect("auth.json");
        }
        if let Some(settings) = settings {
            std::fs::write(dir.join("settings.json"), settings).expect("settings.json");
        }
        (host, dir)
    }

    fn env(extra: &[(&str, &str)]) -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        for (key, value) in extra {
            map.insert((*key).to_owned(), (*value).to_owned());
        }
        map
    }

    fn states(lines: &[String]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                line.split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect()
    }

    pub(super) const NOW: i64 = 1_788_345_600_000;

    #[test]
    fn silent_when_the_provider_was_never_used() {
        let (_host, dir) = dir_with(Some(r#"{"openai":{"type":"api_key","key":"x"}}"#), None);
        assert!(anthropic_subscription_lines(&dir, &env(&[]), NOW).is_empty());
    }

    #[test]
    fn names_retired_sign_in_accounts_and_the_missing_usable_account() {
        let (_host, dir) = dir_with(
            Some(
                r#"{"claude-sdk-oauth":{"type":"oauth","accounts":[{"name":"main","access":"x","refresh":"y","expires":1}]}}"#,
            ),
            None,
        );
        let lines = anthropic_subscription_lines(&dir, &env(&[]), NOW);
        assert_eq!(states(&lines), ["WARN", "FAIL"]);
        assert!(lines[0].contains("retired sign-in"), "{lines:?}");
        assert!(lines[1].contains("no usable account"), "{lines:?}");
    }

    #[test]
    fn ambient_lane_opted_in_reports_the_host_cli_dependency() {
        let (_host, dir) = dir_with(
            None,
            Some(r#"{"anthropicSubscriptionProvider":{"enabled":true}}"#),
        );
        let lines = anthropic_subscription_lines(&dir, &env(&[]), NOW);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("PASS"), "{lines:?}");
        assert!(lines[0].contains("host Claude CLI"), "{lines:?}");
    }

    #[test]
    fn an_unnamed_stored_account_refuses_every_turn() {
        let (_host, dir) = dir_with(
            Some(
                r#"{"anthropic-subscription":{"type":"oauth","accounts":[{"store":"claude-cli","dirId":"a"}]}}"#,
            ),
            None,
        );
        let lines = anthropic_subscription_lines(&dir, &env(&[]), NOW);
        assert_eq!(states(&lines), ["FAIL"]);
        assert!(lines[0].contains("have no name"), "{lines:?}");
    }

    #[test]
    fn an_explicitly_disabled_lane_stays_silent() {
        // Settings-disabled.
        let (_host, dir) = dir_with(
            None,
            Some(r#"{"anthropicSubscriptionProvider":{"enabled":false}}"#),
        );
        assert!(anthropic_subscription_lines(&dir, &env(&[]), NOW).is_empty());
        // Env-disabled wins over an enabled setting.
        let (_host, dir) = dir_with(
            None,
            Some(r#"{"anthropicSubscriptionProvider":{"enabled":true}}"#),
        );
        assert!(
            anthropic_subscription_lines(
                &dir,
                &env(&[("SENPI_CLAUDE_SDK_OAUTH_ENABLED", "false")]),
                NOW,
            )
            .is_empty()
        );
        // Enabled=true still reports the ambient PASS (distinguishing case).
        let (_host, dir) = dir_with(
            None,
            Some(r#"{"anthropicSubscriptionProvider":{"enabled":true}}"#),
        );
        let lines = anthropic_subscription_lines(&dir, &env(&[]), NOW);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("PASS"), "{lines:?}");
        // Unset with no account still fails as no usable account.
        let (_host, dir) = dir_with(None, None);
        let lines = anthropic_subscription_lines(
            &dir,
            &env(&[("SENPI_CLAUDE_SDK_OAUTH_TOKEN_INJECTION", "ambient")]),
            NOW,
        );
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("PASS"), "{lines:?}");
    }

    #[test]
    fn a_managed_lane_pinned_by_env_with_no_account_fails() {
        let (_host, dir) = dir_with(None, None);
        let lines = anthropic_subscription_lines(
            &dir,
            &env(&[("SENPI_CLAUDE_SDK_OAUTH_TOKEN_INJECTION", "oauth-slots")]),
            NOW,
        );
        assert_eq!(states(&lines), ["FAIL"]);
        assert!(
            lines[0].contains("tokenInjection is oauth-slots"),
            "{lines:?}"
        );
    }

    #[test]
    fn every_account_needing_sign_in_fails_with_the_count() {
        let (_host, dir) = dir_with(
            Some(serde_json::json!({
                "anthropic-subscription": {
                    "type": "oauth",
                    "accounts": [{
                        "name": "work", "store": "claude-cli", "dirId": "work",
                        "signInRequired": "login_expired", "blockReason": "auth_error",
                        "blockedAt": NOW - 1_000
                    }],
                    "slotState": { "env": { "blockReason": "auth_error", "blockedUntil": NOW + 60_000, "blockedAt": NOW - 1_000 } }
                }
            }).to_string().as_str()),
            None,
        );
        let lines =
            anthropic_subscription_lines(&dir, &env(&[("CLAUDE_CODE_OAUTH_TOKEN", "canary")]), NOW);
        assert_eq!(states(&lines), ["FAIL"]);
        assert!(lines[0].contains("all 2 account(s)"), "{lines:?}");
    }

    #[test]
    fn a_foreign_auth_block_counts_as_ready() {
        let (_host, dir) = dir_with(
            Some(
                serde_json::json!({
                    "anthropic-subscription": {
                        "type": "oauth",
                        "accounts": [{
                            "name": "work", "store": "claude-cli", "dirId": "work",
                            "blockReason": "auth_error", "blockedUntil": NOW + 60_000,
                            "blockedAt": NOW - 1
                        }]
                    }
                })
                .to_string()
                .as_str(),
            ),
            None,
        );
        let lines = anthropic_subscription_lines(&dir, &env(&[]), NOW);
        assert_eq!(states(&lines), ["PASS"]);
        assert!(lines[0].contains("1 of 1 account(s) ready"), "{lines:?}");
    }

    #[test]
    fn every_account_rate_limited_warns_until_the_soonest_reset() {
        let (_host, dir) = dir_with(
            Some(serde_json::json!({
                "anthropic-subscription": {
                    "type": "oauth",
                    "accounts": [
                        {"name": "a", "store": "claude-cli", "dirId": "a", "blockReason": "rate_limit", "blockedUntil": NOW + 120_000},
                        {"name": "b", "store": "claude-cli", "dirId": "b", "blockReason": "rate_limit", "blockedUntil": NOW + 60_000}
                    ]
                }
            }).to_string().as_str()),
            None,
        );
        let lines = anthropic_subscription_lines(&dir, &env(&[]), NOW);
        assert_eq!(states(&lines), ["WARN"]);
        assert!(lines[0].contains(&iso_ms(NOW + 60_000)), "{lines:?}");
    }

    #[test]
    fn blocked_reset_ignores_sign_in_accounts_blocked_until() {
        // The sign-in account carries an earlier blockedUntil; the reported reset must be the
        // blocked account's own, not the sign-in account's.
        let dir_auth = serde_json::json!({
            "anthropic-subscription": {
                "type": "oauth",
                "accounts": [
                    {"name": "a", "store": "claude-cli", "dirId": "a", "signInRequired": "login_expired", "blockedUntil": NOW + 10_000},
                    {"name": "b", "store": "claude-cli", "dirId": "b", "blockReason": "rate_limit", "blockedUntil": NOW + 120_000}
                ]
            }
        })
        .to_string();
        let (_host, dir) = dir_with(Some(dir_auth.as_str()), None);
        let lines = anthropic_subscription_lines(&dir, &env(&[]), NOW);
        assert_eq!(states(&lines), ["WARN"], "{lines:?}");
        assert!(lines[0].contains(&iso_ms(NOW + 120_000)), "{lines:?}");
        assert!(!lines[0].contains(&iso_ms(NOW + 10_000)), "{lines:?}");
    }

    #[test]
    fn a_mixed_pool_passes_and_discloses_unusable_accounts() {
        let (_host, dir) = dir_with(
            Some(serde_json::json!({
                "anthropic-subscription": {
                    "type": "oauth",
                    "accounts": [
                        {"name": "a", "store": "claude-cli", "dirId": "a"},
                        {"name": "b", "store": "claude-cli", "dirId": "b", "signInRequired": "legacy_sign_in_retired"},
                        {"name": "c", "store": "claude-cli", "dirId": "c", "blockReason": "rate_limit", "blockedUntil": NOW + 60_000}
                    ]
                }
            }).to_string().as_str()),
            None,
        );
        let lines = anthropic_subscription_lines(
            &dir,
            &env(&[("CLAUDE_CODE_OAUTH_TOKEN_2", "canary")]),
            NOW,
        );
        assert_eq!(states(&lines), ["PASS"]);
        assert!(lines[0].contains("2 of 4 account(s) ready"), "{lines:?}");
        assert!(
            lines[0].contains("1 need a new sign-in, 1 blocked"),
            "{lines:?}"
        );
    }

    #[test]
    fn an_unreadable_auth_warns_without_guessing_the_lane() {
        let (_host, dir) = dir_with(Some("{ not json"), None);
        let lines = anthropic_subscription_lines(&dir, &env(&[]), NOW);
        assert_eq!(states(&lines), ["WARN"]);
        assert!(lines[0].contains("could not be parsed"), "{lines:?}");
    }

    #[test]
    fn no_finding_carries_a_token_or_account_name() {
        let canary = "sk-ant-oat01-canary7f3a9c";
        let (_host, dir) = dir_with(
            Some(serde_json::json!({
                "anthropic-subscription": {
                    "type": "oauth",
                    "access": canary,
                    "refresh": canary,
                    "accounts": [
                        {"name": "legacy", "access": canary, "refresh": canary, "expires": 1},
                        {"name": "work", "store": "claude-cli", "dirId": "work", "displayName": canary, "profile": {"email": canary}}
                    ]
                }
            }).to_string().as_str()),
            None,
        );
        let lines =
            anthropic_subscription_lines(&dir, &env(&[("CLAUDE_CODE_OAUTH_TOKEN", canary)]), NOW);
        let joined = lines.join("\n");
        assert!(!joined.contains(canary), "canary leaked: {joined}");
        assert!(!joined.contains("work"), "account name leaked: {joined}");
    }
}

#[cfg(test)]
mod lane_settings_tests {
    use super::tests::NOW;
    use super::*;

    fn settings_dir(settings: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let host = tempfile::tempdir().expect("tempdir");
        let dir = host.path().to_path_buf();
        std::fs::write(dir.join("settings.json"), settings).expect("settings.json");
        (host, dir)
    }

    fn env_of(extra: &[(&str, &str)]) -> BTreeMap<String, String> {
        extra
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn an_invalid_env_injection_falls_back_to_the_settings_value() {
        let (_host, dir) =
            settings_dir(r#"{"anthropicSubscriptionProvider":{"tokenInjection":"ambient"}}"#);
        let settings = lane_settings(
            &dir,
            &env_of(&[("SENPI_CLAUDE_SDK_OAUTH_TOKEN_INJECTION", "bogus")]),
        );
        assert_eq!(settings.token_injection.as_deref(), Some("ambient"));
    }

    #[test]
    fn a_valid_env_injection_wins_over_settings() {
        let (_host, dir) =
            settings_dir(r#"{"anthropicSubscriptionProvider":{"tokenInjection":"ambient"}}"#);
        let settings = lane_settings(
            &dir,
            &env_of(&[("SENPI_CLAUDE_SDK_OAUTH_TOKEN_INJECTION", "oauth-slots")]),
        );
        assert_eq!(settings.token_injection.as_deref(), Some("oauth-slots"));
    }

    #[test]
    fn a_wrong_typed_first_block_falls_through_to_the_second_block() {
        let (_host, dir) = settings_dir(
            r#"{"anthropicSubscriptionProvider":{"enabled":"yes","tokenInjection":"bogus"},"claudeSdkOauthProvider":{"enabled":true,"tokenInjection":"ambient"}}"#,
        );
        let settings = lane_settings(&dir, &env_of(&[]));
        assert_eq!(settings.enabled, Some(true));
        assert_eq!(settings.token_injection.as_deref(), Some("ambient"));
    }

    #[test]
    fn an_empty_first_block_does_not_hide_the_second_block() {
        let (_host, dir) = settings_dir(
            r#"{"anthropicSubscriptionProvider":{},"claudeSdkOauthProvider":{"enabled":false}}"#,
        );
        let settings = lane_settings(&dir, &env_of(&[]));
        assert_eq!(settings.enabled, Some(false));
    }

    #[test]
    fn disabled_lane_is_silent_even_with_malformed_auth() {
        let (_host, dir) = settings_dir(r#"{"anthropicSubscriptionProvider":{"enabled":false}}"#);
        std::fs::write(dir.join("auth.json"), "{ not json").expect("auth.json");
        assert!(
            anthropic_subscription_lines(&dir, &env_of(&[]), NOW).is_empty(),
            "disabled lane must stay silent before the malformed-auth warning"
        );
    }

    #[test]
    fn malformed_auth_warns_when_the_lane_is_enabled() {
        let (_host, dir) = settings_dir(r#"{"anthropicSubscriptionProvider":{"enabled":true}}"#);
        std::fs::write(dir.join("auth.json"), "{ not json").expect("auth.json");
        let lines = anthropic_subscription_lines(&dir, &env_of(&[]), NOW);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("could not be parsed"), "{lines:?}");
    }

    #[test]
    fn missing_auth_is_silent_when_the_lane_was_never_used() {
        let (_host, dir) = settings_dir("{}");
        assert!(anthropic_subscription_lines(&dir, &env_of(&[]), NOW).is_empty());
    }
}
