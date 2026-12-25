//! Port of senpi `anthropic-subscription/claude-cli-keychain.ts` (v2026.12.6; senpi#7837, senpi#8194).
//!
//! The macOS-only read of the login the claude CLI keeps in the login Keychain, through the `security` CLI. The
//! protocol is upstream's: the item's existence is checked first without its secret, which never prompts, so a
//! missing login is told apart without touching the Keychain's access control; the secret read itself is bounded
//! at 5 s, so a prompt nobody answers ends as `unreadable`, never as an expired login. The pure parsing and
//! decision logic below (`claude_cli_keychain_service`, `keychain_account`, `parse_item`, `read_login`) runs on
//! any platform; only the `security` spawn is macOS-gated.
use crate::claude_cli_login::{ClaudeCliLoginRead, claude_cli_sign_in_end, parse_claude_cli_login};
use sha2::Digest;
use std::path::Path;
use std::time::Duration;
use unicode_normalization::UnicodeNormalization;

/// Runs `security` with the given arguments; `Err` carries the exit status and stderr, like the upstream runner's
/// rejection.
pub type SecurityRunner =
    std::sync::Arc<dyn Fn(&[String], Duration) -> SecurityFuture + Send + Sync>;

/// The future a [`SecurityRunner`] returns.
pub type SecurityFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, SecurityFailure>> + Send>>;

/// A failed `security` invocation: its exit status (or `None` when it never exited) and its stderr.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecurityFailure {
    pub status: Option<i32>,
    pub stderr: String,
}

const KEYCHAIN_READ_TIMEOUT: Duration = Duration::from_secs(5);
/// `security`'s exit status for errSecItemNotFound.
const ITEM_NOT_FOUND: i32 = 44;

fn is_item_not_found(error: &SecurityFailure) -> bool {
    error.status == Some(ITEM_NOT_FOUND)
        || error
            .stderr
            .to_ascii_lowercase()
            .contains("could not be found")
}

fn keychain_account(user: Option<&str>) -> String {
    // Claude Code's Keychain account: the user name when it is a plain name, else its fixed fallback.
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

/// The Keychain service Claude Code uses for a non-default config dir: the first 8 hex of the dir's sha256 over
/// its NFC form (senpi `claudeCliKeychainService`).
pub fn claude_cli_keychain_service(config_dir: impl AsRef<Path>) -> String {
    let path = config_dir.as_ref().to_string_lossy();
    let normalized: String = path.nfc().collect();
    let digest = sha2::Sha256::digest(normalized.as_bytes());
    format!("Claude Code-credentials-{}", hex8(&digest))
}

fn hex8(digest: &[u8]) -> String {
    const HEX: &[u8] = b"0123456789abcdef";
    let mut text = String::with_capacity(8);
    for byte in digest.iter().take(4) {
        text.push(HEX[(byte >> 4) as usize] as char);
        text.push(HEX[(byte & 0x0f) as usize] as char);
    }
    text
}

/// The stored item: the same JSON as the file store, possibly hex-encoded by the writer (senpi `parseItem`).
fn parse_item(raw: &str) -> Option<serde_json::Value> {
    let text = raw.trim();
    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(text) {
        return Some(parsed);
    }
    let hex = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    if hex.is_empty()
        || !hex.len().is_multiple_of(2)
        || !hex.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    let mut index = 0;
    while index < hex.len() {
        bytes.push(u8::from_str_radix(&hex[index..index + 2], 16).ok()?);
        index += 2;
    }
    serde_json::from_slice::<serde_json::Value>(&bytes).ok()
}

/// A Keychain login read with the item's non-secret modification date (senpi `ClaudeCliKeychainRead`). The
/// secret `-w` read can be denied while the metadata lookup still succeeds; `modified_at` is the hex capture of
/// the `mdat` timedate field, a one-second-precision hint that the item rotated, never proof of identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeychainLogin {
    pub read: ClaudeCliLoginRead,
    pub modified_at: Option<String>,
    /// When the item's refresh grant runs out (senpi#5350).
    pub sign_in_ends_at: Option<u64>,
}

