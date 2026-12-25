//! Port of senpi `anthropic-subscription/claude-cli-linked-login.ts` (v2026.12.6; senpi#8193, senpi#7968).
//!
//! The owner's live access token for a linked `claude-cli` slot. The login lives in the owner's account dir:
//! the file store on Linux and Windows, the macOS Keychain (senpi#7837). A stale login is renewed once by the
//! claude CLI inside the owner's own store (a real dir, never a link), so the rotated pair lands where the
//! owner's CLI reads it and nothing is forked; any login still unusable afterwards refuses with the reason that
//! is true of it. The Keychain item is named from the config dir path as the owner's engine spells it, never
//! resolved (senpi#7968), so the read and the renewal both run under that spelling, falling back to the resolved
//! spelling only when the owner's has no item.
use crate::claude_cli_keychain::KeychainLogin;
use crate::claude_cli_login::{
    ClaudeCliLoginRead, is_account_dir, read_claude_cli_login_with_sign_in_end,
};
use crate::claude_cli_owner_refresh::{
    OwnerLoginRefreshInput, OwnerLoginRefreshTimeout, refresh_owner_login,
};
use serde_json::{Value, json};
use sha2::Digest;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const LINKED_SIGN_IN_REQUIRED_ERROR: &str = "authentication_failed: claude_sign_in_required: The Claude sign-in Dori shares on this computer has expired. Open OmO here and send it one message to renew it, or sign in again.";
const LINKED_LOGIN_MISSING_ERROR: &str = "authentication_failed: claude_linked_sign_in_missing: There's no Claude sign-in on this computer for Dori to use. Sign in to Claude, here or in OmO.";
const LINKED_LOGIN_UNREADABLE_ERROR: &str = "authentication_failed: claude_linked_sign_in_unreadable: Dori couldn't read your Claude sign-in on this computer. Sign in to Claude for this Dori to keep going.";
const OWNER_REFRESH_PROMPT: &str = "Reply with OK.";
/// Leave time for SDK initialization and the first request. Usage polling still checks the actual
/// deadline (senpi#6511).
pub const TURN_EXPIRY_MARGIN_MS: u64 = 120_000;

/// Where the owner's login was found: the file store or the Keychain (senpi `OwnerLogin.store`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LoginStore {
    File,
    Keychain,
}

/// The owner's login, and the config dir spelling it was found under: the claude CLI names the Keychain item
/// from the config dir path as spelled, never resolved, so a refresh must run under that same spelling to renew
/// the item the owner's CLI reads (senpi#7968).
#[derive(Clone, Debug)]
struct OwnerLogin {
    read: ClaudeCliLoginRead,
    store: LoginStore,
    config_dir: PathBuf,
    /// When the stored sign-in ends, from the same read as `read` (senpi#5350).
    sign_in_ends_at: Option<u64>,
}

impl OwnerLogin {
    /// The login a linked slot is prepared with: the Keychain modification date is not tracked for it.
    fn linked_login(&self) -> KeychainLogin {
        KeychainLogin {
            read: self.read.clone(),
            modified_at: None,
            sign_in_ends_at: self.sign_in_ends_at,
        }
    }
}

/// The owner's account dir: each spelling to look the Keychain item up under, the owner's own first; its real
/// path (senpi `OwnerAccountDir`).
#[derive(Clone)]
struct OwnerAccountDir {
    spellings: Vec<PathBuf>,
    resolved: PathBuf,
}

fn owner_account_dir(
    owner: &maho_core::linked_sign_in::LinkedSignInOwner,
    dir_id: &str,
) -> anyhow::Result<OwnerAccountDir> {
    let spelled = crate::claude_cli_account_dir::account_dir_for(&owner.spelled, dir_id)?;
    let resolved = crate::claude_cli_account_dir::account_dir_for(&owner.resolved, dir_id)?;
    let spellings = if spelled == resolved {
        vec![spelled]
    } else {
        vec![spelled, resolved.clone()]
    };
    Ok(OwnerAccountDir {
        spellings,
        resolved,
    })
}

