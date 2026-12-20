use crate::accounts::AccountSlot;
use crate::claude_cli_account_dir::{
    RemoveAccountDirOptions, RemoveAccountDirOutcome, account_dir_for, read_account_links,
    remove_account_dir,
};
use maho_ai::auth::types::CredentialStore;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

async fn read_accounts(store: &dyn CredentialStore) -> Vec<AccountSlot> {
    match store
        .read(crate::provider_id::ANTHROPIC_SUBSCRIPTION_PROVIDER_ID, None)
        .await
    {
        Ok(Some(credential)) => credential
            .as_oauth()
            .and_then(|oauth| crate::accounts::stored_slots(oauth).ok())
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// Account dirs that are left over (senpi#5600): no slot references the dir, and its record names an account that is
/// signed in through a different dir. A re-link picks the newest of several dirs recording one name, and a re-login
/// whose old-dir cleanup failed leaves its old dir behind, so these dirs are referenced by nothing while they may still
/// hold a working Claude login. A dir with no readable record, or whose record names an account with no healthy Claude
/// CLI slot, is never listed: nothing shows it is a duplicate.
async fn duplicate_account_dirs(agent_dir: &Path, accounts: &[AccountSlot]) -> Vec<String> {
    let referenced: HashSet<&str> = accounts
        .iter()
        .filter(|slot| slot.is_claude_cli())
        .filter_map(|slot| slot.dir_id.as_deref())
        .collect();
    let linked_dir: HashMap<&str, &str> = accounts
        .iter()
        .filter(|slot| slot.is_claude_cli() && slot.sign_in_required.is_none())
        .filter_map(|slot| {
            slot.dir_id
                .as_deref()
                .map(|dir_id| (slot.name.as_str(), dir_id))
        })
        .collect();
    let mut duplicates = Vec::new();
    for link in read_account_links(agent_dir).await {
        let owner = linked_dir.get(link.name.as_str()).copied();
        if let Some(owner) = owner
            && owner != link.dir_id
            && !referenced.contains(link.dir_id.as_str())
        {
            duplicates.push(link.dir_id);
        }
    }
    duplicates
}

/// Signs out and removes each duplicate account dir (senpi#5600), outside the auth.json lock: the sign-out runs the
/// `claude` CLI, which must not hold the lock across a subprocess. A dir a live re-login may still roll back to is
/// kept: its marker is checked after the read that listed the dir, and a re-login writes the marker before it publishes
/// the slot that stops referencing the dir, so a listed dir is seen as pending. Each dir is then checked again against
/// a fresh read right before its removal, so a dir a slot references by then (a rolled-back re-login clears its marker
/// only after restoring the slot) is kept. `remove_account_dir` signs out first and only then removes; a sign-out that
/// cannot run still removes the dir and is reported, as an account removal is.
pub async fn retire_duplicate_account_dirs(
    agent_dir: &Path,
    store: &dyn CredentialStore,
    executable: Option<&Path>,
    env: &BTreeMap<String, String>,
    report: &(dyn Fn(String) + Send + Sync),
) {
    let candidates = duplicate_account_dirs(agent_dir, &read_accounts(store).await).await;
    if candidates.is_empty() {
        return;
    }
    for dir_id in candidates {
        if crate::claude_cli_relogin_pending::relogin_pending(agent_dir, &dir_id).await {
            continue;
        }
        if !duplicate_account_dirs(agent_dir, &read_accounts(store).await)
            .await
            .contains(&dir_id)
        {
            continue;
        }
        let account_dir = match account_dir_for(agent_dir, &dir_id) {
            Ok(account_dir) => account_dir,
            Err(error) => {
                report(format!(
                    "A duplicate Claude account dir ({dir_id}) could not be removed: {error}"
                ));
                continue;
            }
        };
        match remove_account_dir(RemoveAccountDirOptions {
            agent_dir,
            dir_id: &dir_id,
            executable,
            parent_env: env,
            signal: None,
        })
        .await
        {
            Ok(RemoveAccountDirOutcome::Removed | RemoveAccountDirOutcome::NotAnAccountDir) => {}
            Ok(RemoveAccountDirOutcome::RemovedWithoutSignOut) => report(format!(
                "Removed a duplicate Claude account dir ({}), but the Claude CLI sign-out could not run; its stored sign-in may remain in the Claude CLI's credential store.",
                account_dir.display()
            )),
            Err(error) => report(format!(
                "A duplicate Claude account dir ({}) could not be removed: {error}",
                account_dir.display()
            )),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::accounts::empty_credential;
    use crate::claude_cli_account_dir::{AccountDirLink, write_account_link};
    use crate::provider_id::ANTHROPIC_SUBSCRIPTION_PROVIDER_ID as PROVIDER_ID;
    use maho_ai::auth::credential_store::InMemoryCredentialStore;
    use maho_ai::auth::types::Credential;
    use std::sync::{Arc, Mutex};

    const OLDER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const NEWER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const UNREFERENCED: &str = "cccccccccccccccccccccccccccccccc";

    fn slot(name: &str, dir_id: &str) -> AccountSlot {
        AccountSlot {
            name: name.into(),
            dir_id: Some(dir_id.into()),
            store: Some(crate::accounts::AccountStore::ClaudeCli),
            signed_in_at: Some(serde_json::Number::from(1)),
            sign_in_required: None,
            ..AccountSlot::default()
        }
    }

    async fn store_with(accounts: Vec<AccountSlot>) -> InMemoryCredentialStore {
        let store = InMemoryCredentialStore::new();
        let credential = empty_credential().with_extra(
            "accounts",
            serde_json::to_value(accounts).expect("accounts"),
        );
        store
            .modify(
                PROVIDER_ID,
                Box::new(move |_| Box::pin(async move { Ok(Some(Credential::OAuth(credential))) })),
                None,
            )
            .await
            .expect("seed");
        store
    }

    fn link(dir_id: &str, name: &str) -> AccountDirLink {
        AccountDirLink {
            dir_id: dir_id.into(),
            name: name.into(),
            signed_in_at: serde_json::Number::from(1),
            display_name: None,
        }
    }

    async fn duplicate_dir(agent: &Path, dir_id: &str, name: &str) {
        let dir = account_dir_for(agent, dir_id).expect("account dir");
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(dir.join("login"), "x").expect("login file");
        write_account_link(agent, &link(dir_id, name))
            .await
            .expect("link");
    }

    async fn retire(agent: &Path, store: &InMemoryCredentialStore) -> Vec<String> {
        let reports = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&reports);
        retire_duplicate_account_dirs(
            agent,
            store,
            None,
            &BTreeMap::new(),
            &move |message: String| {
                captured
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(message);
            },
        )
        .await;
        let done = reports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        done
    }

    #[tokio::test]
    async fn a_referenced_dir_is_never_a_duplicate() {
        let temp = tempfile::tempdir().expect("temp");
        let agent = temp.path();
        duplicate_dir(agent, OLDER, "default").await;
        let store = store_with(vec![slot("default", OLDER)]).await;
        let accounts = read_accounts(&store).await;
        assert!(duplicate_account_dirs(agent, &accounts).await.is_empty());
    }

    #[tokio::test]
    async fn a_duplicate_dir_is_removed_without_a_report() {
        let temp = tempfile::tempdir().expect("temp");
        let agent = temp.path();
        duplicate_dir(agent, OLDER, "default").await;
        duplicate_dir(agent, NEWER, "default").await;
        let store = store_with(vec![slot("default", NEWER)]).await;
        let reports = retire(agent, &store).await;
        assert!(!account_dir_for(agent, OLDER).expect("dir").exists());
        assert!(account_dir_for(agent, NEWER).expect("dir").exists());
        assert!(reports.is_empty(), "{reports:?}");
    }

    #[tokio::test]
    async fn a_live_relogin_marker_keeps_the_duplicate_while_a_dead_pids_does_not() {
        let temp = tempfile::tempdir().expect("temp");
        let agent = temp.path();
        duplicate_dir(agent, OLDER, "default").await;
        duplicate_dir(agent, UNREFERENCED, "default").await;
        crate::claude_cli_relogin_pending::mark_relogin_pending(agent, OLDER)
            .await
            .expect("mark live");
        let mut child = std::process::Command::new("true").spawn().expect("child");
        let ended_pid = child.id();
        child.wait().expect("child ends");
        std::fs::write(
            account_dir_for(agent, UNREFERENCED)
                .expect("dir")
                .join(".senpi-relogin-pending.json"),
            format!("{{\"pid\":{ended_pid}}}"),
        )
        .expect("dead marker");
        let store = store_with(vec![slot("default", NEWER)]).await;
        let _ = retire(agent, &store).await;
        assert!(account_dir_for(agent, OLDER).expect("dir").exists());
        assert!(
            !account_dir_for(agent, UNREFERENCED).expect("dir").exists(),
            "a marker whose process is gone protects nothing"
        );
    }

    #[tokio::test]
    async fn a_cleared_marker_lets_the_rolled_back_dir_be_retired() {
        let temp = tempfile::tempdir().expect("temp");
        let agent = temp.path();
        duplicate_dir(agent, OLDER, "default").await;
        duplicate_dir(agent, NEWER, "default").await;
        crate::claude_cli_relogin_pending::mark_relogin_pending(agent, OLDER)
            .await
            .expect("mark");
        let store = store_with(vec![slot("default", NEWER)]).await;
        let _ = retire(agent, &store).await;
        assert!(account_dir_for(agent, OLDER).expect("dir").exists());
        crate::claude_cli_relogin_pending::clear_relogin_pending(agent, OLDER)
            .await
            .expect("clear");
        let _ = retire(agent, &store).await;
        assert!(!account_dir_for(agent, OLDER).expect("dir").exists());
    }
}