/// The login a Keychain read gives, after the two-phase `security` protocol (senpi `readClaudeCliKeychainToken`).
/// `None` off macOS; `Missing` when no item is named for the dir; `Unreadable` when the item exists but this
/// process may not read it (a refusal, a locked Keychain, a prompt nobody answered before the timeout, an
/// unparsable value); `Stale` when its access token is past its expiry. An unreadable item keeps its `mdat`
/// modification date when the non-secret lookup printed one (senpi#8604).
pub async fn read_claude_cli_keychain(
    config_dir: impl AsRef<Path>,
    now: u64,
    deps: &KeychainReaderDeps,
) -> Option<KeychainLogin> {
    if !deps.enabled {
        return None;
    }
    let item = [
        "-a".to_owned(),
        keychain_account(deps.user.as_deref()),
        "-s".to_owned(),
        claude_cli_keychain_service(&config_dir),
    ];
    let args: Vec<String> = std::iter::once("find-generic-password".to_owned())
        .chain(item.iter().cloned())
        .collect();
    // The existence/metadata lookup never prompts; keep its stdout, which carries the item's modification date.
    let metadata = match (deps.run)(&args, KEYCHAIN_READ_TIMEOUT).await {
        Ok(text) => text,
        Err(error) => {
            return Some(KeychainLogin {
                read: if is_item_not_found(&error) {
                    ClaudeCliLoginRead::Missing
                } else {
                    ClaudeCliLoginRead::Unreadable
                },
                modified_at: None,
                sign_in_ends_at: None,
            });
        }
    };
    let with_secret: Vec<String> = std::iter::once("find-generic-password".to_owned())
        .chain(item.iter().cloned())
        .chain(["-w".to_owned()])
        .collect();
    let (login, sign_in_ends_at) = match (deps.run)(&with_secret, KEYCHAIN_READ_TIMEOUT).await {
        Ok(raw) => read_login(&raw, now),
        Err(_) => (ClaudeCliLoginRead::Unreadable, None),
    };
    // Only an unreadable secret needs the metadata hint; a usable token or a stale one stands on its own value.
    let modified_at = if login == ClaudeCliLoginRead::Unreadable {
        keychain_modified_at(&metadata)
    } else {
        None
    };
    Some(KeychainLogin {
        read: login,
        modified_at,
        sign_in_ends_at,
    })
}

/// The login kind alone, as [`read_claude_cli_keychain`] reports it (senpi `readClaudeCliKeychainToken`).
pub async fn read_claude_cli_keychain_token(
    config_dir: impl AsRef<Path>,
    now: u64,
    deps: &KeychainReaderDeps,
) -> Option<ClaudeCliLoginRead> {
    read_claude_cli_keychain(config_dir, now, deps)
        .await
        .map(|login| login.read)
}

/// The hex `mdat` timedate of a `security find-generic-password` metadata listing (senpi#8604): the ASCII UTC
/// timestamp plus its NUL terminator, e.g. `20261213083000Z\0`, captured as hex. `None` when the field is absent.
fn keychain_modified_at(metadata: &str) -> Option<String> {
    static MDAT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"(?im)^\s*"mdat"<timedate>=0x([0-9a-f]{30}(?:00)?)\b"#)
            .expect("mdat pattern")
    });
    MDAT.captures(metadata)
        .and_then(|captures| captures.get(1))
        .map(|matching| matching.as_str().to_owned())
}

/// The login read of a Keychain item's raw text (senpi `parseItem` then `parseClaudeCliLogin`).
fn read_login(raw: &str, now: u64) -> (ClaudeCliLoginRead, Option<u64>) {
    let record = parse_item(raw);
    (
        parse_claude_cli_login(record.as_ref(), now),
        claude_cli_sign_in_end(record.as_ref(), now),
    )
}

/// The injection point of the Keychain read (senpi `KeychainReaderDeps`): the platform gate, the user name, and
/// the `security` runner. Production deps run the real CLI on macOS and are inert elsewhere.
#[derive(Clone)]
pub struct KeychainReaderDeps {
    /// Whether this platform has a login Keychain to interrogate (upstream's `platform === "darwin"`).
    pub enabled: bool,
    pub user: Option<String>,
    pub run: SecurityRunner,
}

impl KeychainReaderDeps {
    /// The `security` CLI, macOS only; off macOS the runner is never called because `enabled` is false.
    pub fn default_deps() -> Self {
        #[cfg(target_os = "macos")]
        let runner = run_security;
        #[cfg(not(target_os = "macos"))]
        let runner = |_args: &[String], _timeout: Duration| -> SecurityFuture {
            Box::pin(async move {
                Err(SecurityFailure {
                    status: None,
                    stderr: String::new(),
                })
            })
        };
        Self {
            enabled: cfg!(target_os = "macos"),
            user: current_user_name(),
            run: std::sync::Arc::new(runner),
        }
    }
}

fn current_user_name() -> Option<String> {
    // senpi's `userInfo().username` fallback: `USER` is the login name the Keychain account wants on a macOS
    // login session, and reading the passwd entry for it would spawn a second process.
    match std::env::var("USER") {
        Ok(user) if !user.is_empty() => Some(user),
        _ => None,
    }
}

