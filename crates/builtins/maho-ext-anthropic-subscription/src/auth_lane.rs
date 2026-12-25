use crate::{
    accounts::{AccountSlot, AccountSource, env_slot_token},
    auth_environment::{
        has_request_oauth_token, merge_request_auth_environment, strip_ambient_auth_environment,
        strip_managed_auth_environment,
    },
    settings::ProviderSettings,
};
use sha2::Digest;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};
pub const EXPIRING_WITHIN_MS: f64 = 5.0 * 60000.0;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenInjection {
    Ambient,
    OAuthSlots,
    ConfigDir,
    /// The attempt lane of a claude CLI account (senpi `AnthropicSubscriptionAuthLane` `claude-cli`, senpi#4436): its
    /// own config dir links `projects` to the shared transcript root. Never a configured `tokenInjection`.
    ClaudeCli,
}
/// A stored account that names no account cannot be selected, signed into, or affinity-routed. Refusing keeps the turn
/// from silently falling back to ambient host credentials (oh-my-openagent#12228).
const UNUSABLE_STORED_ACCOUNT_ERROR: &str = "claude_account_unusable: a stored Claude account has no name, so no turn can use it; run /login anthropic-subscription to add a named account";
pub use crate::provider_id::ANTHROPIC_SUBSCRIPTION_PROVIDER_ID as PROVIDER_ID;
pub struct ManagedPool {
    pub accounts: Vec<AccountSlot>,
    pub environment: BTreeMap<String, String>,
    pub lane: TokenInjection,
    pub pinned_account: Option<String>,
    pub pin_source: Option<crate::affinity::PinSource>,
    /// The user's stored account order (senpi#3591).
    pub account_order: Option<Vec<String>>,
}
/// The spawn-time projection of a selected slot: the child environment and the digest of the access token it
/// authenticates with, so a resident process spawned with another token never serves the turn.
pub struct PreparedSlot {
    pub env: BTreeMap<String, String>,
    pub credential_digest: String,
    /// Checks the account the CLI initialized with; absent when this engine chose the token itself (senpi
    /// `PreparedSlot.verifyInitialization`).
    pub verify_initialization: bool,
    /// senpi `laneFor`: `claude-cli` for a claude CLI account, else the pool's lane.
    pub lane: TokenInjection,
    /// senpi `PreparedSlot.loginAfterRejection`: the post-rejection login probe for unlinked and
    /// linked-owner CLI slots; `None` for token and connection-probe slots.
    pub login_probe: Option<LoginProbe>,
}

