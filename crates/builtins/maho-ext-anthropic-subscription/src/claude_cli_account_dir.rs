//! Port of senpi `anthropic-subscription/claude-cli-account-dir.ts` (v2026.11.19-5).
//!
//! `readClaudeCliAccessToken` is only read by the usage poller, which lives in maho-core and cannot import this
//! crate; its port is in `maho_core::subscription_limits::usage_accounts`.
use crate::{
    accounts::{AccountSlot, AccountStore, SignInRequiredReason},
    claude_cli_auth_status::logout_claude_cli,
    claude_cli_process::ClaudeCliRun,
};
use maho_ai::utils::abort::AbortSignal;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// Entries of a CLI-store account dir that point at the shared Claude root, so every account reads one
/// transcript tree (`projects`) and the user's own settings, memory, agents, commands, skills and output
/// styles. The credential store and everything else stay per account.
pub const CLAUDE_CLI_SHARED_LINKS: [&str; 7] = [
    "projects",
    "settings.json",
    "CLAUDE.md",
    "agents",
    "commands",
    "skills",
    "output-styles",
];

const SHARED_FILES: [&str; 2] = ["settings.json", "CLAUDE.md"];

pub fn new_account_dir_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

pub fn is_valid_account_dir_id(dir_id: &str) -> bool {
    dir_id.len() == 32
        && dir_id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// `<agentDir>/anthropic-subscription-claude/<dirId>` (the parent is overridable, see
/// `maho_core::config::claude_cli_account_root`); a stored id of any other shape is refused.
pub fn account_dir_for(agent_dir: &Path, dir_id: &str) -> anyhow::Result<PathBuf> {
    if !is_valid_account_dir_id(dir_id) {
        anyhow::bail!("Invalid Claude account dir id");
    }
    // SAFETY-DIVERGENCE SD-20: all lifecycle operations use the same overridable account root.
    Ok(maho_core::config::claude_cli_account_root(agent_dir).join(dir_id))
}

/// The root the accounts share: an inherited `CLAUDE_CONFIG_DIR`, else `~/.claude`.
pub fn claude_cli_shared_root(env: &BTreeMap<String, String>) -> PathBuf {
    match env.get("CLAUDE_CONFIG_DIR").filter(|dir| !dir.is_empty()) {
        Some(inherited) => std::path::absolute(inherited).unwrap_or_else(|_| inherited.into()),
        None => maho_core::config::home_dir_path().join(".claude"),
    }
}

fn link_entry(entry: &str, target: &Path, path: &Path) -> std::io::Result<()> {
    if !SHARED_FILES.contains(&entry) {
        std::fs::create_dir_all(target)?;
        return symlink_dir(target, path);
    }
    if std::fs::symlink_metadata(target).is_err() {
        return Ok(());
    }
    match symlink_file(target, path) {
        Ok(()) => Ok(()),
        // Windows refuses file symlinks without Developer Mode; the account then keeps its own copy.
        Err(_) if cfg!(windows) => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn symlink_dir(target: &Path, path: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, path)
}
#[cfg(unix)]
fn symlink_file(target: &Path, path: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, path)
}
#[cfg(windows)]
fn symlink_dir(target: &Path, path: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_dir(target, path)
}
#[cfg(windows)]
fn symlink_file(target: &Path, path: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_file(target, path)
}

#[cfg(unix)]
fn restrict_to_owner(account_dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    // Only a dir whose mode differs is touched: an account dir already at 0700 is left exactly as it is.
    if std::fs::metadata(account_dir)?.permissions().mode() & 0o777 != 0o700 {
        std::fs::set_permissions(account_dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}
#[cfg(not(unix))]
fn restrict_to_owner(_account_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

pub(crate) fn create_private_account_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    if !std::fs::symlink_metadata(path)?.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotADirectory,
            "Claude account path is not a directory",
        ));
    }
    restrict_to_owner(path)
}

/// The record a signed-in account dir keeps of the account that owns it (senpi#5594): the slot name and when it
/// signed in, never a token. auth.json alone cannot be trusted to keep that link: an engine from before senpi#4436
/// that is still running writes its own copy of the entry back over the Claude CLI slots, and the dirs that hold the
/// working logins are then referenced by nothing. The record lives inside the dir, so removing the dir (sign-out, a
/// cancelled login, a re-login retiring its old dir) removes the record with it.
const ACCOUNT_LINK_FILE: &str = ".senpi-account.json";

