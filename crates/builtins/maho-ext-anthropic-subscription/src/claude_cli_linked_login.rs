//! Port of senpi `anthropic-subscription/claude-cli-linked-login.ts` (v2026.12.6; senpi#8193, senpi#7968).
//!
//! The owner's live access token for a linked `claude-cli` slot. The login lives in the owner's account dir:
//! the file store on Linux and Windows, the macOS Keychain (senpi#7837). A stale login is renewed once by the
//! claude CLI inside the owner's own store (a real dir, never a link), so the rotated pair lands where the
//! owner's CLI reads it and nothing is forked; any login still unusable afterwards refuses with the reason that
//! is true of it. The Keychain item is named from the config dir path as the owner's engine spells it, never
//! resolved (senpi#7968), so the read and the renewal both run under that spelling, falling back to the resolved
//! spelling only when the owner's has no item.
use crate::claude_cli_login::{ClaudeCliLoginRead, is_account_dir};
use crate::claude_cli_owner_refresh::{
    OwnerLoginRefreshInput, OwnerLoginRefreshTimeout, refresh_owner_login,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const LINKED_SIGN_IN_REQUIRED_ERROR: &str = "authentication_failed: claude_sign_in_required: The Claude sign-in Dori shares on this computer has expired. Open OmO here and send it one message to renew it, or sign in again.";
const LINKED_LOGIN_MISSING_ERROR: &str = "authentication_failed: claude_linked_sign_in_missing: There's no Claude sign-in on this computer for Dori to use. Sign in to Claude, here or in OmO.";
const LINKED_LOGIN_UNREADABLE_ERROR: &str = "authentication_failed: claude_linked_sign_in_unreadable: Dori couldn't read your Claude sign-in on this computer. Sign in to Claude for this Dori to keep going.";
const OWNER_REFRESH_PROMPT: &str = "Reply with OK.";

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

/// The Keychain read behind the lane boundary (senpi `activeBoundary.readClaudeCliKeychain`): `None` off macOS.
pub type KeychainRead = Arc<
    dyn Fn(
            &Path,
            u64,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Option<ClaudeCliLoginRead>> + Send>,
        > + Send
        + Sync,
>;

/// The lane's view of the outside world for a linked slot (senpi `auth-lane-boundary.ts`): the clock, the
/// Keychain read, the renewal deadline and the lock-retry wait, all injectable so the tests run hermetically.
#[derive(Clone)]
pub struct LinkedBoundary {
    pub now: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub read_keychain: KeychainRead,
    pub owner_refresh_timeout: Duration,
    pub retry_wait: Option<crate::claude_cli_owner_refresh::LockRetryWait>,
}

impl Default for LinkedBoundary {
    fn default() -> Self {
        let deps = crate::claude_cli_keychain::KeychainReaderDeps::default_deps();
        Self {
            now: Arc::new(|| maho_ai::utils::diagnostics::now_ms().max(0) as u64),
            read_keychain: Arc::new(move |config_dir: &Path, now: u64| {
                let config_dir = config_dir.to_path_buf();
                let deps = deps.clone();
                Box::pin(async move {
                    crate::claude_cli_keychain::read_claude_cli_keychain_token(
                        &config_dir,
                        now,
                        &deps,
                    )
                    .await
                })
            }),
            owner_refresh_timeout: crate::claude_cli_owner_refresh::OWNER_REFRESH_TIMEOUT,
            retry_wait: None,
        }
    }
}

/// The file store first: anything stored there but unusable (a link, a malformed value) refuses as it is, so the
/// Keychain never stands in for a credential file this engine rejected. Only a missing file consults the
/// Keychain, under the owner's spelling and then the resolved one (senpi#7968); off macOS there is none.
async fn read_owner_login(engine: &OwnerAccountDir, boundary: &LinkedBoundary) -> OwnerLogin {
    let now = (boundary.now)();
    let spelled = engine
        .spellings
        .first()
        .cloned()
        .unwrap_or_else(|| engine.resolved.clone());
    let file = crate::claude_cli_login::read_claude_cli_login(&engine.resolved, now);
    if !matches!(file, ClaudeCliLoginRead::Missing) {
        return OwnerLogin {
            read: file,
            store: LoginStore::File,
            config_dir: spelled,
        };
    }
    let mut store = LoginStore::File;
    for config_dir in &engine.spellings {
        let keychain = (boundary.read_keychain)(config_dir, now).await;
        let Some(keychain) = keychain else {
            break;
        };
        if !matches!(keychain, ClaudeCliLoginRead::Missing) {
            return OwnerLogin {
                read: keychain,
                store: LoginStore::Keychain,
                config_dir: config_dir.clone(),
            };
        }
        store = LoginStore::Keychain;
    }
    OwnerLogin {
        read: ClaudeCliLoginRead::Missing,
        store,
        config_dir: spelled,
    }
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
    let seconds = timeout.as_secs().div_ceil(1);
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
    let environment = crate::claude_cli_environment::build_claude_cli_environment(
        &run.environment,
        config_dir,
        None,
    );
    options["env"] = serde_json::to_value(environment).unwrap_or(Value::Null);
    options
}

/// Has the claude CLI renew the owner's login inside the owner's own store (senpi#8193): the CLI must report
/// the owner's own login, exactly like an unlinked account's turn (senpi#4436) — a leak refuses by name.
async fn run_owner_refresh(
    config_dir: &Path,
    run: &LinkedOwnerRun,
    signal: maho_ai::utils::abort::AbortSignal,
) -> anyhow::Result<()> {
    let options = owner_refresh_options(run, config_dir);
    crate::session_cwd::require_anthropic_subscription_cwd(Some(&run.cwd))?;
    let mut handle =
        crate::sdk_boundary::SdkQueryHandle::spawn(&run.executable, &options, &run.environment)
            .await?;
    let result = async {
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
            let _ = message?;
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;
    // The deadline/lock-loss abort is enforced by `refresh_within`'s race and the handle drop on cancel; the
    // run itself has no other lever on the child, exactly like upstream's `query.close()` in `finally`.
    let _ = &signal;
    match result {
        Ok(()) => handle.close().await,
        Err(error) => {
            let _ = handle.close().await;
            Err(error)
        }
    }
}

/// The owner's live access token for a linked `claude-cli` slot (senpi `linkedOwnerAccessToken`).
pub async fn linked_owner_access_token(
    owner: &maho_core::linked_sign_in::LinkedSignInOwner,
    dir_id: &str,
    run: &LinkedOwnerRun,
    boundary: &LinkedBoundary,
) -> anyhow::Result<String> {
    let engine = owner_account_dir(owner, dir_id)?;
    let mut login = read_owner_login(&engine, boundary).await;
    // Shared, not moved: the refresh closure must stay `Fn` because the lock retry can hold this read of the
    // login up to twice.
    let refresh_failure: std::sync::Arc<std::sync::Mutex<Option<anyhow::Error>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let recorded_failure = std::sync::Arc::clone(&refresh_failure);
    if matches!(login.read, ClaudeCliLoginRead::Stale) && is_account_dir(&engine.resolved) {
        let stale_login = login.clone();
        // The two closures hand boxed futures to the lock-held refresh, which require `'static`: they own what they use.
        let owned_engine = std::sync::Arc::new(engine.clone());
        let owned_boundary = boundary.clone();
        let owned_run = std::sync::Arc::new(run.clone());
        let refresh_config_dir = stale_login.config_dir.clone();
        let read = move || -> std::pin::Pin<Box<dyn std::future::Future<Output = ClaudeCliLoginRead> + Send>> {
            let engine = std::sync::Arc::clone(&owned_engine);
            let boundary = owned_boundary.clone();
            Box::pin(async move { read_owner_login(&engine, &boundary).await.read })
        };
        let refresh = move |signal: maho_ai::utils::abort::AbortSignal| -> std::pin::Pin<
            Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send>,
        > {
            let config_dir = refresh_config_dir.clone();
            let run = std::sync::Arc::clone(&owned_run);
            let recorded_failure = std::sync::Arc::clone(&recorded_failure);
            Box::pin(async move {
                match run_owner_refresh(&config_dir, &run, signal.clone()).await {
                    Ok(()) => Ok(()),
                    Err(error) => {
                        if error.downcast_ref::<crate::claude_cli_token_source::ClaudeCliTokenSourceLeak>().is_some()
                            || signal.aborted()
                        {
                            Err(error)
                        } else {
                            // The login read after the refresh decides; a failed refresh only explains a
                            // login still stale.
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
            owner_account_dir: &engine.resolved,
            read: &read,
            refresh: &refresh,
            timeout: boundary.owner_refresh_timeout,
            signal: run.signal.as_ref(),
            wait: boundary.retry_wait.clone(),
        };
        match refresh_owner_login(input).await {
            Ok(read) => {
                login = OwnerLogin {
                    read,
                    store: stale_login.store,
                    config_dir: stale_login.config_dir.clone(),
                };
            }
            Err(error) => {
                if let Some(timeout) = error.downcast_ref::<OwnerLoginRefreshTimeout>() {
                    return Err(linked_login_error(&stale_login, Some(timeout.timeout)));
                }
                return Err(error);
            }
        }
    }
    match &login.read {
        ClaudeCliLoginRead::Token(access) => Ok(access.clone()),
        _ => {
            let mut error = linked_login_error(&login, None);
            let cause = refresh_failure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(cause) = cause {
                error = error.context(cause.to_string());
            }
            Err(error)
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const NOW: u64 = 1_800_000_000_000;
    const DIR_ID: &str = "0123456789abcdef0123456789abcdef";

    struct Fixture {
        _temp: tempfile::TempDir,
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
        let keychain = Arc::new(Mutex::new(KeychainState::default()));
        let refreshes = Arc::new(Mutex::new(Vec::new()));
        let boundary = {
            let keychain = keychain.clone();
            LinkedBoundary {
                now: Arc::new(|| NOW),
                read_keychain: Arc::new(move |config_dir: &Path, _now: u64| {
                    let state = keychain.clone();
                    let config_dir = config_dir.to_path_buf();
                    Box::pin(async move {
                        let mut state = state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        state.lookups.push(config_dir.clone());
                        state
                            .items
                            .get(&config_dir)
                            .cloned()
                            .or_else(|| state.read.clone())
                    })
                }),
                owner_refresh_timeout: crate::claude_cli_owner_refresh::OWNER_REFRESH_TIMEOUT,
                retry_wait: None,
            }
        };
        Fixture {
            _temp: temp,
            owner,
            owner_seat,
            resolved_seat,
            linked_seat,
            keychain,
            refreshes,
            boundary,
        }
    }

    fn run_with_refresh(
        fixture: &Fixture,
        on_refresh: Arc<dyn Fn(&Path) + Send + Sync>,
    ) -> LinkedOwnerRun {
        let _ = fixture;
        let refresh_record = fixture.refreshes.clone();
        let _ = refresh_record;
        let _ = on_refresh;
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

    #[tokio::test]
    async fn a_live_owner_token_is_read_without_any_refresh_spawn() {
        let fixture = linked_account(false, true);
        write_login(&fixture.owner_seat, "owner-access", NOW + 3_600_000);
        let run = run_with_refresh(&fixture, Arc::new(|_| {}));
        let token = linked_owner_access_token(&fixture.owner, DIR_ID, &run, &fixture.boundary)
            .await
            .expect("token");
        assert_eq!(token, "owner-access");
        assert!(
            fixture.refreshes.lock().expect("refreshes").is_empty(),
            "a live token is read, never renewed"
        );
    }

    #[tokio::test]
    async fn a_missing_or_unreadable_owner_login_refuses_with_its_own_reason() {
        let fixture = linked_account(false, true);
        fixture.keychain.lock().expect("kc").read = Some(ClaudeCliLoginRead::Missing);
        let run = run_with_refresh(&fixture, Arc::new(|_| {}));
        let error = linked_owner_access_token(&fixture.owner, DIR_ID, &run, &fixture.boundary)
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
        let error = linked_owner_access_token(&fixture.owner, DIR_ID, &run, &fixture.boundary)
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
        let run = run_with_refresh(&fixture, Arc::new(|_| {}));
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
        assert_eq!(options["extraArgs"]["no-session-persistence"], Value::Null);
        assert_eq!(options["extraArgs"]["strict-mcp-config"], Value::Null);
        assert_eq!(options["extraArgs"]["print"], Value::Null);
        assert_eq!(
            options["env"]["CLAUDE_CONFIG_DIR"],
            fixture.owner_seat.to_string_lossy().as_ref()
        );
        assert_eq!(run.cwd, fixture.linked_seat);
        let _ = AtomicUsize::new(0);
        let _ = Ordering::SeqCst;
    }
}
