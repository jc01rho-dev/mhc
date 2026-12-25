//! omo `packages/account-core/src/account-home.ts`: where every process of one OS user
//! meets on one credential lock (#12978) — the OS user record's home when it can hold the
//! lock, otherwise `$HOME` with one warning.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use regex::Regex;

/// What the OS says about the user running this process; tests pass their own (#12978).
pub trait PlatformFacts {
    /// `process.platform`: "linux", "darwin", "win32", or another value.
    fn os(&self) -> &'static str;
    fn uid(&self) -> Option<u32>;
    fn env_var(&self, key: &str) -> Option<String>;
    fn read_file(&self, path: &str) -> std::io::Result<String>;
    fn is_file(&self, path: &str) -> bool;
    /// Always called with an absolute executable path, never a bare name a search could
    /// resolve.
    fn run(&self, command: &str, args: &[&str]) -> std::io::Result<String>;
}

/// What the default lock home is chosen from. Tests and fixtures pass their own; there is
/// no environment override (#12978).
pub trait AccountFacts: Send + Sync {
    /// The home the OS user record names, independent of `$HOME`/`%USERPROFILE%`;
    /// `None` when the OS cannot say.
    fn record_home(&self) -> Option<String>;
    /// `$HOME` or `%USERPROFILE%`: the lock home before #12978, and the fallback when the
    /// record's home cannot hold the lock.
    fn homedir(&self) -> String;
    /// Creates the lock directory and proves it writable, or throws.
    fn prepare_lock_directory(&self, directory: &Path) -> std::io::Result<()>;
    fn warn(&self, message: &str);
}

/// The omo home for account state: `OMO_HOME` when set and non-blank (resolved absolute),
/// else `<home>/.omo` (omo#17049).
pub(crate) fn omo_home_in(home: &str) -> PathBuf {
    omo_home_from_env(Path::new(home), std::env::var("OMO_HOME").ok().as_deref())
}

pub(crate) fn omo_home_from_env(
    home: &std::path::Path,
    configured: Option<&str>,
) -> std::path::PathBuf {
    let Some(raw) = configured.map(str::trim).filter(|value| !value.is_empty()) else {
        return home.join(".omo");
    };
    let absolute = std::path::absolute(std::path::Path::new(raw))
        .unwrap_or_else(|_| std::path::PathBuf::from(raw));
    let mut normalized = std::path::PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

pub fn lock_directory_in(home: &str) -> PathBuf {
    omo_home_in(home).join("session-locks")
}

/// The OS user record's home. The credential item belongs to the OS user (the Secret
/// Service on the session bus, the login Keychain, Credential Manager), not to `$HOME`.
pub fn user_record_home(facts: &dyn PlatformFacts) -> Option<String> {
    match facts.os() {
        "linux" => passwd_home(facts).filter(|home| home.starts_with('/')),
        "darwin" => darwin_home(facts).filter(|home| home.starts_with('/')),
        "win32" => windows_profile(facts).filter(|home| is_win32_absolute(home)),
        _ => None,
    }
}

/// `win32.isAbsolute`: a drive-rooted, root-relative or UNC path.
fn is_win32_absolute(path: &str) -> bool {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?:[A-Za-z]:)?[\\/]").expect("static regex"));
    RE.is_match(path)
}

/// The first record that names the uid decides, even a short one: a later record for the same
/// uid is never consulted, as in the TS lookup.
fn passwd_home(facts: &dyn PlatformFacts) -> Option<String> {
    let uid = facts.uid()?.to_string();
    let passwd = facts.read_file("/etc/passwd").ok()?;
    let record = passwd
        .lines()
        .map(|line| line.split(':').collect::<Vec<_>>())
        .find(|fields| fields.get(2).copied() == Some(uid.as_str()))?;
    record.get(5).map(|home| (*home).to_string())
}

/// `id -P` prints the real uid's record in master.passwd form, looked up through Open
/// Directory, never from `$HOME`.
fn darwin_home(facts: &dyn PlatformFacts) -> Option<String> {
    let out = facts.run("/usr/bin/id", &["-P"]).ok()?;
    let fields: Vec<&str> = out.trim().split(':').collect();
    if let Some(uid) = facts.uid()
        && fields.get(2).copied() != Some(uid.to_string()).as_deref()
    {
        return None;
    }
    fields.get(8).map(|s| s.to_string())
}

