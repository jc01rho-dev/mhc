//! Port of senpi `anthropic-subscription/claude-cli-account-retire.ts` (senpi#5600).
use crate::{
    accounts::{AccountSlot, stored_slots},
    claude_cli_account_dir::{
        RemoveAccountDirOptions, RemoveAccountDirOutcome, account_dir_for, read_account_links,
        remove_account_dir,
    },
    executable::ExecutableResolver,
    provider_id::ANTHROPIC_SUBSCRIPTION_PROVIDER_ID,
};
use maho_ai::auth::types::{Credential, CredentialStore};
use maho_ai::utils::abort::AbortSignal;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, OnceLock},
};

/// Account dirs that are left over (senpi#5600): no slot references the dir, and its record names an account that is
/// signed in through a different dir. A re-link picks the newest of several dirs recording one name, and a re-login
/// whose old-dir cleanup failed leaves its old dir behind, so these dirs are referenced by nothing while they may
/// still hold a working Claude login. A dir with no readable record, or whose record names an account with no healthy
/// Claude CLI slot, is never listed: nothing shows it is a duplicate.
pub async fn duplicate_account_dirs(agent_dir: &Path, accounts: &[AccountSlot]) -> Vec<String> {
    let referenced: BTreeSet<String> = accounts
        .iter()
        .filter(|slot| slot.is_claude_cli())
        .filter_map(|slot| slot.dir_id.clone())
        .collect();
    let mut linked_dir: BTreeMap<String, Option<String>> = BTreeMap::new();
    for slot in accounts {
        if slot.is_claude_cli() && slot.sign_in_required.is_none() {
            linked_dir.insert(slot.name.clone(), slot.dir_id.clone());
        }
    }
    let mut duplicates = Vec::new();
    for link in read_account_links(agent_dir).await {
        if let Some(owner) = linked_dir.get(&link.name)
            && owner.as_deref().is_some_and(|owner| owner != link.dir_id)
            && !referenced.contains(&link.dir_id)
        {
            duplicates.push(link.dir_id);
        }
    }
    duplicates
}

/// The stored accounts read again before each removal; a failed read reports itself and yields no accounts, like the
/// load snapshot `AuthStorage.readLatestData` hands `retireDuplicateAccountDirs`.
pub type AccountsReadFuture<'a> = Pin<Box<dyn Future<Output = Vec<AccountSlot>> + Send + 'a>>;
pub type AccountsReader<'a> = Box<dyn Fn() -> AccountsReadFuture<'a> + Send + Sync + 'a>;

type AgentDirRetirementLocks = std::sync::Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>;

/// Serializes duplicate-dir retirement per `agent_dir` so concurrent streams never race on
/// `claude auth logout` or removing the same duplicate directory.
fn retirement_lock_for(agent_dir: &Path) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<AgentDirRetirementLocks> = OnceLock::new();
    let key = std::fs::canonicalize(agent_dir).unwrap_or_else(|_| agent_dir.to_path_buf());
    let mut locks = LOCKS
        .get_or_init(|| std::sync::Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Arc::clone(
        locks
            .entry(key)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
    )
}

pub struct RetireDuplicateAccountDirsOptions<'a> {
    pub agent_dir: &'a Path,
    /// The stored accounts, read again under the auth.json lock before each removal.
    pub read_accounts: AccountsReader<'a>,
    /// Resolves the Claude CLI executable; run outside any store lock, once per run.
    pub resolve_executable: &'a ExecutableResolver,
    /// The parent environment of the `claude auth logout` subprocess.
    pub parent_env: &'a BTreeMap<String, String>,
    /// Optional cancellation signal forwarded to `claude auth logout` and directory removal.
    pub signal: Option<&'a AbortSignal>,
    /// Told about every dir that could not be signed out or removed, so the user hears of it.
    pub report: &'a (dyn Fn(String) + Send + Sync),
}

