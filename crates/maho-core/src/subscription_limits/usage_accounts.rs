use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use maho_ai::auth::types::{Credential, CredentialStore, OAuthCredential};
use serde::Serialize;
use serde_json::Value;
use sha2::Digest;
use unicode_normalization::UnicodeNormalization;

use super::usage_endpoints::UsageProvider;
pub use super::usage_poller::{
    AccessFuture, AccessOutcome, AccessResult, PollAccount, SIGN_IN_NEEDED, SIGN_IN_WITHOUT_LIMITS,
};

/// How long a rejected credential sits out before one request probes it again (senpi#3264).
pub const AUTH_BLOCK_REPROBE_MS: u64 = 15 * 60_000;

pub type EnvLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// What reading a Claude CLI login gave (senpi `ClaudeCliLoginRead`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaudeLoginRead {
    Token(String),
    Missing,
    Unreadable,
    Stale,
}

pub type KeychainFuture = Pin<Box<dyn std::future::Future<Output = ClaudeLoginRead> + Send>>;
/// Injected Keychain lookup for status tests (senpi `readClaudeCliKeychain`).
pub type KeychainLookup = Arc<dyn Fn(PathBuf, u64) -> KeychainFuture + Send + Sync>;

#[derive(Clone)]
pub struct AccountSources {
    pub store: Arc<dyn CredentialStore>,
    pub env: EnvLookup,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    /// Where the claude CLI account dirs live; without it, claude CLI accounts are not polled.
    pub agent_dir: Option<PathBuf>,
    /// Reads the Keychain item the claude CLI keeps for a config dir on macOS (senpi#6361).
    pub read_claude_cli_keychain: Option<KeychainLookup>,
}

#[derive(Debug, Clone)]
struct ClaudeSlot {
    name: String,
    is_env: bool,
    /// A claude CLI account's dir: its token is the CLI's own, never refreshed here.
    cli_account_dir: Option<PathBuf>,
}

fn text(slot: &Value, key: &str) -> String {
    slot.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn is_valid_account_dir_id(dir_id: &str) -> bool {
    dir_id.len() == 32
        && dir_id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Upstream `if (slot.signInRequired)` is JS truthiness: `false`, `""` and `null` do not mean a sign-in is needed.
fn sign_in_required(slot: &Value) -> bool {
    match slot.get("signInRequired") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(_) => true,
    }
}

/// A claude CLI slot's account dir, or `None` when it cannot be polled: no agent dir, a sign-in it must redo, or a
/// dir id that names no directory.
fn cli_account_dir(slot: &Value, agent_dir: Option<&Path>) -> Option<PathBuf> {
    let dir_id = text(slot, "dirId");
    if sign_in_required(slot) || !is_valid_account_dir_id(&dir_id) {
        return None;
    }
    Some(crate::config::claude_cli_account_root(agent_dir?).join(dir_id))
}

fn stored_claude_slots(credential: &OAuthCredential, agent_dir: Option<&Path>) -> Vec<ClaudeSlot> {
    let Some(accounts) = credential.extra.get("accounts").and_then(Value::as_array) else {
        return Vec::new();
    };
    accounts
        .iter()
        .filter(|slot| !text(slot, "name").trim().is_empty())
        .filter(|slot| slot.get("store").and_then(Value::as_str) == Some("claude-cli"))
        .filter_map(|slot| {
            Some(ClaudeSlot {
                name: text(slot, "name"),
                is_env: false,
                cli_account_dir: Some(cli_account_dir(slot, agent_dir)?),
            })
        })
        .collect()
}

fn env_claude_slots(env: &(dyn Fn(&str) -> Option<String> + Send + Sync)) -> Vec<ClaudeSlot> {
    (1..=16)
        .filter_map(|index| {
            let key = if index == 1 {
                "CLAUDE_CODE_OAUTH_TOKEN".to_owned()
            } else {
                format!("CLAUDE_CODE_OAUTH_TOKEN_{index}")
            };
            env(&key)
                .filter(|value| !value.is_empty())
                .map(|_| ClaudeSlot {
                    name: if index == 1 {
                        "env".to_owned()
                    } else {
                        format!("env-{index}")
                    },
                    is_env: true,
                    cli_account_dir: None,
                })
        })
        .collect()
}

fn env_slot_token(
    env: &(dyn Fn(&str) -> Option<String> + Send + Sync),
    name: &str,
) -> Option<String> {
    if name == "env" {
        return env("CLAUDE_CODE_OAUTH_TOKEN");
    }
    let suffix = name.strip_prefix("env-")?;
    if suffix.is_empty() || !suffix.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    env(&format!("CLAUDE_CODE_OAUTH_TOKEN_{suffix}"))
}

pub async fn list_poll_accounts(sources: &AccountSources) -> Vec<PollAccount> {
    let claude = sources
        .store
        .read("anthropic-subscription", None)
        .await
        .ok()
        .flatten();
    let chatgpt = sources
        .store
        .read("chatgpt-subscription", None)
        .await
        .ok()
        .flatten();
    let mut accounts = claude_accounts(claude, sources);
    accounts.extend(chatgpt_accounts(chatgpt, Arc::clone(&sources.now)));
    accounts
}

/// Why a signed-in account has no reading to show (senpi `UnreadReason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnreadReason {
    Reading,
    TokenExpired,
    KeychainUnreadable,
    SignInRequired,
    NoToken,
}

