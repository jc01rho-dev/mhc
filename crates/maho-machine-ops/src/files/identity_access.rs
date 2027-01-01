//! The device identity files, refused before any file effect (senpi `files/identity-access.ts`, senpi#7528).
//!
//! The identity is private key material: reading, listing, editing or overwriting it - directly, through a
//! symlink or hard link, or by a rotation or backup sibling of its name - is `policy_denied` with
//! `IDENTITY_FILE_REFUSED {name}`. The check is metadata only: a name is compared after canonicalization,
//! and an opened descriptor is compared by platform file identity, so no identity byte is read to decide.
//!
//! The file effect opens first and truncates only afterwards: a descriptor must be authorized before even a
//! destructive write.

use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::io::{self, Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::task_local;

use crate::cancel::CancellationToken;
use crate::errors::{MachineOpError, OpErrorCode};
#[cfg(windows)]
use crate::files::bounded_realpath::is_missing_path_error;
use crate::files::filesystem_answer::{
    FILESYSTEM_ANSWER_DEADLINE_MS, filesystem_answer_ms, lookup_answered,
};
use crate::files::identity_walk::{mounted_directory_aliases, path_equals};
use crate::policy::filesystem::canonicalize_filesystem_path;

/// Set by the device service on every process it launches: the absolute state dir it runs with.
pub const DEVICE_SERVICE_STATE_DIR_ENV: &str = "OMO_DEVICE_SERVICE_STATE_DIR";

/// The `$XDG_CONFIG_HOME` override of the vault config directory.
pub const XDG_CONFIG_HOME_ENV: &str = "XDG_CONFIG_HOME";

/// Prefix carried by policy-denied errors refusing access to a protected identity file or directory.
pub const IDENTITY_FILE_REFUSED: &str = "IDENTITY_FILE_REFUSED";

task_local! {
    /// The authenticated service's state directory for the current task, when a caller set one.
    static SERVICE_DIRECTORY: PathBuf;
}

/// Run `future` with the authenticated service's state directory set, if any: it adds protection and never
/// replaces the local roots (senpi `withDeviceIdentityDirectory`).
pub async fn with_device_identity_directory<F>(dir: Option<PathBuf>, future: F) -> F::Output
where
    F: Future,
{
    match dir {
        Some(dir) => SERVICE_DIRECTORY.scope(dir, future).await,
        None => future.await,
    }
}

fn service_directory() -> Option<PathBuf> {
    SERVICE_DIRECTORY.try_with(PathBuf::clone).ok()
}

fn home_directory_from(
    env_home: Option<OsString>,
    env_userprofile: Option<OsString>,
    os_home: Option<PathBuf>,
) -> Option<PathBuf> {
    #[cfg(windows)]
    let env = env_userprofile
        .filter(|value| !value.is_empty())
        .or_else(|| env_home.filter(|value| !value.is_empty()));
    #[cfg(not(windows))]
    let env = env_home
        .filter(|value| !value.is_empty())
        .or_else(|| env_userprofile.filter(|value| !value.is_empty()));
    env.map(PathBuf::from).or(os_home)
}

/// A home directory: `$HOME` (or `$USERPROFILE` on Windows), else the OS account's own home.
/// Never falls back to `"."`, which would drop the account's protection and misclassify `./.omo`.
fn home_directory() -> Option<PathBuf> {
    home_directory_from(
        std::env::var_os("HOME"),
        std::env::var_os("USERPROFILE"),
        dirs::home_dir(),
    )
}

#[cfg(test)]
tokio::task_local! {
    static TEST_HOME: Option<PathBuf>;
}

fn home_dir() -> Option<PathBuf> {
    #[cfg(test)]
    if let Ok(home) = TEST_HOME.try_with(Clone::clone) {
        return home;
    }
    home_directory()
}

/// The home that holds the identity files. Without one nobody can tell which files are protected, so every check
/// fails closed instead of protecting names below the working directory.
fn home() -> Result<PathBuf, MachineOpError> {
    home_dir().ok_or_else(|| {
        MachineOpError::policy_denied(format!(
            "{IDENTITY_FILE_REFUSED} no home directory was found, so the device identity files cannot be told from other files. Set HOME."
        ))
    })
}

/// `~/.omo`: it holds an identity file among the settings, skills, plans and worktrees every session works with.
pub(crate) fn shared_home() -> Result<PathBuf, MachineOpError> {
    Ok(crate::node_path::resolve(
        Path::new(""),
        &home()?.join(".omo"),
    ))
}

/// Every spelling of an identity file for this process: the home config, the vault config, the device
/// service state dir and the task-local service dir. Without a home the check cannot tell which files are
/// protected, so it is refused rather than left with no names.
pub fn identity_names() -> Result<Vec<PathBuf>, MachineOpError> {
    let mut names = Vec::new();
    let home = home()?;
    names.push(home.join(".omo").join("device-identity.json"));
    names.push(
        home.join(".omo")
            .join("device-service")
            .join("device-identity.json"),
    );
    names.push(home.join(".config").join("typevault").join("identity.json"));
    if let Some(omo_home) = std::env::var("OMO_HOME")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        let root =
            std::path::absolute(Path::new(&omo_home)).unwrap_or_else(|_| PathBuf::from(&omo_home));
        names.push(root.join("device-identity.json"));
        names.push(root.join("device-service").join("device-identity.json"));
    }
    if let Some(xdg) = std::env::var_os(XDG_CONFIG_HOME_ENV).filter(|value| !value.is_empty()) {
        names.push(PathBuf::from(xdg).join("typevault").join("identity.json"));
    }
    if let Some(state) =
        std::env::var_os(DEVICE_SERVICE_STATE_DIR_ENV).filter(|value| !value.is_empty())
    {
        names.push(PathBuf::from(state).join("device-identity.json"));
    }
    if let Some(service) = service_directory() {
        names.push(service.join("device-identity.json"));
    }
    Ok(names)
}

/// The directories holding identity files, whole: a walk never enters one.
pub fn identity_directories() -> Result<Vec<PathBuf>, MachineOpError> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for name in identity_names()? {
        let Some(dir) = crate::node_path::resolve(Path::new(""), &name)
            .parent()
            .map(Path::to_path_buf)
            .filter(|dir| !dir.as_os_str().is_empty())
        else {
            continue;
        };
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    Ok(dirs)
}

fn variant_regexes() -> &'static (Regex, Regex, Regex) {
    static REGEXES: OnceLock<(Regex, Regex, Regex)> = OnceLock::new();
    REGEXES.get_or_init(|| {
        let rotation = Regex::new(
            r"^(?:pending|tmp|bak|backup|old|prev(?:ious)?|rotat(?:e|ed|ion))(?:[.-].*)?$",
        );
        let stamped = Regex::new(r"^\d+[.-].*tmp$");
        let tmp = Regex::new(r"^\d+\.tmp$");
        match (rotation, stamped, tmp) {
            (Ok(rotation), Ok(stamped), Ok(tmp)) => (rotation, stamped, tmp),
            // The three sources are literals above: a compile error is a bug, and no name then matches.
            (Err(_), _, _) | (_, Err(_), _) | (_, _, Err(_)) => (
                Regex::new("$^").expect("a never-matching literal"),
                Regex::new("$^").expect("a never-matching literal"),
                Regex::new("$^").expect("a never-matching literal"),
            ),
        }
    })
}

