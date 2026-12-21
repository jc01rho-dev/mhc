//! omo `packages/account-core/src/state-file-store.ts`: the shared OmO sign-in at rest on a Linux
//! machine with no Secret Service (#7185b, "the Tailscale way", like `tailscaled.state`). The file is
//! the credential, so every read proves it is still private before using it, and a write never leaves a
//! partial or briefly readable file behind.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crate::account_home::account_home;

const ACCOUNT_STATE_DIR: &str = "account-state";
const GROUP_OR_WORLD: u32 = 0o077;

/// The file or its directory is not private to this user: it is never used and never written to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateFileRefusal {
    DirNotADirectory,
    DirOtherOwner,
    DirOpen,
    Symlink,
    NotAFile,
    OtherOwner,
    Open,
}

impl StateFileRefusal {
    /// The upstream code string, which the failure message carries.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::DirNotADirectory => "dir-not-a-directory",
            Self::DirOtherOwner => "dir-other-owner",
            Self::DirOpen => "dir-open",
            Self::Symlink => "symlink",
            Self::NotAFile => "not-a-file",
            Self::OtherOwner => "other-owner",
            Self::Open => "open",
        }
    }

    /// `the private sign-in file was refused (<code>)`, the whole of `StateFileRefused.message`.
    #[must_use]
    pub fn to_message(self) -> String {
        format!("the private sign-in file was refused ({})", self.code())
    }
}

#[derive(Debug)]
pub struct StateFileRefused(pub StateFileRefusal);

impl std::fmt::Display for StateFileRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.to_message())
    }
}

impl std::error::Error for StateFileRefused {}

#[must_use]
pub fn state_file_directory(home: &str) -> PathBuf {
    crate::account_home::omo_home_in(home).join(ACCOUNT_STATE_DIR)
}

#[must_use]
pub fn refusal_message(refusal: StateFileRefusal) -> String {
    refusal.to_message()
}

/// The directory's own entry (never followed): a real directory of this user nobody else can enter.
#[must_use]
pub fn dir_refusal(
    is_directory: bool,
    uid: Option<u32>,
    mode: u32,
    self_uid: u32,
) -> Option<StateFileRefusal> {
    if !is_directory {
        return Some(StateFileRefusal::DirNotADirectory);
    }
    if uid != Some(self_uid) {
        return Some(StateFileRefusal::DirOtherOwner);
    }
    if mode & GROUP_OR_WORLD != 0 {
        return Some(StateFileRefusal::DirOpen);
    }
    None
}

/// The opened file itself: a regular file of this user nobody else can read or write.
#[must_use]
pub fn file_refusal(
    is_file: bool,
    uid: Option<u32>,
    mode: u32,
    self_uid: u32,
) -> Option<StateFileRefusal> {
    if !is_file {
        return Some(StateFileRefusal::NotAFile);
    }
    if uid != Some(self_uid) {
        return Some(StateFileRefusal::OtherOwner);
    }
    if mode & GROUP_OR_WORLD != 0 {
        return Some(StateFileRefusal::Open);
    }
    None
}

#[cfg(unix)]
fn entry_facts(meta: &fs::Metadata) -> (Option<u32>, u32) {
    use std::os::unix::fs::MetadataExt;
    (Some(meta.uid()), meta.mode() & 0o7777)
}

#[cfg(not(unix))]
fn entry_facts(_meta: &fs::Metadata) -> (Option<u32>, u32) {
    (None, 0)
}

fn check_dir(dir: &Path, uid: u32) -> Result<bool, StateFileFailure> {
    let meta = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(StateFileFailure::Io(error)),
    };
    let (entry_uid, mode) = entry_facts(&meta);
    match dir_refusal(meta.is_dir(), entry_uid, mode, uid) {
        Some(refusal) => Err(StateFileFailure::Refused(StateFileRefused(refusal))),
        None => Ok(true),
    }
}

/// The file's text, `None` when there is none. It is opened without following a symlink and judged on
/// the open descriptor, so it cannot be swapped between the check and the read; `O_NONBLOCK` keeps a
/// FIFO from hanging the open.
fn read_state_file(dir: &Path, name: &str, uid: u32) -> Result<Option<String>, StateFileFailure> {
    if !check_dir(dir, uid)? {
        return Ok(None);
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = match options.open(dir.join(name)) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) if is_symlink_refusal(&error) => {
            return Err(StateFileFailure::Refused(StateFileRefused(
                StateFileRefusal::Symlink,
            )));
        }
        Err(error) => return Err(StateFileFailure::Io(error)),
    };
    let meta = file.metadata().map_err(StateFileFailure::Io)?;
    let (entry_uid, mode) = entry_facts(&meta);
    if let Some(refusal) = file_refusal(meta.is_file(), entry_uid, mode, uid) {
        return Err(StateFileFailure::Refused(StateFileRefused(refusal)));
    }
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(StateFileFailure::Io)?;
    Ok(Some(text))
}

#[derive(Debug)]
pub enum StateFileFailure {
    Refused(StateFileRefused),
    Io(std::io::Error),
}

#[cfg(unix)]
fn is_symlink_refusal(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(libc::ELOOP)
}

#[cfg(not(unix))]
fn is_symlink_refusal(_error: &std::io::Error) -> bool {
    false
}