/// A stored account that no poll can ask about (senpi `UnaskableAccount`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnaskableAccount {
    pub provider: UsageProvider,
    pub account: String,
    pub reason: UnreadReason,
}

/// The stored accounts `list_poll_accounts` leaves out, each with the reason (senpi `listUnaskableAccounts`).
/// A store that cannot be read is an error, not an empty list, so the readings report `accounts_unreadable`
/// instead of claiming every account is finished.
pub async fn list_unaskable_accounts(
    sources: &AccountSources,
) -> Result<Vec<UnaskableAccount>, String> {
    let claude = sources
        .store
        .read("anthropic-subscription", None)
        .await
        .map_err(|error| error.to_string())?;
    let chatgpt = sources
        .store
        .read("chatgpt-subscription", None)
        .await
        .map_err(|error| error.to_string())?;
    let mut unaskable = Vec::new();
    if let Some(Credential::OAuth(credential)) = &claude
        && let Some(accounts) = credential.extra.get("accounts").and_then(Value::as_array)
    {
        for slot in accounts {
            let name = text(slot, "name");
            if name.trim().is_empty()
                || slot.get("store").and_then(Value::as_str) != Some("claude-cli")
            {
                continue;
            }
            if sign_in_required(slot) {
                unaskable.push(UnaskableAccount {
                    provider: UsageProvider::AnthropicSubscription,
                    account: name,
                    reason: UnreadReason::SignInRequired,
                });
                continue;
            }
            let dir_id = text(slot, "dirId");
            if sources.agent_dir.is_none() || !is_valid_account_dir_id(&dir_id) {
                unaskable.push(UnaskableAccount {
                    provider: UsageProvider::AnthropicSubscription,
                    account: name,
                    reason: UnreadReason::NoToken,
                });
            }
        }
    }
    if let Some(Credential::OAuth(credential)) = &chatgpt {
        let pooled: Vec<(String, String)> =
            match credential.extra.get("accounts").and_then(Value::as_array) {
                Some(accounts) if !accounts.is_empty() => accounts
                    .iter()
                    .filter(|slot| !text(slot, "name").is_empty())
                    .map(|slot| (text(slot, "name"), text(slot, "access")))
                    .collect(),
                _ => vec![("default".to_owned(), credential.access.clone())],
            };
        for (name, access) in pooled {
            if access.is_empty() {
                unaskable.push(UnaskableAccount {
                    provider: UsageProvider::ChatgptSubscription,
                    account: name,
                    reason: UnreadReason::NoToken,
                });
            }
        }
    }
    Ok(unaskable)
}

fn claude_accounts(stored: Option<Credential>, sources: &AccountSources) -> Vec<PollAccount> {
    let mut slots = match &stored {
        Some(Credential::OAuth(credential)) => {
            stored_claude_slots(credential, sources.agent_dir.as_deref())
        }
        _ => Vec::new(),
    };
    slots.extend(env_claude_slots(&*sources.env));
    slots
        .into_iter()
        .map(|slot| {
            let sources = sources.clone();
            PollAccount {
                provider: UsageProvider::AnthropicSubscription,
                account: slot.name.clone(),
                from_env: slot.is_env,
                expired: None,
                access: Arc::new(move |_signal| {
                    let sources = sources.clone();
                    let slot = slot.clone();
                    Box::pin(async move { claude_access(&sources, &slot).await })
                }),
            }
        })
        .collect()
}

async fn claude_access(sources: &AccountSources, slot: &ClaudeSlot) -> AccessResult {
    if slot.is_env {
        return env_slot_token(&*sources.env, &slot.name).map(AccessOutcome::Access);
    }
    let account_dir = slot.cli_account_dir.as_ref()?;
    let now = (sources.now)() as u64;
    let file = read_claude_cli_login(account_dir, now);
    match file {
        ClaudeLoginRead::Token(access) => return Some(AccessOutcome::Access(access)),
        ClaudeLoginRead::Stale => return Some(AccessOutcome::TokenExpired),
        // The Keychain never stands in for a credential file this engine rejects (senpi#6361).
        ClaudeLoginRead::Unreadable => return None,
        ClaudeLoginRead::Missing => {}
    }
    if !is_account_dir(account_dir) {
        return None;
    }
    let keychain = match &sources.read_claude_cli_keychain {
        Some(read) => read(account_dir.clone(), now).await,
        None => ClaudeLoginRead::Missing,
    };
    match keychain {
        ClaudeLoginRead::Token(access) => Some(AccessOutcome::Access(access)),
        ClaudeLoginRead::Stale => Some(AccessOutcome::TokenExpired),
        ClaudeLoginRead::Unreadable => Some(AccessOutcome::KeychainUnreadable),
        ClaudeLoginRead::Missing => None,
    }
}