#[derive(Clone, Debug, PartialEq)]
pub struct AccountDirLink {
    pub dir_id: String,
    pub name: String,
    pub signed_in_at: f64,
    pub display_name: Option<String>,
}

fn link_path(agent_dir: &Path, dir_id: &str) -> anyhow::Result<PathBuf> {
    Ok(account_dir_for(agent_dir, dir_id)?.join(ACCOUNT_LINK_FILE))
}

pub async fn write_account_link(agent_dir: &Path, link: &AccountDirLink) -> anyhow::Result<()> {
    let mut record = serde_json::Map::new();
    record.insert("name".into(), serde_json::Value::String(link.name.clone()));
    record.insert("signedInAt".into(), serde_json::json!(link.signed_in_at));
    if let Some(display_name) = &link.display_name {
        record.insert(
            "displayName".into(),
            serde_json::Value::String(display_name.clone()),
        );
    }
    let path = link_path(agent_dir, &link.dir_id)?;
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let content = serde_json::to_string(&serde_json::Value::Object(record))? + "\n";
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&path)?;
            file.write_all(content.as_bytes())?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&path, content)?;
        }
        Ok(())
    })
    .await
    .map_err(|error| anyhow::anyhow!(error.to_string()))?
}

fn parse_link(dir_id: &str, text: &str) -> Option<AccountDirLink> {
    let parsed: serde_json::Value = serde_json::from_str(text).ok()?;
    let object = parsed.as_object()?;
    let name = object.get("name")?.as_str()?.to_owned();
    let signed_in_at = object.get("signedInAt")?.as_f64()?;
    let display_name = object
        .get("displayName")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    Some(AccountDirLink {
        dir_id: dir_id.to_owned(),
        name,
        signed_in_at,
        display_name,
    })
}

async fn read_link(agent_dir: &Path, dir_id: &str) -> Option<AccountDirLink> {
    let path = link_path(agent_dir, dir_id).ok()?;
    let text = tokio::fs::read_to_string(path).await.ok()?;
    parse_link(dir_id, &text)
}

/// A rename or clear-name of a signed-in Claude CLI account rewrites its dir's record with the new display name. The
/// caller runs it inside the auth.json lock of the rename, so the record and the slot change together and a later
/// re-link restores the name the user chose, not the one a stale writer still holds. A slot without a recorded dir
/// (signed out, never signed in on this engine) has nothing to rewrite.
pub async fn rename_account_link(
    agent_dir: &Path,
    slot: Option<&AccountSlot>,
) -> anyhow::Result<()> {
    let Some(slot) = slot else {
        return Ok(());
    };
    if !slot.is_claude_cli() {
        return Ok(());
    }
    let Some(dir_id) = slot.dir_id.as_deref() else {
        return Ok(());
    };
    if !is_valid_account_dir_id(dir_id) {
        return Ok(());
    }
    let Some(link) = read_link(agent_dir, dir_id).await else {
        return Ok(());
    };
    if link.name != slot.name {
        return Ok(());
    }
    write_account_link(
        agent_dir,
        &AccountDirLink {
            display_name: slot.display_name.clone(),
            ..link
        },
    )
    .await
}

/// Gives every signed-in Claude CLI account whose dir has no record one, at load (senpi#5594): accounts signed in
/// before records existed are otherwise left without the link that lets a stale writer's drop be undone. Only a
/// healthy slot whose dir is a real dir is recorded; a signed-out slot owns no login yet. Returns the accounts whose
/// record could not be written, so the caller can report them.
pub async fn backfill_account_links(agent_dir: &Path, accounts: &[AccountSlot]) -> Vec<String> {
    let mut unrecorded = Vec::new();
    for slot in accounts {
        if !slot.is_claude_cli() || slot.sign_in_required.is_some() {
            continue;
        }
        let Some(dir_id) = slot.dir_id.as_deref() else {
            continue;
        };
        if !is_valid_account_dir_id(dir_id) {
            continue;
        }
        let dir = match account_dir_for(agent_dir, dir_id) {
            Ok(dir) => dir,
            Err(_) => continue,
        };
        if !tokio::fs::symlink_metadata(&dir)
            .await
            .is_ok_and(|metadata| metadata.file_type().is_dir())
        {
            continue;
        }
        if read_link(agent_dir, dir_id).await.is_some() {
            continue;
        }
        let result = write_account_link(
            agent_dir,
            &AccountDirLink {
                dir_id: dir_id.to_owned(),
                name: slot.name.clone(),
                signed_in_at: slot
                    .signed_in_at
                    .as_ref()
                    .and_then(|n| n.as_f64())
                    .unwrap_or(0.0),
                display_name: slot.display_name.clone(),
            },
        )
        .await;
        if result.is_err() {
            unrecorded.push(slot.name.clone());
        }
    }
    unrecorded
}