/// Runs `security` with the given arguments and resolves its stdout; a timeout past `timeout` kills the child
/// and reads as a failure (senpi `runSecurity`).
#[cfg(target_os = "macos")]
fn run_security(args: &[String], timeout: Duration) -> SecurityFuture {
    let args = args.to_vec();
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
            Ok(Ok(output)) => {
                if output.status.success() {
                    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
                } else {
                    Err(SecurityFailure {
                        status: output.status.code(),
                        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                    })
                }
            }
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    const NOW: u64 = 1_000_000;

    fn item(expires: u64) -> String {
        format!("{{\"claudeAiOauth\":{{\"accessToken\":\"owner-token\",\"expiresAt\":{expires}}}}}")
    }

    fn answers(list: Vec<Result<String, SecurityFailure>>) -> SecurityRunner {
        let queue = std::sync::Arc::new(std::sync::Mutex::new(list.into_iter()));
        std::sync::Arc::new(move |_args: &[String], _timeout: Duration| {
            let next = queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .next()
                .unwrap_or_else(|| Ok(String::new()));
            Box::pin(async move { next })
        })
    }

    #[test]
    fn the_service_is_the_first_eight_hex_of_the_dirs_sha256() {
        let dir = "/Users/owner/.omo/agent/anthropic-subscription-claude/0123456789abcdef0123456789abcdef";
        let expected = {
            use sha2::Digest;
            format!(
                "Claude Code-credentials-{}",
                &format!("{:x}", sha2::Sha256::digest(dir.as_bytes()))[..8]
            )
        };
        assert_eq!(claude_cli_keychain_service(dir), expected);
        assert_eq!(keychain_account(Some("o wner")), "claude-code-user");
        assert_eq!(keychain_account(None), "claude-code-user");
        assert_eq!(keychain_account(Some("owner")), "owner");
    }

    #[tokio::test]
    async fn reads_the_dirs_own_item_after_the_existence_check() {
        let dir = "/Users/owner/.omo/agent/anthropic-subscription-claude/0123456789abcdef0123456789abcdef";
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let item_text = item(NOW + 60_000);
        let run: SecurityRunner = std::sync::Arc::new(
            move |args: &[String], _timeout: Duration| -> SecurityFuture {
                let recorded = recorded.clone();
                let item_text = item_text.clone();
                let args = args.to_vec();
                Box::pin(async move {
                    recorded
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(args);
                    Ok(item_text)
                })
            },
        );
        let deps = KeychainReaderDeps {
            enabled: true,
            user: Some("owner".into()),
            run,
        };
        let read = read_claude_cli_keychain_token(dir, NOW, &deps).await;
        assert_eq!(read, Some(ClaudeCliLoginRead::Token("owner-token".into())));
        let service = claude_cli_keychain_service(dir);
        let recorded = calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            recorded.as_slice(),
            [
                vec![
                    "find-generic-password".to_owned(),
                    "-a".to_owned(),
                    "owner".to_owned(),
                    "-s".to_owned(),
                    service.clone(),
                ],
                vec![
                    "find-generic-password".to_owned(),
                    "-a".to_owned(),
                    "owner".to_owned(),
                    "-s".to_owned(),
                    service,
                    "-w".to_owned(),
                ],
            ]
            .as_slice()
        );
    }

    #[tokio::test]
    async fn a_hex_encoded_item_and_a_stale_one_read_as_the_upstream_kinds() {
        let dir = Path::new("/tmp/accounts/0123456789abcdef0123456789abcdef");
        let hex: String = item(NOW + 60_000)
            .bytes()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let deps = KeychainReaderDeps {
            enabled: true,
            user: Some("owner".into()),
            run: answers(vec![Ok(String::new()), Ok(hex)]),
        };
        assert_eq!(
            read_claude_cli_keychain_token(dir, NOW, &deps).await,
            Some(ClaudeCliLoginRead::Token("owner-token".into()))
        );
        let deps = KeychainReaderDeps {
            enabled: true,
            user: Some("owner".into()),
            run: answers(vec![Ok(String::new()), Ok(item(NOW))]),
        };
        assert_eq!(
            read_claude_cli_keychain_token(dir, NOW, &deps).await,
            Some(ClaudeCliLoginRead::Stale)
        );
        let deps = KeychainReaderDeps {
            enabled: true,
            user: Some("o wner".into()),
            run: answers(vec![Ok(String::new()), Ok("not json".into())]),
        };
        assert_eq!(
            read_claude_cli_keychain_token(dir, NOW, &deps).await,
            Some(ClaudeCliLoginRead::Unreadable)
        );
    }

    #[tokio::test]
    async fn a_missing_item_is_missing_and_a_refused_secret_read_is_unreadable() {
        let dir = Path::new("/tmp/accounts/0123456789abcdef0123456789abcdef");
        let missing = KeychainReaderDeps {
            enabled: true,
            user: Some("owner".into()),
            run: answers(vec![Err(SecurityFailure {
                status: Some(ITEM_NOT_FOUND),
                stderr: "The specified item could not be found.".into(),
            })]),
        };
        assert_eq!(
            read_claude_cli_keychain_token(dir, NOW, &missing).await,
            Some(ClaudeCliLoginRead::Missing)
        );
        let refused = KeychainReaderDeps {
            enabled: true,
            user: Some("owner".into()),
            run: answers(vec![
                Ok(String::new()),
                Err(SecurityFailure {
                    status: Some(36),
                    stderr: "User interaction is not allowed.".into(),
                }),
            ]),
        };
        assert_eq!(
            read_claude_cli_keychain_token(dir, NOW, &refused).await,
            Some(ClaudeCliLoginRead::Unreadable)
        );
        let off_macos = KeychainReaderDeps {
            enabled: false,
            user: Some("owner".into()),
            run: answers(vec![Ok(item(NOW + 1))]),
        };
        assert_eq!(
            read_claude_cli_keychain_token(dir, NOW, &off_macos).await,
            None
        );
    }

    #[tokio::test]
    async fn an_item_reports_when_its_sign_in_ends_from_the_same_secret_read() {
        let dir = Path::new("/tmp/accounts/0123456789abcdef0123456789abcdef");
        let ends_at = NOW + 86_400_000;
        let record = format!(
            "{{\"claudeAiOauth\":{{\"accessToken\":\"owner-token\",\"expiresAt\":{},\"refreshTokenExpiresAt\":{ends_at}}}}}",
            NOW + 60_000
        );
        let deps = KeychainReaderDeps {
            enabled: true,
            user: Some("owner".into()),
            run: answers(vec![Ok(String::new()), Ok(record)]),
        };
        let login = read_claude_cli_keychain(dir, NOW, &deps)
            .await
            .expect("a keychain read");
        assert_eq!(login.read, ClaudeCliLoginRead::Token("owner-token".into()));
        assert_eq!(login.sign_in_ends_at, Some(ends_at));
    }

    fn mdat_line(date: &str) -> (String, String) {
        let hex: String = (date.to_owned() + "\0")
            .bytes()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let line = format!("    \"mdat\"<timedate>=0x{hex}  \"{date}\\000\"");
        (line, hex)
    }

    #[test]
    fn the_mdat_date_is_captured_and_absent_without_the_field() {
        let (line, hex) = mdat_line("20261213083000Z");
        assert_eq!(keychain_modified_at(&line), Some(hex));
        assert_eq!(keychain_modified_at("no timedate here"), None);
        assert_eq!(keychain_modified_at(""), None);
    }

    #[tokio::test]
    async fn a_refused_secret_read_keeps_the_items_modification_date() {
        let dir = Path::new("/tmp/accounts/0123456789abcdef0123456789abcdef");
        let (metadata, hex) = mdat_line("20261213083000Z");
        let refused = || SecurityFailure {
            status: Some(36),
            stderr: "User interaction is not allowed.".into(),
        };
        let deps = KeychainReaderDeps {
            enabled: true,
            user: Some("owner".into()),
            run: answers(vec![Ok(metadata.clone()), Err(refused())]),
        };
        let login = read_claude_cli_keychain(dir, NOW, &deps)
            .await
            .expect("a keychain read");
        assert_eq!(login.read, ClaudeCliLoginRead::Unreadable);
        assert_eq!(login.modified_at.as_deref(), Some(hex.as_str()));
        // The token-only wrapper preserves the read kind for existing callers.
        let deps = KeychainReaderDeps {
            enabled: true,
            user: Some("owner".into()),
            run: answers(vec![Ok(metadata), Err(refused())]),
        };
        assert_eq!(
            read_claude_cli_keychain_token(dir, NOW, &deps).await,
            Some(ClaudeCliLoginRead::Unreadable)
        );
        // A metadata listing without mdat yields no date, but the login is still unreadable.
        let deps = KeychainReaderDeps {
            enabled: true,
            user: Some("owner".into()),
            run: answers(vec![
                Ok("keychain metadata without a date".into()),
                Err(refused()),
            ]),
        };
        let login = read_claude_cli_keychain(dir, NOW, &deps)
            .await
            .expect("a keychain read");
        assert_eq!(login.read, ClaudeCliLoginRead::Unreadable);
        assert_eq!(login.modified_at, None);
    }
}