/// A real directory, never a link to one (`isAccountDir`).
fn is_account_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_dir())
}

/// `parseClaudeCliLogin`: the `claudeAiOauth` record both stores hold, as a four-way read.
fn parse_claude_cli_login(parsed: Option<&Value>, now: u64) -> ClaudeLoginRead {
    let Some(parsed) = parsed else {
        return ClaudeLoginRead::Unreadable;
    };
    let Some(oauth) = parsed.get("claudeAiOauth").filter(|value| !value.is_null()) else {
        return ClaudeLoginRead::Unreadable;
    };
    let Some(object) = oauth.as_object() else {
        return ClaudeLoginRead::Unreadable;
    };
    let Some(access) = object
        .get("accessToken")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
    else {
        return ClaudeLoginRead::Unreadable;
    };
    if object
        .get("expiresAt")
        .and_then(Value::as_f64)
        .is_some_and(|expires| expires <= now as f64)
    {
        return ClaudeLoginRead::Stale;
    }
    ClaudeLoginRead::Token(access.to_owned())
}

/// senpi `readClaudeCliLogin`: the file store's login as a four-way read. It follows no link: a linked account dir
/// or credential file offers none, including one swapped in after the check.
pub fn read_claude_cli_login(account_dir: &Path, now: u64) -> ClaudeLoginRead {
    let file = account_dir.join(".credentials.json");
    let dir_before = match std::fs::symlink_metadata(account_dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return ClaudeLoginRead::Missing;
        }
        Err(_) => return ClaudeLoginRead::Unreadable,
    };
    let file_before = match std::fs::symlink_metadata(&file) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return ClaudeLoginRead::Missing;
        }
        Err(_) => return ClaudeLoginRead::Unreadable,
    };
    if !dir_before.is_dir() || !file_before.is_file() {
        return ClaudeLoginRead::Unreadable;
    }
    let Some(contents) = read_unlinked(&file, &file_before) else {
        return ClaudeLoginRead::Unreadable;
    };
    let dir_after = match std::fs::symlink_metadata(account_dir) {
        Ok(metadata) => metadata,
        Err(_) => return ClaudeLoginRead::Unreadable,
    };
    if !dir_after.is_dir() || !same_file(&dir_before, &dir_after) {
        return ClaudeLoginRead::Unreadable;
    }
    let Ok(parsed) = serde_json::from_str::<Value>(&contents) else {
        return ClaudeLoginRead::Unreadable;
    };
    parse_claude_cli_login(Some(&parsed), now)
}

/// The file store's current access token; `None` unless it holds a live one.
pub fn read_claude_cli_access_token(account_dir: &Path, now: f64) -> Option<String> {
    match read_claude_cli_login(account_dir, now as u64) {
        ClaudeLoginRead::Token(access) => Some(access),
        _ => None,
    }
}

/// Checked, then read: the open refuses a final link where the platform can, and the opened handle must be the very
/// file that was checked. O_NONBLOCK keeps a FIFO swapped in from blocking the open, so the handle check refuses it
/// (senpi#5768).
fn read_unlinked(file: &Path, checked: &std::fs::Metadata) -> Option<String> {
    use std::io::Read;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .custom_flags((nix::fcntl::OFlag::O_NOFOLLOW | nix::fcntl::OFlag::O_NONBLOCK).bits());
    }
    let mut handle = options.open(file).ok()?;
    let opened = handle.metadata().ok()?;
    if !opened.is_file() || !same_file(&opened, checked) {
        return None;
    }
    let mut contents = String::new();
    handle.read_to_string(&mut contents).ok()?;
    Some(contents)
}

#[cfg(unix)]
fn same_file(left: &std::fs::Metadata, right: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    left.ino() == right.ino() && left.dev() == right.dev()
}
#[cfg(not(unix))]
fn same_file(_left: &std::fs::Metadata, _right: &std::fs::Metadata) -> bool {
    true
}

/// A failed `security` invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecurityFailure {
    pub status: Option<i32>,
    pub stderr: String,
}

#[allow(clippy::type_complexity)]
type SecurityRunner = Arc<
    dyn Fn(
            Vec<String>,
            Duration,
        )
            -> Pin<Box<dyn std::future::Future<Output = Result<String, SecurityFailure>> + Send>>
        + Send
        + Sync,
>;

const KEYCHAIN_READ_TIMEOUT: Duration = Duration::from_secs(5);
const ITEM_NOT_FOUND: i32 = 44;

fn is_item_not_found(error: &SecurityFailure) -> bool {
    error.status == Some(ITEM_NOT_FOUND)
        || error
            .stderr
            .to_ascii_lowercase()
            .contains("could not be found")
}

