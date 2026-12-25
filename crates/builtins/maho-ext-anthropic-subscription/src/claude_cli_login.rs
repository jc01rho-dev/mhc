//! Port of senpi `anthropic-subscription/claude-cli-account-dir.ts` login-read parts (v2026.12.6; senpi#8194).
//!
//! The read-only, never-refreshed inspection of the login the claude CLI keeps for an account dir, split into the
//! four outcomes the linked owner renewal branches on. Upstream reads the credential file with an
//! `O_RDONLY|O_NOFOLLOW` open and an inode/device re-check; mhc's twin (`O_NOFOLLOW|O_NONBLOCK`, from senpi#5768)
//! lives here in the `O_NOFOLLOW` family alongside the `remove_cap` drop check, so the
//! `dangling`-link / `ELOOP` swap is refused by the same guard instead of a second hand-rolled open.
use std::path::Path;

/// What reading a Claude CLI login gave (senpi `ClaudeCliLoginRead`). `Missing`: no login stored.
/// `Unreadable`: something is stored but cannot be used as this account's login (a link, a refusal, a malformed
/// value). `Stale`: read, and its access token is past its expiry — only the claude CLI, run on the store's own
/// config dir, can refresh it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaudeCliLoginRead {
    Token(String),
    Missing,
    Unreadable,
    Stale,
}

/// A real directory, never a link to one (senpi `isAccountDir`).
pub fn is_account_dir(path: impl AsRef<Path>) -> bool {
    std::fs::symlink_metadata(path.as_ref()).is_ok_and(|metadata| metadata.file_type().is_dir())
}

/// The `claudeAiOauth` record both stores hold (the file, the Keychain item), told as a login read (senpi
/// `parseClaudeCliLogin`). `now` is milliseconds, the units `expiresAt` carries.
pub fn parse_claude_cli_login(parsed: Option<&serde_json::Value>, now: u64) -> ClaudeCliLoginRead {
    let Some(parsed) = parsed else {
        return ClaudeCliLoginRead::Unreadable;
    };
    let Some(oauth) = parsed.get("claudeAiOauth").filter(|value| !value.is_null()) else {
        return ClaudeCliLoginRead::Unreadable;
    };
    let Some(object) = oauth.as_object() else {
        return ClaudeCliLoginRead::Unreadable;
    };
    let Some(access) = object
        .get("accessToken")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
    else {
        return ClaudeCliLoginRead::Unreadable;
    };
    if object
        .get("expiresAt")
        .and_then(serde_json::Value::as_u64)
        .is_some_and(|expires| expires <= now)
    {
        return ClaudeCliLoginRead::Stale;
    }
    ClaudeCliLoginRead::Token(access.to_owned())
}

/// When the refresh grant of a login record runs out (`refreshTokenExpiresAt`, epoch milliseconds): after that only
/// a new sign-in renews the login (senpi#5350). Only a usable login (live or stale) reports one.
pub fn claude_cli_sign_in_end(parsed: Option<&serde_json::Value>, now: u64) -> Option<u64> {
    if !matches!(
        parse_claude_cli_login(parsed, now),
        ClaudeCliLoginRead::Token(_) | ClaudeCliLoginRead::Stale
    ) {
        return None;
    }
    parsed?
        .pointer("/claudeAiOauth/refreshTokenExpiresAt")
        .and_then(serde_json::Value::as_u64)
        .filter(|ends_at| *ends_at > 0)
}

#[cfg(unix)]
fn same_file_metadata(left: &std::fs::Metadata, right: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    left.ino() == right.ino() && left.dev() == right.dev()
}

#[cfg(not(unix))]
fn same_file_metadata(_left: &std::fs::Metadata, _right: &std::fs::Metadata) -> bool {
    true
}

/// Checked, then read: the open refuses a final link where the platform can (`O_NOFOLLOW`; Windows has none), and
/// the opened handle must be the very file that was checked. `O_NONBLOCK` keeps a FIFO swapped in from blocking
/// the open, so the handle check refuses it (senpi#5768).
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
    if !opened.is_file() || !same_file_metadata(&opened, checked) {
        return None;
    }
    let mut contents = String::new();
    handle.read_to_string(&mut contents).ok()?;
    Some(contents)
}