/// The profile directory the registry records for the token's SID; `%USERPROFILE%` only
/// defaults to it. Pure over `PlatformFacts`, so it is compiled and tested on every host.
fn windows_profile(facts: &dyn PlatformFacts) -> Option<String> {
    static SID: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"S-1-[0-9-]+").expect("static regex"));
    static PROFILE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"ProfileImagePath\s+REG_(?:EXPAND_)?SZ\s+(.+)").expect("static regex")
    });
    let whoami = system32_tool(facts, "whoami.exe")?;
    let reg = system32_tool(facts, "reg.exe")?;
    let out = facts.run(&whoami, &["/user", "/fo", "csv", "/nh"]).ok()?;
    // whoami prints `"NAME","SID"`, so the SID is the last match: an account whose name is itself
    // shaped like a SID must not select another profile's registry key. TS takes the first match;
    // the merge-gate review of #145 recorded this hardening.
    let sid = SID.find_iter(&out).last()?.as_str().to_string();
    let key = format!("HKLM\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\ProfileList\\{sid}");
    let out = facts
        .run(&reg, &["query", &key, "/v", "ProfileImagePath"])
        .ok()?;
    let value = PROFILE.captures(&out)?.get(1)?.as_str().trim().to_string();
    let home = expand_percent_vars(&value, facts);
    if home.contains('%') {
        return None;
    }
    Some(home)
}

fn expand_percent_vars(value: &str, facts: &dyn PlatformFacts) -> String {
    static VAR: LazyLock<Regex> = LazyLock::new(|| Regex::new("%([^%]+)%").expect("static regex"));
    VAR.replace_all(value, |caps: &regex::Captures<'_>| {
        facts
            .env_var(&caps[1])
            .unwrap_or_else(|| caps[0].to_string())
    })
    .into_owned()
}

/// Windows searches the current directory before PATH for a bare command name, so only the
/// copy in `%SystemRoot%\System32` runs, and only when SystemRoot is a drive-absolute path
/// without `..` and the tool exists there. The path is built with `\` like `win32.join`.
fn system32_tool(facts: &dyn PlatformFacts, name: &str) -> Option<String> {
    static DRIVE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z]:[\\/]").expect("static regex"));
    let root = facts.env_var("SystemRoot")?;
    if !DRIVE.is_match(&root) || root.split(['\\', '/']).any(|part| part == "..") {
        return None;
    }
    let tool = format!(
        "{}\\System32\\{name}",
        root.trim_end_matches(['\\', '/']).replace('/', "\\")
    );
    facts.is_file(&tool).then_some(tool)
}

/// The record's home when it can hold the lock; otherwise today's homedir() with one
/// warning, so a read-only or missing account home never fails a sign-in because of where
/// the lock lives.
pub fn choose_lock_home(facts: &dyn AccountFacts) -> String {
    let home = facts.homedir();
    let Some(record) = facts.record_home() else {
        return home;
    };
    if record == home {
        return home;
    }
    match facts.prepare_lock_directory(&lock_directory_in(&record)) {
        Ok(()) => record,
        Err(err) => {
            let reason = err
                .raw_os_error()
                .map(|c| c.to_string())
                .unwrap_or_else(|| err.to_string());
            facts.warn(&format!(
                "omo: the account home {record} cannot hold the credential lock ({reason}); using {home}. A process started with another HOME may refresh the same sign-in at the same time (#12978)."
            ));
            home
        }
    }
}

/// The system platform facts.
pub struct SystemPlatformFacts;

impl PlatformFacts for SystemPlatformFacts {
    fn os(&self) -> &'static str {
        match std::env::consts::OS {
            "macos" => "darwin",
            "windows" => "win32",
            other => other,
        }
    }

    /// `process.getuid()`: the real uid, read through the absolute `/usr/bin/id -ru`;
    /// `None` where there is no such tool (Windows, as `getuid` is undefined there).
    fn uid(&self) -> Option<u32> {
        self.run("/usr/bin/id", &["-ru"])
            .ok()
            .and_then(|out| out.trim().parse().ok())
    }

    fn env_var(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }

    fn read_file(&self, path: &str) -> std::io::Result<String> {
        std::fs::read_to_string(path)
    }

    fn is_file(&self, path: &str) -> bool {
        std::fs::metadata(path)
            .map(|m| m.is_file())
            .unwrap_or(false)
    }

    /// `execFileSync` with a 5 s timeout: a failed start, a nonzero exit or a timeout is an
    /// error, never partial stdout.
    fn run(&self, command: &str, args: &[&str]) -> std::io::Result<String> {
        let mut child = std::process::Command::new(command);
        child.args(args);
        match crate::bounded_command::run_bounded(&mut child, std::time::Duration::from_secs(5)) {
            Some((status, out)) if status.success() => Ok(out),
            Some((status, _)) => Err(std::io::Error::other(format!(
                "{command} exited with {status}"
            ))),
            None => Err(std::io::Error::other(format!("{command} did not finish"))),
        }
    }
}