/// The login a CLI slot was prepared with, so a post-rejection re-read can tell a rotated or
/// engine-opaque login from an unchanged one (senpi#8604, senpi#6511).
#[derive(Clone)]
pub struct LoginProbe {
    pub spellings: Vec<PathBuf>,
    pub account_dir: PathBuf,
    pub prepared: crate::claude_cli_keychain::KeychainLogin,
    pub digest: String,
    /// `true` for a linked owner store (must supply a readable token); `false` for a regular CLI slot.
    pub linked: bool,
}
const TRANSIENT_REFRESH_FAILURE: &str = r"\bstatus=5\d\d\b|\bTimeoutError\b";
/// senpi `refreshFailure`: throttling, server errors and timeouts on the token endpoint are not a verdict on the
/// grant; anything else is an authentication failure.
pub fn refresh_failure(error: &anyhow::Error) -> anyhow::Error {
    static TRANSIENT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(TRANSIENT_REFRESH_FAILURE).expect("transient refresh pattern")
    });
    let detail = error.to_string();
    let classification = crate::errors::classify_sdk_error(&serde_json::json!(detail));
    if matches!(
        classification.kind,
        crate::errors::SdkErrorKind::RateLimit | crate::errors::SdkErrorKind::Overloaded
    ) {
        return anyhow::anyhow!("{detail}");
    }
    if (classification.kind == crate::errors::SdkErrorKind::Other && classification.retryable)
        || TRANSIENT.is_match(&detail)
    {
        return anyhow::anyhow!("server_error: {detail}");
    }
    anyhow::anyhow!("authentication_failed: {detail}")
}
/// senpi `isGrantRejected`: the token endpoint rejected the grant itself, not throttled or unavailable.
pub fn is_grant_rejected(error: &anyhow::Error) -> bool {
    refresh_failure(error)
        .to_string()
        .starts_with("authentication_failed:")
}
/// Whether a store write failed only because another writer held the credential lock past its budget.
pub fn is_store_busy(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<maho_core::lockfile_policy::CredentialStoreBusyError>()
        .is_some()
        || error.to_string().starts_with("Credential store is busy")
}
impl ManagedPool {
    fn stored_accounts(
        &self,
        credential: Option<&maho_ai::auth::types::Credential>,
    ) -> anyhow::Result<Vec<AccountSlot>> {
        let empty = crate::accounts::empty_credential();
        crate::accounts::list_accounts(
            credential
                .and_then(|value| value.as_oauth())
                .unwrap_or(&empty),
            Some(&|name| self.environment.get(name).cloned()),
        )
    }
    /// Re-reads the stored slots, so auth-block recovery sees what it wrote.
    pub async fn reload_accounts(
        &self,
        store: &dyn maho_ai::auth::types::CredentialStore,
    ) -> anyhow::Result<Vec<AccountSlot>> {
        self.stored_accounts(store.read(PROVIDER_ID, None).await?.as_ref())
    }
    /// Another writer holds auth.json past the lock budget, almost always a sibling session redeeming this slot.
    /// Contention says nothing about the credential: adopt the sibling's rotated token, or keep the stored one while
    /// it is still inside its lifetime.
    async fn continue_while_store_busy(
        &self,
        store: &dyn maho_ai::auth::types::CredentialStore,
        selected: &mut AccountSlot,
        now: f64,
        busy: anyhow::Error,
    ) -> anyhow::Result<()> {
        let latest = self
            .reload_accounts(store)
            .await?
            .into_iter()
            .find(|candidate| candidate.name == selected.name);
        if let Some(latest) = latest
            && latest.refresh != selected.refresh
        {
            *selected = latest;
            return Ok(());
        }
        if now < selected.expires {
            return Ok(());
        }
        Err(busy)
    }
    pub async fn refresh_selected<F, Fut>(
        &self,
        store: &dyn maho_ai::auth::types::CredentialStore,
        selected: &mut AccountSlot,
        now: f64,
        signal: maho_ai::utils::abort::AbortSignal,
        refresh: F,
    ) -> anyhow::Result<()>
    where
        F: FnOnce(String, maho_ai::utils::abort::AbortSignal) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = anyhow::Result<maho_ai::auth::types::OAuthCredential>>
            + Send
            + 'static,
    {
        // A claude CLI account holds no token: the CLI renews its own login (senpi#4436).
        if selected.is_claude_cli()
            || selected.source == AccountSource::Env
            || now < selected.expires - EXPIRING_WITHIN_MS
        {
            return Ok(());
        }
        let abort = signal.clone();
        let refreshed = crate::accounts::refresh_slot(
            store,
            PROVIDER_ID,
            &selected.name,
            refresh,
            signal,
            move |expires| now >= expires - EXPIRING_WITHIN_MS,
        )
        .await;
        let update = match refreshed {
            Ok(credential) => self
                .stored_accounts(credential.as_ref())?
                .into_iter()
                .find(|candidate| candidate.name == selected.name)
                .ok_or_else(|| anyhow::anyhow!("selected account disappeared during refresh")),
            Err(error) => Err(error),
        };
        match update {
            Ok(updated) => {
                *selected = updated;
                Ok(())
            }
            Err(error) => {
                // A cancelled turn is not an authentication verdict: an aborted refresh must not auth-block it.
                abort
                    .throw_if_aborted()
                    .map_err(|reason| anyhow::anyhow!("{reason}"))?;
                if !is_store_busy(&error) {
                    return Err(refresh_failure(&error));
                }
                self.continue_while_store_busy(store, selected, now, error)
                    .await
            }
        }
    }
    pub async fn refresh_for_attempt(
        &self,
        store: &dyn maho_ai::auth::types::CredentialStore,
        selected: &mut AccountSlot,
        now: f64,
        signal: maho_ai::utils::abort::AbortSignal,
        refresh: Arc<dyn maho_ai::auth::types::OAuthAuth>,
    ) -> anyhow::Result<()> {
        let access = selected.access.clone();
        let refresh_token = selected.refresh.clone();
        let expires = selected.expires;
        self.refresh_selected(store, selected, now, signal, move |_, signal| async move {
            refresh
                .refresh(
                    &maho_ai::auth::types::OAuthCredential::new(access, refresh_token, expires),
                    &signal,
                )
                .await
        })
        .await
    }
}
pub async fn managed_pool(
    store: &dyn maho_ai::auth::types::CredentialStore,
    settings: &ProviderSettings,
    host: &BTreeMap<String, String>,
    request: Option<&BTreeMap<String, String>>,
    agent_dir: &Path,
) -> anyhow::Result<Option<ManagedPool>> {
    use maho_ai::auth::types::Credential;
    let mut credential = store.read(PROVIDER_ID, None).await?;
    let environment = merge_request_auth_environment(host, request);
    let read_env = |name: &str| environment.get(name).cloned();
    let empty = crate::accounts::empty_credential();
    // senpi#5594: a stale pre-#4436 writer can overwrite auth.json and drop CLI slots. Re-link from the
    // per-dir records of this agent dir before reading accounts, and persist the repaired credential when it
    // changed.
    let snapshot_repair =
        if let Some(oauth) = credential.as_ref().and_then(|value| value.as_oauth()) {
            crate::claude_cli_account_dir::relink_credential_after_stale_write(agent_dir, oauth)
                .await
                .ok()
                .flatten()
        } else {
            None
        };
    if let Some(snapshot_repair) = snapshot_repair {
        // The snapshot above only says that something is to repair. The write recomputes the re-link from the
        // credential the store holds under its lock, so what another session committed since the read (a rotated
        // token, a sign-out, a new login) is kept, and nothing is written when that already repaired it.
        let locked_dir = agent_dir.to_path_buf();
        let persisted = store
            .modify(
                PROVIDER_ID,
                Box::new(move |current| {
                    Box::pin(async move {
                        let Some(oauth) = current.as_ref().and_then(|value| value.as_oauth())
                        else {
                            return Ok(None);
                        };
                        let repaired =
                            crate::claude_cli_account_dir::relink_credential_after_stale_write(
                                &locked_dir,
                                oauth,
                            )
                            .await
                            .ok()
                            .flatten();
                        Ok::<_, anyhow::Error>(repaired.map(Credential::OAuth))
                    })
                }),
                None,
            )
            .await;
        credential = match persisted {
            Ok(latest) => latest,
            Err(_) => Some(Credential::OAuth(snapshot_repair)),
        };
    }
    // Backfill missing per-dir records for healthy signed-in CLI accounts (best-effort).
    if let Some(oauth) = credential.as_ref().and_then(|value| value.as_oauth())
        && let Ok(slots) = crate::accounts::stored_slots(oauth)
    {
        let _ = crate::claude_cli_account_dir::backfill_account_links(agent_dir, &slots).await;
    }
    let mut accounts = crate::accounts::list_accounts(
        credential
            .as_ref()
            .and_then(|value| value.as_oauth())
            .unwrap_or(&empty),
        Some(&read_env),
    )?;
    if credential.is_none() && !accounts.is_empty() {
        credential = store
            .modify(
                PROVIDER_ID,
                Box::new(|_| {
                    Box::pin(async {
                        Ok(Some(Credential::OAuth(crate::accounts::empty_credential())))
                    })
                }),
                None,
            )
            .await?;
        accounts = crate::accounts::list_accounts(
            credential
                .as_ref()
                .and_then(|value| value.as_oauth())
                .unwrap_or(&empty),
            Some(&read_env),
        )?;
    }
    let lane = request_lane(settings, &accounts, request)?;
    if lane == TokenInjection::Ambient {
        // An ambient lane the user configured explicitly is their choice and is never overridden (omo#6784); a lane that
        // defaulted to ambient only because every stored account was dropped names the real cause instead.
        let explicit = settings
            .values
            .get("tokenInjection")
            .and_then(serde_json::Value::as_str)
            == Some("ambient");
        let unusable = credential
            .as_ref()
            .and_then(|value| value.as_oauth())
            .map_or(0, crate::accounts::unusable_stored_slot_count);
        if explicit || unusable == 0 {
            return Ok(None);
        }
        anyhow::bail!(UNUSABLE_STORED_ACCOUNT_ERROR);
    }
    let settings_pin = settings
        .values
        .get("pinnedAccount")
        .and_then(serde_json::Value::as_str);
    let stored_pin = credential
        .as_ref()
        .and_then(|value| value.as_oauth())
        .and_then(|value| value.get_extra_str("pinned"));
    let pin_source = if settings_pin.is_some() {
        Some(crate::affinity::PinSource::Settings)
    } else if stored_pin.is_some() {
        Some(crate::affinity::PinSource::Stored)
    } else {
        None
    };
    let pinned_account = settings_pin.or(stored_pin).map(str::to_owned);
    let account_order = credential
        .as_ref()
        .and_then(|value| value.as_oauth())
        .and_then(|value| value.get_extra("order"))
        .and_then(|order| serde_json::from_value(order.clone()).ok());
    Ok(Some(ManagedPool {
        accounts,
        environment,
        lane,
        pinned_account,
        pin_source,
        account_order,
    }))
}
pub fn resolve_effective_lane(
    settings: &ProviderSettings,
    accounts: &[AccountSlot],
) -> TokenInjection {
    match settings
        .values
        .get("tokenInjection")
        .and_then(serde_json::Value::as_str)
    {
        Some("ambient") => TokenInjection::Ambient,
        Some("oauth-slots") => TokenInjection::OAuthSlots,
        Some("config-dir") => TokenInjection::ConfigDir,
        _ => {
            if accounts.is_empty() {
                TokenInjection::Ambient
            } else {
                TokenInjection::OAuthSlots
            }
        }
    }
}
pub fn request_lane(
    settings: &ProviderSettings,
    accounts: &[AccountSlot],
    request: Option<&BTreeMap<String, String>>,
) -> anyhow::Result<TokenInjection> {
    let mut lane = resolve_effective_lane(settings, accounts);
    if lane == TokenInjection::ConfigDir && has_request_oauth_token(request) {
        lane = TokenInjection::OAuthSlots;
    }
    if lane != TokenInjection::Ambient && accounts.is_empty() {
        anyhow::bail!(
            "authentication_failed: No Anthropic Subscription accounts configured for the managed lane; run /login anthropic-subscription or set CLAUDE_CODE_OAUTH_TOKEN"
        );
    }
    Ok(lane)
}
pub fn ambient_environment(
    host: &BTreeMap<String, String>,
    request: Option<&BTreeMap<String, String>>,
) -> BTreeMap<String, String> {
    crate::auth_environment::without_bare_mode(&strip_ambient_auth_environment(
        &merge_request_auth_environment(host, request),
    ))
}
/// What a linked slot's owner-run renewal spawns with (senpi `LinkedOwnerRun` minus env/cwd, which the lane
/// supplies): the turn's executable, model and abort signal.
#[derive(Clone, Default)]
pub struct LinkedRunInput {
    pub executable: Option<std::path::PathBuf>,
    pub model: Option<String>,
    pub signal: Option<maho_ai::utils::abort::AbortSignal>,
}