/// The Keychain read behind the lane boundary (senpi `activeBoundary.readClaudeCliKeychain`): `None` off macOS. It
/// carries the item modification date an engine-opaque login can be told rotated by, and the sign-in end.
pub type KeychainLoginRead = Arc<
    dyn Fn(
            &Path,
            u64,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<KeychainLogin>> + Send>>
        + Send
        + Sync,
>;

/// The owner-run renewal (senpi's scripted `query` in tests): runs the claude CLI on the given owner config dir
/// until it settles or the signal aborts. `None` on the boundary is the real spawn ([`run_owner_refresh`]).
pub type OwnerRefreshRunner = Arc<
    dyn Fn(
            PathBuf,
            maho_ai::utils::abort::AbortSignal,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send>>
        + Send
        + Sync,
>;

/// The lane's view of the outside world for a linked slot (senpi `auth-lane-boundary.ts`): the clock, the
/// Keychain read, the renewal run, the renewal deadline and the lock-retry wait, all injectable so the tests run
/// hermetically.
#[derive(Clone)]
pub struct LinkedBoundary {
    pub now: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub read_keychain_login: KeychainLoginRead,
    pub run_refresh: Option<OwnerRefreshRunner>,
    pub owner_refresh_timeout: Duration,
    pub retry_wait: Option<crate::claude_cli_owner_refresh::LockRetryWait>,
}

impl Default for LinkedBoundary {
    fn default() -> Self {
        let deps = crate::claude_cli_keychain::KeychainReaderDeps::default_deps();
        Self {
            now: Arc::new(|| maho_ai::utils::diagnostics::now_ms().max(0) as u64),
            read_keychain_login: Arc::new(move |config_dir: &Path, now: u64| {
                let config_dir = config_dir.to_path_buf();
                let deps = deps.clone();
                Box::pin(async move {
                    crate::claude_cli_keychain::read_claude_cli_keychain(&config_dir, now, &deps)
                        .await
                })
            }),
            run_refresh: None,
            owner_refresh_timeout: crate::claude_cli_owner_refresh::OWNER_REFRESH_TIMEOUT,
            retry_wait: None,
        }
    }
}

/// The file store first: anything stored there but unusable (a link, a malformed value) refuses as it is, so the
/// Keychain never stands in for a credential file this engine rejected. Only a missing file consults the
/// Keychain, under the owner's spelling and then the resolved one (senpi#7968); off macOS there is none.
async fn read_owner_login(engine: &OwnerAccountDir, boundary: &LinkedBoundary) -> OwnerLogin {
    let deadline = (boundary.now)().saturating_add(TURN_EXPIRY_MARGIN_MS);
    let spelled = engine
        .spellings
        .first()
        .cloned()
        .unwrap_or_else(|| engine.resolved.clone());
    let (file, sign_in_ends_at) =
        read_claude_cli_login_with_sign_in_end(&engine.resolved, deadline);
    if !matches!(file, ClaudeCliLoginRead::Missing) {
        return OwnerLogin {
            read: file,
            store: LoginStore::File,
            config_dir: spelled,
            sign_in_ends_at,
        };
    }
    let mut store = LoginStore::File;
    for config_dir in &engine.spellings {
        let Some(keychain) = (boundary.read_keychain_login)(config_dir, deadline).await else {
            break;
        };
        if !matches!(keychain.read, ClaudeCliLoginRead::Missing) {
            return OwnerLogin {
                read: keychain.read,
                store: LoginStore::Keychain,
                config_dir: config_dir.clone(),
                sign_in_ends_at: keychain.sign_in_ends_at,
            };
        }
        store = LoginStore::Keychain;
    }
    OwnerLogin {
        read: ClaudeCliLoginRead::Missing,
        store,
        config_dir: spelled,
        sign_in_ends_at: None,
    }
}

/// The verdict of re-reading a login after an authentication rejection (senpi `LoginAfterRejection`): the stored
/// login already changed (`replaced`), only the CLI can read the current opaque store (`opaque`), or nothing
/// suggests a different login (`unchanged`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginAfterRejection {
    Replaced,
    Opaque,
    Unchanged,
}

/// The login an unlinked CLI slot's own directory holds (senpi `readClaudeCliLogin` plus the Keychain metadata):
/// the file store first, then the Keychain under that one directory. Unlike [`read_owner_login`], there is no owner
/// spelling and no renewal: a regular account reopens its own opaque store through a fresh CLI process.
pub async fn read_cli_login(account_dir: &Path, boundary: &LinkedBoundary) -> KeychainLogin {
    let deadline = (boundary.now)().saturating_add(TURN_EXPIRY_MARGIN_MS);
    let (file, sign_in_ends_at) = read_claude_cli_login_with_sign_in_end(account_dir, deadline);
    if !matches!(file, ClaudeCliLoginRead::Missing) {
        return KeychainLogin {
            read: file,
            modified_at: None,
            sign_in_ends_at,
        };
    }
    let Some(keychain) = (boundary.read_keychain_login)(account_dir, deadline).await else {
        return KeychainLogin {
            read: ClaudeCliLoginRead::Missing,
            modified_at: None,
            sign_in_ends_at: None,
        };
    };
    if matches!(keychain.read, ClaudeCliLoginRead::Missing) {
        return KeychainLogin {
            read: ClaudeCliLoginRead::Missing,
            modified_at: None,
            sign_in_ends_at: None,
        };
    }
    keychain
}

/// `claude-cli\0{dir}\0{kind}` digest of a prepared login, adding the access token for a readable one or the
/// Keychain modification date for an opaque unreadable one (senpi `loginDigest`). A changed Keychain date therefore
/// changes the resident credential digest and retires the CLI even though the secret itself was never read.
pub fn login_digest(resolved: &Path, login: &KeychainLogin) -> String {
    let mut digest = sha2::Sha256::new();
    digest.update(b"claude-cli\0");
    digest.update(resolved.to_string_lossy().as_bytes());
    digest.update(b"\0");
    let kind = match &login.read {
        ClaudeCliLoginRead::Token(_) => "token",
        ClaudeCliLoginRead::Missing => "missing",
        ClaudeCliLoginRead::Unreadable => "unreadable",
        ClaudeCliLoginRead::Stale => "stale",
    };
    digest.update(kind.as_bytes());
    if let ClaudeCliLoginRead::Token(access) = &login.read {
        digest.update(access.as_bytes());
    } else if matches!(login.read, ClaudeCliLoginRead::Unreadable)
        && let Some(modified_at) = &login.modified_at
    {
        digest.update(modified_at.as_bytes());
    }
    format!("{:x}", digest.finalize())
}

/// Whether the rejected login was replaced, is opaque to this engine, or is unchanged (senpi
/// `loginAfterRejection`). `prepared_digest` is the digest the rejected attempt was spawned with; `linked` marks a
/// slot served by an owner token, which must supply a readable token and so never retries an opaque store.
pub fn login_after_rejection(
    prepared: &KeychainLogin,
    prepared_digest: &str,
    latest: &KeychainLogin,
    resolved: &Path,
    linked: bool,
) -> LoginAfterRejection {
    if matches!(latest.read, ClaudeCliLoginRead::Token(_))
        && login_digest(resolved, latest) != prepared_digest
    {
        return LoginAfterRejection::Replaced;
    }
    // Only a regular (unlinked) CLI can reopen its own opaque store. A linked account runs on the owner's token
    // and must present a readable one; its opaque login is not retried here.
    if !linked
        && (matches!(latest.read, ClaudeCliLoginRead::Unreadable)
            || matches!(prepared.read, ClaudeCliLoginRead::Unreadable))
    {
        if latest.modified_at.is_some() && latest.modified_at != prepared.modified_at {
            return LoginAfterRejection::Replaced;
        }
        return LoginAfterRejection::Opaque;
    }
    LoginAfterRejection::Unchanged
}

/// Why the owner's login could not be used, each told truly (senpi `linkedLoginError`). Test-only visibility:
/// the strings are the machine-consumed refusal prefixes of the lane, pinned by the tests below.
fn linked_login_error(login: &OwnerLogin, timeout: Option<Duration>) -> anyhow::Error {
    if let Some(timeout) = timeout {
        return anyhow::anyhow!("{}", refresh_timeout_message(login.store, timeout));
    }
    match login.read {
        ClaudeCliLoginRead::Unreadable => anyhow::anyhow!("{LINKED_LOGIN_UNREADABLE_ERROR}"),
        ClaudeCliLoginRead::Missing if login.store == LoginStore::Keychain => {
            anyhow::anyhow!("{LINKED_LOGIN_MISSING_ERROR}")
        }
        ClaudeCliLoginRead::Missing | ClaudeCliLoginRead::Stale | ClaudeCliLoginRead::Token(_) => {
            anyhow::anyhow!("{LINKED_SIGN_IN_REQUIRED_ERROR}")
        }
    }
}

fn refresh_timeout_message(store: LoginStore, timeout: Duration) -> String {
    let seconds = timeout.as_millis().div_ceil(1000);
    match store {
        LoginStore::Keychain => format!(
            "authentication_failed: claude_linked_sign_in_unreadable: Your Claude sign-in on this computer has expired, and Claude didn't finish renewing it within {seconds} seconds: macOS is likely waiting for you to allow Keychain access. Allow it and try again, or sign in to Claude for this Dori."
        ),
        LoginStore::File => format!(
            "authentication_failed: claude_sign_in_required: The Claude sign-in Dori shares on this computer has expired, and Claude didn't finish renewing it within {seconds} seconds. Open OmO here and send it one message to renew it, or sign in again."
        ),
    }
}

/// What the owner-run renewal spawns (senpi `LinkedOwnerRun`): the claude CLI on the owner's config dir spelling,
/// with the attempt's environment and cwd.
#[derive(Clone)]
pub struct LinkedOwnerRun {
    pub executable: std::path::PathBuf,
    pub model: Option<String>,
    pub environment: BTreeMap<String, String>,
    pub cwd: PathBuf,
    pub signal: Option<maho_ai::utils::abort::AbortSignal>,
}

/// The environment of the renewal spawn: the attempt's environment with every inherited credential and redirect
/// stripped and the owner's config dir pinned (`buildClaudeCliEnvironment`), so the CLI can only renew the login
/// in the owner's own store.
pub fn owner_refresh_environment(
    run: &LinkedOwnerRun,
    config_dir: &Path,
) -> BTreeMap<String, String> {
    crate::claude_cli_environment::build_claude_cli_environment(&run.environment, config_dir, None)
}

/// Options of the renewal spawn (senpi `runOwnerRefresh`): one turn on the owner's account dir with no token
/// injected, no tools, none of the owner's settings, hooks or MCP servers, and no session written
/// (`persistSession: false`), so nothing lands in the owner's transcripts or settings.
pub fn owner_refresh_options(run: &LinkedOwnerRun, config_dir: &Path) -> Value {
    let mut options = json!({
        "cwd": run.cwd.to_string_lossy(),
        "tools": [],
        "maxTurns": 1,
        "settingSources": [],
        "mcpServers": {},
        "extraArgs": {
            "print": null,
            "no-session-persistence": null,
            "strict-mcp-config": null,
        },
    });
    if let Some(model) = &run.model {
        options["model"] = json!(model);
    }
    options["env"] =
        serde_json::to_value(owner_refresh_environment(run, config_dir)).unwrap_or(Value::Null);
    options
}

/// Has the claude CLI renew the owner's login inside the owner's own store (senpi#8193): the CLI must report
/// the owner's own login, exactly like an unlinked account's turn (senpi#4436) — a leak refuses by name. The
/// child runs on the cleaned environment only, never the attempt's raw one. An abort (deadline, caller, lock
/// loss) closes the handle, which kills and reaps the child before this returns, like upstream's `query.close()`
/// in `finally`.
pub async fn run_owner_refresh(
    config_dir: &Path,
    run: &LinkedOwnerRun,
    signal: maho_ai::utils::abort::AbortSignal,
) -> anyhow::Result<()> {
    let options = owner_refresh_options(run, config_dir);
    let environment = owner_refresh_environment(run, config_dir);
    crate::session_cwd::require_anthropic_subscription_cwd(Some(&run.cwd))?;
    let mut handle =
        crate::sdk_boundary::SdkQueryHandle::spawn(&run.executable, &options, &environment).await?;
    let turn = async {
        crate::claude_cli_token_source::verify_claude_cli_initialization(&handle.initialization)?;
        handle
            .send(json!({
                "type": "user",
                "message": { "role": "user", "content": OWNER_REFRESH_PROMPT },
                "parent_tool_use_id": null,
                "session_id": "",
            }))
            .await?;
        while let Some(message) = handle.next().await {
            let message = message?;
            if let Some(failure) = crate::long_context_retry::sdk_failure(&message) {
                let detail = failure
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| failure.to_string());
                anyhow::bail!("{detail}");
            }
            if message["type"] == "result" {
                break;
            }
        }
        Ok::<(), anyhow::Error>(())
    };
    let result = maho_ai::utils::abort::race_with_abort_signal(turn, &signal)
        .await
        .unwrap_or_else(|reason| Err(anyhow::Error::from(reason)));
    let closed = handle.close().await;
    result.and(closed)
}

