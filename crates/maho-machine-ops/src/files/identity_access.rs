//! The device identity files, refused before any file effect (senpi `files/identity-access.ts`, senpi#7528).
//!
//! The identity is private key material: reading, listing, editing or overwriting it - directly, through a
//! symlink or hard link, or by a rotation or backup sibling of its name - is `policy_denied` with
//! `IDENTITY_FILE_REFUSED {name}`. The check is metadata only: a name is compared after canonicalization,
//! and an opened descriptor is compared by device and inode, so no identity byte is read to decide.
//!
//! The file effect opens first and truncates only afterwards: a descriptor must be authorized before even a
//! destructive write.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::task_local;

use crate::errors::MachineOpError;
use crate::files::bounded_realpath::is_missing_path_error;
use crate::policy::filesystem::canonicalize_filesystem_path;

/// Set by the device service on every process it launches: the absolute state dir it runs with.
pub const DEVICE_SERVICE_STATE_DIR_ENV: &str = "OMO_DEVICE_SERVICE_STATE_DIR";

/// The `$XDG_CONFIG_HOME` override of the vault config directory.
pub const XDG_CONFIG_HOME_ENV: &str = "XDG_CONFIG_HOME";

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

/// A home directory: `$HOME`, else the account's own.
fn home_directory() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
        return PathBuf::from(home);
    }
    std::env::var_os("USERPROFILE")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Every spelling of an identity file for this process: the home config, the vault config, the device
/// service state dir and the task-local service dir.
pub fn identity_names() -> Vec<PathBuf> {
    let home = home_directory();
    let mut names = vec![
        home.join(".omo").join("device-identity.json"),
        home.join(".omo")
            .join("device-service")
            .join("device-identity.json"),
        home.join(".config").join("typevault").join("identity.json"),
    ];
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
    names
}

/// The directories holding identity files, whole: a walk never enters one.
pub fn identity_directories() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for name in identity_names() {
        let dir = crate::node_path::resolve(Path::new(""), &name)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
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
fn variant(name: &str, base: &str) -> bool {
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

/// Every name that must be refused for `target`, the identity files themselves, the pending file, the
/// target's own identity-shaped spelling, and - when `include_rotations` - every rotation sibling found by
/// directory entry (a hard link need not resemble the identity at all).
async fn protected_names(
    target: &Path,
    include_rotations: bool,
) -> Result<Vec<PathBuf>, MachineOpError> {
    let requested = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut names: Vec<PathBuf> = Vec::new();
    let mut bases: Vec<PathBuf> = Vec::new();
    for base in identity_names() {
        if !bases.contains(&base) {
            bases.push(base);
        }
    }
    for base in bases {
        names.push(base.clone());
        let dir = base.parent().map(Path::to_path_buf).unwrap_or_default();
        let name = base
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if name == "device-identity.json" {
            names.push(dir.join("device-identity.pending"));
        }
        if variant(&requested, &name) {
            names.push(dir.join(&requested));
        }
        if !include_rotations {
            continue;
        }
        let mut entries = match tokio::fs::read_dir(&dir).await {
            Ok(entries) => entries,
            Err(error) if is_missing_path_error(&error) => continue,
            Err(error) => return Err(error.into()),
        };
        while let Some(entry) = entries.next_entry().await? {
            let entry = entry.file_name().to_string_lossy().into_owned();
            if entry != requested && variant(&entry, &name) {
                names.push(dir.join(entry));
            }
        }
    }
    Ok(names)
}

/// Every identity-shaped name, for a native search helper that takes path globs.
pub async fn identity_files_for_native_search() -> Result<Vec<PathBuf>, MachineOpError> {
    protected_names(Path::new(""), true).await
}

/// The metadata of `path`, `None` when it is missing (senpi `metadata`).
async fn metadata(path: &Path) -> Result<Option<std::fs::Metadata>, MachineOpError> {
    match tokio::fs::metadata(path).await {
        Ok(info) => Ok(Some(info)),
        Err(error) if is_missing_path_error(&error) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Whether two metadata describe one file on this platform.
#[cfg(unix)]
fn same_file(left: &std::fs::Metadata, right: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    left.dev() == right.dev() && left.ino() == right.ino()
}

#[cfg(not(unix))]
fn same_file(left: &std::fs::Metadata, right: &std::fs::Metadata) -> bool {
    // Windows has no stable metadata identity in std (`volume_serial_number` is unstable), so a file
    // system that does not answer with one is compared by the metadata it does expose.
    left.is_file() == right.is_file()
        && left.len() == right.len()
        && left.modified().ok() == right.modified().ok()
}

pub(crate) fn refused(name: &Path) -> MachineOpError {
    MachineOpError::policy_denied(format!("IDENTITY_FILE_REFUSED {}", name.display()))
}

/// Metadata only. Volume semantics, not the platform name, decide case and aliases: the target and every
/// protected name are canonicalized before they are compared
/// (senpi `checkIdentityAccess(path, opened?)`).
pub async fn check_identity_access(path: &Path) -> Result<(), MachineOpError> {
    check_identity_access_with_metadata(path, None).await
}

pub(crate) async fn check_identity_access_with_metadata(
    path: &Path,
    opened: Option<&std::fs::Metadata>,
) -> Result<(), MachineOpError> {
    let canonical = canonicalize_filesystem_path(path).await?;
    let info = match opened {
        Some(info) => Some(info.clone()),
        None => metadata(&canonical).await?,
    };
    for name in protected_names(&canonical, info.is_some()).await? {
        let resolved = crate::node_path::resolve(Path::new(""), &name);
        if resolved == canonical
            || (info.is_none() && canonicalize_filesystem_path(&name).await? == canonical)
        {
            return Err(refused(&name));
        }
        if let Some(info) = &info
            && let Some(identity) = metadata(&name).await?
            && same_file(&identity, info)
        {
            return Err(refused(&name));
        }
    }
    Ok(())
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
    check_identity_access(path).await?;
    let file = tokio::fs::OpenOptions::new()
        .read(options.read)
        .write(options.write)
        .create(options.create)
        .truncate(false)
        .open(path)
        .await?;
    let info = file.metadata().await?;
    match check_identity_access_with_metadata(path, Some(&info)).await {
        Ok(()) => Ok(file),
        Err(error) => {
            drop(file);
            Err(error)
        }
    }
}

/// Replace the file's contents with `bytes`, like `fs::write`. The open does not truncate: the descriptor
/// is authorized first, so a write whose open the filesystem answers only after the call gave up cannot
/// empty the file (senpi `writeWhole`).
pub async fn write_whole(path: &Path, bytes: &[u8]) -> Result<(), MachineOpError> {
    let mut file = open_tool_file(path, ToolFileOpen::write()).await?;
    file.set_len(0).await?;
    file.write_all(bytes).await?;
    file.flush().await?;
    Ok(())
}