async fn read_account_links(agent_dir: &Path) -> Vec<AccountDirLink> {
    let root = maho_core::config::claude_cli_account_root(agent_dir);
    let mut dir = match tokio::fs::read_dir(root).await {
        Ok(dir) => dir,
        Err(_) => return Vec::new(),
    };
    let mut dir_ids = Vec::new();
    while let Ok(Some(entry)) = dir.next_entry().await {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if is_valid_account_dir_id(&name) {
            dir_ids.push(name);
        }
    }
    dir_ids.sort();
    let mut links = Vec::new();
    for dir_id in dir_ids {
        if let Some(link) = read_link(agent_dir, &dir_id).await {
            links.push(link);
        }
    }
    links
}

fn newest_unreferenced(
    links: &[AccountDirLink],
    accounts: &[AccountSlot],
) -> std::collections::BTreeMap<String, AccountDirLink> {
    let referenced: std::collections::BTreeSet<String> = accounts
        .iter()
        .filter(|slot| slot.is_claude_cli())
        .filter_map(|slot| slot.dir_id.clone())
        .collect();
    let mut by_name: std::collections::BTreeMap<String, AccountDirLink> =
        std::collections::BTreeMap::new();
    for link in links {
        if referenced.contains(&link.dir_id) {
            continue;
        }
        let replace = match by_name.get(&link.name) {
            None => true,
            Some(held) => {
                link.signed_in_at > held.signed_in_at
                    || (link.signed_in_at == held.signed_in_at && link.dir_id < held.dir_id)
            }
        };
        if replace {
            by_name.insert(link.name.clone(), link.clone());
        }
    }
    by_name
}

fn relinked_slot(slot: Option<&AccountSlot>, link: &AccountDirLink) -> AccountSlot {
    AccountSlot {
        name: link.name.clone(),
        display_name: link.display_name.clone(),
        source: crate::accounts::AccountSource::Login,
        store: Some(AccountStore::ClaudeCli),
        dir_id: Some(link.dir_id.clone()),
        signed_in_at: Some(
            serde_json::Number::from_f64(link.signed_in_at)
                .unwrap_or_else(|| serde_json::Number::from(0)),
        ),
        model_blocks: slot.and_then(|s| s.model_blocks.clone()),
        ..Default::default()
    }
}

/// The accounts after an old-format writer replaced the entry (senpi#5594): each signed-in account dir that no slot
/// references takes back its account. A slot of that name that must sign in again points at the dir again and keeps
/// its model blocks; a missing account is appended. The display name comes from the record, which every rename
/// rewrites, so a stale writer's older label never wins. A healthy slot of that name already signed in
/// elsewhere keeps its dir. Of several dirs recording one name, the newest sign-in wins. Returns `accounts` itself
/// (unchanged Vec identity not possible; caller compares by content) when nothing was re-linked.
fn relink_account_dirs(
    mut accounts: Vec<AccountSlot>,
    links: &[AccountDirLink],
) -> (Vec<AccountSlot>, bool) {
    let mut pending = newest_unreferenced(links, &accounts);
    let mut changed = false;
    for slot in &mut accounts {
        let Some(link) = pending.get(&slot.name).cloned() else {
            continue;
        };
        pending.remove(&slot.name);
        if slot.is_claude_cli() && slot.sign_in_required.is_none() {
            continue;
        }
        changed = true;
        *slot = relinked_slot(Some(slot), &link);
    }
    if !changed && pending.is_empty() {
        return (accounts, false);
    }
    for link in pending.values() {
        accounts.push(relinked_slot(None, link));
    }
    (accounts, true)
}