/// Prepared `claude-cli` login state for a single attempt (senpi `prepareClaudeLogin`, senpi#6511).
pub struct PreparedClaudeLogin {
    pub spellings: Vec<PathBuf>,
    pub account_dir: PathBuf,
    pub prepared: KeychainLogin,
    pub credential_digest: String,
    pub access_token: Option<String>,
    pub linked: bool,
    /// When the account's sign-in itself ends; only reported for a usable login (senpi#5350).
    pub sign_in_ends_at: Option<u64>,
}

/// Re-reads a linked slot's owner login under its stored spellings (senpi#6511).
pub async fn read_linked_login(
    spellings: &[PathBuf],
    resolved: &Path,
    boundary: &LinkedBoundary,
) -> KeychainLogin {
    read_owner_login(
        &OwnerAccountDir {
            spellings: spellings.to_vec(),
            resolved: resolved.to_path_buf(),
        },
        boundary,
    )
    .await
    .linked_login()
}

async fn read_login_for_preparation(
    dir: &OwnerAccountDir,
    boundary: &LinkedBoundary,
    linked: bool,
) -> (OwnerLogin, KeychainLogin) {
    if linked {
        let owner_login = read_owner_login(dir, boundary).await;
        let keychain_login = owner_login.linked_login();
        (owner_login, keychain_login)
    } else {
        let keychain_login = read_cli_login(&dir.resolved, boundary).await;
        let owner_login = OwnerLogin {
            read: keychain_login.read.clone(),
            store: LoginStore::File,
            config_dir: dir
                .spellings
                .first()
                .cloned()
                .unwrap_or_else(|| dir.resolved.clone()),
            sign_in_ends_at: keychain_login.sign_in_ends_at,
        };
        (owner_login, keychain_login)
    }
}

