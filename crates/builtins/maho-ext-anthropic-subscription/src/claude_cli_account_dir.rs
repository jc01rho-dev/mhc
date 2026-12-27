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
use maho_support::{create_dir_link, remove_dir_link};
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

/// Creates the link `path` to `target`: `(target, path)`.
pub(crate) type MakeLink = fn(&Path, &Path) -> std::io::Result<()>;

/// Windows creates symlinks only with Developer Mode or administrator rights.
pub(crate) fn is_missing_symlink_right(error: &std::io::Error) -> bool {
    const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;
    error.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD)
}

/// Links a directory with `symlink`, or with a junction when this user may not create symlinks.
/// A junction that does not reach `target` is removed again and reported.
pub(crate) fn link_dir(target: &Path, path: &Path, symlink: MakeLink) -> std::io::Result<()> {
    match symlink(target, path) {
        Err(error) if is_missing_symlink_right(&error) => {
            create_dir_link(target, path)?;
            // Windows accepts a junction to a mapped network drive but cannot follow it.
            if let Err(error) = std::fs::metadata(path) {
                remove_dir_link(path)?;
                return Err(error);
            }
            Ok(())
        }
        result => result,
    }
}

fn link_entry(
    entry: &str,
    target: &Path,
    path: &Path,
    symlink_dir: MakeLink,
) -> std::io::Result<()> {
    if !SHARED_FILES.contains(&entry) {
        std::fs::create_dir_all(target)?;
        return link_dir(target, path, symlink_dir);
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
pub(crate) fn symlink_dir(target: &Path, path: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, path)
}
#[cfg(unix)]
pub(crate) fn symlink_file(target: &Path, path: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, path)
}
#[cfg(windows)]
pub(crate) fn symlink_dir(target: &Path, path: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_dir(target, path)
}
#[cfg(windows)]
pub(crate) fn symlink_file(target: &Path, path: &Path) -> std::io::Result<()> {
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
    pub signed_in_at: serde_json::Number,
    pub display_name: Option<String>,
}

fn link_path(agent_dir: &Path, dir_id: &str) -> anyhow::Result<PathBuf> {
    Ok(account_dir_for(agent_dir, dir_id)?.join(ACCOUNT_LINK_FILE))
}

/// Writes `content` to a new private file beside `path` and renames it over `path`: a reader (another session, a
/// concurrent backfill) sees the old record or the new one and never a truncated file, and the record always carries
/// the new file's owner-only mode, whatever the old file's mode or kind was. A failed write leaves the old record in
/// place and the temporary file is removed.
fn replace_file_atomically(path: &Path, content: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "account record has no parent directory",
        )
    })?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(content)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

pub async fn write_account_link(agent_dir: &Path, link: &AccountDirLink) -> anyhow::Result<()> {
    let mut record = serde_json::Map::new();
    record.insert("name".into(), serde_json::Value::String(link.name.clone()));
    record.insert(
        "signedInAt".into(),
        serde_json::Value::Number(link.signed_in_at.clone()),
    );
    if let Some(display_name) = &link.display_name {
        record.insert(
            "displayName".into(),
            serde_json::Value::String(display_name.clone()),
        );
    }
    let path = link_path(agent_dir, &link.dir_id)?;
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let content = serde_json::to_string(&serde_json::Value::Object(record))? + "\n";
        replace_file_atomically(&path, content.as_bytes())?;
        Ok(())
    })
    .await
    .map_err(|error| anyhow::anyhow!(error.to_string()))?
}

fn parse_link(dir_id: &str, text: &str) -> Option<AccountDirLink> {
    let parsed: serde_json::Value = serde_json::from_str(text).ok()?;
    let object = parsed.as_object()?;
    let name = object.get("name")?.as_str()?.to_owned();
    if name.trim().is_empty() {
        return None;
    }
    let serde_json::Value::Number(signed_in_at) = object.get("signedInAt")? else {
        return None;
    };
    if !signed_in_at
        .as_f64()
        .is_some_and(|at| at.is_finite() && at >= 0.0)
    {
        return None;
    }
    let display_name = object
        .get("displayName")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    Some(AccountDirLink {
        dir_id: dir_id.to_owned(),
        name,
        signed_in_at: signed_in_at.clone(),
        display_name,
    })
}