/// Whether `name` is a rotation, backup or temporary sibling of an identity file called `base`.
/// Compared ASCII-case-insensitively so differently cased siblings on APFS/NTFS never slip past.
pub(crate) fn variant(name: &str, base: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let base = base.to_ascii_lowercase();
    let device = base == "device-identity.json";
    let stem = if device {
        "device-identity"
    } else {
        "identity"
    };
    if device && name == "device-identity.pending" {
        return true;
    }
    let suffix: &str = if let Some(rest) = name.strip_prefix(&format!("{base}.")) {
        rest
    } else {
        name.strip_prefix(&format!("{stem}.")).unwrap_or_default()
    };
    let (rotation, stamped, tmp) = variant_regexes();
    rotation.is_match(suffix)
        || stamped.is_match(suffix)
        || tmp.is_match(suffix)
        || name == format!("{base}~")
}

fn abort_if_cancelled(signal: Option<&CancellationToken>) -> Result<(), MachineOpError> {
    if signal.is_some_and(CancellationToken::is_cancelled) {
        Err(MachineOpError::aborted())
    } else {
        Ok(())
    }
}

async fn read_linux_mountinfo(
    signal: Option<&CancellationToken>,
    deadline_ms: u64,
) -> Result<Option<String>, MachineOpError> {
    abort_if_cancelled(signal)?;
    if cfg!(target_os = "linux") {
        let path = Path::new("/proc/self/mountinfo");
        match filesystem_answer_ms(tokio::fs::read_to_string(path), path, signal, deadline_ms).await
        {
            Ok(text) => Ok(Some(text)),
            Err(error)
                if error.is_filesystem_not_answering() || error.code == OpErrorCode::Aborted =>
            {
                Err(error)
            }
            Err(_) => Ok(None),
        }
    } else {
        Ok(None)
    }
}

pub(crate) async fn canonicalize_answered(
    path: &Path,
    signal: Option<&CancellationToken>,
    deadline_ms: u64,
) -> Result<PathBuf, MachineOpError> {
    let lookup = async { Ok::<_, io::Error>(canonicalize_filesystem_path(path).await) };
    lookup_answered(lookup, path, signal, deadline_ms).await??
}

async fn identity_bases_with_mounts(
    mountinfo: Option<&str>,
    signal: Option<&CancellationToken>,
    deadline_ms: u64,
) -> Result<Vec<PathBuf>, MachineOpError> {
    abort_if_cancelled(signal)?;
    let mut bases: Vec<PathBuf> = Vec::new();
    for base in identity_names()? {
        if !bases.contains(&base) {
            bases.push(base);
        }
    }
    let Some(mountinfo) = mountinfo.filter(|text| !text.is_empty()) else {
        return Ok(bases);
    };
    let originals = bases.clone();
    for base in originals {
        let (Some(dir), Some(file_name)) = (base.parent(), base.file_name()) else {
            continue;
        };
        let canonical_dir = match canonicalize_answered(dir, signal, deadline_ms).await {
            Ok(path) => path,
            Err(error)
                if error.code == OpErrorCode::PermissionDenied || is_symlink_loop_error(&error) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        for alias_dir in mounted_directory_aliases(&canonical_dir, mountinfo) {
            let alias_base = alias_dir.join(file_name);
            if !bases.contains(&alias_base) {
                bases.push(alias_base);
            }
        }
    }
    Ok(bases)
}

fn directory_scan_may_skip(error: &MachineOpError) -> bool {
    !error.is_filesystem_not_answering()
        && matches!(
            error.code,
            OpErrorCode::NotFound | OpErrorCode::PermissionDenied
        )
}

/// Every name that must be refused for `target`, the identity files themselves, the pending file, the
/// target's own identity-shaped spelling, bind-mount coordinates on Linux, and - when
/// `include_rotations` - every rotation sibling found by directory entry (a hard link need not
/// resemble the identity at all).
async fn protected_names_with_mountinfo(
    target: &Path,
    include_rotations: bool,
    mountinfo: Option<&str>,
    signal: Option<&CancellationToken>,
    deadline_ms: u64,
) -> Result<Vec<PathBuf>, MachineOpError> {
    abort_if_cancelled(signal)?;
    let requested_os: Option<&OsStr> = target.file_name();
    let requested_lossy = requested_os
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut names: Vec<PathBuf> = Vec::new();
    for base in identity_bases_with_mounts(mountinfo, signal, deadline_ms).await? {
        names.push(base.clone());
        let dir = base.parent().map(Path::to_path_buf).unwrap_or_default();
        let name = base
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if name.eq_ignore_ascii_case("device-identity.json") {
            names.push(dir.join("device-identity.pending"));
        }
        if let Some(requested_os) = requested_os
            && variant(&requested_lossy, &name)
        {
            names.push(dir.join(requested_os));
        }
        if !include_rotations {
            continue;
        }
        let mut entries = match filesystem_answer_ms(
            tokio::fs::read_dir(&dir),
            &dir,
            signal,
            deadline_ms,
        )
        .await
        {
            Ok(entries) => entries,
            Err(error) if directory_scan_may_skip(&error) => continue,
            Err(error) => return Err(error),
        };
        while let Some(entry) =
            filesystem_answer_ms(entries.next_entry(), &dir, signal, deadline_ms).await?
        {
            let entry_os = entry.file_name();
            let entry_lossy = entry_os.to_string_lossy();
            if requested_os != Some(entry_os.as_os_str()) && variant(&entry_lossy, &name) {
                names.push(dir.join(entry_os));
            }
        }
    }
    Ok(names)
}

/// Every identity-shaped name, for a native search helper that takes path globs: each as written and by its
/// canonical directory, the spelling a walk meets when the home is reached through a link.
pub async fn identity_files_for_native_search() -> Result<Vec<PathBuf>, MachineOpError> {
    let signal: Option<&CancellationToken> = None;
    let deadline_ms = FILESYSTEM_ANSWER_DEADLINE_MS;
    let mountinfo = read_linux_mountinfo(signal, deadline_ms).await?;
    let mut files = protected_names_with_mountinfo(
        Path::new(""),
        true,
        mountinfo.as_deref(),
        signal,
        deadline_ms,
    )
    .await?;
    let count = files.len();
    for index in 0..count {
        let (Some(dir), Some(name)) = (files[index].parent(), files[index].file_name()) else {
            continue;
        };
        let dir = dir.to_path_buf();
        let name = name.to_os_string();
        match canonicalize_answered(&dir, signal, deadline_ms).await {
            Ok(canonical_dir) => {
                let canonical = canonical_dir.join(name);
                if !files.contains(&canonical) {
                    files.push(canonical);
                }
            }
            // Loose identity policy (identity_walk::loose_identity_files): a directory that cannot be
            // normalized (PermissionDenied/NotFound/...) keeps the spelling it was written with; only a
            // filesystem that stops answering or an aborted call propagates.
            Err(error)
                if error.is_filesystem_not_answering() || error.code == OpErrorCode::Aborted =>
            {
                return Err(error);
            }
            Err(_) => continue,
        }
    }
    let mut unique: Vec<PathBuf> = Vec::with_capacity(files.len());
    for file in files {
        if !unique.contains(&file) {
            unique.push(file);
        }
    }
    Ok(unique)
}

/// Platform file identity: `(dev, ino)` on Unix, `(volume_serial_number, file_index)` via
/// `GetFileInformationByHandle` on Windows. Never compared by length or timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileIdentity {
    volume: u64,
    index: u64,
}

