//! Read and write the engine's `<agentDir>/auth.json` (upstream `omo-native/bin/lib/auth-store.js`):
//! every setup stage that imports a key goes through here, so they all escape, back up and write it
//! the same way.

use serde_json::{Map, Value, json};
use std::path::Path;

// The placeholder shapes omo's and senpi's test fixtures store as keys. One of them reached a real
// auth.json and every request on that provider failed (#16885), so no read stage imports one and
// the writer refuses one.
const FIXTURE_CREDENTIAL_PREFIXES: [&str; 2] = ["sk-sentinel-", "sk-test-synthetic-"];

/// `isFixtureCredential`: whether `key` has one of the placeholder shapes test fixtures store.
pub fn is_fixture_credential(key: &str) -> bool {
    let trimmed = key.trim();
    FIXTURE_CREDENTIAL_PREFIXES.iter().any(|&prefix| {
        trimmed
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    })
}

/// A test fixture's placeholder reached an auth.json write; it is never a credential (#16885).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FixtureCredentialError {
    pub provider: String,
}

impl std::fmt::Display for FixtureCredentialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let provider = &self.provider;
        write!(
            f,
            "Refusing to store a test fixture placeholder as the {provider} key"
        )
    }
}

impl std::error::Error for FixtureCredentialError {}

/// opencode keeps a pasted key verbatim and never interprets it, but the engine resolves every
/// stored key as a config value: a leading `!` runs a shell command and `$NAME` / `${NAME}`
/// interpolate the environment. `$$` and `$!` are the engine's literal escapes, so the engine reads
/// back the exact bytes opencode held.
pub fn literal_config_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for character in value.chars() {
        if character == '$' || character == '!' {
            out.push('$');
        }
        out.push(character);
    }
    out
}

/// `readAuthStore`: the parsed entries and the text they came from, or `malformed`. A file that cannot be
/// read is `malformed` without text: taken for a missing one, the next write would replace it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AuthStore {
    pub entries: Map<String, Value>,
    pub bytes: Option<String>,
    pub malformed: bool,
}

pub fn read_auth_store(path: &Path) -> AuthStore {
    let bytes = match maho_support::read_text(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            return AuthStore {
                malformed: error.kind() != std::io::ErrorKind::NotFound,
                ..AuthStore::default()
            };
        }
    };
    match serde_json::from_str::<Value>(&bytes) {
        Ok(Value::Object(entries)) => AuthStore {
            entries,
            bytes: Some(bytes),
            malformed: false,
        },
        _ => AuthStore {
            entries: Map::new(),
            bytes: Some(bytes),
            malformed: true,
        },
    }
}

/// A key to store for `provider`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyAddition {
    pub provider: String,
    pub key: String,
}