/// Replaces the file atomically: a temp file created 0600 (never wider, whatever the umask) in the same
/// private dir, written and synced, then renamed over the old one, then the dir synced. A refused dir is
/// never written to.
pub fn write_state_file(
    dir: &Path,
    name: &str,
    contents: &str,
    uid: u32,
) -> Result<(), StateFileFailure> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir).map_err(StateFileFailure::Io)?;
    check_dir(dir, uid)?;
    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce)
        .map_err(|error| StateFileFailure::Io(std::io::Error::other(error)))?;
    let suffix: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    let temp = dir.join(format!(".{name}.{suffix}.tmp"));
    let written = (|| {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = options.open(&temp)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, dir.join(name))
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written.map_err(StateFileFailure::Io)?;
    // The rename is durable only once the directory entry is; a filesystem that cannot sync a directory
    // still renamed.
    if let Ok(directory) = fs::File::open(dir) {
        let _ = directory.sync_all();
    }
    Ok(())
}

/// A symlink in the file's place is unlinked itself, never followed to its target.
fn remove_state_file(dir: &Path, name: &str) -> std::io::Result<()> {
    match fs::remove_file(dir.join(name)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// The codec a store is built with.
pub struct StateFileCodec<T> {
    pub parse: fn(&str) -> T,
    pub serialize: fn(&T) -> String,
    pub amend: Option<fn(Option<&str>, &T) -> T>,
}

pub type StateFileLogger = Box<dyn Fn(&str)>;

/// `createStateFileStore`'s input.
pub struct StateFileStoreOptions<T> {
    /// The credential lock's origin: a same-origin key never removes another origin's file.
    pub api: String,
    pub name: String,
    /// The credential lock's home; the file sits beside the lock, so every process of this user meets on
    /// both.
    pub home: Option<String>,
    pub codec: StateFileCodec<T>,
    pub failure: Box<dyn Fn(String) -> crate::protocol::SignInError>,
    pub log: Option<StateFileLogger>,
}

/// One private state file: the stored text, its parse, and the writes under the credential lock.
pub struct StateFileStore<T> {
    api: String,
    name: String,
    home: String,
    directory: PathBuf,
    uid: u32,
    codec: StateFileCodec<T>,
    failure: Box<dyn Fn(String) -> crate::protocol::SignInError>,
    log: Box<dyn Fn(&str)>,
}

pub fn create_state_file_store<T: 'static>(options: StateFileStoreOptions<T>) -> StateFileStore<T> {
    let home = options.home.unwrap_or_else(account_home);
    StateFileStore {
        directory: state_file_directory(&home),
        api: options.api,
        name: options.name,
        home,
        uid: process_uid(),
        codec: options.codec,
        failure: options.failure,
        log: options
            .log
            .unwrap_or_else(|| Box::new(|line| eprintln!("{line}"))),
    }
}

impl<T> StateFileStore<T> {
    #[must_use]
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    #[must_use]
    pub fn home(&self) -> &str {
        &self.home
    }

    #[must_use]
    pub fn api(&self) -> &str {
        &self.api
    }

    /// The stored text as written, or `None` when there is none or it was refused (one line, never its
    /// content).
    pub fn text(&self) -> Result<Option<String>, crate::protocol::SignInError> {
        match read_state_file(&self.directory, &self.name, self.uid) {
            Ok(text) => Ok(text),
            Err(StateFileFailure::Refused(refusal)) => {
                (self.log)(&format!(
                    "omo: {refusal} in {} and is not used; this computer reads as signed out.",
                    self.directory.display()
                ));
                Ok(None)
            }
            Err(StateFileFailure::Io(error)) => Err((self.failure)(self.failed("read", &error))),
        }
    }

    fn failed(&self, operation: &str, error: &std::io::Error) -> String {
        format!(
            "omo: cannot {operation} the private sign-in file in {} ({}).",
            self.directory.display(),
            errno_code(error)
        )
    }

    pub fn read(&self) -> Result<Option<T>, crate::protocol::SignInError> {
        Ok(self.text()?.map(|stored| (self.codec.parse)(&stored)))
    }

    /// A read started now that never joins a coalesced read begun earlier. A file read never coalesces,
    /// so this is the same read.
    pub fn read_authoritative(&self) -> Result<Option<T>, crate::protocol::SignInError> {
        self.read()
    }

    /// True while any entry sits at the file's path, refused or not.
    #[must_use]
    pub fn present(&self) -> bool {
        fs::symlink_metadata(self.directory.join(&self.name)).is_ok()
    }

    pub fn write(&self, value: &T) -> Result<(), crate::protocol::SignInError> {
        let text = match self.codec.amend {
            Some(amend) => (self.codec.serialize)(&amend(self.text()?.as_deref(), value)),
            None => (self.codec.serialize)(value),
        };
        write_state_file(&self.directory, &self.name, &text, self.uid)
            .map_err(|error| (self.failure)(self.failed_parts("write", &error)))
    }

    fn failed_parts(&self, operation: &str, error: &StateFileFailure) -> String {
        match error {
            StateFileFailure::Refused(refusal) => format!(
                "omo: cannot {operation} the private sign-in file in {}: {refusal}.",
                self.directory.display()
            ),
            StateFileFailure::Io(error) => format!(
                "omo: cannot {operation} the private sign-in file in {} ({}).",
                self.directory.display(),
                errno_code(error)
            ),
        }
    }

    pub fn clear(&self) -> Result<(), crate::protocol::SignInError> {
        remove_state_file(&self.directory, &self.name)
            .map_err(|error| (self.failure)(self.failed("remove", &error)))
    }
}

fn errno_code(error: &std::io::Error) -> String {
    match error.raw_os_error() {
        Some(code) => format!("errno {code}"),
        None => "unknown".to_string(),
    }
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn process_uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail; it only returns this process's real uid.
    unsafe { libc::getuid() }
}

/// The uid every privacy check compares against.
#[must_use]
pub fn current_uid() -> u32 {
    process_uid()
}

/// `process.getuid?.() ?? -1`: a host that has no uid answers a value no entry matches.
#[cfg(not(unix))]
fn process_uid() -> u32 {
    u32::MAX
}