fn keychain_account(user: Option<&str>) -> String {
    match user {
        Some(user)
            if !user.is_empty()
                && user.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')
                }) =>
        {
            user.to_owned()
        }
        _ => "claude-code-user".into(),
    }
}

/// `claudeCliKeychainService`: the first 8 hex of the dir's sha256 over its NFC form.
fn claude_cli_keychain_service(config_dir: &Path) -> String {
    let path = config_dir.to_string_lossy();
    let normalized: String = path.nfc().collect();
    let digest = sha2::Sha256::digest(normalized.as_bytes());
    let mut service = String::from("Claude Code-credentials-");
    for byte in digest.iter().take(4) {
        use std::fmt::Write;
        let _ = write!(service, "{byte:02x}");
    }
    service
}

fn parse_item(raw: &str) -> Option<Value> {
    let text = raw.trim();
    if let Ok(parsed) = serde_json::from_str::<Value>(text) {
        return Some(parsed);
    }
    if text.is_empty()
        || !text.len().is_multiple_of(2)
        || !text.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    let mut bytes = Vec::with_capacity(text.len() / 2);
    let mut index = 0;
    while index < text.len() {
        bytes.push(u8::from_str_radix(&text[index..index + 2], 16).ok()?);
        index += 2;
    }
    serde_json::from_slice::<Value>(&bytes).ok()
}

/// The two-phase `security` protocol (senpi `readClaudeCliKeychainToken`): existence check without the secret,
/// then the secret read, both bounded.
async fn read_claude_cli_keychain_with(
    config_dir: &Path,
    now: u64,
    user: Option<&str>,
    enabled: bool,
    run: &SecurityRunner,
) -> Option<ClaudeLoginRead> {
    if !enabled {
        return None;
    }
    let item = vec![
        "-a".to_owned(),
        keychain_account(user),
        "-s".to_owned(),
        claude_cli_keychain_service(config_dir),
    ];
    let mut args = vec!["find-generic-password".to_owned()];
    args.extend(item.iter().cloned());
    if let Err(error) = run(args, KEYCHAIN_READ_TIMEOUT).await {
        return Some(if is_item_not_found(&error) {
            ClaudeLoginRead::Missing
        } else {
            ClaudeLoginRead::Unreadable
        });
    }
    let mut with_secret = vec!["find-generic-password".to_owned()];
    with_secret.extend(item);
    with_secret.push("-w".to_owned());
    Some(match run(with_secret, KEYCHAIN_READ_TIMEOUT).await {
        Ok(raw) => parse_claude_cli_login(parse_item(&raw).as_ref(), now),
        Err(_) => ClaudeLoginRead::Unreadable,
    })
}

#[cfg(target_os = "macos")]
fn run_security(
    args: Vec<String>,
    timeout: Duration,
) -> Pin<Box<dyn std::future::Future<Output = Result<String, SecurityFailure>> + Send>> {
    Box::pin(async move {
        let mut command = tokio::process::Command::new("security");
        command
            .args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let child = command.spawn().map_err(|error| SecurityFailure {
            status: None,
            stderr: error.to_string(),
        })?;
        match tokio::time::timeout(timeout, child.wait_with_output()).await {
            Ok(Ok(output)) if output.status.success() => {
                Ok(String::from_utf8_lossy(&output.stdout).into_owned())
            }
            Ok(Ok(output)) => Err(SecurityFailure {
                status: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            }),
            Ok(Err(error)) => Err(SecurityFailure {
                status: None,
                stderr: error.to_string(),
            }),
            Err(_) => Err(SecurityFailure {
                status: None,
                stderr: "timed out".into(),
            }),
        }
    })
}

#[cfg(not(target_os = "macos"))]
fn run_security(
    _args: Vec<String>,
    _timeout: Duration,
) -> Pin<Box<dyn std::future::Future<Output = Result<String, SecurityFailure>> + Send>> {
    Box::pin(async {
        Err::<String, SecurityFailure>(SecurityFailure {
            status: None,
            stderr: String::new(),
        })
    })
}

/// The production Keychain lookup: macOS only, inert elsewhere.
pub async fn read_claude_cli_keychain_default(config_dir: &Path, now: u64) -> ClaudeLoginRead {
    let user = std::env::var("USER").ok();
    let run: SecurityRunner = Arc::new(run_security);
    read_claude_cli_keychain_with(
        config_dir,
        now,
        user.as_deref(),
        cfg!(target_os = "macos"),
        &run,
    )
    .await
    .unwrap_or(ClaudeLoginRead::Missing)
}