/// Only Claude Code exchanges and persists the grant. Both regular and linked turns use the same owner
/// lock and re-read the login inside it, including the spelling of the Keychain item to renew (senpi#6511).
async fn prepare_owner_login(
    dir: &OwnerAccountDir,
    run: &LinkedOwnerRun,
    boundary: &LinkedBoundary,
    linked: bool,
) -> anyhow::Result<(OwnerLogin, KeychainLogin)> {
    let refresh_failure: Arc<std::sync::Mutex<Option<anyhow::Error>>> =
        Arc::new(std::sync::Mutex::new(None));
    let latest_read: Arc<std::sync::Mutex<Option<(OwnerLogin, KeychainLogin)>>> =
        Arc::new(std::sync::Mutex::new(None));
    let refreshing: Arc<std::sync::Mutex<Option<OwnerLogin>>> =
        Arc::new(std::sync::Mutex::new(None));

    let owned_dir = Arc::new(dir.clone());
    let owned_boundary = boundary.clone();
    let read_slot = Arc::clone(&latest_read);
    let read = move || -> std::pin::Pin<Box<dyn std::future::Future<Output = ClaudeCliLoginRead> + Send>> {
        let dir = Arc::clone(&owned_dir);
        let boundary = owned_boundary.clone();
        let read_slot = Arc::clone(&read_slot);
        Box::pin(async move {
            let pair = read_login_for_preparation(&dir, &boundary, linked).await;
            let kind = pair.0.read.clone();
            *read_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(pair);
            kind
        })
    };

    let owned_run = Arc::new(run.clone());
    let owned_runner = boundary.run_refresh.clone();
    let fallback_config_dir = dir
        .spellings
        .first()
        .cloned()
        .unwrap_or_else(|| dir.resolved.clone());
    let read_for_refresh = Arc::clone(&latest_read);
    let refreshing_slot = Arc::clone(&refreshing);
    let recorded_failure = Arc::clone(&refresh_failure);
    let refresh = move |signal: maho_ai::utils::abort::AbortSignal| -> std::pin::Pin<
        Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send>,
    > {
        let current = read_for_refresh
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|(owner, _)| owner.clone())
            .unwrap_or_else(|| OwnerLogin {
                read: ClaudeCliLoginRead::Stale,
                store: LoginStore::File,
                config_dir: fallback_config_dir.clone(),
                sign_in_ends_at: None,
            });
        *refreshing_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(current.clone());
        let config_dir = current.config_dir;
        let run = Arc::clone(&owned_run);
        let runner = owned_runner.clone();
        let recorded_failure = Arc::clone(&recorded_failure);
        Box::pin(async move {
            let ran = match &runner {
                Some(runner) => runner(config_dir.clone(), signal.clone()).await,
                None => run_owner_refresh(&config_dir, &run, signal.clone()).await,
            };
            match ran {
                Ok(()) => Ok(()),
                Err(error) => {
                    if error
                        .downcast_ref::<crate::claude_cli_token_source::ClaudeCliTokenSourceLeak>()
                        .is_some()
                        || signal.aborted()
                    {
                        Err(error)
                    } else {
                        // The CLI may have saved the login before its model request failed.
                        *recorded_failure
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(error);
                        Ok(())
                    }
                }
            }
        })
    };

    let input = OwnerLoginRefreshInput {
        owner_account_dir: &dir.resolved,
        read: &read,
        refresh: &refresh,
        timeout: boundary.owner_refresh_timeout,
        signal: run.signal.as_ref(),
        wait: boundary.retry_wait.clone(),
    };

    let renewed_kind = match refresh_owner_login(input).await {
        Ok(read) => read,
        Err(error) => {
            if linked
                && let Some(timeout) = error.downcast_ref::<OwnerLoginRefreshTimeout>()
                && let Some(stale) = refreshing
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
                    .filter(|owner| matches!(owner.read, ClaudeCliLoginRead::Stale))
            {
                return Err(linked_login_error(&stale, Some(timeout.timeout)));
            }
            return Err(error);
        }
    };

    let (owner_login, keychain_login) = latest_read
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
        .unwrap_or_else(|| {
            let owner_login = OwnerLogin {
                read: renewed_kind.clone(),
                store: LoginStore::File,
                config_dir: dir
                    .spellings
                    .first()
                    .cloned()
                    .unwrap_or_else(|| dir.resolved.clone()),
                sign_in_ends_at: None,
            };
            let keychain_login = KeychainLogin {
                read: renewed_kind,
                modified_at: None,
                sign_in_ends_at: None,
            };
            (owner_login, keychain_login)
        });

    if !matches!(owner_login.read, ClaudeCliLoginRead::Token(_)) {
        let cause = refresh_failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if linked {
            let mut error = linked_login_error(&owner_login, None);
            if let Some(cause) = cause {
                error = error.context(cause.to_string());
            }
            return Err(error);
        }
        // After an attempted rotation, never start another CLI with the unconfirmed grant.
        if refreshing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
        {
            return Err(cause.unwrap_or_else(|| {
                anyhow::anyhow!(
                    "Claude Code did not save a renewed login. Try again or run /login anthropic-subscription."
                )
            }));
        }
    }

    Ok((owner_login, keychain_login))
}

/// When an account's sign-in itself ends (its refresh grant), as its store reads now; never refreshes anything
/// (senpi `readClaudeSignInEnd`). `account_dir` is used when no owner store is linked.
pub async fn read_claude_sign_in_end(
    owner: Option<&maho_core::linked_sign_in::LinkedSignInOwner>,
    dir_id: &str,
    account_dir: &Path,
    boundary: &LinkedBoundary,
) -> Option<u64> {
    let dir = match owner {
        Some(owner) => owner_account_dir(owner, dir_id).ok()?,
        None => OwnerAccountDir {
            spellings: vec![account_dir.to_path_buf()],
            resolved: account_dir.to_path_buf(),
        },
    };
    read_owner_login(&dir, boundary).await.sign_in_ends_at
}