/// The system account facts.
pub struct SystemAccountFacts;

impl AccountFacts for SystemAccountFacts {
    fn record_home(&self) -> Option<String> {
        user_record_home(&SystemPlatformFacts)
    }

    fn homedir(&self) -> String {
        user_home_dir(&|key| std::env::var(key).ok(), SystemPlatformFacts.os())
    }

    fn prepare_lock_directory(&self, directory: &Path) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(directory)?;
        }
        #[cfg(not(unix))]
        {
            std::fs::create_dir_all(directory)?;
        }
        prove_writable(directory)
    }

    fn warn(&self, message: &str) {
        eprintln!("{message}");
    }
}

/// `accessSync(directory, W_OK)` without `access(2)`: create and remove a probe whose name
/// is unique to this process and call, so processes starting together never remove each
/// other's probe and misjudge a writable home.
fn prove_writable(directory: &Path) -> std::io::Result<()> {
    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce).map_err(std::io::Error::other)?;
    let suffix: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    let probe = directory.join(format!(".write-probe-{}-{suffix}", std::process::id()));
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)?;
    drop(file);
    std::fs::remove_file(&probe)
}

/// Names the lock home of a CLI child a test starts; read only in a process whose
/// credential store is a test stand-in.
pub const TEST_LOCK_HOME_ENV: &str = "OMO_TEST_CREDENTIAL_LOCK_HOME";

static TEST_SECRETS_MARKED: AtomicBool = AtomicBool::new(false);

/// The `Bun.secrets` stand-in marker: a production process never has it and ignores the
/// variable, so an override cannot put two processes of one OS user on different locks
/// (#12978).
#[doc(hidden)]
pub fn set_test_secrets_marked(marked: bool) {
    TEST_SECRETS_MARKED.store(marked, Ordering::Relaxed);
}

/// The lock home a test hands to the real CLI it starts as a child, honored only when the
/// process carries the test stand-in marker. A path absolute in either platform's form counts on
/// every host (`posix.isAbsolute || win32.isAbsolute`), never the host's own rule.
pub fn test_lock_home(env: &dyn Fn(&str) -> Option<String>, marked: bool) -> Option<String> {
    let home = env(TEST_LOCK_HOME_ENV)?;
    if !(home.starts_with('/') || is_win32_absolute(&home)) {
        return None;
    }
    if marked { Some(home) } else { None }
}

static FACTS: Mutex<Option<Arc<dyn AccountFacts>>> = Mutex::new(None);
static CHOSEN: Mutex<Option<String>> = Mutex::new(None);

fn facts() -> Arc<dyn AccountFacts> {
    FACTS
        .lock()
        .expect("facts mutex")
        .clone()
        .unwrap_or_else(|| Arc::new(SystemAccountFacts))
}

/// Where every process of this OS user meets on one credential lock, chosen once per
/// process (#12978).
pub fn account_home() -> String {
    let mut chosen = CHOSEN.lock().expect("chosen mutex");
    chosen
        .get_or_insert_with(|| {
            test_lock_home(
                &|k| std::env::var(k).ok(),
                TEST_SECRETS_MARKED.load(Ordering::Relaxed),
            )
            .unwrap_or_else(|| choose_lock_home(&*facts()))
        })
        .clone()
}

/// Test preloads and fixtures only; returns the facts it replaced, which a caller passes back
/// to restore them (`None` restores the system facts).
#[doc(hidden)]
pub fn use_account_facts(next: Option<Arc<dyn AccountFacts>>) -> Option<Arc<dyn AccountFacts>> {
    let previous = std::mem::replace(&mut *FACTS.lock().expect("facts mutex"), next);
    *CHOSEN.lock().expect("chosen mutex") = None;
    previous
}

/// omo `utils/home-directory.ts` `userHomeDir`: the home read from the environment on every
/// call the way Node's `os.homedir()` does — `USERPROFILE` on Windows, `HOME` elsewhere — and
/// the OS answer when that variable is unset or empty.
pub fn user_home_dir(env: &dyn Fn(&str) -> Option<String>, platform: &str) -> String {
    let key = if platform == "win32" {
        "USERPROFILE"
    } else {
        "HOME"
    };
    env(key).filter(|home| !home.is_empty()).unwrap_or_else(|| {
        dirs::home_dir()
            .map(|home| home.to_string_lossy().into_owned())
            .unwrap_or_default()
    })
}