/// The caller refreshes stored slots before invoking this spawn-time projection.
pub async fn prepared_environment(
    environment: &BTreeMap<String, String>,
    lane: TokenInjection,
    slot: &AccountSlot,
    agent_dir: &Path,
    now_ms: u64,
    boundary: &crate::claude_cli_linked_login::LinkedBoundary,
    run_input: &LinkedRunInput,
) -> anyhow::Result<PreparedSlot> {
    if slot.is_claude_cli() {
        return prepare_claude_cli_slot(environment, slot, agent_dir, boundary, run_input).await;
    }
    let access = if slot.source == AccountSource::Env {
        env_slot_token(&|name| environment.get(name).cloned(), &slot.name)
    } else {
        Some(slot.access.clone())
    }
    .filter(|token| !token.is_empty())
    .ok_or_else(|| anyhow::anyhow!("authentication_failed: selected OAuth token is unavailable"))?;
    let mut child = strip_managed_auth_environment(environment);
    let credential_digest = format!("{:x}", sha2::Sha256::digest(access.as_bytes()));
    match lane {
        TokenInjection::OAuthSlots => {
            child.insert("CLAUDE_CODE_OAUTH_TOKEN".into(), access);
        }
        TokenInjection::ConfigDir => {
            let directory = crate::config_dir_credentials::write_config_dir_credential(
                agent_dir, slot, &access, now_ms,
            )?;
            child.insert(
                "CLAUDE_CONFIG_DIR".into(),
                directory.to_string_lossy().into_owned(),
            );
        }
        TokenInjection::Ambient | TokenInjection::ClaudeCli => {
            anyhow::bail!("this lane does not prepare a token slot")
        }
    };
    Ok(PreparedSlot {
        env: child,
        credential_digest,
        lane,
        verify_initialization: false,
        login_probe: None,
    })
}
/// Prepare a named CLI-store slot without normal turn admission or account selection.
pub(crate) fn prepare_claude_cli_probe(
    environment: &BTreeMap<String, String>,
    slot: &AccountSlot,
    agent_dir: &Path,
) -> anyhow::Result<PreparedSlot> {
    if !slot.is_claude_cli() {
        anyhow::bail!("authentication_failed: a connection probe requires a Claude CLI account");
    }
    if slot.sign_in_required.is_some() {
        anyhow::bail!("authentication_failed: the Claude CLI account needs to sign in again");
    }
    // Use only this account's own login. Unlike turn admission, a probe ignores blocks and has no
    // store, account pool, or retry path from which it could recover or rotate a slot.
    let account_dir = crate::claude_cli_account_dir::ensure_account_dir(
        agent_dir,
        slot.dir_id.as_deref().unwrap_or_default(),
        &crate::claude_cli_account_dir::claude_cli_shared_root(environment),
    )?;
    let env = crate::claude_cli_environment::build_claude_cli_environment(
        environment,
        &account_dir,
        None,
    );
    Ok(PreparedSlot {
        env,
        credential_digest: config_dir_digest(&account_dir),
        lane: TokenInjection::ClaudeCli,
        verify_initialization: true,
        login_probe: None,
    })
}

/// `claude-cli\0{accountDir}` digest of a config dir (senpi `configDirDigest`).
fn config_dir_digest(account_dir: &Path) -> String {
    let mut digest = sha2::Sha256::new();
    digest.update(b"claude-cli\0");
    digest.update(account_dir.to_string_lossy().as_bytes());
    format!("{:x}", digest.finalize())
}

/// senpi `prepareClaudeCliSlot`: a claude-cli account turn gets no token, only the account's own config dir (its links
/// repaired first, so the transcript lands in the shared root). Every inherited auth variable is stripped, so the CLI
/// can only use the login in its own store. A store linked from the owner's agent dir runs on the owner's current
/// token instead (senpi#7815/#8193): the login lives in the owner's account dir, a live token is read, never copied;
/// the turn keeps this agent dir's own config dir, so nothing of the owner's is written but the login itself.
async fn prepare_claude_cli_slot(
    environment: &BTreeMap<String, String>,
    slot: &AccountSlot,
    agent_dir: &Path,
    boundary: &crate::claude_cli_linked_login::LinkedBoundary,
    run_input: &LinkedRunInput,
) -> anyhow::Result<PreparedSlot> {
    let account_dir = crate::claude_cli_account_dir::ensure_account_dir(
        agent_dir,
        slot.dir_id.as_deref().unwrap_or_default(),
        &crate::claude_cli_account_dir::claude_cli_shared_root(environment),
    )?;
    let mut env = crate::claude_cli_environment::build_claude_cli_environment(
        environment,
        &account_dir,
        None,
    );
    let owner = maho_core::linked_sign_in::linked_sign_in_owner(agent_dir.join("auth.json"));
    let dir_id = slot.dir_id.as_deref().unwrap_or_default();
    let prepared = crate::claude_cli_linked_login::prepare_claude_login(
        owner.as_ref(),
        dir_id,
        &crate::claude_cli_linked_login::LinkedOwnerRun {
            executable: run_input.executable.clone().unwrap_or_default(),
            model: run_input.model.clone(),
            environment: environment.clone(),
            cwd: account_dir,
            signal: run_input.signal.clone(),
        },
        boundary,
    )
    .await?;
    crate::sign_in_end::note_sign_in_end(&slot.name, prepared.sign_in_ends_at, (boundary.now)());
    let verify_initialization = prepared.access_token.is_none();
    if let Some(access_token) = prepared.access_token {
        env.insert("CLAUDE_CODE_OAUTH_TOKEN".into(), access_token);
    }
    let login_probe = LoginProbe {
        spellings: prepared.spellings,
        account_dir: prepared.account_dir,
        prepared: prepared.prepared,
        digest: prepared.credential_digest.clone(),
        linked: prepared.linked,
    };
    Ok(PreparedSlot {
        env,
        credential_digest: prepared.credential_digest,
        lane: TokenInjection::ClaudeCli,
        verify_initialization,
        login_probe: Some(login_probe),
    })
}