// The credential and custom-provider stages of one run can both rewrite auth.json within the same
// millisecond. The first backup holds the older bytes, so a later one never replaces it.
fn backup(path: &Path) -> std::io::Result<()> {
    let target = format!("{}.bak-{}", path.display(), super::timestamp());
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)
    {
        Ok(_) => std::fs::copy(path, &target).map(|_| ()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

/// Backs up `path` (when it existed) and writes `current` plus `additions` with mode 0600.
///
/// # Errors
/// The path is the real account's agent state in a test run or a link to another agent dir's store
/// (senpi#7815), an addition is a test fixture's
/// placeholder, or a filesystem step failed.
pub fn write_auth_store(
    path: &Path,
    current: &AuthStore,
    additions: &[KeyAddition],
) -> std::io::Result<()> {
    write_auth_store_with_env(path, current, additions, &maho_core::config::current_env())
}

/// [`write_auth_store`] judging the real-agent-dir test guard against `env` instead of the process
/// environment.
fn write_auth_store_with_env(
    path: &Path,
    current: &AuthStore,
    additions: &[KeyAddition],
    env: &std::collections::HashMap<String, String>,
) -> std::io::Result<()> {
    if let Err(error) = maho_core::config::assert_agent_dir_allowed_in_tests(
        &path.to_string_lossy(),
        &maho_core::config::config_dir_name(),
        env,
    ) {
        return Err(std::io::Error::other(error));
    }
    if let Some(fixture) = additions
        .iter()
        .find(|item| is_fixture_credential(&item.key))
    {
        return Err(std::io::Error::other(FixtureCredentialError {
            provider: fixture.provider.clone(),
        }));
    }
    if maho_core::linked_sign_in::is_linked_sign_in_store(path) {
        return Err(std::io::Error::other(
            maho_core::linked_sign_in::LinkedSignInError::new(path.to_string_lossy()),
        ));
    }
    if let Some(parent) = path.parent() {
        super::create_private_dir(parent)?;
    }
    if current.bytes.is_some() {
        backup(path)?;
    }
    let mut next = current.entries.clone();
    for item in additions {
        next.insert(
            item.provider.clone(),
            json!({"type": "api_key", "key": item.key}),
        );
    }
    let text = serde_json::to_string_pretty(&Value::Object(next)).map_err(std::io::Error::other)?;
    super::write_private(path, text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_values_escape_dollar_and_bang() {
        assert_eq!(literal_config_value("!cmd $HOME ok"), "$!cmd $$HOME ok");
    }

    #[test]
    fn fixture_markers_are_recognized_in_any_case_and_after_trimming() {
        assert!(is_fixture_credential("SK-SENTINEL-DO-NOT-LOG-16885"));
        assert!(is_fixture_credential("  sk-sentinel-lower  "));
        assert!(is_fixture_credential("sk-test-SYNTHETIC-16885"));
        assert!(!is_fixture_credential("sk-test-SYNTHETIC"));
        assert!(!is_fixture_credential("sk-0123456789abcdef"));
        assert!(!is_fixture_credential(""));
    }

    /// A fixture marker is refused before the store is touched: the bytes stay and no backup lands.
    #[test]
    fn a_fixture_marker_is_refused_before_the_store_is_touched() {
        const MARKER: &str = "SK-SENTINEL-DO-NOT-LOG-16885";
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("agent/auth.json");
        let original = r#"{"openai":{"type":"api_key","key":"sk-0123456789abcdef"}}"#;
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, original).expect("write");
        let error = write_auth_store(
            &path,
            &read_auth_store(&path),
            &[KeyAddition {
                provider: "google".into(),
                key: MARKER.into(),
            }],
        )
        .expect_err("refuse");
        assert_eq!(
            error
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<FixtureCredentialError>()),
            Some(&FixtureCredentialError {
                provider: "google".into()
            })
        );
        assert_eq!(
            error.to_string(),
            "Refusing to store a test fixture placeholder as the google key"
        );
        assert_eq!(std::fs::read_to_string(&path).expect("read"), original);
        let names: Vec<String> = std::fs::read_dir(path.parent().expect("parent"))
            .expect("dir")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["auth.json".to_owned()]);
    }

    #[test]
    fn write_keeps_entries_backs_up_and_reads_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("agent/auth.json");
        assert_eq!(read_auth_store(&path), AuthStore::default());
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, r#"{"anthropic":{"type":"oauth"}}"#).expect("write");
        let current = read_auth_store(&path);
        write_auth_store(
            &path,
            &current,
            &[KeyAddition {
                provider: "openai".into(),
                key: "k".into(),
            }],
        )
        .expect("write");
        let after = read_auth_store(&path);
        assert_eq!(
            after.entries["openai"],
            json!({"type": "api_key", "key": "k"})
        );
        assert_eq!(after.entries["anthropic"], json!({"type": "oauth"}));
        let backups = std::fs::read_dir(path.parent().expect("parent"))
            .expect("dir")
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("auth.json.bak-")
            })
            .count();
        assert_eq!(backups, 1);
        std::fs::write(&path, "[1]").expect("write");
        assert!(read_auth_store(&path).malformed);
    }

    #[test]
    fn a_store_that_cannot_be_read_is_not_taken_for_a_missing_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("auth.json");
        std::fs::write(&path, b"{\"openai\":\"\xff\"}").expect("write");
        assert!(read_auth_store(&path).malformed);
        let utf16: Vec<u8> = "\u{feff}{\"openai\":{\"type\":\"oauth\"}}"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        std::fs::write(&path, utf16).expect("write");
        let store = read_auth_store(&path);
        assert!(!store.malformed);
        assert_eq!(store.entries["openai"], json!({"type": "oauth"}));
    }

    #[cfg(unix)]
    #[test]
    fn a_store_linked_from_another_agent_dir_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let owner = dir.path().join("owner.json");
        let path = dir.path().join("auth.json");
        std::fs::write(&owner, "{}").expect("write");
        std::os::unix::fs::symlink(&owner, &path).expect("symlink");
        let addition = KeyAddition {
            provider: "openai".into(),
            key: "k".into(),
        };
        let error =
            write_auth_store(&path, &read_auth_store(&path), &[addition]).expect_err("refused");
        assert!(maho_core::linked_sign_in::is_linked_sign_in_refusal(
            &error.to_string()
        ));
        assert_eq!(std::fs::read_to_string(&owner).expect("read"), "{}");
        assert_eq!(std::fs::read_link(&path).expect("still a link"), owner);
    }

    /// A guarded test run refuses the real account's `auth.json` before touching it: the existing
    /// bytes and directory stay as they were. The guard runs first, so a broken guard would be
    /// caught here before any write could reach the real directory.
    #[test]
    fn a_guarded_test_run_refuses_to_write_the_real_agent_auth_json() {
        let Some(home) = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .filter(|home| !home.is_empty())
            .map(std::path::PathBuf::from)
        else {
            return;
        };
        let agent_dir = home
            .join(maho_core::config::config_dir_name())
            .join("agent");
        let path = agent_dir.join("auth.json");
        let guarded = [("SENPI_TEST_AGENT_DIR_GUARD".to_owned(), "1".to_owned())]
            .into_iter()
            .collect();
        // The guard itself refuses the file path handed to it (not only the directory).
        let refused = maho_core::config::assert_agent_dir_allowed_in_tests(
            &path.to_string_lossy(),
            &maho_core::config::config_dir_name(),
            &guarded,
        )
        .expect_err("the real agent dir auth.json is refused");
        assert_eq!(refused.what, "agent directory");
        let before = std::fs::read(&path).ok();
        let error = write_auth_store_with_env(
            &path,
            &AuthStore::default(),
            &[KeyAddition {
                provider: "openai".into(),
                key: "sk-0123456789abcdef".into(),
            }],
            &guarded,
        )
        .expect_err("refuse the real agent dir");
        assert!(
            error
                .to_string()
                .contains("Refusing to use the real agent directory")
        );
        assert_eq!(std::fs::read(&path).ok(), before);
    }
}