/// Undoes a stale writer's drop (senpi#5594). Only an engine from before senpi#4436 writes a token slot, and the load
/// seam signs every such slot out as `legacy_sign_in_retired`; while one is left, the dirs that write left unreferenced
/// take their accounts back. The marker is in auth.json, so the re-link still runs when the load that signed the slots
/// out could not read the account dirs (the synchronous first load) or the process stopped before it did. Without that
/// marker nothing is read and nothing is re-linked, so an account removed on purpose is never resurrected.
pub async fn relink_after_stale_write(
    agent_dir: &Path,
    accounts: Vec<AccountSlot>,
) -> Vec<AccountSlot> {
    let signed_out = accounts.iter().any(|slot| {
        slot.is_claude_cli()
            && slot.sign_in_required == Some(SignInRequiredReason::LegacySignInRetired)
    });
    if !signed_out {
        return accounts;
    }
    let links = read_account_links(agent_dir).await;
    let (accounts, _changed) = relink_account_dirs(accounts, &links);
    accounts
}

/// Credential-level relink (senpi#5594): when a stale legacy writer dropped CLI account refs,
/// re-link from per-dir records and return the repaired credential only when it actually changed.
pub async fn relink_credential_after_stale_write(
    agent_dir: &Path,
    credential: &maho_ai::auth::types::OAuthCredential,
) -> anyhow::Result<Option<maho_ai::auth::types::OAuthCredential>> {
    let accounts = crate::accounts::stored_slots(credential)?;
    let signed_out = accounts.iter().any(|slot| {
        slot.is_claude_cli()
            && slot.sign_in_required == Some(SignInRequiredReason::LegacySignInRetired)
    });
    if !signed_out {
        return Ok(None);
    }
    let links = read_account_links(agent_dir).await;
    let (accounts, changed) = relink_account_dirs(accounts, &links);
    if !changed {
        return Ok(None);
    }
    let mut repaired = credential.clone();
    repaired
        .extra
        .insert("accounts".to_owned(), serde_json::to_value(&accounts)?);
    Ok(Some(repaired))
}

/// `path` with its parent's links resolved, so `~/.claude/projects` and the same entry reached through a linked home
/// compare equal even while the entry itself is missing (a dangling `CLAUDE.md` link).
fn resolved_location(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    match (absolute.parent(), absolute.file_name()) {
        (Some(parent), Some(name)) => std::fs::canonicalize(parent)
            .map(|parent| parent.join(name))
            .unwrap_or(absolute.clone()),
        _ => absolute,
    }
}

/// Creates the account dir (0700) and creates or repairs its links to the shared root. A link pointing
/// elsewhere is replaced; a real file or dir in a link's place is account data and is left alone.
pub fn ensure_account_dir(
    agent_dir: &Path,
    dir_id: &str,
    shared_root: &Path,
) -> anyhow::Result<PathBuf> {
    let account_dir = account_dir_for(agent_dir, dir_id)?;
    create_private_account_dir(&account_dir)?;
    for entry in CLAUDE_CLI_SHARED_LINKS {
        let path = account_dir.join(entry);
        let target = shared_root.join(entry);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                let linked = std::fs::read_link(&path)?;
                if resolved_location(&account_dir.join(&linked)) == resolved_location(&target) {
                    continue;
                }
                std::fs::remove_file(&path)?;
            }
            Ok(_) => continue,
            Err(_) => {}
        }
        link_entry(entry, &target, &path)?;
    }
    Ok(account_dir)
}

pub struct RemoveAccountDirOptions<'a> {
    pub agent_dir: &'a Path,
    pub dir_id: &'a str,
    pub executable: Option<&'a Path>,
    pub parent_env: &'a BTreeMap<String, String>,
    pub signal: Option<&'a AbortSignal>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoveAccountDirOutcome {
    Removed,
    RemovedWithoutSignOut,
    NotAnAccountDir,
}

/// Sign out against the exact (possibly SD-20-overridden) path, then remove only that directory.
/// A missing directory still needs a sign-out: the credential store is keyed by the path.
pub async fn remove_account_dir(
    options: RemoveAccountDirOptions<'_>,
) -> anyhow::Result<RemoveAccountDirOutcome> {
    let account_dir = account_dir_for(options.agent_dir, options.dir_id)?;
    if let Some(signal) = options.signal {
        signal.throw_if_aborted()?;
    }
    let before = match std::fs::symlink_metadata(&account_dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            create_private_account_dir(&account_dir)?;
            std::fs::symlink_metadata(&account_dir)?
        }
        metadata => metadata?,
    };
    if !before.is_dir() {
        return Ok(RemoveAccountDirOutcome::NotAnAccountDir);
    }
    let signed_out = match options.executable {
        Some(executable) => {
            logout_claude_cli(
                &ClaudeCliRun {
                    executable,
                    config_dir: account_dir.clone(),
                    parent_env: options.parent_env,
                },
                None,
                options.signal,
            )
            .await
        }
        None => false,
    };
    finish_account_dir_removal(account_dir, before, signed_out, options.signal)
}