fn chatgpt_accounts(
    stored: Option<Credential>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
) -> Vec<PollAccount> {
    let Some(Credential::OAuth(credential)) = stored else {
        return Vec::new();
    };
    let pooled: Vec<(String, String, Option<f64>)> =
        match credential.extra.get("accounts").and_then(Value::as_array) {
            Some(accounts) if !accounts.is_empty() => accounts
                .iter()
                .filter(|slot| !text(slot, "name").is_empty())
                .map(|slot| {
                    (
                        text(slot, "name"),
                        text(slot, "access"),
                        slot.get("expires").and_then(Value::as_f64),
                    )
                })
                .collect(),
            _ => vec![(
                "default".to_owned(),
                credential.access.clone(),
                Some(credential.expires),
            )],
        };
    pooled
        .into_iter()
        .filter(|(_, access, _)| !access.is_empty())
        .map(|(name, access, expires)| {
            let now = Arc::clone(&now);
            // An expired token is not renewed here; a turn renews it.
            let expired: Arc<dyn Fn() -> bool + Send + Sync> =
                Arc::new(move || expires.is_some_and(|expires| ((now)() as f64) >= expires));
            PollAccount {
                provider: UsageProvider::ChatgptSubscription,
                account: name,
                from_env: false,
                expired: Some(Arc::clone(&expired)),
                access: Arc::new(move |_signal| {
                    let result: AccessResult =
                        (!expired()).then(|| AccessOutcome::Access(access.clone()));
                    Box::pin(async move { result })
                }),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use serde_json::json;

    #[test]
    fn chatgpt_accounts_skip_empty_access_and_expired_tokens_yield_none() {
        let credential = Credential::OAuth(OAuthCredential::new("tok", "ref", 1_000.0));
        let accounts = chatgpt_accounts(Some(credential), Arc::new(|| 5_000));
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].account, "default");
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let result = futures::executor::block_on((accounts[0].access)(rx));
        assert_eq!(result, None);
    }

    #[test]
    fn env_slots_name_like_turns_do() {
        let env: EnvLookup = Arc::new(|key| {
            matches!(key, "CLAUDE_CODE_OAUTH_TOKEN" | "CLAUDE_CODE_OAUTH_TOKEN_2")
                .then(|| "secret".to_owned())
        });
        let names: Vec<String> = env_claude_slots(&*env)
            .into_iter()
            .map(|slot| slot.name)
            .collect();
        assert_eq!(names, ["env", "env-2"]);
        assert_eq!(env_slot_token(&*env, "env-2").as_deref(), Some("secret"));
    }

    /// senpi 8540-env-slot-usage-403.test.ts: `/login` cannot replace a token read from the environment.
    #[tokio::test]
    async fn a_refused_env_token_is_not_reported_as_a_stale_login() {
        use crate::subscription_limits::usage_endpoints::{UsageError, UsageHttpError};
        use crate::subscription_limits::usage_poller::{
            ENV_TOKEN_REFUSED, PollReport, UsagePoller, UsagePollerDeps,
        };
        for (status, expected) in [
            (401, ENV_TOKEN_REFUSED),
            (403, ENV_TOKEN_REFUSED),
            (429, "rate limited"),
        ] {
            let temp = tempfile::tempdir().expect("temp");
            let sources = AccountSources {
                store: Arc::new(maho_ai::auth::credential_store::InMemoryCredentialStore::new()),
                env: Arc::new(|key| {
                    (key == "CLAUDE_CODE_OAUTH_TOKEN").then(|| "synthetic".to_owned())
                }),
                now: Arc::new(|| 1_000),
                agent_dir: None,
                read_claude_cli_keychain: None,
            };
            let reports: Arc<std::sync::Mutex<Vec<(String, PollReport)>>> = Arc::default();
            let sink = Arc::clone(&reports);
            let poller = UsagePoller::new(UsagePollerDeps {
                report: Arc::new(move |_, account, report| {
                    sink.lock()
                        .expect("lock")
                        .push((account.to_owned(), report));
                }),
                cache_path: temp.path().join("subscription-usage.json"),
                list_unaskable: None,
                list_accounts: Arc::new(move || {
                    let sources = sources.clone();
                    Box::pin(async move { list_poll_accounts(&sources).await })
                }),
                fetch: Arc::new(move |_url, _headers| {
                    Box::pin(async move {
                        Err(UsageError::Http(UsageHttpError {
                            status,
                            retry_after_ms: None,
                            code: None,
                        }))
                    })
                }),
                now: Arc::new(|| 1_000),
            });
            let (_stop, signal) = tokio::sync::watch::channel(false);
            poller.poll_once(signal).await;
            assert_eq!(
                *reports.lock().expect("lock"),
                [(
                    "env".to_owned(),
                    PollReport::Error {
                        error: expected.to_owned(),
                        reported_at_ms: 1_000,
                    }
                )]
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn claude_cli_accounts_poll_with_the_cli_token_as_it_stands_and_never_through_a_link() {
        let temp = tempfile::tempdir().expect("temp");
        let dir_id = "0123456789abcdef0123456789abcdef";
        let account_dir = temp
            .path()
            .join("anthropic-subscription-claude")
            .join(dir_id);
        std::fs::create_dir_all(&account_dir).expect("account dir");
        let credential = OAuthCredential::new("claude-sdk-oauth-managed", "claude-sdk-oauth-managed", 1.0).with_extra(
            "accounts",
            json!([
                {"name":"cli","source":"login","store":"claude-cli","dirId":dir_id},
                {"name":"expired","source":"login","store":"claude-cli","dirId":dir_id,"signInRequired":"login_expired"},
                {"name":"broken","source":"login","store":"claude-cli","dirId":"nope"},
                {"name":"token","source":"login","access":"a","refresh":"r","expires":1}
            ]),
        );
        assert!(stored_claude_slots(&credential, None).is_empty());
        let slots = stored_claude_slots(&credential, Some(temp.path()));
        assert_eq!(slots.len(), 1);
        assert_eq!(
            slots[0].cli_account_dir.as_deref(),
            Some(account_dir.as_path())
        );
        assert_eq!(
            read_claude_cli_login(&account_dir, 10),
            ClaudeLoginRead::Missing
        );
        let file = account_dir.join(".credentials.json");
        std::fs::write(
            &file,
            r#"{"claudeAiOauth":{"accessToken":"synthetic","expiresAt":100}}"#,
        )
        .expect("credentials");
        assert_eq!(
            read_claude_cli_access_token(&account_dir, 10.0).as_deref(),
            Some("synthetic")
        );
        assert_eq!(
            read_claude_cli_login(&account_dir, 100),
            ClaudeLoginRead::Stale
        );
        let elsewhere = temp.path().join("elsewhere.json");
        std::fs::rename(&file, &elsewhere).expect("move");
        std::os::unix::fs::symlink(&elsewhere, &file).expect("link");
        assert_eq!(
            read_claude_cli_login(&account_dir, 10),
            ClaudeLoginRead::Unreadable
        );
    }

    /// senpi 5768-claude-cli-credential-fifo.test.ts: a FIFO swapped in between the check and the open is refused
    /// by the post-open check instead of blocking the open.
    #[cfg(unix)]
    #[test]
    fn a_fifo_swapped_in_for_the_checked_credential_file_is_refused_not_blocked_on() {
        let temp = tempfile::tempdir().expect("temp");
        let file = temp.path().join(".credentials.json");
        std::fs::write(
            &file,
            r#"{"claudeAiOauth":{"accessToken":"synthetic","expiresAt":100}}"#,
        )
        .expect("credentials");
        let checked = std::fs::symlink_metadata(&file).expect("checked");
        std::fs::remove_file(&file).expect("remove");
        nix::unistd::mkfifo(
            &file,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .expect("fifo");
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            done.send(read_unlinked(&file, &checked))
                .expect("the test is still waiting");
        });
        let read = finished
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the read must not block on a FIFO");
        assert_eq!(read, None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_missing_file_falls_back_to_the_macos_keychain_but_a_refused_file_never_does() {
        use std::sync::Mutex;
        let temp = tempfile::tempdir().expect("temp");
        let account_dir = temp.path().join("account");
        std::fs::create_dir_all(&account_dir).expect("dir");
        let calls = Arc::new(Mutex::new(0usize));
        let seen = Arc::clone(&calls);
        let lookup: KeychainLookup = Arc::new(move |_dir, _now| {
            *seen.lock().expect("lock") += 1;
            Box::pin(async { ClaudeLoginRead::Token("dummy-keychain".into()) })
        });
        let sources = AccountSources {
            store: Arc::new(maho_ai::auth::credential_store::InMemoryCredentialStore::new()),
            env: Arc::new(|_| None),
            now: Arc::new(|| 0),
            agent_dir: Some(temp.path().to_path_buf()),
            read_claude_cli_keychain: Some(lookup),
        };
        // Direct slot access through the claude account dir shape.
        let slot = ClaudeSlot {
            name: "my".into(),
            is_env: false,
            cli_account_dir: Some(account_dir.clone()),
        };
        assert_eq!(
            claude_access(&sources, &slot).await,
            Some(AccessOutcome::Access("dummy-keychain".into()))
        );
        assert_eq!(*calls.lock().expect("lock"), 1);
        // An expired file is stale, not missing: no Keychain fallback, and the list can say it renews.
        std::fs::write(
            account_dir.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"dummy-expired","expiresAt":1}}"#,
        )
        .expect("write");
        let sources_now = AccountSources {
            now: Arc::new(|| 100),
            ..sources.clone()
        };
        assert_eq!(
            claude_access(&sources_now, &slot).await,
            Some(AccessOutcome::TokenExpired)
        );
        assert_eq!(*calls.lock().expect("lock"), 1);
        // A malformed/unreadable file also never falls back to the Keychain.
        std::fs::write(account_dir.join(".credentials.json"), "{}").expect("write");
        assert_eq!(claude_access(&sources_now, &slot).await, None);
        assert_eq!(*calls.lock().expect("lock"), 1);
    }

    #[tokio::test]
    async fn an_unreadable_keychain_item_is_reported_as_such_and_a_missing_item_offers_nothing() {
        use std::sync::Mutex;
        let temp = tempfile::tempdir().expect("temp");
        let account_dir = temp.path().join("account");
        std::fs::create_dir_all(&account_dir).expect("dir");
        let answers = Arc::new(Mutex::new(vec![
            ClaudeLoginRead::Unreadable,
            ClaudeLoginRead::Missing,
        ]));
        let queue = Arc::clone(&answers);
        let lookup: KeychainLookup = Arc::new(move |_dir, _now| {
            let next = queue.lock().expect("lock").remove(0);
            Box::pin(async move { next })
        });
        let sources = AccountSources {
            store: Arc::new(maho_ai::auth::credential_store::InMemoryCredentialStore::new()),
            env: Arc::new(|_| None),
            now: Arc::new(|| 0),
            agent_dir: Some(temp.path().to_path_buf()),
            read_claude_cli_keychain: Some(lookup),
        };
        let slot = ClaudeSlot {
            name: "my".into(),
            is_env: false,
            cli_account_dir: Some(account_dir),
        };
        assert_eq!(
            claude_access(&sources, &slot).await,
            Some(AccessOutcome::KeychainUnreadable)
        );
        assert_eq!(claude_access(&sources, &slot).await, None);
    }

    #[tokio::test]
    async fn the_keychain_reader_reads_once_existence_is_known_and_marks_locked_items_unreadable() {
        let dir = std::path::Path::new("/tmp/accounts/0123456789abcdef0123456789abcdef");
        let service = claude_cli_keychain_service(dir);
        assert!(service.starts_with("Claude Code-credentials-"));
        let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder = Arc::clone(&recorded);
        let run: SecurityRunner = Arc::new(move |args, _timeout| {
            recorder.lock().expect("lock").push(args.clone());
            let result = if args.iter().any(|arg| arg == "-w") {
                Ok(r#"{"claudeAiOauth":{"accessToken":"dummy","expiresAt":200}}"#.to_owned())
            } else {
                Ok(String::new())
            };
            Box::pin(async move { result })
        });
        assert_eq!(
            read_claude_cli_keychain_with(dir, 100, Some("owner"), true, &run).await,
            Some(ClaudeLoginRead::Token("dummy".into()))
        );
        {
            let calls = recorded.lock().expect("lock");
            assert_eq!(calls.len(), 2);
            assert!(!calls[0].iter().any(|arg| arg == "-w"));
            assert!(calls[1].iter().any(|arg| arg == "-w"));
        }
        let locked: SecurityRunner = Arc::new(|args, _timeout| {
            let has_secret = args.iter().any(|arg| arg == "-w");
            Box::pin(async move {
                if has_secret {
                    Err(SecurityFailure {
                        status: Some(36),
                        stderr: "User interaction is not allowed.".into(),
                    })
                } else {
                    Ok(String::new())
                }
            })
        });
        assert_eq!(
            read_claude_cli_keychain_with(dir, 100, Some("owner"), true, &locked).await,
            Some(ClaudeLoginRead::Unreadable)
        );
        assert_eq!(
            read_claude_cli_keychain_with(dir, 100, Some("owner"), false, &locked).await,
            None
        );
    }

    #[tokio::test]
    async fn unaskable_accounts_name_slots_without_a_token_and_chatgpt_accounts_report_expiry() {
        use serde_json::json;
        let store = Arc::new(maho_ai::auth::credential_store::InMemoryCredentialStore::new());
        let claude = Credential::OAuth(OAuthCredential::new("", "", 0.0).with_extra(
            "accounts",
            json!([
                {"name": "signed-out", "store": "claude-cli", "signInRequired": "expired"},
                {"name": "no-dir", "store": "claude-cli", "dirId": "not-a-dir"},
                {"name": "ok", "store": "claude-cli", "dirId": "0123456789abcdef0123456789abcdef"}
            ]),
        ));
        store
            .modify(
                "anthropic-subscription",
                Box::new(move |_| {
                    let claude = claude.clone();
                    Box::pin(async move { Ok(Some(claude)) })
                }),
                None,
            )
            .await
            .expect("store claude");
        let chatgpt = Credential::OAuth(OAuthCredential::new("tok", "ref", 1_000.0).with_extra(
            "accounts",
            json!([
                {"name": "empty", "access": ""},
                {"name": "live", "access": "a", "expires": 9_999.0}
            ]),
        ));
        store
            .modify(
                "chatgpt-subscription",
                Box::new(move |_| {
                    let chatgpt = chatgpt.clone();
                    Box::pin(async move { Ok(Some(chatgpt)) })
                }),
                None,
            )
            .await
            .expect("store chatgpt");
        let sources = AccountSources {
            store,
            env: Arc::new(|_| None),
            now: Arc::new(|| 5_000),
            agent_dir: Some(std::path::PathBuf::from("/tmp/agent")),
            read_claude_cli_keychain: None,
        };
        assert_eq!(
            list_unaskable_accounts(&sources).await.expect("list"),
            vec![
                UnaskableAccount {
                    provider: UsageProvider::AnthropicSubscription,
                    account: "signed-out".into(),
                    reason: UnreadReason::SignInRequired,
                },
                UnaskableAccount {
                    provider: UsageProvider::AnthropicSubscription,
                    account: "no-dir".into(),
                    reason: UnreadReason::NoToken,
                },
                UnaskableAccount {
                    provider: UsageProvider::ChatgptSubscription,
                    account: "empty".into(),
                    reason: UnreadReason::NoToken,
                },
            ]
        );
        let accounts = chatgpt_accounts(
            Some(Credential::OAuth(OAuthCredential::new(
                "tok", "ref", 1_000.0,
            ))),
            Arc::new(|| 5_000),
        );
        assert!(
            accounts[0].expired.as_ref().expect("expired check")(),
            "a token past its expiry reports expired"
        );
    }

    struct UnreadableStore;

    #[async_trait::async_trait]
    impl CredentialStore for UnreadableStore {
        async fn read(
            &self,
            _provider_id: &str,
            _options: Option<maho_ai::auth::types::AuthOperationOptions>,
        ) -> anyhow::Result<Option<Credential>> {
            Err(anyhow::anyhow!("auth.json unreadable"))
        }

        async fn list(
            &self,
            _options: Option<maho_ai::auth::types::AuthOperationOptions>,
        ) -> anyhow::Result<Vec<maho_ai::auth::types::CredentialInfo>> {
            Err(anyhow::anyhow!("auth.json unreadable"))
        }

        async fn modify(
            &self,
            _provider_id: &str,
            _f: Box<
                dyn FnOnce(
                        Option<Credential>,
                    ) -> Pin<
                        Box<
                            dyn std::future::Future<Output = anyhow::Result<Option<Credential>>>
                                + Send,
                        >,
                    > + Send,
            >,
            _options: Option<maho_ai::auth::types::AuthOperationOptions>,
        ) -> anyhow::Result<Option<Credential>> {
            Err(anyhow::anyhow!("auth.json unreadable"))
        }

        async fn modify_or_delete(
            &self,
            _provider_id: &str,
            _f: Box<
                dyn FnOnce(
                        Option<Credential>,
                    ) -> Pin<
                        Box<
                            dyn std::future::Future<Output = anyhow::Result<Option<Credential>>>
                                + Send,
                        >,
                    > + Send,
            >,
            _options: Option<maho_ai::auth::types::AuthOperationOptions>,
        ) -> anyhow::Result<Option<Credential>> {
            Err(anyhow::anyhow!("auth.json unreadable"))
        }

        async fn delete(
            &self,
            _provider_id: &str,
            _options: Option<maho_ai::auth::types::AuthOperationOptions>,
        ) -> anyhow::Result<()> {
            Err(anyhow::anyhow!("auth.json unreadable"))
        }
    }

    #[tokio::test]
    async fn an_unreadable_credential_store_is_an_error_not_an_empty_list() {
        let sources = AccountSources {
            store: Arc::new(UnreadableStore),
            env: Arc::new(|_| None),
            now: Arc::new(|| 5_000),
            agent_dir: None,
            read_claude_cli_keychain: None,
        };
        let error = list_unaskable_accounts(&sources)
            .await
            .expect_err("a store read error propagates");
        assert!(error.contains("auth.json unreadable"));
    }

    #[tokio::test]
    async fn falsy_sign_in_required_marks_are_not_signed_out() {
        use serde_json::json;
        let store = Arc::new(maho_ai::auth::credential_store::InMemoryCredentialStore::new());
        let claude = Credential::OAuth(OAuthCredential::new("", "", 0.0).with_extra(
            "accounts",
            json!([
                {"name": "false-flag", "store": "claude-cli", "signInRequired": false, "dirId": "0123456789abcdef0123456789abcdef"},
                {"name": "empty-reason", "store": "claude-cli", "signInRequired": "", "dirId": "0123456789abcdef0123456789abcdef"},
                {"name": "null-reason", "store": "claude-cli", "signInRequired": null, "dirId": "0123456789abcdef0123456789abcdef"},
                {"name": "signed-out", "store": "claude-cli", "signInRequired": "login_expired"}
            ]),
        ));
        store
            .modify(
                "anthropic-subscription",
                Box::new(move |_| {
                    let claude = claude.clone();
                    Box::pin(async move { Ok(Some(claude)) })
                }),
                None,
            )
            .await
            .expect("store claude");
        let sources = AccountSources {
            store,
            env: Arc::new(|_| None),
            now: Arc::new(|| 5_000),
            agent_dir: Some(std::path::PathBuf::from("/tmp/agent")),
            read_claude_cli_keychain: None,
        };
        assert_eq!(
            list_unaskable_accounts(&sources).await.expect("list"),
            vec![UnaskableAccount {
                provider: UsageProvider::AnthropicSubscription,
                account: "signed-out".into(),
                reason: UnreadReason::SignInRequired,
            }]
        );
    }
}