async fn read_link(agent_dir: &Path, dir_id: &str) -> Option<AccountDirLink> {
    let path = link_path(agent_dir, dir_id).ok()?;
    if !tokio::fs::symlink_metadata(&path)
        .await
        .is_ok_and(|metadata| metadata.file_type().is_file())
    {
        return None;
    }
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
                    .clone()
                    .unwrap_or_else(|| serde_json::Number::from(0)),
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

pub async fn read_account_links(agent_dir: &Path) -> Vec<AccountDirLink> {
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
        if is_valid_account_dir_id(&name) && entry.file_type().await.is_ok_and(|kind| kind.is_dir())
        {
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

fn signed_in_at_ms(link: &AccountDirLink) -> f64 {
    link.signed_in_at.as_f64().unwrap_or(0.0)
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
                let (at, held_at) = (signed_in_at_ms(link), signed_in_at_ms(held));
                at > held_at || (at == held_at && link.dir_id < held.dir_id)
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
        signed_in_at: Some(link.signed_in_at.clone()),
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

/// The accounts after the re-link and whether it changed any: the one core both entry points below share.
async fn relink_stored_slots(
    agent_dir: &Path,
    accounts: Vec<AccountSlot>,
) -> (Vec<AccountSlot>, bool) {
    let signed_out = accounts.iter().any(|slot| {
        slot.is_claude_cli()
            && slot.sign_in_required == Some(SignInRequiredReason::LegacySignInRetired)
    });
    if !signed_out {
        return (accounts, false);
    }
    let links = read_account_links(agent_dir).await;
    relink_account_dirs(accounts, &links)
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
    relink_stored_slots(agent_dir, accounts).await.0
}

/// Credential-level relink (senpi#5594): when a stale legacy writer dropped CLI account refs,
/// re-link from per-dir records and return the repaired credential only when it actually changed.
pub async fn relink_credential_after_stale_write(
    agent_dir: &Path,
    credential: &maho_ai::auth::types::OAuthCredential,
) -> anyhow::Result<Option<maho_ai::auth::types::OAuthCredential>> {
    let accounts = crate::accounts::stored_slots(credential)?;
    let (accounts, changed) = relink_stored_slots(agent_dir, accounts).await;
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
    ensure_account_dir_with(agent_dir, dir_id, shared_root, symlink_dir)
}

fn ensure_account_dir_with(
    agent_dir: &Path,
    dir_id: &str,
    shared_root: &Path,
    symlink_dir: MakeLink,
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
                // On Windows `remove_file` only unlinks file symlinks; directory symlinks and
                // junctions need `remove_dir_link`, whose error is the one that surfaces.
                std::fs::remove_file(&path).or_else(|_| remove_dir_link(&path))?;
            }
            Ok(_) => continue,
            Err(_) => {}
        }
        link_entry(entry, &target, &path, symlink_dir).map_err(|error| {
            anyhow::anyhow!(
                "Could not link {} to {}: {error}",
                path.display(),
                target.display()
            )
        })?;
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

#[cfg_attr(not(unix), allow(unused_variables))]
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
    // Unlike manually walking shared paths, remove_dir_all never follows symlinks or junctions.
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

#[cfg(test)]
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

    /// A Windows user without Developer Mode or administrator rights.
    fn refuse_symlink(_target: &Path, _path: &Path) -> std::io::Result<()> {
        Err(std::io::Error::from_raw_os_error(1314))
    }

    #[tokio::test]
    async fn without_the_symlink_right_shared_dirs_are_linked_and_survive_repair_and_removal() {
        let temp = tempfile::tempdir().expect("temp");
        let agent = temp.path().join("agent");
        let old_shared = temp.path().join("old-claude");
        let shared = temp.path().join("claude");
        assert!(
            account_dir_for(&agent, DIR_ID)
                .unwrap()
                .starts_with(temp.path())
        );
        for root in [&old_shared, &shared] {
            let dir = ensure_account_dir_with(&agent, DIR_ID, root, refuse_symlink)
                .expect("account without the symlink right");
            for entry in CLAUDE_CLI_SHARED_LINKS {
                if SHARED_FILES.contains(&entry) {
                    continue;
                }
                let link = dir.join(entry);
                assert!(maho_support::is_symlink(&link), "{entry}");
                assert_eq!(
                    std::fs::canonicalize(&link).expect("linked dir"),
                    std::fs::canonicalize(root.join(entry)).expect("shared dir")
                );
            }
            std::fs::write(dir.join("projects").join("keep"), "transcript").expect("write");
        }
        // Links that already point at the shared root are kept, so none is created again.
        ensure_account_dir_with(&agent, DIR_ID, &shared, |_, path| {
            panic!("linked again: {}", path.display())
        })
        .expect("second call");
        assert_eq!(
            remove_account_dir(RemoveAccountDirOptions {
                agent_dir: &agent,
                dir_id: DIR_ID,
                executable: None,
                parent_env: &BTreeMap::new(),
                signal: None,
            })
            .await
            .expect("remove"),
            RemoveAccountDirOutcome::RemovedWithoutSignOut
        );
        assert!(!account_dir_for(&agent, DIR_ID).unwrap().exists());
        for root in [&old_shared, &shared] {
            assert_eq!(
                std::fs::read_to_string(root.join("projects").join("keep")).expect("shared file"),
                "transcript"
            );
        }
    }

    #[test]
    fn a_fallback_link_that_does_not_reach_its_target_is_removed_and_reported() {
        let temp = tempfile::tempdir().expect("temp");
        let link = temp.path().join("link");
        // A missing folder stands in for a network drive that a junction cannot follow.
        let error = link_dir(&temp.path().join("unreachable"), &link, refuse_symlink)
            .expect_err("the link is unusable");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert!(!maho_support::is_symlink(&link));
    }

    #[test]
    fn a_real_folder_that_blocks_a_link_is_kept_and_named_in_the_error() {
        // The folder appears after the check for an existing entry.
        fn folder_then_refusal(_target: &Path, path: &Path) -> std::io::Result<()> {
            std::fs::create_dir(path)?;
            std::fs::write(path.join("own"), "account data")?;
            Err(std::io::Error::from_raw_os_error(1314))
        }
        let temp = tempfile::tempdir().expect("temp");
        let agent = temp.path().join("agent");
        let blocked = account_dir_for(&agent, DIR_ID).unwrap().join("projects");
        assert!(blocked.starts_with(temp.path()));
        let error = ensure_account_dir_with(
            &agent,
            DIR_ID,
            &temp.path().join("claude"),
            folder_then_refusal,
        )
        .expect_err("the folder is in the way");
        assert!(
            error.to_string().contains(&*blocked.to_string_lossy()),
            "{error}"
        );
        assert!(!maho_support::is_symlink(&blocked));
        assert_eq!(
            std::fs::read_to_string(blocked.join("own")).expect("kept"),
            "account data"
        );
    }

    #[cfg(unix)]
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

    const MAIN_DIR: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const WORK_DIR: &str = "0123456789abcdef0123456789abcdef";
    const SECOND_DIR: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn marked(name: &str, dir_id: &str) -> AccountSlot {
        cli_slot(
            name,
            dir_id,
            Some(SignInRequiredReason::LegacySignInRetired),
        )
    }

    fn dir_link(dir_id: &str, name: &str, signed_in_at: u64) -> AccountDirLink {
        AccountDirLink {
            dir_id: dir_id.into(),
            name: name.into(),
            signed_in_at: serde_json::Number::from(signed_in_at),
            display_name: None,
        }
    }

    async fn record_dir(agent: &Path, link: &AccountDirLink) {
        write_dir(agent, &link.dir_id);
        write_account_link(agent, link).await.unwrap();
    }

    async fn relinked(agent: &Path, accounts: Vec<AccountSlot>) -> Option<Vec<AccountSlot>> {
        let credential =
            empty_credential().with_extra("accounts", serde_json::to_value(accounts).unwrap());
        relink_credential_after_stale_write(agent, &credential)
            .await
            .unwrap()
            .map(|repaired| stored_slots(&repaired).unwrap())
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
                signed_in_at: serde_json::Number::from(5),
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
                signed_in_at: serde_json::Number::from(5),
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

    #[tokio::test]
    async fn a_lost_second_account_is_appended_from_its_dir_record() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path();
        record_dir(agent, &dir_link(SECOND_DIR, "second", 7)).await;
        let slots = relinked(agent, vec![marked("main", MAIN_DIR)])
            .await
            .expect("must append");
        assert_eq!(slots.len(), 2);
        assert_eq!(slots[0].dir_id.as_deref(), Some(MAIN_DIR));
        assert_eq!(
            slots[0].sign_in_required,
            Some(SignInRequiredReason::LegacySignInRetired)
        );
        assert_eq!(slots[1].name, "second");
        assert_eq!(slots[1].dir_id.as_deref(), Some(SECOND_DIR));
        assert!(slots[1].is_claude_cli());
        assert!(slots[1].sign_in_required.is_none());
    }

    #[tokio::test]
    async fn a_signed_out_slot_points_at_its_dir_again_and_keeps_its_model_blocks() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path();
        let mut recorded = dir_link(WORK_DIR, "work", 9);
        recorded.display_name = Some("Work".into());
        record_dir(agent, &recorded).await;
        let mut stale = marked("work", MAIN_DIR);
        stale.display_name = Some("Older label".into());
        stale.model_blocks = Some(
            [(
                "opus".to_owned(),
                crate::model_blocks::ModelBlock {
                    blocked_until: 60_000.0,
                },
            )]
            .into(),
        );
        let slots = relinked(agent, vec![stale]).await.expect("must relink");
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].dir_id.as_deref(), Some(WORK_DIR));
        assert_eq!(slots[0].display_name.as_deref(), Some("Work"));
        assert!(slots[0].sign_in_required.is_none());
        assert_eq!(
            slots[0]
                .model_blocks
                .as_ref()
                .and_then(|blocks| blocks.get("opus"))
                .map(|block| block.blocked_until),
            Some(60_000.0)
        );
    }

    #[tokio::test]
    async fn a_healthy_slot_of_the_same_name_keeps_its_own_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path();
        record_dir(agent, &dir_link(SECOND_DIR, "work", 99)).await;
        let healthy = cli_slot("work", MAIN_DIR, None);
        assert!(
            relinked(agent, vec![healthy, marked("old", WORK_DIR)])
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn the_newest_sign_in_wins_among_dirs_recording_one_name() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path();
        let (older, tied_low, tied_high) = ("1".repeat(32), "2".repeat(32), "3".repeat(32));
        record_dir(agent, &dir_link(&older, "work", 5)).await;
        record_dir(agent, &dir_link(&tied_high, "work", 9)).await;
        record_dir(agent, &dir_link(&tied_low, "work", 9)).await;
        let slots = relinked(agent, vec![marked("work", MAIN_DIR)])
            .await
            .expect("must relink");
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].dir_id.as_deref(), Some(tied_low.as_str()));
    }

    #[tokio::test]
    async fn signed_in_at_stays_an_integer_in_the_record_and_the_relinked_slot() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path();
        let at = serde_json::Number::from(1_764_000_000_000_u64);
        let mut recorded = dir_link(WORK_DIR, "work", 0);
        recorded.signed_in_at = at.clone();
        record_dir(agent, &recorded).await;
        let text = std::fs::read_to_string(link_path(agent, WORK_DIR).unwrap()).unwrap();
        let stored: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(stored["signedInAt"].as_u64(), Some(1_764_000_000_000));
        assert_eq!(read_link(agent, WORK_DIR).await.unwrap().signed_in_at, at);
        let slots = relinked(agent, vec![marked("work", MAIN_DIR)])
            .await
            .expect("must relink");
        assert_eq!(slots[0].signed_in_at, Some(at));
    }

    #[tokio::test]
    async fn a_rename_rewrites_only_the_record_of_the_matching_claude_cli_slot() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path();
        let mut recorded = dir_link(WORK_DIR, "work", 5);
        recorded.display_name = Some("Old".into());
        record_dir(agent, &recorded).await;
        let renamed = |display_name: Option<&str>| AccountSlot {
            display_name: display_name.map(str::to_owned),
            ..cli_slot("work", WORK_DIR, None)
        };

        rename_account_link(agent, Some(&renamed(Some("New"))))
            .await
            .unwrap();
        let after = read_link(agent, WORK_DIR).await.unwrap();
        assert_eq!(after.display_name.as_deref(), Some("New"));
        assert_eq!(after.signed_in_at, recorded.signed_in_at);

        rename_account_link(agent, Some(&renamed(None)))
            .await
            .unwrap();
        assert_eq!(read_link(agent, WORK_DIR).await.unwrap().display_name, None);

        let mut other_account = renamed(Some("Other"));
        other_account.name = "other".into();
        let mut token_slot = renamed(Some("Token"));
        token_slot.store = None;
        for slot in [Some(&other_account), Some(&token_slot), None] {
            rename_account_link(agent, slot).await.unwrap();
        }
        assert_eq!(read_link(agent, WORK_DIR).await.unwrap().display_name, None);

        write_dir(agent, SECOND_DIR);
        let unrecorded = AccountSlot {
            display_name: Some("X".into()),
            ..cli_slot("work", SECOND_DIR, None)
        };
        rename_account_link(agent, Some(&unrecorded)).await.unwrap();
        assert!(read_link(agent, SECOND_DIR).await.is_none());
    }

    #[tokio::test]
    async fn relink_after_stale_write_repairs_only_behind_the_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path();
        record_dir(agent, &dir_link(WORK_DIR, "work", 5)).await;
        let healthy = vec![cli_slot("other", MAIN_DIR, None)];
        assert_eq!(
            relink_after_stale_write(agent, healthy.clone()).await,
            healthy
        );
        let repaired = relink_after_stale_write(agent, vec![marked("work", MAIN_DIR)]).await;
        assert_eq!(repaired.len(), 1);
        assert_eq!(repaired[0].dir_id.as_deref(), Some(WORK_DIR));
    }

    #[test]
    fn a_record_without_a_usable_name_or_sign_in_time_is_not_read() {
        let parse = |text: &str| parse_link(WORK_DIR, text);
        assert!(parse(r#"{"name":"work","signedInAt":5}"#).is_some());
        assert!(parse(r#"{"name":"  ","signedInAt":5}"#).is_none());
        assert!(parse(r#"{"name":"work","signedInAt":-1}"#).is_none());
        assert!(parse(r#"{"name":"work","signedInAt":"5"}"#).is_none());
        assert!(parse(r#"{"name":"work"}"#).is_none());
        assert!(parse(r#"{"name":"wo"#).is_none());
        assert!(parse("").is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlinked_record_or_account_dir_is_not_read() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path();
        let record_elsewhere = tmp.path().join("elsewhere.json");
        std::fs::write(&record_elsewhere, r#"{"name":"work","signedInAt":5}"#).unwrap();
        write_dir(agent, WORK_DIR);
        std::os::unix::fs::symlink(&record_elsewhere, link_path(agent, WORK_DIR).unwrap()).unwrap();
        let target = tmp.path().join("target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(
            target.join(ACCOUNT_LINK_FILE),
            r#"{"name":"second","signedInAt":5}"#,
        )
        .unwrap();
        std::os::unix::fs::symlink(&target, account_dir_for(agent, SECOND_DIR).unwrap()).unwrap();
        assert!(read_link(agent, WORK_DIR).await.is_none());
        assert!(read_account_links(agent).await.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rewriting_a_record_replaces_it_whole_with_owner_only_mode() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path();
        write_dir(agent, WORK_DIR);
        let path = link_path(agent, WORK_DIR).unwrap();
        std::fs::write(&path, "stale").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_account_link(agent, &dir_link(WORK_DIR, "work", 5))
            .await
            .unwrap();
        write_account_link(agent, &dir_link(WORK_DIR, "work", 6))
            .await
            .unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            read_link(agent, WORK_DIR).await.unwrap().signed_in_at,
            serde_json::Number::from(6)
        );
        let entries: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, [std::ffi::OsString::from(ACCOUNT_LINK_FILE)]);
    }
}