/// Re-reads the login after an auth rejection and reports whether it rotated, is opaque to this engine, or is
/// unchanged (senpi `loginAfterRejection`). The failed attempt's resident is closed on the error path, so a
/// `replaced`/`opaque` retry spawns a fresh CLI that reads the current login itself.
pub async fn login_after_rejection(
    probe: &LoginProbe,
    boundary: &crate::claude_cli_linked_login::LinkedBoundary,
) -> crate::claude_cli_linked_login::LoginAfterRejection {
    let latest = if probe.linked {
        crate::claude_cli_linked_login::read_linked_login(
            &probe.spellings,
            &probe.account_dir,
            boundary,
        )
        .await
    } else {
        crate::claude_cli_linked_login::read_cli_login(&probe.account_dir, boundary).await
    };
    crate::claude_cli_linked_login::login_after_rejection(
        &probe.prepared,
        &probe.digest,
        &latest,
        &probe.account_dir,
        probe.linked,
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn refresh_at_expiry_margin_updates_selected_slot_before_spawn() {
        use maho_ai::{
            auth::{
                credential_store::InMemoryCredentialStore,
                types::{Credential, CredentialStore, OAuthCredential},
            },
            utils::abort::AbortController,
        };
        let store = InMemoryCredentialStore::new();
        let mut selected = slot();
        selected.name = "work".into();
        selected.source = AccountSource::Login;
        selected.access = "expired".into();
        selected.refresh = "synthetic-refresh".into();
        selected.expires = EXPIRING_WITHIN_MS;
        let credential =
            crate::accounts::add_account(&crate::accounts::empty_credential(), selected.clone())
                .expect("account");
        store
            .modify(
                PROVIDER_ID,
                Box::new(move |_| Box::pin(async move { Ok(Some(Credential::OAuth(credential))) })),
                None,
            )
            .await
            .expect("seed");
        let pool = ManagedPool {
            accounts: vec![selected.clone()],
            environment: BTreeMap::new(),
            lane: TokenInjection::OAuthSlots,
            pinned_account: None,
            pin_source: None,
            account_order: None,
        };
        pool.refresh_selected(
            &store,
            &mut selected,
            0.0,
            AbortController::new().signal(),
            |_, _| async { Ok(OAuthCredential::new("fresh", "fresh-refresh", 1000000.0)) },
        )
        .await
        .expect("refresh");
        assert_eq!(selected.access, "fresh");
        let directory = tempfile::tempdir().expect("dir");
        assert_eq!(
            prepared_environment(
                &pool.environment,
                pool.lane,
                &selected,
                directory.path(),
                0,
                &crate::claude_cli_linked_login::LinkedBoundary::default(),
                &LinkedRunInput::default()
            )
            .await
            .expect("spawn environment")
            .env["CLAUDE_CODE_OAUTH_TOKEN"],
            "fresh"
        );
    }
    #[tokio::test]
    async fn env_only_discovery_seeds_sentinel_and_settings_pin_wins() {
        use maho_ai::auth::{credential_store::InMemoryCredentialStore, types::CredentialStore};
        let store = InMemoryCredentialStore::new();
        let environment = [("CLAUDE_CODE_OAUTH_TOKEN".into(), "synthetic".into())].into();
        let settings = crate::settings::load(
            &serde_json::json!({"anthropicSubscriptionProvider":{"pinnedAccount":"env"}}),
            &serde_json::Value::Null,
            &BTreeMap::new(),
        );
        let agent_dir = tempfile::tempdir().expect("agent dir");
        let pool = managed_pool(&store, &settings, &environment, None, agent_dir.path())
            .await
            .expect("pool")
            .expect("managed");
        assert_eq!(pool.lane, TokenInjection::OAuthSlots);
        assert_eq!(pool.accounts.len(), 1);
        assert_eq!(pool.pinned_account.as_deref(), Some("env"));
        assert_eq!(pool.pin_source, Some(crate::affinity::PinSource::Settings));
        let credential = store
            .read(PROVIDER_ID, None)
            .await
            .expect("read")
            .expect("credential")
            .into_oauth()
            .expect("oauth");
        crate::accounts::assert_sentinel_invariant(&credential).expect("sentinel");
        assert!(
            crate::accounts::list_accounts(&credential, None)
                .expect("stored accounts")
                .is_empty()
        );
    }
    fn settings(lane: &str) -> ProviderSettings {
        crate::settings::load(
            &serde_json::json!({"anthropicSubscriptionProvider":{"tokenInjection":lane}}),
            &serde_json::Value::Null,
            &BTreeMap::new(),
        )
    }
    fn slot() -> AccountSlot {
        AccountSlot {
            name: "env".into(),
            display_name: None,
            refresh: String::new(),
            access: String::new(),
            expires: 0.0,
            source: AccountSource::Env,
            blocked_until: None,
            block_reason: None,
            ..Default::default()
        }
    }
    #[tokio::test]
    async fn a_claude_cli_account_runs_in_its_own_dir_with_no_token_and_is_never_refreshed() {
        use maho_ai::{
            auth::{
                credential_store::InMemoryCredentialStore,
                types::{Credential, CredentialStore},
            },
            utils::abort::AbortController,
        };
        let temp = tempfile::tempdir().expect("temp");
        let shared = temp.path().join("claude");
        let environment: BTreeMap<String, String> = [
            (
                "CLAUDE_CONFIG_DIR".into(),
                shared.to_string_lossy().into_owned(),
            ),
            ("CLAUDE_CODE_OAUTH_TOKEN".into(), "host".into()),
            ("ANTHROPIC_API_KEY".into(), "host".into()),
            ("PATH".into(), "/bin".into()),
        ]
        .into();
        let mut slot = AccountSlot {
            name: "default".into(),
            store: Some(crate::accounts::AccountStore::ClaudeCli),
            dir_id: Some("0123456789abcdef0123456789abcdef".into()),
            ..Default::default()
        };
        let store = InMemoryCredentialStore::new();
        let credential =
            crate::accounts::add_account(&crate::accounts::empty_credential(), slot.clone())
                .expect("account");
        store
            .modify(
                PROVIDER_ID,
                Box::new(move |_| Box::pin(async move { Ok(Some(Credential::OAuth(credential))) })),
                None,
            )
            .await
            .expect("seed");
        let pool = managed_pool(&store, &settings_default(), &environment, None, temp.path())
            .await
            .expect("pool")
            .expect("managed");
        assert_eq!(pool.lane, TokenInjection::OAuthSlots);
        assert_eq!(pool.accounts.len(), 2);
        pool.refresh_selected(
            &store,
            &mut slot,
            0.0,
            AbortController::new().signal(),
            |_, _| async { anyhow::bail!("a claude CLI account is never refreshed") },
        )
        .await
        .expect("no refresh");
        let prepared = prepared_environment(
            &environment,
            pool.lane,
            &slot,
            temp.path(),
            0,
            &crate::claude_cli_linked_login::LinkedBoundary::default(),
            &LinkedRunInput::default(),
        )
        .await
        .expect("prepare");
        let account_dir = temp
            .path()
            .join("anthropic-subscription-claude")
            .join("0123456789abcdef0123456789abcdef");
        assert_eq!(prepared.lane, TokenInjection::ClaudeCli);
        assert_eq!(
            prepared.env,
            [
                (
                    "CLAUDE_CONFIG_DIR".into(),
                    account_dir.to_string_lossy().into_owned()
                ),
                ("NO_COLOR".into(), "1".into()),
                ("PATH".into(), "/bin".into()),
            ]
            .into()
        );
        assert_eq!(
            std::fs::read_link(account_dir.join("projects")).expect("projects"),
            shared.join("projects")
        );
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn a_linked_claude_cli_slot_runs_on_the_owners_token_in_its_own_config_dir() {
        // senpi#7815/#8193: a store linked from the owner's agent dir serves the owner's current token; the CLI
        // keeps this agent dir's own config dir, the leak check is off (this engine chose the token) and the
        // digest is the token's.
        let temp = tempfile::tempdir().expect("temp");
        let root = std::fs::canonicalize(temp.path()).expect("root");
        let owner = root.join("owner-agent");
        let dori = root.join("dori-agent");
        std::fs::create_dir_all(&owner).expect("owner");
        std::fs::create_dir_all(&dori).expect("dori");
        std::fs::write(owner.join("auth.json"), "{}").expect("owner store");
        std::os::unix::fs::symlink(owner.join("auth.json"), dori.join("auth.json")).expect("link");
        let dir_id = "0123456789abcdef0123456789abcdef";
        let owner_seat =
            crate::claude_cli_account_dir::account_dir_for(&owner, dir_id).expect("owner seat");
        std::fs::create_dir_all(&owner_seat).expect("owner seat dir");
        let expires = maho_ai::utils::diagnostics::now_ms() + 3_600_000;
        std::fs::write(
            owner_seat.join(".credentials.json"),
            format!(
                "{{\"claudeAiOauth\":{{\"accessToken\":\"owner-access\",\"expiresAt\":{expires}}}}}"
            ),
        )
        .expect("owner login");
        let before = std::fs::read(owner_seat.join(".credentials.json")).expect("owner bytes");
        let environment: BTreeMap<String, String> = [
            (
                "CLAUDE_CONFIG_DIR".to_owned(),
                root.join("claude").to_string_lossy().into_owned(),
            ),
            ("CLAUDE_CODE_OAUTH_TOKEN".to_owned(), "host".to_owned()),
            ("PATH".to_owned(), "/bin".to_owned()),
        ]
        .into();
        let slot = AccountSlot {
            name: "owner".into(),
            store: Some(crate::accounts::AccountStore::ClaudeCli),
            dir_id: Some(dir_id.into()),
            ..Default::default()
        };
        // The file store answers; no Keychain is consulted and no renewal may run.
        let boundary = crate::claude_cli_linked_login::LinkedBoundary {
            read_keychain_login: Arc::new(
                |_config_dir: &Path,
                 _now: u64|
                 -> std::pin::Pin<
                    Box<
                        dyn std::future::Future<
                                Output = Option<crate::claude_cli_keychain::KeychainLogin>,
                            > + Send,
                    >,
                > { Box::pin(async { None }) },
            ),
            run_refresh: Some(Arc::new(
                |_config_dir: std::path::PathBuf,
                 _signal: maho_ai::utils::abort::AbortSignal|
                 -> std::pin::Pin<
                    Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send>,
                > {
                    Box::pin(async { anyhow::bail!("a live owner token is never renewed") })
                },
            )),
            ..Default::default()
        };
        let prepared = prepared_environment(
            &environment,
            TokenInjection::OAuthSlots,
            &slot,
            &dori,
            0,
            &boundary,
            &LinkedRunInput::default(),
        )
        .await
        .expect("linked prepare");
        let dori_seat =
            crate::claude_cli_account_dir::account_dir_for(&dori, dir_id).expect("dori seat");
        assert_eq!(prepared.lane, TokenInjection::ClaudeCli);
        assert!(!prepared.verify_initialization);
        assert_eq!(
            prepared
                .env
                .get("CLAUDE_CODE_OAUTH_TOKEN")
                .map(String::as_str),
            Some("owner-access")
        );
        assert_eq!(
            prepared.env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
            Some(dori_seat.to_string_lossy().as_ref())
        );
        assert_eq!(
            prepared.credential_digest,
            crate::claude_cli_linked_login::login_digest(
                &owner_seat,
                &crate::claude_cli_keychain::KeychainLogin {
                    read: crate::claude_cli_login::ClaudeCliLoginRead::Token("owner-access".into()),
                    modified_at: None,
                    sign_in_ends_at: None,
                },
            )
        );
        assert_eq!(
            std::fs::read(owner_seat.join(".credentials.json")).expect("owner bytes"),
            before,
            "the owner's login is read, never written"
        );
    }

    #[tokio::test]
    async fn a_pool_left_with_only_nameless_claude_cli_accounts_refuses_instead_of_going_ambient() {
        use maho_ai::auth::{
            credential_store::InMemoryCredentialStore,
            types::{Credential, CredentialStore},
        };
        let store = InMemoryCredentialStore::new();
        let credential = crate::accounts::empty_credential().with_extra(
            "accounts",
            serde_json::json!([{"source":"login","store":"claude-cli","dirId":"0123456789abcdef0123456789abcdef"}]),
        );
        store
            .modify(
                PROVIDER_ID,
                Box::new(move |_| Box::pin(async move { Ok(Some(Credential::OAuth(credential))) })),
                None,
            )
            .await
            .expect("seed");
        let agent_dir = tempfile::tempdir().expect("agent dir");
        let error = managed_pool(
            &store,
            &settings_default(),
            &BTreeMap::new(),
            None,
            agent_dir.path(),
        )
        .await
        .err()
        .expect("refused");
        assert!(error.to_string().starts_with("claude_account_unusable:"));
        assert!(
            managed_pool(
                &store,
                &settings("ambient"),
                &BTreeMap::new(),
                None,
                agent_dir.path(),
            )
            .await
            .expect("explicit ambient")
            .is_none()
        );
    }
    fn settings_default() -> ProviderSettings {
        crate::settings::load(
            &serde_json::Value::Null,
            &serde_json::Value::Null,
            &BTreeMap::new(),
        )
    }
    #[test]
    fn managed_empty_pool_refuses_and_request_token_changes_config_root_lane() {
        assert!(request_lane(&settings("oauth-slots"), &[], None).is_err());
        assert_eq!(
            request_lane(&settings("ambient"), &[], None).expect("ambient"),
            TokenInjection::Ambient
        );
        let request = [("CLAUDE_CODE_OAUTH_TOKEN".into(), "synthetic".into())].into();
        assert_eq!(
            request_lane(&settings("config-dir"), &[slot()], Some(&request)).expect("request"),
            TokenInjection::OAuthSlots
        );
    }
    #[tokio::test]
    async fn managed_spawn_uses_only_selected_token_and_ambient_keeps_only_the_host_login() {
        let environment: BTreeMap<_, _> = [
            ("CLAUDE_CODE_OAUTH_TOKEN".into(), "synthetic".into()),
            ("CLAUDE_CODE_OAUTH_TOKEN_2".into(), "other".into()),
            ("ANTHROPIC_API_KEY".into(), "host".into()),
            ("SENPI_PRIVATE".into(), "marker".into()),
            ("PATH".into(), "/bin".into()),
        ]
        .into();
        let directory = tempfile::tempdir().expect("dir");
        let child = prepared_environment(
            &environment,
            TokenInjection::OAuthSlots,
            &slot(),
            directory.path(),
            0,
            &crate::claude_cli_linked_login::LinkedBoundary::default(),
            &LinkedRunInput::default(),
        )
        .await
        .expect("prepare");
        assert_eq!(
            child.credential_digest,
            format!("{:x}", sha2::Sha256::digest(b"synthetic"))
        );
        let child = child.env;
        assert_eq!(child.len(), 2);
        assert_eq!(child["CLAUDE_CODE_OAUTH_TOKEN"], "synthetic");
        let ambient = ambient_environment(&environment, None);
        assert!(!ambient.contains_key("ANTHROPIC_API_KEY"));
        assert!(ambient.contains_key("CLAUDE_CODE_OAUTH_TOKEN"));
        assert!(!ambient.contains_key("SENPI_PRIVATE"));
    }

    #[test]
    fn refresh_failures_keep_throttling_and_server_errors_off_the_grant() {
        let map = |text: &str| refresh_failure(&anyhow::anyhow!("{text}")).to_string();
        assert_eq!(map("rate_limit_error"), "rate_limit_error");
        assert_eq!(
            map("token endpoint status=503"),
            "server_error: token endpoint status=503"
        );
        assert_eq!(map("invalid_grant"), "authentication_failed: invalid_grant");
        assert!(is_grant_rejected(&anyhow::anyhow!("invalid_grant")));
        assert!(!is_grant_rejected(&anyhow::anyhow!(
            "token endpoint status=502"
        )));
        assert!(is_store_busy(&anyhow::Error::new(
            maho_core::lockfile_policy::CredentialStoreBusyError::new("auth.json", 10)
        )));
    }
    struct BusyStore(maho_ai::auth::credential_store::InMemoryCredentialStore);
    #[async_trait::async_trait]
    impl maho_ai::auth::types::CredentialStore for BusyStore {
        async fn read(
            &self,
            provider_id: &str,
            options: Option<maho_ai::auth::types::AuthOperationOptions>,
        ) -> anyhow::Result<Option<maho_ai::auth::types::Credential>> {
            self.0.read(provider_id, options).await
        }
        async fn list(
            &self,
            options: Option<maho_ai::auth::types::AuthOperationOptions>,
        ) -> anyhow::Result<Vec<maho_ai::auth::types::CredentialInfo>> {
            self.0.list(options).await
        }
        async fn modify(
            &self,
            _: &str,
            _: Box<
                dyn FnOnce(
                        Option<maho_ai::auth::types::Credential>,
                    ) -> std::pin::Pin<
                        Box<
                            dyn std::future::Future<
                                    Output = anyhow::Result<
                                        Option<maho_ai::auth::types::Credential>,
                                    >,
                                > + Send,
                        >,
                    > + Send,
            >,
            _: Option<maho_ai::auth::types::AuthOperationOptions>,
        ) -> anyhow::Result<Option<maho_ai::auth::types::Credential>> {
            Err(anyhow::Error::new(
                maho_core::lockfile_policy::CredentialStoreBusyError::new("auth.json", 10),
            ))
        }
        async fn modify_or_delete(
            &self,
            provider_id: &str,
            f: Box<
                dyn FnOnce(
                        Option<maho_ai::auth::types::Credential>,
                    ) -> std::pin::Pin<
                        Box<
                            dyn std::future::Future<
                                    Output = anyhow::Result<
                                        Option<maho_ai::auth::types::Credential>,
                                    >,
                                > + Send,
                        >,
                    > + Send,
            >,
            options: Option<maho_ai::auth::types::AuthOperationOptions>,
        ) -> anyhow::Result<Option<maho_ai::auth::types::Credential>> {
            self.modify(provider_id, f, options).await
        }
        async fn delete(
            &self,
            provider_id: &str,
            options: Option<maho_ai::auth::types::AuthOperationOptions>,
        ) -> anyhow::Result<()> {
            self.0.delete(provider_id, options).await
        }
    }
    #[tokio::test]
    async fn a_busy_store_keeps_a_live_token_and_adopts_a_sibling_rotation() {
        use maho_ai::{
            auth::{
                credential_store::InMemoryCredentialStore,
                types::{Credential, CredentialStore, OAuthCredential},
            },
            utils::abort::AbortController,
        };
        let mut selected = slot();
        selected.name = "work".into();
        selected.source = AccountSource::Login;
        selected.access = "current".into();
        selected.refresh = "current-refresh".into();
        selected.expires = 100.0;
        let pool = ManagedPool {
            accounts: vec![selected.clone()],
            environment: BTreeMap::new(),
            lane: TokenInjection::OAuthSlots,
            pinned_account: None,
            pin_source: None,
            account_order: None,
        };
        let refresh = |_: String, _| async { Ok(OAuthCredential::new("unused", "unused", 0.0)) };
        for (stored_refresh, now, outcome) in [
            ("current-refresh", 50.0, Some("current")),
            ("sibling-refresh", 500.0, Some("sibling")),
            ("current-refresh", 500.0, None),
        ] {
            let inner = InMemoryCredentialStore::new();
            let mut stored = selected.clone();
            stored.refresh = stored_refresh.into();
            stored.access = if stored_refresh == "current-refresh" {
                "current"
            } else {
                "sibling"
            }
            .into();
            let credential =
                crate::accounts::add_account(&crate::accounts::empty_credential(), stored)
                    .expect("account");
            inner
                .modify(
                    PROVIDER_ID,
                    Box::new(move |_| {
                        Box::pin(async move { Ok(Some(Credential::OAuth(credential))) })
                    }),
                    None,
                )
                .await
                .expect("seed");
            let store = BusyStore(inner);
            let mut attempt = selected.clone();
            let result = pool
                .refresh_selected(
                    &store,
                    &mut attempt,
                    now,
                    AbortController::new().signal(),
                    refresh,
                )
                .await;
            match outcome {
                Some(access) => {
                    result.expect("continues while busy");
                    assert_eq!(attempt.access, access);
                }
                None => assert!(is_store_busy(
                    &result.expect_err("expired token stays busy")
                )),
            }
        }
    }

    const MAIN_DIR: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SECOND_DIR: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    fn signed_out_cli_slot(name: &str, dir_id: &str) -> AccountSlot {
        AccountSlot {
            name: name.into(),
            store: Some(crate::accounts::AccountStore::ClaudeCli),
            dir_id: Some(dir_id.into()),
            sign_in_required: Some(crate::accounts::SignInRequiredReason::LegacySignInRetired),
            ..Default::default()
        }
    }
    fn stored_credential(accounts: Vec<AccountSlot>) -> maho_ai::auth::types::Credential {
        maho_ai::auth::types::Credential::OAuth(crate::accounts::empty_credential().with_extra(
            "accounts",
            serde_json::to_value(accounts).expect("accounts"),
        ))
    }
    async fn record_account_dir(agent_dir: &Path, dir_id: &str, name: &str) {
        std::fs::create_dir_all(
            crate::claude_cli_account_dir::account_dir_for(agent_dir, dir_id).expect("account dir"),
        )
        .expect("create account dir");
        crate::claude_cli_account_dir::write_account_link(
            agent_dir,
            &crate::claude_cli_account_dir::AccountDirLink {
                dir_id: dir_id.into(),
                name: name.into(),
                signed_in_at: serde_json::Number::from(5),
                display_name: None,
            },
        )
        .await
        .expect("record");
    }
    fn stored_names(credential: Option<maho_ai::auth::types::Credential>) -> Vec<String> {
        let oauth = credential
            .and_then(maho_ai::auth::types::Credential::into_oauth)
            .expect("oauth credential");
        crate::accounts::stored_slots(&oauth)
            .expect("slots")
            .into_iter()
            .map(|slot| slot.name)
            .collect()
    }
    #[tokio::test]
    async fn a_stale_writers_drop_is_relinked_from_the_given_agent_dir_and_persisted() {
        use maho_ai::auth::{credential_store::InMemoryCredentialStore, types::CredentialStore};
        let agent_dir = tempfile::tempdir().expect("agent dir");
        record_account_dir(agent_dir.path(), SECOND_DIR, "second").await;
        let seeded = stored_credential(vec![signed_out_cli_slot("main", MAIN_DIR)]);
        let store = InMemoryCredentialStore::new();
        store
            .modify(
                PROVIDER_ID,
                Box::new(move |_| Box::pin(async move { Ok(Some(seeded)) })),
                None,
            )
            .await
            .expect("seed");
        let pool = managed_pool(
            &store,
            &settings_default(),
            &BTreeMap::new(),
            None,
            agent_dir.path(),
        )
        .await
        .expect("pool")
        .expect("managed");
        let listed: Vec<_> = pool
            .accounts
            .iter()
            .map(|slot| slot.name.as_str())
            .collect();
        assert_eq!(listed, ["main", "second"]);
        assert_eq!(
            stored_names(store.read(PROVIDER_ID, None).await.expect("read")),
            ["main", "second"]
        );
    }
    struct StaleReadStore {
        snapshot: maho_ai::auth::types::Credential,
        held: maho_ai::auth::credential_store::InMemoryCredentialStore,
    }
    type ModifyFn = Box<
        dyn FnOnce(
                Option<maho_ai::auth::types::Credential>,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = anyhow::Result<Option<maho_ai::auth::types::Credential>>,
                        > + Send,
                >,
            > + Send,
    >;
    #[async_trait::async_trait]
    impl maho_ai::auth::types::CredentialStore for StaleReadStore {
        async fn read(
            &self,
            _: &str,
            _: Option<maho_ai::auth::types::AuthOperationOptions>,
        ) -> anyhow::Result<Option<maho_ai::auth::types::Credential>> {
            Ok(Some(self.snapshot.clone()))
        }
        async fn list(
            &self,
            options: Option<maho_ai::auth::types::AuthOperationOptions>,
        ) -> anyhow::Result<Vec<maho_ai::auth::types::CredentialInfo>> {
            self.held.list(options).await
        }
        async fn modify(
            &self,
            provider_id: &str,
            f: ModifyFn,
            options: Option<maho_ai::auth::types::AuthOperationOptions>,
        ) -> anyhow::Result<Option<maho_ai::auth::types::Credential>> {
            self.held.modify(provider_id, f, options).await
        }
        async fn modify_or_delete(
            &self,
            provider_id: &str,
            f: ModifyFn,
            options: Option<maho_ai::auth::types::AuthOperationOptions>,
        ) -> anyhow::Result<Option<maho_ai::auth::types::Credential>> {
            self.held.modify_or_delete(provider_id, f, options).await
        }
        async fn delete(
            &self,
            provider_id: &str,
            options: Option<maho_ai::auth::types::AuthOperationOptions>,
        ) -> anyhow::Result<()> {
            self.held.delete(provider_id, options).await
        }
    }
    #[tokio::test]
    async fn the_relink_is_computed_from_what_the_store_holds_not_from_the_read_snapshot() {
        use maho_ai::auth::{credential_store::InMemoryCredentialStore, types::CredentialStore};
        let agent_dir = tempfile::tempdir().expect("agent dir");
        record_account_dir(agent_dir.path(), SECOND_DIR, "second").await;
        let snapshot = stored_credential(vec![signed_out_cli_slot("main", MAIN_DIR)]);
        let committed_meanwhile = stored_credential(vec![
            signed_out_cli_slot("main", MAIN_DIR),
            AccountSlot {
                name: "late".into(),
                access: "late-access".into(),
                refresh: "late-refresh".into(),
                expires: 1.0e12,
                source: AccountSource::Login,
                ..Default::default()
            },
        ]);
        let held = InMemoryCredentialStore::new();
        held.modify(
            PROVIDER_ID,
            Box::new(move |_| Box::pin(async move { Ok(Some(committed_meanwhile)) })),
            None,
        )
        .await
        .expect("seed");
        let store = StaleReadStore { snapshot, held };
        managed_pool(
            &store,
            &settings_default(),
            &BTreeMap::new(),
            None,
            agent_dir.path(),
        )
        .await
        .expect("pool");
        assert_eq!(
            stored_names(store.held.read(PROVIDER_ID, None).await.expect("read")),
            ["main", "late", "second"]
        );
    }
    #[tokio::test]
    async fn a_healthy_claude_cli_account_gets_its_dir_record_when_the_pool_loads() {
        use maho_ai::auth::{credential_store::InMemoryCredentialStore, types::CredentialStore};
        let agent_dir = tempfile::tempdir().expect("agent dir");
        let dir = crate::claude_cli_account_dir::account_dir_for(agent_dir.path(), MAIN_DIR)
            .expect("account dir");
        std::fs::create_dir_all(&dir).expect("create account dir");
        let healthy = AccountSlot {
            sign_in_required: None,
            ..signed_out_cli_slot("main", MAIN_DIR)
        };
        let seeded = stored_credential(vec![healthy]);
        let store = InMemoryCredentialStore::new();
        store
            .modify(
                PROVIDER_ID,
                Box::new(move |_| Box::pin(async move { Ok(Some(seeded)) })),
                None,
            )
            .await
            .expect("seed");
        managed_pool(
            &store,
            &settings_default(),
            &BTreeMap::new(),
            None,
            agent_dir.path(),
        )
        .await
        .expect("pool");
        let record: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join(".senpi-account.json")).expect("record"),
        )
        .expect("record json");
        assert_eq!(record["name"], "main");
    }

    #[cfg(unix)]
    fn write_cli_credentials(dir: &Path, access: &str, refresh: &str, expires: u64) {
        std::fs::create_dir_all(dir).expect("seat");
        let tmp = dir.join(".credentials.json.tmp");
        std::fs::write(
            &tmp,
            format!(
                "{{\"claudeAiOauth\":{{\"accessToken\":\"{access}\",\"refreshToken\":\"{refresh}\",\"expiresAt\":{expires}}}}}"
            ),
        )
        .expect("write credentials");
        std::fs::rename(&tmp, dir.join(".credentials.json")).expect("rename credentials");
    }

    /// senpi#5350: preparing a turn on a login whose sign-in ends soon announces it for that account.
    #[cfg(unix)]
    #[tokio::test]
    async fn preparing_a_turn_announces_a_sign_in_that_ends_soon() {
        use crate::account_events::{ProviderAccountEvent, provider_account_events};
        let temp = tempfile::tempdir().expect("temp");
        let agent_dir = std::fs::canonicalize(temp.path()).expect("agent dir");
        let dir_id = "0123456789abcdef0123456789abcdef";
        let seat =
            crate::claude_cli_account_dir::account_dir_for(&agent_dir, dir_id).expect("seat");
        let now = 1_800_000_000_000_u64;
        let ends_at = now + 24 * 60 * 60 * 1000_u64;
        std::fs::create_dir_all(&seat).expect("seat dir");
        std::fs::write(
            seat.join(".credentials.json"),
            serde_json::json!({"claudeAiOauth": {
                "accessToken": "access",
                "expiresAt": now + 3_600_000,
                "refreshTokenExpiresAt": ends_at,
            }})
            .to_string(),
        )
        .expect("credentials");
        let boundary = crate::claude_cli_linked_login::LinkedBoundary {
            now: Arc::new(move || now),
            ..Default::default()
        };
        let slot = AccountSlot {
            name: "ending-soon-535".into(),
            store: Some(crate::accounts::AccountStore::ClaudeCli),
            dir_id: Some(dir_id.into()),
            ..Default::default()
        };
        let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = observed.clone();
        let unsubscribe = provider_account_events().subscribe(Arc::new(move |event| {
            if let ProviderAccountEvent::SignInEnding {
                account, ends_at, ..
            } = event
                && account == "ending-soon-535"
            {
                sink.lock().expect("observed").push(*ends_at);
            }
        }));
        let environment: BTreeMap<String, String> = [("PATH".into(), "/bin".into())].into();
        prepared_environment(
            &environment,
            TokenInjection::OAuthSlots,
            &slot,
            &agent_dir,
            0,
            &boundary,
            &LinkedRunInput::default(),
        )
        .await
        .expect("prepare");
        unsubscribe();
        assert_eq!(*observed.lock().expect("observed"), [ends_at]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reattaches_the_existing_thread_when_a_different_login_replaces_the_same_account_dir() {
        let temp = tempfile::tempdir().expect("temp");
        let agent_dir = std::fs::canonicalize(temp.path()).expect("agent dir");
        let dir_id = "0123456789abcdef0123456789abcdef";
        let seat =
            crate::claude_cli_account_dir::account_dir_for(&agent_dir, dir_id).expect("seat");
        let now = 1_800_000_000_000_u64;
        let lifetime = 8 * 60 * 60 * 1000_u64;
        write_cli_credentials(&seat, "access-0", "grant-0", now + lifetime);
        let boundary = crate::claude_cli_linked_login::LinkedBoundary {
            now: Arc::new(move || now),
            ..Default::default()
        };
        let slot = AccountSlot {
            name: "owner".into(),
            store: Some(crate::accounts::AccountStore::ClaudeCli),
            dir_id: Some(dir_id.into()),
            ..Default::default()
        };
        let environment: BTreeMap<String, String> = [("PATH".into(), "/bin".into())].into();
        let first = prepared_environment(
            &environment,
            TokenInjection::OAuthSlots,
            &slot,
            &agent_dir,
            0,
            &boundary,
            &LinkedRunInput::default(),
        )
        .await
        .expect("first prepare");
        assert!(!first.env.contains_key("CLAUDE_CODE_OAUTH_TOKEN"));
        let second = prepared_environment(
            &environment,
            TokenInjection::OAuthSlots,
            &slot,
            &agent_dir,
            0,
            &boundary,
            &LinkedRunInput::default(),
        )
        .await
        .expect("second prepare");
        assert_eq!(first.credential_digest, second.credential_digest);
        write_cli_credentials(&seat, "access-1", "grant-1", now + lifetime);
        let next = prepared_environment(
            &environment,
            TokenInjection::OAuthSlots,
            &slot,
            &agent_dir,
            0,
            &boundary,
            &LinkedRunInput::default(),
        )
        .await
        .expect("rotated prepare");
        assert!(!next.env.contains_key("CLAUDE_CODE_OAUTH_TOKEN"));
        assert_ne!(next.credential_digest, first.credential_digest);

        let hashes: Vec<String> = ["a", "b", "c"].into_iter().map(str::to_owned).collect();
        let entry = crate::session_continuity::Snapshot {
            sdk_session_id: "original".into(),
            account_name: "owner".into(),
            model_id: "claude-test".into(),
            system_prompt_hash: "prompt".into(),
            toolset_hash: "tools".into(),
            sent_count: 2,
            sent_hashes: vec!["a".into(), "b".into()],
            last_assistant_uuid: Some("b".into()),
            assistant_uuid_by_index: [(2, "b".into())].into_iter().collect(),
            credential_digest: Some(first.credential_digest),
            ..Default::default()
        };
        assert_eq!(
            crate::session_continuity::decide(&crate::session_continuity::ContinuityInput {
                entry: Some(&entry),
                binding: None,
                current_hashes: &hashes,
                account_name: "owner",
                model_id: "claude-test",
                system_prompt_hash: "prompt",
                toolset_hash: "tools",
                transcript_available: true,
                cross_account_resume_supported: true,
                idle_expired: false,
                invalidation_reason: None,
                credential_digest: Some(&next.credential_digest),
            }),
            crate::session_continuity::Decision::Reattach {
                sdk_session_id: "original".into(),
                from: 2,
                reason: "credential_refreshed".into(),
            }
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn retries_the_owner_and_linked_login_replaced_between_selection_and_rejection_without_blocking()
     {
        use maho_ai::auth::{
            credential_store::InMemoryCredentialStore,
            types::{Credential, CredentialStore},
        };
        for linked in [false, true] {
            let temp = tempfile::tempdir().expect("temp");
            let root = std::fs::canonicalize(temp.path()).expect("root");
            let owner_dir = root.join("owner-agent");
            let run_dir = root.join("run-agent");
            std::fs::create_dir_all(&owner_dir).expect("owner");
            std::fs::create_dir_all(&run_dir).expect("run");
            if linked {
                std::fs::write(owner_dir.join("auth.json"), "{}").expect("owner auth");
                std::os::unix::fs::symlink(owner_dir.join("auth.json"), run_dir.join("auth.json"))
                    .expect("link auth");
            }
            let dir_id = "0123456789abcdef0123456789abcdef";
            let seat_owner = if linked { &owner_dir } else { &run_dir };
            let owner_seat =
                crate::claude_cli_account_dir::account_dir_for(seat_owner, dir_id).expect("seat");
            let now = 1_800_000_000_000_u64;
            let lifetime = 8 * 60 * 60 * 1000_u64;
            write_cli_credentials(&owner_seat, "access-0", "grant-0", now + lifetime);
            let boundary = crate::claude_cli_linked_login::LinkedBoundary {
                now: Arc::new(move || now),
                ..Default::default()
            };
            let slot = AccountSlot {
                name: "owner".into(),
                store: Some(crate::accounts::AccountStore::ClaudeCli),
                dir_id: Some(dir_id.into()),
                ..Default::default()
            };
            let store = InMemoryCredentialStore::new();
            let credential =
                crate::accounts::add_account(&crate::accounts::empty_credential(), slot.clone())
                    .expect("account");
            store
                .modify(
                    PROVIDER_ID,
                    Box::new(move |_| {
                        Box::pin(async move { Ok(Some(Credential::OAuth(credential))) })
                    }),
                    None,
                )
                .await
                .expect("seed");
            let accounts = [slot.clone()];
            let mut turn = crate::failover::FailoverTurn::new(
                &accounts,
                crate::failover::FailoverTurnOptions {
                    store: &store,
                    provider: PROVIDER_ID,
                    model: Some("claude-test"),
                    session_key: None,
                    warm_account: None,
                    turn_key: None,
                    account_fallback: Some(true),
                    base_block_ms: crate::failover::DEFAULT_RATE_LIMIT_BLOCK_MS,
                    now: now as f64,
                    persist_blocks: true,
                    agent_dir: Some(&run_dir),
                    rechecked_accounts: None,
                },
            );
            let environment: BTreeMap<String, String> = [("PATH".into(), "/bin".into())].into();
            let first = prepared_environment(
                &environment,
                TokenInjection::OAuthSlots,
                &slot,
                &run_dir,
                0,
                &boundary,
                &LinkedRunInput::default(),
            )
            .await
            .expect("first prepare");
            let probe = first.login_probe.expect("probe");
            write_cli_credentials(&owner_seat, "access-1", "grant-1", now + lifetime);
            let verdict = login_after_rejection(&probe, &boundary).await;
            assert_eq!(
                verdict,
                crate::claude_cli_linked_login::LoginAfterRejection::Replaced,
                "linked={linked}"
            );
            turn.note_login_after_rejection(verdict);
            let err = serde_json::json!(
                "Failed to authenticate. API Error: 401 OAuth access token has been revoked. (authentication_failed)"
            );
            let step = turn
                .on_failure(
                    &slot,
                    err.clone(),
                    crate::errors::classify_sdk_error(&err),
                    false,
                    now as f64,
                )
                .await
                .expect("retry step");
            assert!(
                matches!(step, crate::failover::FailureStep::RetrySame { .. }),
                "expected same-account retry for linked={linked}, got {step:?}"
            );
            let stored = store
                .read(PROVIDER_ID, None)
                .await
                .expect("read")
                .expect("credential")
                .into_oauth()
                .expect("oauth");
            let stored_slots = crate::accounts::list_accounts(&stored, None).expect("slots");
            assert_eq!(stored_slots[0].block_reason, None);
            let accepted = prepared_environment(
                &environment,
                TokenInjection::OAuthSlots,
                &slot,
                &run_dir,
                0,
                &boundary,
                &LinkedRunInput::default(),
            )
            .await
            .expect("second prepare");
            assert_ne!(accepted.credential_digest, first.credential_digest);
            if linked {
                assert_eq!(
                    accepted
                        .env
                        .get("CLAUDE_CODE_OAUTH_TOKEN")
                        .map(String::as_str),
                    Some("access-1")
                );
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn renews_owner_and_linked_login_before_a_slow_request_crosses_expiry_twice_in_one_day() {
        use std::sync::atomic::{AtomicU64, Ordering};
        for linked in [false, true] {
            let temp = tempfile::tempdir().expect("temp");
            let root = std::fs::canonicalize(temp.path()).expect("root");
            let owner_dir = root.join("owner-agent");
            let run_dir = root.join("run-agent");
            std::fs::create_dir_all(&owner_dir).expect("owner");
            std::fs::create_dir_all(&run_dir).expect("run");
            if linked {
                std::fs::write(owner_dir.join("auth.json"), "{}").expect("owner auth");
                std::os::unix::fs::symlink(owner_dir.join("auth.json"), run_dir.join("auth.json"))
                    .expect("link auth");
            }
            let dir_id = "0123456789abcdef0123456789abcdef";
            let seat_owner = if linked { &owner_dir } else { &run_dir };
            let owner_seat =
                crate::claude_cli_account_dir::account_dir_for(seat_owner, dir_id).expect("seat");
            let lifetime = 8 * 60 * 60 * 1000_u64;
            let now_clock = Arc::new(AtomicU64::new(1_800_000_000_000));
            let mut expires = now_clock.load(Ordering::SeqCst) + lifetime;
            write_cli_credentials(&owner_seat, "access-0", "grant-0", expires);

            let exchanges: Arc<std::sync::Mutex<Vec<String>>> =
                Arc::new(std::sync::Mutex::new(Vec::new()));
            let exchanges_ref = Arc::clone(&exchanges);
            let now_for_boundary = Arc::clone(&now_clock);
            let now_for_refresh = Arc::clone(&now_clock);
            let boundary = crate::claude_cli_linked_login::LinkedBoundary {
                now: Arc::new(move || now_for_boundary.load(Ordering::SeqCst)),
                run_refresh: Some(Arc::new(
                    move |config_dir: PathBuf, _signal: maho_ai::utils::abort::AbortSignal| {
                        let exchanges = Arc::clone(&exchanges_ref);
                        let now = Arc::clone(&now_for_refresh);
                        Box::pin(async move {
                            let raw = std::fs::read_to_string(config_dir.join(".credentials.json"))
                                .expect("read current");
                            let parsed: serde_json::Value =
                                serde_json::from_str(&raw).expect("parse");
                            let grant = parsed["claudeAiOauth"]["refreshToken"]
                                .as_str()
                                .unwrap_or_default()
                                .to_owned();
                            let next_gen = {
                                let mut guard = exchanges.lock().expect("exchanges");
                                guard.push(grant);
                                guard.len()
                            };
                            let ts = now.load(Ordering::SeqCst);
                            write_cli_credentials(
                                &config_dir,
                                &format!("access-{next_gen}"),
                                &format!("grant-{next_gen}"),
                                ts + lifetime,
                            );
                            Ok(())
                        })
                    },
                )),
                ..Default::default()
            };
            let slot = AccountSlot {
                name: "owner".into(),
                store: Some(crate::accounts::AccountStore::ClaudeCli),
                dir_id: Some(dir_id.into()),
                ..Default::default()
            };
            let environment: BTreeMap<String, String> = [("PATH".into(), "/bin".into())].into();
            let mut previous = prepared_environment(
                &environment,
                TokenInjection::OAuthSlots,
                &slot,
                &run_dir,
                0,
                &boundary,
                &LinkedRunInput::default(),
            )
            .await
            .expect("initial prepare");
            for generation in 1..=2_usize {
                let check_now = expires - 60_000;
                now_clock.store(check_now, Ordering::SeqCst);
                let linked_input = LinkedRunInput::default();
                let (first, second) = tokio::join!(
                    prepared_environment(
                        &environment,
                        TokenInjection::OAuthSlots,
                        &slot,
                        &run_dir,
                        0,
                        &boundary,
                        &linked_input,
                    ),
                    prepared_environment(
                        &environment,
                        TokenInjection::OAuthSlots,
                        &slot,
                        &run_dir,
                        0,
                        &boundary,
                        &linked_input,
                    ),
                );
                let first = first.expect("first concurrent prepare");
                let second = second.expect("second concurrent prepare");
                assert_eq!(first.credential_digest, second.credential_digest);
                assert_ne!(first.credential_digest, previous.credential_digest);
                let expected_access = format!("access-{generation}");
                assert_eq!(
                    first.env.get("CLAUDE_CODE_OAUTH_TOKEN").map(String::as_str),
                    linked.then_some(expected_access.as_str())
                );
                expires = check_now + lifetime;
                let stored: serde_json::Value = serde_json::from_str(
                    &std::fs::read_to_string(owner_seat.join(".credentials.json"))
                        .expect("stored credentials"),
                )
                .expect("json");
                assert_eq!(stored["claudeAiOauth"]["accessToken"], expected_access);
                assert_eq!(stored["claudeAiOauth"]["expiresAt"], expires);
                previous = prepared_environment(
                    &environment,
                    TokenInjection::OAuthSlots,
                    &slot,
                    &run_dir,
                    0,
                    &boundary,
                    &LinkedRunInput::default(),
                )
                .await
                .expect("follow-up prepare");
                assert_eq!(previous.credential_digest, first.credential_digest);
            }
            assert_eq!(
                *exchanges.lock().expect("exchanges"),
                vec!["grant-0".to_owned(), "grant-1".to_owned()]
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn does_not_start_work_with_an_expired_login_when_the_cli_did_not_save_a_replacement() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().expect("temp");
        let root = std::fs::canonicalize(temp.path()).expect("root");
        let agent_dir = root.join("owner-agent");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        let dir_id = "0123456789abcdef0123456789abcdef";
        let seat =
            crate::claude_cli_account_dir::account_dir_for(&agent_dir, dir_id).expect("seat");
        let now = 1_800_000_000_000_u64;
        let lifetime = 8 * 60 * 60 * 1000_u64;
        write_cli_credentials(&seat, "access-0", "grant-0", now - lifetime);

        let fake_cli = root.join("claude-expired");
        std::fs::write(
            &fake_cli,
            "#!/usr/bin/python3\nimport json,sys\nfor line in sys.stdin:\n f=json.loads(line)\n if f['type']=='control_request':\n  print(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':f['request_id'],'response':{'account':{'apiProvider':'firstParty','tokenSource':'claude.ai','apiKeySource':'none'}}}}),flush=True)\n  continue\n print(json.dumps({'type':'result','subtype':'error_during_execution','is_error':True,'errors':['OAuth session expired and could not be refreshed']}),flush=True)\n",
        )
        .expect("write fake cli");
        std::fs::set_permissions(&fake_cli, std::fs::Permissions::from_mode(0o700))
            .expect("chmod fake cli");

        let boundary = crate::claude_cli_linked_login::LinkedBoundary {
            now: Arc::new(move || now),
            ..Default::default()
        };
        let slot = AccountSlot {
            name: "owner".into(),
            store: Some(crate::accounts::AccountStore::ClaudeCli),
            dir_id: Some(dir_id.into()),
            ..Default::default()
        };
        let environment: BTreeMap<String, String> =
            [("PATH".into(), "/usr/bin:/bin".into())].into();
        let error = match prepared_environment(
            &environment,
            TokenInjection::OAuthSlots,
            &slot,
            &agent_dir,
            0,
            &boundary,
            &LinkedRunInput {
                executable: Some(fake_cli),
                model: None,
                signal: None,
            },
        )
        .await
        {
            Ok(_) => panic!("expired login without saved replacement must refuse before spawn"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("expired"),
            "unexpected error: {error}"
        );
    }
}