/// Signs out and removes each duplicate account dir (senpi#5600), outside the auth.json lock: the sign-out runs the
/// `claude` CLI, which must not hold the lock across a subprocess. Each dir is checked again against a fresh read
/// right before its removal, so a dir a slot references by then is kept. `removeAccountDir` signs out first and only
/// then removes; a sign-out that cannot run still removes the dir and is reported, as an account removal is.
/// A dir a live re-login may still roll back to is kept: the re-login writes its marker before it publishes the slot
/// that stops referencing the dir, so a listed dir is seen as pending.
pub async fn retire_duplicate_account_dirs(options: RetireDuplicateAccountDirsOptions<'_>) {
    if options.signal.is_some_and(AbortSignal::aborted) {
        return;
    }
    let dir_lock = retirement_lock_for(options.agent_dir);
    let _guard = dir_lock.lock().await;
    if options.signal.is_some_and(AbortSignal::aborted) {
        return;
    }
    let candidates =
        duplicate_account_dirs(options.agent_dir, &(options.read_accounts)().await).await;
    if candidates.is_empty() {
        return;
    }
    let executable: Option<PathBuf> = (options.resolve_executable)()
        .ok()
        .map(|(executable, _)| executable);
    for dir_id in candidates {
        if options.signal.is_some_and(AbortSignal::aborted) {
            return;
        }
        if crate::claude_cli_relogin_pending::relogin_pending(options.agent_dir, &dir_id).await {
            continue;
        }
        let still_duplicate =
            duplicate_account_dirs(options.agent_dir, &(options.read_accounts)().await)
                .await
                .contains(&dir_id);
        if !still_duplicate {
            continue;
        }
        let Ok(account_dir) = account_dir_for(options.agent_dir, &dir_id) else {
            continue;
        };
        match remove_account_dir(RemoveAccountDirOptions {
            agent_dir: options.agent_dir,
            dir_id: &dir_id,
            executable: executable.as_deref(),
            parent_env: options.parent_env,
            signal: options.signal,
        })
        .await
        {
            Ok(RemoveAccountDirOutcome::RemovedWithoutSignOut) => (options.report)(format!(
                "Removed a duplicate Claude account dir ({}), but the Claude CLI sign-out could not run; its stored sign-in may remain in the Claude CLI's credential store.",
                account_dir.display()
            )),
            Ok(RemoveAccountDirOutcome::Removed | RemoveAccountDirOutcome::NotAnAccountDir) => {}
            Err(_) if options.signal.is_some_and(AbortSignal::aborted) => return,
            Err(error) => (options.report)(format!(
                "A duplicate Claude account dir ({}) could not be removed: {error}",
                account_dir.display()
            )),
        }
    }
}