/// A regular account only hands the CLI its directory. A linked one needs a live access token from the
/// owner's store. Both renew a login near expiry and retire a resident process when the login changes in
/// place (senpi#6511).
pub async fn prepare_claude_login(
    owner: Option<&maho_core::linked_sign_in::LinkedSignInOwner>,
    dir_id: &str,
    run: &LinkedOwnerRun,
    boundary: &LinkedBoundary,
) -> anyhow::Result<PreparedClaudeLogin> {
    let linked = owner.is_some();
    let dir = match owner {
        Some(owner) => owner_account_dir(owner, dir_id)?,
        None => OwnerAccountDir {
            spellings: vec![run.cwd.clone()],
            resolved: run.cwd.clone(),
        },
    };
    let (owner_login, prepared_login) = if linked {
        let initial = read_owner_login(&dir, boundary).await;
        let pair =
            if matches!(initial.read, ClaudeCliLoginRead::Stale) && is_account_dir(&dir.resolved) {
                prepare_owner_login(&dir, run, boundary, true).await?
            } else {
                let keychain_login = initial.linked_login();
                (initial, keychain_login)
            };
        if !matches!(pair.0.read, ClaudeCliLoginRead::Token(_)) {
            return Err(linked_login_error(&pair.0, None));
        }
        pair
    } else if is_account_dir(&dir.resolved) {
        // Wait out a concurrent refresh even if the CLI store is opaque to the engine.
        prepare_owner_login(&dir, run, boundary, false).await?
    } else {
        // An unlinked slot whose directory is missing or a link has no owner lock to take.
        read_login_for_preparation(&dir, boundary, false).await
    };
    let credential_digest = login_digest(&dir.resolved, &prepared_login);
    let access_token = match (&owner, &owner_login.read) {
        (Some(_), ClaudeCliLoginRead::Token(access)) => Some(access.clone()),
        _ => None,
    };
    let sign_in_ends_at = match prepared_login.read {
        ClaudeCliLoginRead::Token(_) => prepared_login.sign_in_ends_at,
        _ => None,
    };
    Ok(PreparedClaudeLogin {
        sign_in_ends_at,
        spellings: dir.spellings,
        account_dir: dir.resolved,
        prepared: prepared_login,
        credential_digest,
        access_token,
        linked,
    })
}