/// Read the file store's login as a four-way read (senpi `readClaudeCliLogin`). Only the file store is read,
/// which the CLI uses on Linux and Windows; on macOS the CLI keeps the token in the Keychain, so a macOS account
/// reads as `Missing` here. Like `removeAccountDir`, it follows no link: a linked account dir or credential file
/// (say, to the user's own `~/.claude`) is `Unreadable`, including one swapped in after the check.
pub fn read_claude_cli_login(account_dir: impl AsRef<Path>, now: u64) -> ClaudeCliLoginRead {
    read_claude_cli_login_with_sign_in_end(account_dir, now).0
}

/// [`read_claude_cli_login`] plus the sign-in end of the very record it read, so a caller never reads the store
/// a second time for it. The end is `None` when the store says nothing.
pub fn read_claude_cli_login_with_sign_in_end(
    account_dir: impl AsRef<Path>,
    now: u64,
) -> (ClaudeCliLoginRead, Option<u64>) {
    match read_login_record(account_dir.as_ref()) {
        Ok(parsed) => (
            parse_claude_cli_login(Some(&parsed), now),
            claude_cli_sign_in_end(Some(&parsed), now),
        ),
        Err(read) => (read, None),
    }
}

/// The parsed credential file, or the login read that says why there is none.
fn read_login_record(account_dir: &Path) -> Result<serde_json::Value, ClaudeCliLoginRead> {
    let file = account_dir.join(".credentials.json");
    let dir_before = match std::fs::symlink_metadata(account_dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(ClaudeCliLoginRead::Missing);
        }
        Err(_) => return Err(ClaudeCliLoginRead::Unreadable),
    };
    let file_before = match std::fs::symlink_metadata(&file) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(ClaudeCliLoginRead::Missing);
        }
        Err(_) => return Err(ClaudeCliLoginRead::Unreadable),
    };
    if !dir_before.is_dir() || !file_before.is_file() {
        return Err(ClaudeCliLoginRead::Unreadable);
    }
    let Some(contents) = read_unlinked(&file, &file_before) else {
        return Err(ClaudeCliLoginRead::Unreadable);
    };
    // The dir is not opened, so a dir swapped for a link during the read shows up as a changed dir afterwards.
    let dir_after = match std::fs::symlink_metadata(account_dir) {
        Ok(metadata) => metadata,
        Err(_) => return Err(ClaudeCliLoginRead::Unreadable),
    };
    if !dir_after.is_dir() || !same_file_metadata(&dir_before, &dir_after) {
        return Err(ClaudeCliLoginRead::Unreadable);
    }
    serde_json::from_str::<serde_json::Value>(&contents).map_err(|_| ClaudeCliLoginRead::Unreadable)
}