/// Runs [`retire_duplicate_account_dirs`] against the provider's credential store, for the seams that hold only the
/// store, the agent dir, the parent environment and the executable resolver (senpi#5600).
pub async fn retire_duplicates_in_store<'a>(
    store: &'a dyn CredentialStore,
    agent_dir: &'a Path,
    environment: &'a BTreeMap<String, String>,
    resolve: &'a ExecutableResolver,
    signal: Option<&'a AbortSignal>,
    report: &'a (dyn Fn(String) + Send + Sync),
) {
    let read_accounts: AccountsReader<'a> = Box::new(move || {
        Box::pin(async move {
            match store.read(ANTHROPIC_SUBSCRIPTION_PROVIDER_ID, None).await {
                Ok(Some(Credential::OAuth(credential))) => {
                    stored_slots(&credential).unwrap_or_else(|error| {
                        report(format!(
                            "Could not read the stored Claude accounts to remove duplicate account dirs: {error}"
                        ));
                        Vec::new()
                    })
                }
                Ok(_) => Vec::new(),
                Err(error) => {
                    report(format!(
                        "Could not read the stored Claude accounts to remove duplicate account dirs: {error}"
                    ));
                    Vec::new()
                }
            }
        })
    });
    retire_duplicate_account_dirs(RetireDuplicateAccountDirsOptions {
        agent_dir,
        read_accounts,
        resolve_executable: resolve,
        parent_env: environment,
        signal,
        report,
    })
    .await;
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::accounts::{AccountSource, AccountStore};
    use maho_ai::auth::credential_store::InMemoryCredentialStore;
    use std::sync::{Arc, Mutex};

    const OLDER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OLDEST: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const SIGNED_IN: &str = "0123456789abcdef0123456789abcdef";

    struct Fixture {
        _temp: tempfile::TempDir,
        agent_dir: PathBuf,
        executable: PathBuf,
        record: PathBuf,
        marker: PathBuf,
        environment: BTreeMap<String, String>,
    }

    impl Fixture {
        /// A `claude` that records every call. Signing out a config dir ending in `race_suffix` touches `marker`
        /// first, so the next accounts read sees a concurrent writer's reference.
        fn new(race_suffix: Option<&str>) -> Self {
            let temp = tempfile::tempdir().expect("temp");
            let agent_dir = temp.path().join("agent");
            std::fs::create_dir_all(&agent_dir).expect("agent dir");
            let executable = temp.path().join("claude");
            let record = temp.path().join("claude-calls");
            let marker = temp.path().join("raced");
            std::fs::write(
                &executable,
                [
                    "#!/bin/sh",
                    r#"printf '%s %s\n' "$2" "$CLAUDE_CONFIG_DIR" >> "$RECORD""#,
                    r#"if [ -n "$RACE_SUFFIX" ]; then"#,
                    r#"  case "$CLAUDE_CONFIG_DIR" in"#,
                    r#"    *"$RACE_SUFFIX") touch "$RACE_MARK" ;;"#,
                    "  esac",
                    "fi",
                    r#"case "$1 $2" in"#,
                    "  'auth logout') exit 0 ;;",
                    "  *) exit 2 ;;",
                    "esac",
                ]
                .join("\n"),
            )
            .expect("fake claude");
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
                .expect("executable");
            let environment = BTreeMap::from([
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("RACE_MARK".into(), marker.display().to_string()),
                (
                    "RACE_SUFFIX".into(),
                    race_suffix.unwrap_or_default().to_owned(),
                ),
                ("RECORD".into(), record.display().to_string()),
            ]);
            Self {
                _temp: temp,
                agent_dir,
                executable,
                record,
                marker,
                environment,
            }
        }

        fn resolver(&self) -> ExecutableResolver {
            let executable = self.executable.clone();
            Arc::new(move || {
                Ok((
                    executable.clone(),
                    Some(crate::executable::ExecutableSource::Override),
                ))
            })
        }

        fn account_dir(&self, dir_id: &str) -> PathBuf {
            account_dir_for(&self.agent_dir, dir_id).expect("account dir")
        }

        fn signed_out_dirs(&self) -> Vec<String> {
            let Ok(text) = std::fs::read_to_string(&self.record) else {
                return Vec::new();
            };
            text.lines()
                .filter_map(|line| {
                    let (command, config_dir) = line.split_once(' ')?;
                    (command == "logout").then(|| config_dir.to_owned())
                })
                .collect()
        }
    }

    fn write_duplicate(agent_dir: &Path, dir_id: &str, record: Option<&str>) {
        let dir = account_dir_for(agent_dir, dir_id).expect("account dir");
        std::fs::create_dir_all(&dir).expect("create account dir");
        if let Some(record) = record {
            std::fs::write(dir.join(".senpi-account.json"), record).expect("record");
        }
    }

    fn healthy_slot(dir_id: &str) -> AccountSlot {
        AccountSlot {
            name: "default".into(),
            source: AccountSource::Login,
            store: Some(AccountStore::ClaudeCli),
            dir_id: Some(dir_id.into()),
            signed_in_at: Some(serde_json::Number::from(5)),
            ..Default::default()
        }
    }

    async fn seed_accounts(store: &InMemoryCredentialStore, accounts: Vec<AccountSlot>) {
        let credential = Credential::OAuth(crate::accounts::empty_credential().with_extra(
            "accounts",
            serde_json::to_value(accounts).expect("accounts"),
        ));
        store
            .modify(
                ANTHROPIC_SUBSCRIPTION_PROVIDER_ID,
                Box::new(move |_| Box::pin(async move { Ok(Some(credential)) })),
                None,
            )
            .await
            .expect("seed");
    }

    fn collect_reports() -> Arc<Mutex<Vec<String>>> {
        Arc::new(Mutex::new(Vec::new()))
    }

    #[tokio::test]
    async fn a_live_relogin_marker_keeps_the_duplicate_until_it_is_cleared() {
        let fixture = Fixture::new(None);
        let agent = fixture.agent_dir.as_path();
        for dir_id in [OLDER, OLDEST, SIGNED_IN] {
            write_duplicate(agent, dir_id, Some(r#"{"name":"default","signedInAt":0}"#));
        }
        crate::claude_cli_relogin_pending::mark_relogin_pending(agent, OLDER)
            .await
            .expect("mark live");
        let mut child = std::process::Command::new("true").spawn().expect("child");
        let ended_pid = child.id();
        child.wait().expect("child ends");
        std::fs::write(
            fixture
                .account_dir(OLDEST)
                .join(".senpi-relogin-pending.json"),
            format!("{{\"pid\":{ended_pid}}}"),
        )
        .expect("dead marker");
        let store = InMemoryCredentialStore::new();
        seed_accounts(&store, vec![healthy_slot(SIGNED_IN)]).await;
        let resolve = fixture.resolver();
        let retire = || {
            retire_duplicates_in_store(&store, agent, &fixture.environment, &resolve, None, &|_| {})
        };

        retire().await;
        assert!(fixture.account_dir(OLDER).exists());
        assert!(
            !fixture.account_dir(OLDEST).exists(),
            "a marker whose process is gone protects nothing"
        );

        crate::claude_cli_relogin_pending::clear_relogin_pending(agent, OLDER)
            .await
            .expect("clear");
        retire().await;
        assert!(!fixture.account_dir(OLDER).exists());
        assert!(fixture.account_dir(SIGNED_IN).exists());
    }

    #[tokio::test]
    async fn keeps_the_newest_sign_in_linked_and_signs_the_older_dir_out_before_removing_it() {
        // given two dirs recording `default`, the newer one linked and the older one left behind
        let fixture = Fixture::new(None);
        write_duplicate(
            &fixture.agent_dir,
            OLDER,
            Some(r#"{"name":"default","signedInAt":0}"#),
        );
        std::fs::create_dir_all(fixture.account_dir(SIGNED_IN)).expect("signed-in dir");
        let store = InMemoryCredentialStore::new();
        seed_accounts(&store, vec![healthy_slot(SIGNED_IN)]).await;
        let reports = collect_reports();
        let report = reports.clone();
        let resolve = fixture.resolver();

        // when the load settles
        retire_duplicates_in_store(
            &store,
            &fixture.agent_dir,
            &fixture.environment,
            &resolve,
            None,
            &|message| report.lock().expect("reports").push(message),
        )
        .await;

        // then the newest dir stays linked, and the older one was signed out and is gone
        let oauth = store
            .read(ANTHROPIC_SUBSCRIPTION_PROVIDER_ID, None)
            .await
            .expect("read")
            .expect("credential")
            .into_oauth()
            .expect("oauth");
        let linked = stored_slots(&oauth)
            .expect("slots")
            .into_iter()
            .find(|slot| slot.name == "default")
            .and_then(|slot| slot.dir_id);
        assert_eq!(linked.as_deref(), Some(SIGNED_IN));
        assert!(fixture.account_dir(SIGNED_IN).exists());
        assert_eq!(
            fixture.signed_out_dirs(),
            [fixture.account_dir(OLDER).to_string_lossy().into_owned()]
        );
        assert!(!fixture.account_dir(OLDER).exists());
        assert!(reports.lock().expect("reports").is_empty());
    }

    #[tokio::test]
    async fn keeps_a_duplicate_that_a_slot_starts_referencing_while_another_duplicate_is_being_signed_out()
     {
        // given two older duplicates of `default`, and a writer that references the second one during the first
        // sign-out
        let fixture = Fixture::new(Some(OLDER));
        write_duplicate(
            &fixture.agent_dir,
            OLDER,
            Some(r#"{"name":"default","signedInAt":1}"#),
        );
        write_duplicate(
            &fixture.agent_dir,
            OLDEST,
            Some(r#"{"name":"default","signedInAt":0}"#),
        );
        std::fs::create_dir_all(fixture.account_dir(SIGNED_IN)).expect("signed-in dir");
        let marker = fixture.marker.clone();
        let reports = collect_reports();
        let report = reports.clone();
        let resolve = fixture.resolver();

        // when the load settles
        retire_duplicate_account_dirs(RetireDuplicateAccountDirsOptions {
            agent_dir: &fixture.agent_dir,
            read_accounts: Box::new(move || {
                let mut accounts = vec![healthy_slot(SIGNED_IN)];
                if marker.exists() {
                    accounts.push(AccountSlot {
                        name: "third".into(),
                        source: AccountSource::Login,
                        store: Some(AccountStore::ClaudeCli),
                        dir_id: Some(OLDEST.into()),
                        signed_in_at: Some(serde_json::Number::from(5)),
                        ..Default::default()
                    });
                }
                Box::pin(async move { accounts })
            }),
            resolve_executable: &resolve,
            parent_env: &fixture.environment,
            signal: None,
            report: &|message| report.lock().expect("reports").push(message),
        })
        .await;

        // then only the dir nothing referenced at its removal was signed out and removed
        assert_eq!(
            fixture.signed_out_dirs(),
            [fixture.account_dir(OLDER).to_string_lossy().into_owned()]
        );
        assert!(!fixture.account_dir(OLDER).exists());
        assert!(fixture.account_dir(OLDEST).exists());
        assert!(reports.lock().expect("reports").is_empty());
    }

    #[tokio::test]
    async fn never_touches_a_dir_without_a_readable_record_or_whose_record_names_an_account_that_has_no_slot()
     {
        // given an unreadable record and a record for an account that was removed
        let fixture = Fixture::new(None);
        write_duplicate(&fixture.agent_dir, OLDER, Some("not json"));
        write_duplicate(
            &fixture.agent_dir,
            OLDEST,
            Some(r#"{"name":"removed-account","signedInAt":0}"#),
        );
        std::fs::create_dir_all(fixture.account_dir(SIGNED_IN)).expect("signed-in dir");
        let store = InMemoryCredentialStore::new();
        seed_accounts(&store, vec![healthy_slot(SIGNED_IN)]).await;
        let reports = collect_reports();
        let report = reports.clone();
        let resolve: ExecutableResolver =
            Arc::new(|| panic!("no duplicate should resolve the executable"));

        // when the load settles
        retire_duplicates_in_store(
            &store,
            &fixture.agent_dir,
            &fixture.environment,
            &resolve,
            None,
            &|message| report.lock().expect("reports").push(message),
        )
        .await;

        // then neither dir is signed out or removed
        assert!(fixture.signed_out_dirs().is_empty());
        assert!(fixture.account_dir(OLDER).exists());
        assert!(fixture.account_dir(OLDEST).exists());
        assert!(reports.lock().expect("reports").is_empty());
    }

    #[tokio::test]
    async fn concurrent_retire_calls_for_the_same_agent_dir_sign_out_each_duplicate_once() {
        let fixture = Fixture::new(None);
        write_duplicate(
            &fixture.agent_dir,
            OLDER,
            Some(r#"{"name":"default","signedInAt":0}"#),
        );
        std::fs::create_dir_all(fixture.account_dir(SIGNED_IN)).expect("signed-in dir");
        let store = InMemoryCredentialStore::new();
        seed_accounts(&store, vec![healthy_slot(SIGNED_IN)]).await;
        let reports = collect_reports();
        let report_a = reports.clone();
        let report_b = reports.clone();
        let on_report_a = |message| report_a.lock().expect("reports").push(message);
        let on_report_b = |message| report_b.lock().expect("reports").push(message);
        let resolve = fixture.resolver();

        tokio::join!(
            retire_duplicates_in_store(
                &store,
                &fixture.agent_dir,
                &fixture.environment,
                &resolve,
                None,
                &on_report_a,
            ),
            retire_duplicates_in_store(
                &store,
                &fixture.agent_dir,
                &fixture.environment,
                &resolve,
                None,
                &on_report_b,
            ),
        );

        assert_eq!(
            fixture.signed_out_dirs(),
            [fixture.account_dir(OLDER).to_string_lossy().into_owned()]
        );
        assert!(!fixture.account_dir(OLDER).exists());
        assert!(reports.lock().expect("reports").is_empty());
    }

    #[tokio::test]
    async fn aborted_signal_skips_duplicate_retirement_without_diagnostics() {
        let fixture = Fixture::new(None);
        write_duplicate(
            &fixture.agent_dir,
            OLDER,
            Some(r#"{"name":"default","signedInAt":0}"#),
        );
        std::fs::create_dir_all(fixture.account_dir(SIGNED_IN)).expect("signed-in dir");
        let store = InMemoryCredentialStore::new();
        seed_accounts(&store, vec![healthy_slot(SIGNED_IN)]).await;
        let reports = collect_reports();
        let report = reports.clone();
        let resolve = fixture.resolver();
        let controller = maho_ai::utils::abort::AbortController::new();
        controller.abort(None);
        let signal = controller.signal();

        retire_duplicates_in_store(
            &store,
            &fixture.agent_dir,
            &fixture.environment,
            &resolve,
            Some(&signal),
            &|message| report.lock().expect("reports").push(message),
        )
        .await;

        assert!(fixture.signed_out_dirs().is_empty());
        assert!(fixture.account_dir(OLDER).exists());
        assert!(reports.lock().expect("reports").is_empty());
    }
}