/// The owner's live access token for a linked `claude-cli` slot (senpi `linkedOwnerAccessToken`).
pub async fn linked_owner_access_token(
    owner: &maho_core::linked_sign_in::LinkedSignInOwner,
    dir_id: &str,
    run: &LinkedOwnerRun,
    boundary: &LinkedBoundary,
) -> anyhow::Result<String> {
    let prepared = prepare_claude_login(Some(owner), dir_id, run, boundary).await?;
    prepared
        .access_token
        .ok_or_else(|| anyhow::anyhow!("{LINKED_SIGN_IN_REQUIRED_ERROR}"))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const NOW: u64 = 1_800_000_000_000;
    const DIR_ID: &str = "0123456789abcdef0123456789abcdef";

    struct Fixture {
        _temp: tempfile::TempDir,
        root: PathBuf,
        owner: maho_core::linked_sign_in::LinkedSignInOwner,
        owner_seat: PathBuf,
        resolved_seat: PathBuf,
        linked_seat: PathBuf,
        keychain: Arc<Mutex<KeychainState>>,
        refreshes: Arc<Mutex<Vec<PathBuf>>>,
        boundary: LinkedBoundary,
    }

    #[derive(Default)]
    struct KeychainState {
        read: Option<ClaudeCliLoginRead>,
        items: BTreeMap<PathBuf, ClaudeCliLoginRead>,
        sign_in_ends_at: Option<u64>,
        lookups: Vec<PathBuf>,
    }

    fn seat_for(agent_dir: &Path) -> PathBuf {
        crate::claude_cli_account_dir::account_dir_for(agent_dir, DIR_ID).expect("seat")
    }

    fn linked_account(symlinked_parent: bool, seat_dir: bool) -> Fixture {
        let temp = tempfile::tempdir().expect("temp");
        let root = std::fs::canonicalize(temp.path()).expect("real root");
        let real_owner = root.join("real-home").join("owner-agent");
        std::fs::create_dir_all(&real_owner).expect("owner");
        let mut owner_dir = real_owner.clone();
        if symlinked_parent {
            std::os::unix::fs::symlink(root.join("real-home"), root.join("home"))
                .expect("home link");
            owner_dir = root.join("home").join("owner-agent");
        }
        let linked = root.join("linked-agent");
        std::fs::create_dir(&linked).expect("linked");
        let owner = maho_core::linked_sign_in::LinkedSignInOwner {
            spelled: owner_dir.clone(),
            resolved: real_owner.clone(),
        };
        let owner_seat = seat_for(&owner_dir);
        if seat_dir {
            std::fs::create_dir_all(&owner_seat).expect("owner seat");
        }
        let resolved_seat = seat_for(&real_owner);
        let linked_seat = seat_for(&linked);
        std::fs::create_dir_all(&linked_seat).expect("linked seat");
        let keychain = Arc::new(Mutex::new(KeychainState::default()));
        let refreshes = Arc::new(Mutex::new(Vec::new()));
        let boundary = {
            let keychain = keychain.clone();
            LinkedBoundary {
                now: Arc::new(|| NOW),
                read_keychain_login: Arc::new(move |config_dir: &Path, _now: u64| {
                    let state = keychain.clone();
                    let config_dir = config_dir.to_path_buf();
                    Box::pin(async move {
                        let mut state = state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        state.lookups.push(config_dir.clone());
                        let sign_in_ends_at = state.sign_in_ends_at;
                        state
                            .items
                            .get(&config_dir)
                            .cloned()
                            .or_else(|| state.read.clone())
                            .map(|read| crate::claude_cli_keychain::KeychainLogin {
                                read,
                                modified_at: None,
                                sign_in_ends_at,
                            })
                    })
                }),
                run_refresh: None,
                owner_refresh_timeout: crate::claude_cli_owner_refresh::OWNER_REFRESH_TIMEOUT,
                retry_wait: None,
            }
        };
        Fixture {
            _temp: temp,
            root,
            owner,
            owner_seat,
            resolved_seat,
            linked_seat,
            keychain,
            refreshes,
            boundary,
        }
    }

    /// Scripts the renewal: every run is recorded with the config dir it ran under, then `on_refresh` plays the
    /// CLI renewing (or not) the owner's login.
    fn script_refresh(fixture: &mut Fixture, on_refresh: Arc<dyn Fn(&Path) + Send + Sync>) {
        let refreshes = fixture.refreshes.clone();
        fixture.boundary.run_refresh = Some(Arc::new(
            move |config_dir: PathBuf,
                  _signal: maho_ai::utils::abort::AbortSignal|
                  -> std::pin::Pin<
                Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send>,
            > {
                refreshes
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(config_dir.clone());
                on_refresh(&config_dir);
                Box::pin(async { Ok(()) })
            },
        ));
    }

    fn run(fixture: &Fixture) -> LinkedOwnerRun {
        LinkedOwnerRun {
            executable: PathBuf::from("must-not-spawn"),
            model: Some("claude-test".into()),
            environment: BTreeMap::new(),
            cwd: fixture.linked_seat.clone(),
            signal: None,
        }
    }

    fn write_login(dir: &Path, access: &str, expires: u64) {
        std::fs::create_dir_all(dir).expect("seat");
        std::fs::write(
            dir.join(".credentials.json"),
            format!(
                "{{\"claudeAiOauth\":{{\"accessToken\":\"{access}\",\"expiresAt\":{expires}}}}}"
            ),
        )
        .expect("login");
    }

    fn refreshes(fixture: &Fixture) -> Vec<PathBuf> {
        fixture
            .refreshes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[tokio::test]
    async fn a_live_owner_token_is_read_without_any_refresh_run() {
        let mut fixture = linked_account(false, true);
        write_login(&fixture.owner_seat, "owner-access", NOW + 3_600_000);
        script_refresh(&mut fixture, Arc::new(|_| {}));
        let token =
            linked_owner_access_token(&fixture.owner, DIR_ID, &run(&fixture), &fixture.boundary)
                .await
                .expect("token");
        assert_eq!(token, "owner-access");
        assert_eq!(
            refreshes(&fixture),
            Vec::<PathBuf>::new(),
            "a live token is read, never renewed"
        );
    }

    /// senpi#5350: the sign-in end arrives with the login read itself, so a turn opens the Keychain item once,
    /// also for an item that names no end.
    #[tokio::test]
    async fn a_keychain_turn_reads_the_item_once_and_carries_its_sign_in_end() {
        for sign_in_ends_at in [Some(NOW + 1_000), None] {
            for linked in [true, false] {
                let fixture = linked_account(false, true);
                {
                    let mut keychain = fixture.keychain.lock().expect("kc");
                    keychain.read = Some(ClaudeCliLoginRead::Token("kc-token".into()));
                    keychain.sign_in_ends_at = sign_in_ends_at;
                }
                let owner = linked.then_some(&fixture.owner);
                let seat = if linked {
                    &fixture.owner_seat
                } else {
                    &fixture.linked_seat
                };
                let prepared =
                    prepare_claude_login(owner, DIR_ID, &run(&fixture), &fixture.boundary)
                        .await
                        .expect("prepare");
                assert_eq!(prepared.sign_in_ends_at, sign_in_ends_at);
                assert_eq!(
                    fixture.keychain.lock().expect("kc").lookups,
                    vec![seat.clone()]
                );
                assert_eq!(
                    read_claude_sign_in_end(owner, DIR_ID, &fixture.linked_seat, &fixture.boundary)
                        .await,
                    sign_in_ends_at
                );
            }
        }
    }

    #[tokio::test]
    async fn a_file_login_carries_its_sign_in_end_to_the_turn_and_the_account_list() {
        let fixture = linked_account(false, true);
        let ends_at = NOW + 86_400_000;
        for seat in [&fixture.owner_seat, &fixture.linked_seat] {
            std::fs::write(
                seat.join(".credentials.json"),
                format!(
                    "{{\"claudeAiOauth\":{{\"accessToken\":\"live\",\"expiresAt\":{},\"refreshTokenExpiresAt\":{ends_at}}}}}",
                    NOW + 3_600_000
                ),
            )
            .expect("login");
        }
        for owner in [Some(&fixture.owner), None] {
            let prepared = prepare_claude_login(owner, DIR_ID, &run(&fixture), &fixture.boundary)
                .await
                .expect("prepare");
            assert_eq!(prepared.sign_in_ends_at, Some(ends_at));
            assert_eq!(
                read_claude_sign_in_end(owner, DIR_ID, &fixture.linked_seat, &fixture.boundary)
                    .await,
                Some(ends_at)
            );
        }
        assert!(fixture.keychain.lock().expect("kc").lookups.is_empty());
    }

    #[tokio::test]
    async fn a_stale_owner_login_is_renewed_once_in_the_owners_store_and_its_new_token_used() {
        let mut fixture = linked_account(false, true);
        write_login(&fixture.owner_seat, "owner-expired", NOW - 1);
        script_refresh(
            &mut fixture,
            Arc::new(|config_dir: &Path| write_login(config_dir, "owner-renewed", NOW + 3_600_000)),
        );
        let token =
            linked_owner_access_token(&fixture.owner, DIR_ID, &run(&fixture), &fixture.boundary)
                .await
                .expect("renewed token");
        assert_eq!(token, "owner-renewed");
        assert_eq!(refreshes(&fixture), vec![fixture.owner_seat.clone()]);
    }

    #[tokio::test]
    async fn a_renewal_that_leaves_the_login_stale_asks_for_a_fresh_sign_in() {
        let mut fixture = linked_account(false, true);
        write_login(&fixture.owner_seat, "owner-expired", NOW - 1);
        script_refresh(&mut fixture, Arc::new(|_| {}));
        let error =
            linked_owner_access_token(&fixture.owner, DIR_ID, &run(&fixture), &fixture.boundary)
                .await
                .expect_err("still stale");
        assert!(
            error.to_string().contains("claude_sign_in_required"),
            "{error}"
        );
        assert_eq!(refreshes(&fixture).len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_keychain_renewal_past_the_45_second_deadline_refuses_naming_the_keychain() {
        let mut fixture = linked_account(false, true);
        fixture.keychain.lock().expect("kc").read = Some(ClaudeCliLoginRead::Stale);
        let started = Arc::new(Mutex::new(Vec::new()));
        let recorded = started.clone();
        // A CLI blocked on a Keychain prompt nobody answers: it never settles and ignores the abort.
        fixture.boundary.run_refresh = Some(Arc::new(
            move |config_dir: PathBuf,
                  _signal: maho_ai::utils::abort::AbortSignal|
                  -> std::pin::Pin<
                Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send>,
            > {
                recorded
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(config_dir);
                Box::pin(std::future::pending::<anyhow::Result<()>>())
            },
        ));
        let error =
            linked_owner_access_token(&fixture.owner, DIR_ID, &run(&fixture), &fixture.boundary)
                .await
                .expect_err("deadline refusal");
        let message = error.to_string();
        assert!(
            message.starts_with("authentication_failed: claude_linked_sign_in_unreadable:"),
            "{message}"
        );
        assert!(message.contains("within 45 seconds"), "{message}");
        assert!(message.contains("Keychain"), "{message}");
        assert_eq!(
            *started.lock().expect("started"),
            vec![fixture.owner_seat.clone()]
        );
        // The deadline released the lock: a waiter takes it at once.
        crate::claude_cli_owner_refresh::await_login_refresh(&fixture.resolved_seat, None, None)
            .await
            .expect("lock released");
    }

    #[test]
    fn the_deadline_rounds_partial_seconds_up() {
        assert!(
            refresh_timeout_message(LoginStore::File, Duration::from_millis(1_500))
                .contains("within 2 seconds")
        );
        assert!(
            refresh_timeout_message(LoginStore::Keychain, Duration::from_secs(45))
                .contains("within 45 seconds")
        );
    }

    #[tokio::test]
    async fn a_lock_taken_over_during_the_renewal_stops_it_with_the_lock_loss() {
        let mut fixture = linked_account(false, true);
        write_login(&fixture.owner_seat, "owner-expired", NOW - 1);
        let lock_file =
            crate::claude_cli_owner_refresh::login_refresh_lock_file(&fixture.resolved_seat)
                .expect("lock file");
        let mut name = lock_file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        name.push_str(".lock");
        let token_path = lock_file.with_file_name(name).join("owner-token");
        fixture.boundary.run_refresh = Some(Arc::new(
            move |_config_dir: PathBuf,
                  signal: maho_ai::utils::abort::AbortSignal|
                  -> std::pin::Pin<
                Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send>,
            > {
                let token_path = token_path.clone();
                Box::pin(async move {
                    std::fs::write(&token_path, "another-engine").expect("takeover");
                    signal.cancelled().await;
                    Ok(())
                })
            },
        ));
        // Bounded by more than one lock heartbeat (FILE_STORAGE_LOCK_UPDATE_MS).
        let error = tokio::time::timeout(
            Duration::from_secs(40),
            linked_owner_access_token(&fixture.owner, DIR_ID, &run(&fixture), &fixture.boundary),
        )
        .await
        .expect("the loss stops the renewal before its deadline")
        .expect_err("a lost lock refuses");
        assert!(
            error
                .downcast_ref::<maho_core::file_lock::FileLockLostError>()
                .is_some(),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_missing_or_unreadable_owner_login_refuses_with_its_own_reason() {
        let fixture = linked_account(false, true);
        fixture.keychain.lock().expect("kc").read = Some(ClaudeCliLoginRead::Missing);
        let error =
            linked_owner_access_token(&fixture.owner, DIR_ID, &run(&fixture), &fixture.boundary)
                .await
                .expect_err("missing refuses");
        assert!(
            error.to_string().contains("claude_linked_sign_in_missing"),
            "{error}"
        );
        let fixture = linked_account(false, true);
        write_login(&fixture.owner_seat, "x", 1);
        std::fs::remove_file(fixture.owner_seat.join(".credentials.json")).expect("unlink");
        std::os::unix::fs::symlink(
            fixture.owner_seat.join("nowhere"),
            fixture.owner_seat.join(".credentials.json"),
        )
        .expect("link");
        let error =
            linked_owner_access_token(&fixture.owner, DIR_ID, &run(&fixture), &fixture.boundary)
                .await
                .expect_err("unreadable refuses");
        assert!(
            error
                .to_string()
                .contains("claude_linked_sign_in_unreadable"),
            "{error}"
        );
        assert!(
            fixture.keychain.lock().expect("kc").lookups.is_empty(),
            "a rejected credential file never falls back to the Keychain"
        );
    }

    #[tokio::test]
    async fn a_missing_login_off_macos_asks_for_a_fresh_sign_in_like_upstream() {
        // senpi 8193-linked-claude-cli-stale-refresh: "no credential file exists off macOS" refuses with
        // claude_sign_in_required; only a Keychain that holds no item says claude_linked_sign_in_missing.
        let fixture = linked_account(false, true);
        let error =
            linked_owner_access_token(&fixture.owner, DIR_ID, &run(&fixture), &fixture.boundary)
                .await
                .expect_err("missing refuses");
        assert!(
            error
                .to_string()
                .starts_with("authentication_failed: claude_sign_in_required:"),
            "{error}"
        );
        assert_eq!(refreshes(&fixture), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_symlinked_owner_parent_is_looked_up_under_the_owners_spelling_first_then_the_resolved_one()
    {
        let fixture = linked_account(true, true);
        assert_ne!(fixture.owner_seat, fixture.resolved_seat);
        let dir = owner_account_dir(&fixture.owner, DIR_ID).expect("owner account dir");
        assert_eq!(
            dir.spellings,
            vec![fixture.owner_seat.clone(), fixture.resolved_seat.clone()]
        );
        assert_eq!(dir.resolved, fixture.resolved_seat);
    }

    #[test]
    fn the_owner_refresh_spawn_writes_no_session_and_loads_no_settings() {
        let fixture = linked_account(false, true);
        let run = run(&fixture);
        let options = owner_refresh_options(&run, &fixture.owner_seat);
        assert_eq!(options["maxTurns"], 1);
        assert_eq!(options["tools"], json!([]));
        assert_eq!(options["settingSources"], json!([]));
        assert_eq!(options["mcpServers"], json!({}));
        let args = crate::sdk_boundary::arguments(&options);
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--mcp-config", r#"{"mcpServers":{}}"#])
        );
        assert!(args.iter().any(|arg| arg == "--no-session-persistence"));
        assert!(args.iter().any(|arg| arg == "--strict-mcp-config"));
        assert_eq!(options["extraArgs"]["print"], Value::Null);
        assert_eq!(run.cwd, fixture.linked_seat);
    }

    /// A fake claude CLI: records its environment and pid, reports the owner's own first-party login at
    /// initialize, and on the prompt either renews the login in its config dir (`renew`) or hangs forever.
    fn fake_cli(fixture: &Fixture, renew: bool) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = fixture.root.join("claude");
        let env_file = fixture.root.join("spawn-env.json");
        let pid_file = fixture.root.join("spawn-pid");
        let on_prompt = if renew {
            " d=os.environ['CLAUDE_CONFIG_DIR']\n open(os.path.join(d,'.credentials.json'),'w').write(json.dumps({'claudeAiOauth':{'accessToken':'owner-renewed','expiresAt':9999999999999}}))\n print(json.dumps({'type':'result','subtype':'success','result':'OK'}),flush=True)\n"
        } else {
            " time.sleep(3600)\n"
        };
        let body = format!(
            "#!/usr/bin/python3\nimport json,os,sys,time\nopen({env},'w').write(json.dumps(dict(os.environ)))\nopen({pid},'w').write(str(os.getpid()))\nfor line in sys.stdin:\n f=json.loads(line)\n if f['type']=='control_request':\n  print(json.dumps({{'type':'control_response','response':{{'subtype':'success','request_id':f['request_id'],'response':{{'account':{{'apiProvider':'firstParty','tokenSource':'claude.ai','apiKeySource':'none'}}}}}}}}),flush=True)\n  continue\n{on_prompt}",
            env = serde_json::to_string(&env_file.to_string_lossy()).expect("literal"),
            pid = serde_json::to_string(&pid_file.to_string_lossy()).expect("literal"),
        );
        std::fs::write(&script, body).expect("script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
            .expect("permissions");
        script
    }

    fn inherited_environment() -> BTreeMap<String, String> {
        [
            ("CLAUDE_CODE_OAUTH_TOKEN", "inherited-token"),
            ("CLAUDE_CODE_OAUTH_TOKEN_2", "inherited-token-2"),
            ("ANTHROPIC_API_KEY", "inherited-key"),
            ("CLAUDE_CONFIG_DIR", "/somewhere/else"),
            ("PATH", "/usr/bin:/bin"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    #[tokio::test]
    async fn the_real_renewal_spawn_runs_in_the_owners_store_with_no_inherited_credential() {
        let fixture = linked_account(false, true);
        write_login(&fixture.owner_seat, "owner-expired", NOW - 1);
        let linked_run = LinkedOwnerRun {
            executable: fake_cli(&fixture, true),
            model: None,
            environment: inherited_environment(),
            cwd: fixture.linked_seat.clone(),
            signal: None,
        };
        let token = tokio::time::timeout(
            Duration::from_secs(20),
            linked_owner_access_token(&fixture.owner, DIR_ID, &linked_run, &fixture.boundary),
        )
        .await
        .expect("bounded renewal")
        .expect("renewed token");
        assert_eq!(token, "owner-renewed");
        let spawned: BTreeMap<String, String> = serde_json::from_str(
            &std::fs::read_to_string(fixture.root.join("spawn-env.json")).expect("spawn env"),
        )
        .expect("env json");
        for inherited in [
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN_2",
            "ANTHROPIC_API_KEY",
        ] {
            assert!(!spawned.contains_key(inherited), "{inherited} leaked");
        }
        assert_eq!(
            spawned.get("CLAUDE_CONFIG_DIR").map(String::as_str),
            Some(fixture.owner_seat.to_string_lossy().as_ref())
        );
    }

    #[tokio::test]
    async fn a_renewal_stopped_at_its_deadline_kills_and_reaps_its_claude_cli_child() {
        let mut fixture = linked_account(false, true);
        write_login(&fixture.owner_seat, "owner-expired", NOW - 1);
        fixture.boundary.owner_refresh_timeout = Duration::from_secs(2);
        let linked_run = LinkedOwnerRun {
            executable: fake_cli(&fixture, false),
            model: None,
            environment: inherited_environment(),
            cwd: fixture.linked_seat.clone(),
            signal: None,
        };
        let error = tokio::time::timeout(
            Duration::from_secs(20),
            linked_owner_access_token(&fixture.owner, DIR_ID, &linked_run, &fixture.boundary),
        )
        .await
        .expect("bounded by the deadline and the close grace")
        .expect_err("deadline refusal");
        assert!(
            error.to_string().contains("claude_sign_in_required"),
            "{error}"
        );
        let pid: i32 = std::fs::read_to_string(fixture.root.join("spawn-pid"))
            .expect("pid")
            .trim()
            .parse()
            .expect("pid number");
        assert_eq!(
            nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid),
                None::<nix::sys::signal::Signal>
            ),
            Err(nix::errno::Errno::ESRCH),
            "the child is killed and reaped before the refusal returns"
        );
    }

    fn token_login(access: &str) -> KeychainLogin {
        KeychainLogin {
            read: ClaudeCliLoginRead::Token(access.into()),
            modified_at: None,
            sign_in_ends_at: None,
        }
    }

    fn opaque_login(modified_at: Option<&str>) -> KeychainLogin {
        KeychainLogin {
            read: ClaudeCliLoginRead::Unreadable,
            modified_at: modified_at.map(str::to_owned),
            sign_in_ends_at: None,
        }
    }

    #[test]
    fn login_after_rejection_matches_the_upstream_verdicts() {
        let dir = Path::new("/tmp/accounts/0123456789abcdef0123456789abcdef");
        // A rotated readable token is a replacement; the same token is unchanged.
        let prepared = token_login("a");
        let digest = login_digest(dir, &prepared);
        assert_eq!(
            login_after_rejection(&prepared, &digest, &token_login("b"), dir, false),
            LoginAfterRejection::Replaced
        );
        assert_eq!(
            login_after_rejection(&prepared, &digest, &token_login("a"), dir, false),
            LoginAfterRejection::Unchanged
        );
        // An unlinked opaque login whose Keychain date moved is a replacement; the same date is opaque.
        let d1 = "20261213083000";
        let d2 = "20261213083001";
        let opaque = opaque_login(Some(d1));
        let opaque_digest = login_digest(dir, &opaque);
        assert_eq!(
            login_after_rejection(&opaque, &opaque_digest, &opaque_login(Some(d2)), dir, false),
            LoginAfterRejection::Replaced
        );
        assert_eq!(
            login_after_rejection(&opaque, &opaque_digest, &opaque_login(Some(d1)), dir, false),
            LoginAfterRejection::Opaque
        );
        // A hidden date (no mdat) stays opaque rather than claiming a replacement.
        let hidden = opaque_login(None);
        let hidden_digest = login_digest(dir, &hidden);
        assert_eq!(
            login_after_rejection(&hidden, &hidden_digest, &opaque_login(None), dir, false),
            LoginAfterRejection::Opaque
        );
        // A linked slot must present a readable token: its opaque login is never retried here.
        assert_eq!(
            login_after_rejection(&opaque, &opaque_digest, &opaque_login(Some(d2)), dir, true),
            LoginAfterRejection::Unchanged
        );
    }

    /// senpi#8604 worker fixture: a readable login re-read after a rejection is `unchanged`.
    #[tokio::test]
    async fn a_readable_cli_login_is_unchanged_after_rejection() {
        let temp = tempfile::tempdir().expect("temp");
        let dir = temp.path();
        write_login(dir, "readable-token", NOW + 3_600_000);
        let boundary = LinkedBoundary {
            now: Arc::new(|| NOW),
            ..Default::default()
        };
        let prepared = read_cli_login(dir, &boundary).await;
        assert!(
            matches!(prepared.read, ClaudeCliLoginRead::Token(_)),
            "expected a file token, got {:?}",
            prepared.read
        );
        let digest = login_digest(dir, &prepared);
        let latest = read_cli_login(dir, &boundary).await;
        assert_eq!(
            login_after_rejection(&prepared, &digest, &latest, dir, false),
            LoginAfterRejection::Unchanged
        );
    }
}