/// The file store's current access token (senpi `readClaudeCliAccessToken`); `None` unless it holds a live one
/// (the CLI renews it on its next turn).
pub fn read_claude_cli_access_token(account_dir: impl AsRef<Path>, now: u64) -> Option<String> {
    match read_claude_cli_login(account_dir, now) {
        ClaudeCliLoginRead::Token(access) => Some(access),
        ClaudeCliLoginRead::Missing
        | ClaudeCliLoginRead::Unreadable
        | ClaudeCliLoginRead::Stale => None,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    const DIR_ID: &str = "0123456789abcdef0123456789abcdef";

    fn mail_dir(root: &std::path::Path) -> std::path::PathBuf {
        let dir = crate::claude_cli_account_dir::account_dir_for(root, DIR_ID).expect("dir");
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    fn write_login(dir: &std::path::Path, access: &str, expires: u64) {
        std::fs::write(
            dir.join(".credentials.json"),
            format!(
                "{{\"claudeAiOauth\":{{\"accessToken\":\"{access}\",\"expiresAt\":{expires}}}}}"
            ),
        )
        .expect("write login");
    }

    #[test]
    fn a_live_login_reads_as_token_a_stale_one_as_stale() {
        let root = tempfile::tempdir().expect("temp");
        let dir = mail_dir(root.path());
        write_login(&dir, "live", 2_000);
        assert_eq!(
            read_claude_cli_login(&dir, 1_000),
            ClaudeCliLoginRead::Token("live".into())
        );
        assert_eq!(
            read_claude_cli_login(&dir, 2_000),
            ClaudeCliLoginRead::Stale
        );
        assert_eq!(
            read_claude_cli_access_token(&dir, 1_999).as_deref(),
            Some("live")
        );
    }

    #[test]
    fn a_missing_login_file_or_dir_is_missing() {
        let root = tempfile::tempdir().expect("temp");
        let dir = mail_dir(root.path());
        assert_eq!(read_claude_cli_login(&dir, 0), ClaudeCliLoginRead::Missing);
        let absent = root.path().join("absent").join(DIR_ID);
        assert_eq!(
            read_claude_cli_login(&absent, 0),
            ClaudeCliLoginRead::Missing
        );
    }

    #[test]
    fn a_linked_or_malformed_credential_file_is_unreadable_never_a_token() {
        let root = tempfile::tempdir().expect("temp");
        let dir = mail_dir(root.path());
        let elsewhere = root.path().join("elsewhere.json");
        std::fs::write(
            &elsewhere,
            "{\"claudeAiOauth\":{\"accessToken\":\"linked\",\"expiresAt\":999999}}",
        )
        .expect("elsewhere");
        std::os::unix::fs::symlink(&elsewhere, dir.join(".credentials.json")).expect("link");
        assert_eq!(
            read_claude_cli_login(&dir, 0),
            ClaudeCliLoginRead::Unreadable
        );
        std::fs::remove_file(dir.join(".credentials.json")).expect("unlink");
        std::fs::write(dir.join(".credentials.json"), "not json").expect("malformed");
        assert_eq!(
            read_claude_cli_login(&dir, 0),
            ClaudeCliLoginRead::Unreadable
        );
    }

    /// senpi 5768-claude-cli-credential-fifo.test.ts: a FIFO swapped in between the check and the open is refused
    /// by the post-open check instead of blocking the open (and with it every later usage poll).
    #[cfg(unix)]
    #[test]
    fn a_fifo_swapped_in_for_the_checked_credential_file_is_refused_not_blocked_on() {
        let root = tempfile::tempdir().expect("temp");
        let dir = mail_dir(root.path());
        write_login(&dir, "synthetic", 100);
        let file = dir.join(".credentials.json");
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

    #[test]
    fn parse_tells_the_four_outcomes_apart() {
        let live = serde_json::json!({"claudeAiOauth":{"accessToken":"t","expiresAt":100}});
        assert_eq!(
            parse_claude_cli_login(Some(&live), 50),
            ClaudeCliLoginRead::Token("t".into())
        );
        assert_eq!(
            parse_claude_cli_login(Some(&live), 100),
            ClaudeCliLoginRead::Stale
        );
        assert_eq!(
            parse_claude_cli_login(Some(&serde_json::json!({})), 0),
            ClaudeCliLoginRead::Unreadable
        );
        assert_eq!(
            parse_claude_cli_login(None, 0),
            ClaudeCliLoginRead::Unreadable
        );
        let temp = tempfile::tempdir().expect("temp");
        assert!(is_account_dir(temp.path()));
    }

    #[test]
    fn the_sign_in_end_is_read_from_a_live_and_a_stale_login_only() {
        let record = |expires_at: u64, end: Option<u64>| {
            serde_json::json!({"claudeAiOauth": {
                "accessToken": "t", "expiresAt": expires_at, "refreshTokenExpiresAt": end,
            }})
        };
        assert_eq!(
            claude_cli_sign_in_end(Some(&record(20, Some(90))), 10),
            Some(90)
        );
        assert_eq!(
            claude_cli_sign_in_end(Some(&record(5, Some(90))), 10),
            Some(90)
        );
        assert_eq!(claude_cli_sign_in_end(Some(&record(20, None)), 10), None);
        assert_eq!(claude_cli_sign_in_end(Some(&record(20, Some(0))), 10), None);
        let tokenless = serde_json::json!({"claudeAiOauth": {"refreshTokenExpiresAt": 90}});
        assert_eq!(claude_cli_sign_in_end(Some(&tokenless), 10), None);
    }
}