fn finish_account_dir_removal(
    account_dir: PathBuf,
    before: std::fs::Metadata,
    signed_out: bool,
    signal: Option<&AbortSignal>,
) -> anyhow::Result<RemoveAccountDirOutcome> {
    if !signed_out && let Some(signal) = signal {
        signal.throw_if_aborted()?;
    }
    match std::fs::symlink_metadata(&account_dir) {
        Ok(after) if !after.is_dir() => return Ok(RemoveAccountDirOutcome::NotAnAccountDir),
        #[cfg(unix)]
        Ok(after) => {
            use std::os::unix::fs::MetadataExt;
            if (before.dev(), before.ino()) != (after.dev(), after.ino()) {
                return Ok(RemoveAccountDirOutcome::NotAnAccountDir);
            }
        }
        #[cfg(not(unix))]
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    // Unlike manually walking shared paths, remove_dir_all never follows symlinks.
    match std::fs::remove_dir_all(account_dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(if signed_out {
        RemoveAccountDirOutcome::Removed
    } else {
        RemoveAccountDirOutcome::RemovedWithoutSignOut
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    const DIR_ID: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn completed_logout_is_committed_despite_a_late_abort() {
        let temp = tempfile::tempdir().expect("temp");
        let completed = temp.path().join("completed");
        std::fs::create_dir(&completed).expect("completed account directory");
        let before = std::fs::symlink_metadata(&completed).expect("metadata");
        let controller = maho_ai::utils::abort::AbortController::new();
        controller.abort(None);
        assert_eq!(
            finish_account_dir_removal(completed.clone(), before, true, Some(&controller.signal()))
                .expect("completed logout is committed"),
            RemoveAccountDirOutcome::Removed
        );
        assert!(!completed.exists());

        let pending = temp.path().join("pending");
        std::fs::create_dir(&pending).expect("pending account directory");
        let before = std::fs::symlink_metadata(&pending).expect("metadata");
        assert!(
            finish_account_dir_removal(pending.clone(), before, false, Some(&controller.signal()))
                .is_err()
        );
        assert!(pending.exists());
    }

    #[test]
    fn dir_ids_are_32_lowercase_hex() {
        assert!(is_valid_account_dir_id(DIR_ID));
        assert!(!is_valid_account_dir_id("0123456789ABCDEF0123456789abcdef"));
        assert!(!is_valid_account_dir_id("../escape"));
        assert!(account_dir_for(Path::new("/agent"), "nope").is_err());
    }

    #[test]
    fn ensure_creates_links_repairs_a_moved_one_and_keeps_account_data() {
        let temp = tempfile::tempdir().expect("temp");
        let agent = temp.path().join("agent");
        let shared = temp.path().join("claude");
        assert!(
            account_dir_for(&agent, DIR_ID)
                .unwrap()
                .starts_with(temp.path())
        );
        std::fs::create_dir_all(&shared).expect("shared");
        std::fs::write(shared.join("settings.json"), "{}").expect("settings");
        let dir = ensure_account_dir(&agent, DIR_ID, &shared).expect("ensure");
        assert_eq!(
            dir,
            agent.join("anthropic-subscription-claude").join(DIR_ID)
        );
        assert_eq!(
            std::fs::read_link(dir.join("projects")).expect("projects link"),
            shared.join("projects")
        );
        assert_eq!(
            std::fs::read_link(dir.join("settings.json")).expect("settings link"),
            shared.join("settings.json")
        );
        // CLAUDE.md is absent from the shared root, so no link is made for it.
        assert!(std::fs::symlink_metadata(dir.join("CLAUDE.md")).is_err());
        std::fs::remove_file(dir.join("agents")).expect("unlink");
        std::os::unix::fs::symlink(temp.path(), dir.join("agents")).expect("foreign link");
        std::fs::remove_file(dir.join("skills")).expect("unlink");
        std::fs::create_dir(dir.join("skills")).expect("account data");
        ensure_account_dir(&agent, DIR_ID, &shared).expect("repair");
        assert_eq!(
            std::fs::read_link(dir.join("agents")).expect("agents link"),
            shared.join("agents")
        );
        assert!(dir.join("skills").is_dir());
        // A shared root reached through a linked home is the same root: its links are kept as they are.
        let linked_home = temp.path().join("home");
        std::fs::create_dir(&linked_home).expect("home");
        std::os::unix::fs::symlink(&shared, linked_home.join(".claude")).expect("linked root");
        let before = std::fs::symlink_metadata(dir.join("projects"))
            .expect("projects")
            .modified()
            .expect("mtime");
        ensure_account_dir(&agent, DIR_ID, &linked_home.join(".claude")).expect("same root");
        assert_eq!(
            std::fs::read_link(dir.join("projects")).expect("projects link"),
            shared.join("projects")
        );
        assert_eq!(
            std::fs::symlink_metadata(dir.join("projects"))
                .expect("projects")
                .modified()
                .expect("mtime"),
            before
        );
        assert!(
            !std::fs::symlink_metadata(dir.join("skills"))
                .expect("skills")
                .file_type()
                .is_symlink()
        );
    }
}

#[cfg(test)]
mod relink_tests {
    use super::*;
    use crate::accounts::{AccountSource, AccountStore, empty_credential, stored_slots};

    fn cli_slot(name: &str, dir_id: &str, reason: Option<SignInRequiredReason>) -> AccountSlot {
        AccountSlot {
            name: name.into(),
            source: AccountSource::Login,
            store: Some(AccountStore::ClaudeCli),
            dir_id: Some(dir_id.into()),
            signed_in_at: Some(serde_json::Number::from(10)),
            sign_in_required: reason,
            ..Default::default()
        }
    }

    fn write_dir(agent: &Path, dir_id: &str) {
        let dir = account_dir_for(agent, dir_id).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn stale_legacy_writer_drop_relinks_unreferenced_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path();
        let dir_id = "0123456789abcdef0123456789abcdef";
        write_dir(agent, dir_id);
        write_account_link(
            agent,
            &AccountDirLink {
                dir_id: dir_id.into(),
                name: "work".into(),
                signed_in_at: 5.0,
                display_name: Some("Work".into()),
            },
        )
        .await
        .unwrap();
        // A stale pre-#4436 writer left the slot signed out as legacy_sign_in_retired and dropped the dir ref.
        let stale = cli_slot(
            "work",
            "ffffffffffffffffffffffffffffffff",
            Some(SignInRequiredReason::LegacySignInRetired),
        );
        let cred =
            empty_credential().with_extra("accounts", serde_json::to_value(vec![stale]).unwrap());
        let repaired = relink_credential_after_stale_write(agent, &cred)
            .await
            .unwrap()
            .expect("must relink");
        let slots = stored_slots(&repaired).unwrap();
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].name, "work");
        assert_eq!(slots[0].dir_id.as_deref(), Some(dir_id));
        assert_eq!(slots[0].display_name.as_deref(), Some("Work"));
        assert!(slots[0].sign_in_required.is_none());
    }

    #[tokio::test]
    async fn no_legacy_marker_means_no_relink() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path();
        let dir_id = "0123456789abcdef0123456789abcdef";
        write_dir(agent, dir_id);
        write_account_link(
            agent,
            &AccountDirLink {
                dir_id: dir_id.into(),
                name: "work".into(),
                signed_in_at: 5.0,
                display_name: None,
            },
        )
        .await
        .unwrap();
        // Healthy slot pointing elsewhere, no legacy marker: must not resurrect.
        let healthy = cli_slot("other", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", None);
        let cred =
            empty_credential().with_extra("accounts", serde_json::to_value(vec![healthy]).unwrap());
        let repaired = relink_credential_after_stale_write(agent, &cred)
            .await
            .unwrap();
        assert!(repaired.is_none());
    }

    #[tokio::test]
    async fn backfill_writes_missing_record_for_healthy_slot() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path();
        let dir_id = "0123456789abcdef0123456789abcdef";
        write_dir(agent, dir_id);
        let slot = cli_slot("work", dir_id, None);
        let unrecorded = backfill_account_links(agent, &[slot]).await;
        assert!(unrecorded.is_empty());
        let link = read_link(agent, dir_id).await.expect("link written");
        assert_eq!(link.name, "work");
    }
}