impl FileIdentity {
    #[cfg(unix)]
    pub(crate) fn from_metadata(info: &std::fs::Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            volume: info.dev(),
            index: info.ino(),
        })
    }
    #[cfg(not(unix))]
    pub(crate) fn from_metadata(_info: &std::fs::Metadata) -> Option<Self> {
        None
    }
}

#[cfg(unix)]
async fn file_identity_of_path(
    path: &Path,
    signal: Option<&CancellationToken>,
    deadline_ms: u64,
) -> Result<Option<FileIdentity>, MachineOpError> {
    match filesystem_answer_ms(tokio::fs::metadata(path), path, signal, deadline_ms).await {
        Ok(info) => Ok(FileIdentity::from_metadata(&info)),
        Err(error) if error.is_filesystem_not_answering() => Err(error),
        Err(error)
            if error.code == OpErrorCode::NotFound
                || error.code == OpErrorCode::PermissionDenied =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}
#[cfg(unix)]
async fn file_identity_of_open(
    file: &tokio::fs::File,
    path: &Path,
    signal: Option<&CancellationToken>,
    deadline_ms: u64,
) -> Result<Option<FileIdentity>, MachineOpError> {
    let info = filesystem_answer_ms(file.metadata(), path, signal, deadline_ms).await?;
    Ok(FileIdentity::from_metadata(&info))
}

/// The volume serial number and the file index behind an open Windows handle.
#[cfg(windows)]
pub fn windows_file_id(file: &std::fs::File) -> io::Result<(u64, u64)> {
    let info = winapi_util::file::information(file)?;
    Ok((info.volume_serial_number(), info.file_index()))
}

#[cfg(windows)]
fn windows_identity_for_file(file: &std::fs::File) -> io::Result<FileIdentity> {
    let (volume, index) = windows_file_id(file)?;
    Ok(FileIdentity { volume, index })
}

#[cfg(windows)]
fn windows_identity_for_path(path: &Path) -> io::Result<FileIdentity> {
    use std::os::windows::fs::OpenOptionsExt;
    // Metadata-only access (0) with FILE_FLAG_BACKUP_SEMANTICS opens files and directories without
    // requiring read/write rights, sharing full access so concurrent operations are unaffected.
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_SHARE_ALL: u32 = 0x1 | 0x2 | 0x4;
    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .share_mode(FILE_SHARE_ALL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    windows_identity_for_file(&file)
}

#[cfg(windows)]
async fn file_identity_of_path(
    path: &Path,
    signal: Option<&CancellationToken>,
    deadline_ms: u64,
) -> Result<Option<FileIdentity>, MachineOpError> {
    let owned = path.to_path_buf();
    let lookup = async move {
        let join = tokio::task::spawn_blocking(move || windows_identity_for_path(&owned));
        match join.await {
            Ok(result) => result,
            Err(error) => Err(io::Error::other(format!(
                "file identity lookup failed: {error}"
            ))),
        }
    };
    match lookup_answered(lookup, path, signal, deadline_ms).await {
        Ok(Ok(identity)) => Ok(Some(identity)),
        Ok(Err(error))
            if is_missing_path_error(&error) || error.kind() == io::ErrorKind::PermissionDenied =>
        {
            Ok(None)
        }
        Ok(Err(error)) => Err(error.into()),
        Err(error) => Err(error),
    }
}

#[cfg(windows)]
async fn file_identity_of_open(
    file: &tokio::fs::File,
    path: &Path,
    signal: Option<&CancellationToken>,
    deadline_ms: u64,
) -> Result<Option<FileIdentity>, MachineOpError> {
    let std_file = filesystem_answer_ms(file.try_clone(), path, signal, deadline_ms)
        .await?
        .into_std()
        .await;
    let lookup = async move {
        let join = tokio::task::spawn_blocking(move || windows_identity_for_file(&std_file));
        match join.await {
            Ok(result) => result,
            Err(error) => Err(io::Error::other(format!(
                "file identity lookup failed: {error}"
            ))),
        }
    };
    match lookup_answered(lookup, path, signal, deadline_ms).await {
        Ok(Ok(identity)) => Ok(Some(identity)),
        Ok(Err(error)) => Err(error.into()),
        Err(machine_error) => Err(machine_error),
    }
}

#[cfg(not(any(unix, windows)))]
async fn file_identity_of_path(
    _path: &Path,
    _signal: Option<&CancellationToken>,
    _deadline_ms: u64,
) -> Result<Option<FileIdentity>, MachineOpError> {
    Ok(None)
}

#[cfg(not(any(unix, windows)))]
async fn file_identity_of_open(
    _file: &tokio::fs::File,
    _path: &Path,
    _signal: Option<&CancellationToken>,
    _deadline_ms: u64,
) -> Result<Option<FileIdentity>, MachineOpError> {
    Ok(None)
}

/// Whether `path` and `other` name one existing file: other spellings of one name, or links to it.
pub async fn is_same_file(path: &Path, other: &Path) -> Result<bool, MachineOpError> {
    let signal: Option<&CancellationToken> = None;
    let Some(identity) = file_identity_of_path(path, signal, FILESYSTEM_ANSWER_DEADLINE_MS).await?
    else {
        return Ok(false);
    };
    match file_identity_of_path(other, signal, FILESYSTEM_ANSWER_DEADLINE_MS).await {
        Ok(Some(other_identity)) => Ok(identity == other_identity),
        Ok(None) => Ok(false),
        Err(error) if error.code == OpErrorCode::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub(crate) fn refused(name: &Path) -> MachineOpError {
    MachineOpError::policy_denied(format!("{IDENTITY_FILE_REFUSED} {}", name.display()))
}

pub(crate) fn is_symlink_loop_error(error: &MachineOpError) -> bool {
    if error.code != OpErrorCode::IoError {
        return false;
    }
    let lower = error.message.to_ascii_lowercase();
    lower.contains("eloop") || lower.contains("too many levels of symbolic links")
}

struct ProtectedBase {
    dir: PathBuf,
    base_name: String,
    resolved_dir: PathBuf,
    canonical_dir: Option<PathBuf>,
}

struct ProtectedEntry {
    name: PathBuf,
    resolved: PathBuf,
    canonical: Option<PathBuf>,
    identity: Option<FileIdentity>,
}

/// One loaded view of the protected identity files (names, canonical spellings, and platform file
/// identities), reused across every entry of a single `glob`, `list`, or `grep` call.
pub(crate) struct IdentitySnapshot {
    bases: Vec<ProtectedBase>,
    entries: Vec<ProtectedEntry>,
}

impl IdentitySnapshot {
    pub(crate) async fn load_with_signal(
        signal: Option<&CancellationToken>,
        deadline_ms: u64,
    ) -> Result<Self, MachineOpError> {
        abort_if_cancelled(signal)?;
        let mountinfo = read_linux_mountinfo(signal, deadline_ms).await?;
        Self::load_with_mountinfo_signal(true, mountinfo.as_deref(), signal, deadline_ms).await
    }

    #[cfg(all(test, unix))]
    async fn load_with_mountinfo(
        include_rotations: bool,
        mountinfo: Option<&str>,
    ) -> Result<Self, MachineOpError> {
        Self::load_with_mountinfo_signal(
            include_rotations,
            mountinfo,
            None,
            FILESYSTEM_ANSWER_DEADLINE_MS,
        )
        .await
    }

    async fn load_with_mountinfo_signal(
        include_rotations: bool,
        mountinfo: Option<&str>,
        signal: Option<&CancellationToken>,
        deadline_ms: u64,
    ) -> Result<Self, MachineOpError> {
        abort_if_cancelled(signal)?;
        let raw_bases = identity_bases_with_mounts(mountinfo, signal, deadline_ms).await?;
        let mut bases = Vec::with_capacity(raw_bases.len());
        let mut entries = Vec::new();
        for base in raw_bases {
            let dir = base.parent().map(Path::to_path_buf).unwrap_or_default();
            let base_name = base
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let resolved_dir = crate::node_path::resolve(Path::new(""), &dir);
            let canonical_dir = match canonicalize_answered(&dir, signal, deadline_ms).await {
                Ok(path) => Some(path),
                Err(error)
                    if error.code == OpErrorCode::PermissionDenied
                        || is_symlink_loop_error(&error) =>
                {
                    None
                }
                Err(error) => return Err(error),
            };
            bases.push(ProtectedBase {
                dir: dir.clone(),
                base_name: base_name.clone(),
                resolved_dir,
                canonical_dir,
            });
            let mut dir_names = vec![base];
            if base_name.eq_ignore_ascii_case("device-identity.json") {
                dir_names.push(dir.join("device-identity.pending"));
            }
            if include_rotations {
                match filesystem_answer_ms(tokio::fs::read_dir(&dir), &dir, signal, deadline_ms)
                    .await
                {
                    Ok(mut dir_entries) => {
                        while let Some(entry) = filesystem_answer_ms(
                            dir_entries.next_entry(),
                            &dir,
                            signal,
                            deadline_ms,
                        )
                        .await?
                        {
                            let entry_os = entry.file_name();
                            if variant(&entry_os.to_string_lossy(), &base_name) {
                                let path = dir.join(entry_os);
                                if !dir_names.contains(&path) {
                                    dir_names.push(path);
                                }
                            }
                        }
                    }
                    Err(error) if directory_scan_may_skip(&error) => {}
                    Err(error) => return Err(error),
                }
            }
            for name in dir_names {
                let resolved = crate::node_path::resolve(Path::new(""), &name);
                let canonical = match canonicalize_answered(&name, signal, deadline_ms).await {
                    Ok(path) => Some(path),
                    Err(error)
                        if error.code == OpErrorCode::PermissionDenied
                            || is_symlink_loop_error(&error) =>
                    {
                        None
                    }
                    Err(error) => return Err(error),
                };
                let identity = file_identity_of_path(&name, signal, deadline_ms).await?;
                entries.push(ProtectedEntry {
                    name,
                    resolved,
                    canonical,
                    identity,
                });
            }
        }
        Ok(Self { bases, entries })
    }

    async fn check_canonical(
        &self,
        canonical: &Path,
        target_identity: Option<FileIdentity>,
        signal: Option<&CancellationToken>,
        deadline_ms: u64,
    ) -> Result<(), MachineOpError> {
        abort_if_cancelled(signal)?;
        if let Some(requested_os) = canonical.file_name() {
            let requested_lossy = requested_os.to_string_lossy();
            for base in &self.bases {
                if !variant(&requested_lossy, &base.base_name) {
                    continue;
                }
                let candidate = base.dir.join(requested_os);
                if path_equals(&base.resolved_dir.join(requested_os), canonical)
                    || base
                        .canonical_dir
                        .as_ref()
                        .is_some_and(|dir| path_equals(&dir.join(requested_os), canonical))
                {
                    return Err(refused(&candidate));
                }
                match canonicalize_answered(&candidate, signal, deadline_ms).await {
                    Ok(candidate_canonical) if path_equals(&candidate_canonical, canonical) => {
                        return Err(refused(&candidate));
                    }
                    Ok(_) => {}
                    Err(error)
                        if error.code == OpErrorCode::PermissionDenied
                            || is_symlink_loop_error(&error) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        for entry in &self.entries {
            if path_equals(&entry.resolved, canonical)
                || entry
                    .canonical
                    .as_ref()
                    .is_some_and(|entry_canonical| path_equals(entry_canonical, canonical))
            {
                return Err(refused(&entry.name));
            }
            if let (Some(target_id), Some(entry_id)) = (target_identity, entry.identity)
                && target_id == entry_id
            {
                return Err(refused(&entry.name));
            }
        }
        Ok(())
    }

    async fn check_path_with_identity_signal(
        &self,
        path: &Path,
        opened: Option<FileIdentity>,
        signal: Option<&CancellationToken>,
        deadline_ms: u64,
    ) -> Result<(), MachineOpError> {
        abort_if_cancelled(signal)?;
        let canonical = canonicalize_answered(path, signal, deadline_ms).await?;
        let target_identity = match opened {
            Some(identity) => Some(identity),
            None => file_identity_of_path(&canonical, signal, deadline_ms).await?,
        };
        self.check_canonical(&canonical, target_identity, signal, deadline_ms)
            .await
    }

    pub(crate) async fn check_path_with_signal(
        &self,
        path: &Path,
        signal: Option<&CancellationToken>,
        deadline_ms: u64,
    ) -> Result<(), MachineOpError> {
        self.check_path_with_identity_signal(path, None, signal, deadline_ms)
            .await
    }

    #[cfg(all(test, unix))]
    pub(crate) async fn check_path(&self, path: &Path) -> Result<(), MachineOpError> {
        self.check_path_with_identity_signal(path, None, None, FILESYSTEM_ANSWER_DEADLINE_MS)
            .await
    }
}

/// Metadata only. Volume semantics, not the platform name, decide case and aliases: the target and every
/// protected name are canonicalized before they are compared
/// (senpi `checkIdentityAccess(path, opened?)`).
pub async fn check_identity_access(path: &Path) -> Result<(), MachineOpError> {
    check_identity_access_with_identity(path, None).await
}

pub(crate) async fn check_identity_access_with_identity(
    path: &Path,
    opened: Option<FileIdentity>,
) -> Result<(), MachineOpError> {
    check_identity_access_with_identity_signal(path, opened, None, FILESYSTEM_ANSWER_DEADLINE_MS)
        .await
}

pub(crate) async fn check_identity_access_with_signal(
    path: &Path,
    signal: Option<&CancellationToken>,
    deadline_ms: u64,
) -> Result<(), MachineOpError> {
    check_identity_access_with_identity_signal(path, None, signal, deadline_ms).await
}

pub(crate) async fn check_identity_access_with_identity_signal(
    path: &Path,
    opened: Option<FileIdentity>,
    signal: Option<&CancellationToken>,
    deadline_ms: u64,
) -> Result<(), MachineOpError> {
    abort_if_cancelled(signal)?;
    let canonical = canonicalize_answered(path, signal, deadline_ms).await?;
    let target_identity = match opened {
        Some(identity) => Some(identity),
        None => file_identity_of_path(&canonical, signal, deadline_ms).await?,
    };
    let mountinfo = read_linux_mountinfo(signal, deadline_ms).await?;
    let snapshot = IdentitySnapshot::load_with_mountinfo_signal(
        target_identity.is_some(),
        mountinfo.as_deref(),
        signal,
        deadline_ms,
    )
    .await?;
    snapshot
        .check_canonical(&canonical, target_identity, signal, deadline_ms)
        .await
}

/// Read a whole file as UTF-8 text, through an authorized descriptor.
pub async fn read_tool_text(path: &Path) -> Result<String, MachineOpError> {
    let mut file = open_tool_file(path, ToolFileOpen::read()).await?;
    let mut text = String::new();
    file.read_to_string(&mut text).await?;
    Ok(text)
}

/// How a tool file is opened: what senpi passes as `flags`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolFileOpen {
    pub read: bool,
    pub write: bool,
    pub create: bool,
}

impl ToolFileOpen {
    /// `O_RDONLY`.
    pub const fn read() -> Self {
        Self {
            read: true,
            write: false,
            create: false,
        }
    }

    /// `O_WRONLY | O_CREAT`: a whole-file write that truncates only after the descriptor is authorized.
    pub const fn write() -> Self {
        Self {
            read: false,
            write: true,
            create: true,
        }
    }

    /// `O_RDWR | O_CREAT`: a ranged write.
    pub const fn read_write() -> Self {
        Self {
            read: true,
            write: true,
            create: true,
        }
    }
}

/// Open `path` only once the identity guard authorized both the path and the descriptor it returned.
/// Never `O_TRUNC`: the descriptor is authorized before even a destructive write, so truncation is the
/// caller's next step (senpi `openToolFile`).
pub async fn open_tool_file(
    path: &Path,
    options: ToolFileOpen,
) -> Result<tokio::fs::File, MachineOpError> {
    open_tool_file_with_signal(path, options, None, FILESYSTEM_ANSWER_DEADLINE_MS).await
}

/// Signal- and deadline-aware variant of [`open_tool_file`]. The open itself is bounded by `deadline_ms` and
/// released when `signal` is cancelled, and the identity checks before and after it honor the same bound;
/// a handle the filesystem hands over after the call gave up is dropped (closed) on the blocking pool. The
/// public [`open_tool_file`] keeps its signature and uses the default deadline with no signal.
pub async fn open_tool_file_with_signal(
    path: &Path,
    options: ToolFileOpen,
    signal: Option<&CancellationToken>,
    deadline_ms: u64,
) -> Result<tokio::fs::File, MachineOpError> {
    check_identity_access_with_identity_signal(path, None, signal, deadline_ms).await?;
    let mut opts = tokio::fs::OpenOptions::new();
    opts.read(options.read)
        .write(options.write)
        .create(options.create)
        .truncate(false);
    let file = filesystem_answer_ms(opts.open(path), path, signal, deadline_ms).await?;
    let identity = file_identity_of_open(&file, path, signal, deadline_ms).await?;
    match check_identity_access_with_identity_signal(path, identity, signal, deadline_ms).await {
        Ok(()) => Ok(file),
        Err(error) => {
            drop(file);
            Err(error)
        }
    }
}

pub(crate) async fn open_tool_file_with_snapshot(
    path: &Path,
    options: ToolFileOpen,
    snapshot: &IdentitySnapshot,
    signal: Option<&CancellationToken>,
    deadline_ms: u64,
) -> Result<tokio::fs::File, MachineOpError> {
    snapshot
        .check_path_with_identity_signal(path, None, signal, deadline_ms)
        .await?;
    let mut opts = tokio::fs::OpenOptions::new();
    opts.read(options.read)
        .write(options.write)
        .create(options.create)
        .truncate(false);
    let file = filesystem_answer_ms(opts.open(path), path, signal, deadline_ms).await?;
    let identity = file_identity_of_open(&file, path, signal, deadline_ms).await?;
    match snapshot
        .check_path_with_identity_signal(path, identity, signal, deadline_ms)
        .await
    {
        Ok(()) => Ok(file),
        Err(error) => {
            drop(file);
            Err(error)
        }
    }
}

/// Replace the file's contents with `bytes`, like `fs::write`. The open does not truncate: the descriptor
/// is authorized first, so a write whose open the filesystem answers only after the call gave up cannot
/// empty the file (senpi `writeWhole`). The file is rewritten in place; a write that fails puts the old content
/// back, as far as the file could be read.
pub async fn write_whole(path: &Path, bytes: &[u8]) -> Result<(), MachineOpError> {
    write_whole_with_signal(path, bytes, None, FILESYSTEM_ANSWER_DEADLINE_MS).await
}

/// Signal- and deadline-aware variant of [`write_whole`]. The open does not truncate: a write whose open the
/// filesystem answers only after the call gave up cannot empty the file, since truncation waits for the
/// authorized handle. The public [`write_whole`] keeps its signature and uses the default deadline with no
/// signal.
pub async fn write_whole_with_signal(
    path: &Path,
    bytes: &[u8],
    signal: Option<&CancellationToken>,
    deadline_ms: u64,
) -> Result<(), MachineOpError> {
    // One handle reads the bytes about to be overwritten and writes them, so both are the same file.
    let opened =
        open_tool_file_with_signal(path, ToolFileOpen::read_write(), signal, deadline_ms).await;
    let (mut file, readable) = match opened {
        Ok(file) => (file, true),
        // A file the user may write but not read has no copy of the old content.
        Err(error) if error.io_kind == Some(io::ErrorKind::PermissionDenied) => {
            let options = ToolFileOpen::write();
            let file = open_tool_file_with_signal(path, options, signal, deadline_ms).await?;
            (file, false)
        }
        Err(error) => return Err(error),
    };
    abort_if_cancelled(signal)?;
    let info = file.metadata().await?;
    if !info.is_file() {
        file.set_len(0).await?;
        file.write_all(bytes).await?;
        file.flush().await?;
        return Ok(());
    }
    let mut file = file.into_std().await;
    let (old_len, bytes, signal) = (info.len(), bytes.to_vec(), signal.cloned());
    // One blocking task: a dropped call cannot stop between the overwrite and the rollback.
    tokio::task::spawn_blocking(move || {
        rewrite_file(&mut file, old_len, &bytes, readable, signal.as_ref())
    })
    .await
    .map_err(io::Error::other)?
}

/// [`replace_contents`] on a regular file of `old_len` bytes, keeping what it overwrites when `file` can be read.
fn rewrite_file(
    file: &mut std::fs::File,
    old_len: u64,
    bytes: &[u8],
    readable: bool,
    signal: Option<&CancellationToken>,
) -> Result<(), MachineOpError> {
    let previous = if readable {
        let mut previous = Vec::new();
        (&*file)
            .take(overwritten_len(old_len, bytes.len()) as u64)
            .read_to_end(&mut previous)?;
        Some(previous)
    } else {
        None
    };
    abort_if_cancelled(signal)?;
    replace_contents(file, old_len, bytes, previous.as_deref())?;
    Ok(())
}

/// How many of the old bytes a rewrite overwrites.
fn overwritten_len(old_len: u64, new_len: usize) -> usize {
    usize::try_from(old_len).map_or(new_len, |old_len| old_len.min(new_len))
}

/// The file operations of an in-place rewrite, so that a test can make one of them fail.
trait RewritableFile {
    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()>;
    fn resize(&mut self, len: u64) -> io::Result<()>;
}

impl RewritableFile for std::fs::File {
    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.seek(io::SeekFrom::Start(offset))?;
        self.write_all(bytes)
    }

    fn resize(&mut self, len: u64) -> io::Result<()> {
        self.set_len(len)
    }
}

/// Makes `bytes` the content of a file of `old_len` bytes without emptying it first. The part that makes the file longer
/// is written before anything is overwritten, so a full disk or quota leaves the old content as it was. A later failure
/// writes `previous`, the old bytes that were overwritten, back and restores the old length.
fn replace_contents(
    file: &mut impl RewritableFile,
    old_len: u64,
    bytes: &[u8],
    previous: Option<&[u8]>,
) -> io::Result<()> {
    let (head, tail) = bytes.split_at(overwritten_len(old_len, bytes.len()));
    if !tail.is_empty()
        && let Err(error) = file.write_at(old_len, tail)
    {
        return Err(match file.resize(old_len) {
            Ok(()) => error,
            Err(restore) => unrestored(&error, &restore),
        });
    }
    let written = file
        .write_at(0, head)
        .and_then(|()| file.resize(bytes.len() as u64));
    let Err(error) = written else {
        return Ok(());
    };
    let restored = previous
        .map_or(Ok(()), |previous| file.write_at(0, previous))
        .and_then(|()| file.resize(old_len));
    Err(match (restored, previous) {
        (Ok(()), Some(_)) => error,
        (Ok(()), None) => unrestored(&error, &io::Error::other("the file cannot be read")),
        (Err(restore), _) => unrestored(&error, &restore),
    })
}

fn unrestored(error: &io::Error, restore: &io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("{error}; the old content could not be put back: {restore}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file on a disk with room for `capacity` bytes. The writes and resizes named by their number fail; a failing
    /// write stops half way.
    struct FlakyFile {
        content: Vec<u8>,
        capacity: usize,
        writes: usize,
        failing_writes: &'static [usize],
        resizes: usize,
        failing_resizes: &'static [usize],
    }

    impl FlakyFile {
        fn new(content: &[u8]) -> Self {
            Self {
                content: content.to_vec(),
                capacity: usize::MAX,
                writes: 0,
                failing_writes: &[],
                resizes: 0,
                failing_resizes: &[],
            }
        }

        /// Rewrites the file as `rewrite_file` does, with the copy of only the bytes that get overwritten.
        fn rewrite(&mut self, new: &[u8], readable: bool) -> io::Result<()> {
            let old = self.content.clone();
            let previous = readable.then(|| &old[..overwritten_len(old.len() as u64, new.len())]);
            replace_contents(self, old.len() as u64, new, previous)
        }
    }

    impl RewritableFile for FlakyFile {
        fn write_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
            self.writes += 1;
            let start = usize::try_from(offset).expect("offset");
            let fails = self.failing_writes.contains(&self.writes);
            let wanted = if fails { bytes.len() / 2 } else { bytes.len() };
            let room = wanted.min(self.capacity.saturating_sub(start));
            if self.content.len() < start + room {
                self.content.resize(start + room, 0);
            }
            self.content[start..start + room].copy_from_slice(&bytes[..room]);
            if fails || room < bytes.len() {
                return Err(io::Error::other("write failed"));
            }
            Ok(())
        }

        fn resize(&mut self, len: u64) -> io::Result<()> {
            self.resizes += 1;
            if self.failing_resizes.contains(&self.resizes) {
                return Err(io::Error::other("resize failed"));
            }
            self.content
                .resize(usize::try_from(len).expect("length"), 0);
            Ok(())
        }
    }

    const OLD: &[u8] = b"old content\r\n";
    const LONGER: &[u8] = b"a much longer new content\r\n";
    const SHORTER: &[u8] = b"new\n";

    #[test]
    fn a_failed_rewrite_leaves_the_old_content() {
        let flaky = |capacity, failing_writes, failing_resizes| FlakyFile {
            capacity,
            failing_writes,
            failing_resizes,
            ..FlakyFile::new(OLD)
        };
        for (case, new, mut file) in [
            ("disk full", LONGER, flaky(OLD.len() + 2, &[], &[])),
            ("tail write", LONGER, flaky(usize::MAX, &[1], &[])),
            (
                "head write after growth",
                LONGER,
                flaky(usize::MAX, &[2], &[]),
            ),
            (
                "head write of a shorter file",
                SHORTER,
                flaky(usize::MAX, &[1], &[]),
            ),
            ("resize after growth", LONGER, flaky(usize::MAX, &[], &[1])),
            (
                "resize of a shorter file",
                SHORTER,
                flaky(usize::MAX, &[], &[1]),
            ),
        ] {
            let error = file.rewrite(new, true).expect_err("the rewrite fails");
            assert_eq!(file.content, OLD, "{case}");
            assert!(!error.to_string().contains("put back"), "{case}: {error}");
        }
    }

    #[test]
    fn a_rewrite_that_cannot_be_undone_says_so() {
        type Case = (
            &'static str,
            &'static [u8],
            &'static [usize],
            &'static [usize],
            bool,
        );
        let cases: [Case; 4] = [
            ("tail cannot be cut off", LONGER, &[1], &[1], true),
            ("old bytes cannot be written", LONGER, &[2, 3], &[], true),
            ("old length cannot be restored", SHORTER, &[], &[1, 2], true),
            ("unreadable file", SHORTER, &[1], &[], false),
        ];
        for (case, new, failing_writes, failing_resizes, readable) in cases {
            let mut file = FlakyFile {
                failing_writes,
                failing_resizes,
                ..FlakyFile::new(OLD)
            };
            let error = file.rewrite(new, readable).expect_err("the rewrite fails");
            assert!(
                error
                    .to_string()
                    .contains("the old content could not be put back"),
                "{case}: {error}"
            );
        }
    }

    #[test]
    fn an_unreadable_file_gets_its_old_length_back() {
        let mut file = FlakyFile {
            failing_writes: &[2],
            ..FlakyFile::new(OLD)
        };
        file.rewrite(LONGER, false).expect_err("the rewrite fails");
        assert_eq!(file.content.len(), OLD.len());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_whole_replaces_a_write_only_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("write-only");
        std::fs::write(&path, OLD).expect("write");
        let mode = |mode| std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode));
        mode(0o200).expect("write only");
        for bytes in [LONGER, SHORTER] {
            write_whole(&path, bytes).await.expect("write whole");
            mode(0o600).expect("readable");
            assert_eq!(std::fs::read(&path).expect("read"), bytes);
            mode(0o200).expect("write only");
        }
    }

    #[tokio::test]
    async fn write_whole_replaces_longer_and_shorter_content_in_place() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("file");
        let linked = dir.path().join("linked");
        std::fs::write(&path, b"old\n").expect("write");
        std::fs::hard_link(&path, &linked).expect("link");
        for bytes in [&b"a longer content\r\n"[..], b"x", b""] {
            write_whole(&path, bytes).await.expect("write whole");
            assert_eq!(std::fs::read(&linked).expect("read"), bytes);
        }
    }

    #[tokio::test]
    async fn is_same_file_answers_alike_in_both_orders() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("file");
        let linked = dir.path().join("linked");
        let other = dir.path().join("other");
        std::fs::write(&file, b"same").expect("write");
        std::fs::write(&other, b"same").expect("write");
        std::fs::hard_link(&file, &linked).expect("link");
        for (second, same) in [
            (&linked, true),
            (&other, false),
            (&dir.path().join("missing"), false),
        ] {
            for (path, other) in [(&file, second), (second, &file)] {
                assert_eq!(
                    is_same_file(path, other).await.expect("answered"),
                    same,
                    "{path:?} {other:?}"
                );
            }
        }
    }

    #[test]
    fn home_directory_falls_back_to_os_home_and_never_dot() {
        assert_eq!(
            home_directory_from(
                Some(OsString::from("/env/home")),
                None,
                Some(PathBuf::from("/os/home")),
            ),
            Some(PathBuf::from("/env/home"))
        );
        assert_eq!(
            home_directory_from(Some(OsString::new()), None, Some(PathBuf::from("/os/home")),),
            Some(PathBuf::from("/os/home"))
        );
        assert_eq!(home_directory_from(None, None, None), None);
    }

    #[tokio::test]
    async fn without_a_home_nothing_is_opened_or_searched() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("notes.txt");
        tokio::fs::write(&file, "text").await.expect("write notes");

        TEST_HOME
            .scope(None, async {
                let refusals = [
                    open_tool_file(&file, ToolFileOpen::read()).await.err(),
                    crate::files::identity_walk::identity_walk(temp.path())
                        .await
                        .err(),
                    identity_files_for_native_search().await.err(),
                ];
                for error in refusals {
                    let error = error.expect("refused without a home");
                    assert_eq!(error.code, OpErrorCode::PolicyDenied);
                    assert!(error.message.starts_with(IDENTITY_FILE_REFUSED));
                }
            })
            .await;

        let home = temp.path().join("home");
        TEST_HOME
            .scope(Some(home.clone()), async {
                let names = identity_names().expect("a home is known");
                assert!(names.contains(&home.join(".omo/device-identity.json")));
                open_tool_file(&file, ToolFileOpen::read())
                    .await
                    .expect("another file");
            })
            .await;
    }

    #[test]
    fn variant_matches_rotation_backup_and_temp_siblings_case_insensitively() {
        for name in [
            "device-identity.pending",
            "Device-Identity.Pending",
            "device-identity.json.bak",
            "device-identity.json.BAK",
            "device-identity.json.TMP",
            "device-identity.json.backup-1",
            "device-identity.json.12345.tmp",
            "device-identity.json.12345-abc.tmp",
            "device-identity.json~",
            "DEVICE-IDENTITY.JSON~",
            "device-identity.old",
            "device-identity.rotated.2",
        ] {
            assert!(
                variant(name, "device-identity.json"),
                "{name} must be classified as an identity variant"
            );
        }
        assert!(variant("identity.json.BAK", "identity.json"));
        assert!(!variant("device-identity.pending", "identity.json"));
        assert!(!variant("settings.json", "device-identity.json"));
        assert!(!variant(
            "device-identity.json.notes",
            "device-identity.json"
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn check_identity_access_refuses_symlinked_root_even_when_file_identity_differs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let real_state = dir.path().join("real-state");
        let link_state = dir.path().join("link-state");
        std::fs::create_dir_all(&real_state).expect("create real state dir");
        std::os::unix::fs::symlink(&real_state, &link_state).expect("symlink state dir");
        let id_file = real_state.join("device-identity.json");
        std::fs::write(&id_file, "secret").expect("write identity");

        let stale_identity = FileIdentity {
            volume: u64::MAX,
            index: u64::MAX,
        };
        let error = with_device_identity_directory(
            Some(link_state),
            check_identity_access_with_identity(&id_file, Some(stale_identity)),
        )
        .await
        .expect_err("canonical match must refuse even when opened metadata differs");
        assert_eq!(error.code, OpErrorCode::PolicyDenied);
        assert!(error.message.contains("IDENTITY_FILE_REFUSED"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bind_mount_alias_is_refused_before_open_when_file_is_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = std::fs::canonicalize(dir.path()).expect("canonical tempdir");
        let state = base.join("state");
        let mirror = base.join("mirror");
        std::fs::create_dir_all(&state).expect("create state");
        std::fs::create_dir_all(&mirror).expect("create mirror");
        let mountinfo = format!(
            "1 1 0:2 / / rw - rootfs rootfs rw\n\
             25 1 8:1 / / rw - ext4 /dev/sda1 rw\n\
             26 25 8:1 {} {} rw - ext4 /dev/sda1 rw\n",
            state.display(),
            mirror.display()
        );
        let missing_via_mirror = mirror.join("device-identity.json");
        let missing_rotation_via_mirror = mirror.join("device-identity.json.bak");
        with_device_identity_directory(Some(state), async {
            let snapshot = IdentitySnapshot::load_with_mountinfo(false, Some(&mountinfo))
                .await
                .expect("load snapshot");
            let err_direct = snapshot
                .check_path(&missing_via_mirror)
                .await
                .expect_err("bind-mount alias must be refused before open");
            assert_eq!(err_direct.code, OpErrorCode::PolicyDenied);
            let err_variant = snapshot
                .check_path(&missing_rotation_via_mirror)
                .await
                .expect_err("bind-mount rotation variant must be refused before open");
            assert_eq!(err_variant.code, OpErrorCode::PolicyDenied);
        })
        .await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn non_utf8_rotation_sibling_is_preserved_and_refused() {
        use std::os::unix::ffi::OsStringExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).expect("create state");
        let raw_name = OsString::from_vec(b"device-identity.json.tmp.\xff".to_vec());
        let target = state.join(&raw_name);
        let hard = dir.path().join("innocent.txt");
        std::fs::write(&target, "secret").expect("write non-utf8 rotation file");
        std::fs::hard_link(&target, &hard).expect("hard link to non-utf8 rotation file");

        with_device_identity_directory(Some(state), async {
            let direct = check_identity_access(&target)
                .await
                .expect_err("non-utf8 rotation sibling must be refused");
            assert_eq!(direct.code, OpErrorCode::PolicyDenied);
            let linked = check_identity_access(&hard)
                .await
                .expect_err("hard link to non-utf8 rotation sibling must be refused");
            assert_eq!(linked.code, OpErrorCode::PolicyDenied);
        })
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unreadable_identity_directory_does_not_fail_unrelated_workspace_check() {
        use std::os::unix::fs::PermissionsExt;

        struct RestoreMode(PathBuf);
        impl Drop for RestoreMode {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let locked = dir.path().join("locked-state");
        let workspace_file = dir.path().join("hello.txt");
        std::fs::create_dir_all(&locked).expect("create locked dir");
        std::fs::write(&workspace_file, "ok").expect("write workspace file");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))
            .expect("chmod 000");
        let _restore = RestoreMode(locked.clone());
        if std::fs::read_dir(&locked).is_ok() {
            return;
        }
        with_device_identity_directory(Some(locked), check_identity_access(&workspace_file))
            .await
            .expect("unrelated workspace file must not fail on another account's 0000 dir");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unreadable_identity_directory_keeps_native_search_identity_files() {
        use std::os::unix::fs::PermissionsExt;

        struct RestoreMode(PathBuf);
        impl Drop for RestoreMode {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let locked = dir.path().join("locked-state");
        let state = locked.join("state");
        std::fs::create_dir_all(&state).expect("create state");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))
            .expect("chmod 000");
        let _restore = RestoreMode(locked);
        if std::fs::metadata(&state).is_ok() {
            return;
        }
        with_device_identity_directory(Some(state.clone()), async {
            let files = identity_files_for_native_search()
                .await
                .expect("an unreadable identity directory must not fail native search");
            assert!(
                files
                    .iter()
                    .any(|file| file.starts_with(&state) && file.ends_with("device-identity.json")),
                "{files:?}"
            );
            let dirs = crate::files::identity_walk::protected_directories()
                .await
                .expect("protected directories");
            assert!(dirs.contains(&state), "{dirs:?}");
        })
        .await;
    }

    #[tokio::test]
    async fn a_hard_link_to_an_identity_file_is_refused_and_a_look_alike_is_not() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = tokio::fs::canonicalize(temp.path())
            .await
            .expect("canonicalize");
        let service = root.join("svc");
        tokio::fs::create_dir(&service).await.expect("mkdir svc");
        let identity = service.join("device-identity.json");
        tokio::fs::write(&identity, "{}\n")
            .await
            .expect("write identity");
        let alias = root.join("alias.txt");
        std::fs::hard_link(&identity, &alias).expect("hard link");
        // The same size as the identity, but another file.
        let look_alike = root.join("look-alike.txt");
        tokio::fs::write(&look_alike, "{}\n")
            .await
            .expect("write look-alike");

        with_device_identity_directory(Some(service), async {
            let error = check_identity_access(&alias)
                .await
                .expect_err("a hard link to an identity is refused");
            assert_eq!(error.code, OpErrorCode::PolicyDenied);
            assert!(
                error.message.starts_with("IDENTITY_FILE_REFUSED"),
                "{}",
                error.message
            );
            check_identity_access(&look_alike)
                .await
                .expect("a file of the same size is not an identity");
        })
        .await;
    }

    #[test]
    fn an_unanswered_directory_scan_is_never_skipped_as_missing() {
        use crate::files::filesystem_answer::FilesystemNotAnsweringError;

        let unanswered = MachineOpError::from(FilesystemNotAnsweringError {
            path: PathBuf::from("/held/identity"),
            deadline_ms: 20,
        });
        assert!(unanswered.is_filesystem_not_answering());
        assert!(!directory_scan_may_skip(&unanswered));
        assert!(!directory_scan_may_skip(&MachineOpError::aborted()));
        assert!(!directory_scan_may_skip(&MachineOpError::from(
            std::io::Error::from(std::io::ErrorKind::Other),
        )));
        assert!(directory_scan_may_skip(&MachineOpError::from(
            std::io::Error::from(std::io::ErrorKind::NotFound),
        )));
        assert!(directory_scan_may_skip(&MachineOpError::from(
            std::io::Error::from(std::io::ErrorKind::NotADirectory),
        )));
        assert!(directory_scan_may_skip(&MachineOpError::from(
            std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        )));
    }

    #[tokio::test]
    async fn a_cancelled_protected_name_scan_aborts_instead_of_skipping_directories() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).expect("create state");
        let signal = CancellationToken::new();
        signal.cancel();
        with_device_identity_directory(Some(state), async {
            let error =
                protected_names_with_mountinfo(Path::new(""), true, None, Some(&signal), 600_000)
                    .await
                    .expect_err("a cancelled scan must abort");
            assert_eq!(error.code, OpErrorCode::Aborted);
        })
        .await;
    }

    #[tokio::test]
    async fn a_cancelled_snapshot_load_aborts_before_reading_directories() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).expect("create state");
        let signal = CancellationToken::new();
        signal.cancel();
        with_device_identity_directory(Some(state), async {
            let error = match IdentitySnapshot::load_with_mountinfo_signal(
                true,
                None,
                Some(&signal),
                600_000,
            )
            .await
            {
                Ok(_) => panic!("a cancelled snapshot load must fail"),
                Err(error) => error,
            };
            assert_eq!(error.code, OpErrorCode::Aborted);
        })
        .await;
    }

    #[tokio::test]
    async fn open_tool_file_with_signal_aborts_a_cancelled_call_before_identity_refusal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).expect("create state");
        let id_file = state.join("device-identity.json");
        std::fs::write(&id_file, "secret").expect("write identity");
        let signal = CancellationToken::new();
        signal.cancel();
        with_device_identity_directory(Some(state), async {
            let error =
                open_tool_file_with_signal(&id_file, ToolFileOpen::write(), Some(&signal), 600_000)
                    .await
                    .expect_err("a cancelled open must abort");
            assert_eq!(error.code, OpErrorCode::Aborted);
        })
        .await;
        assert_eq!(
            std::fs::read_to_string(&id_file).expect("identity intact"),
            "secret"
        );
    }
}
