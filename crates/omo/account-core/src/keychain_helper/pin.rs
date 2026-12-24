//! omo packages/account-core/src/keychain-helper/pin.ts: the copy of the helper this process runs.
//!
//! The trusted-application entry macOS stores names the helper path, so one path is used across
//! releases: `keychain-helper/omo-keychain` under the omo application-support directory, never a
//! temporary directory. Only a private, user-owned copy there is executed, and a new build replaces
//! it atomically.

use std::io::{self, ErrorKind, Write as _};
use std::path::{Component, Path, PathBuf};

use super::signature::SignatureVerdict;

const FIXED_DIR: &str = "keychain-helper";
const FIXED_FILE: &str = "omo-keychain";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathKind {
    Parent,
    Directory,
    File,
}

impl PathKind {
    fn name(self) -> &'static str {
        match self {
            Self::Parent => "parent",
            Self::Directory => "directory",
            Self::File => "file",
        }
    }
}

/// The temporary directories, each as given and as the filesystem resolves it: macOS answers
/// `/var/folders/...` for a directory whose real path is `/private/var/folders/...`.
fn temp_roots(temp_dir: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for root in [Path::new("/tmp"), Path::new("/private/tmp"), temp_dir] {
        roots.push(root.to_path_buf());
        roots.extend(std::fs::canonicalize(root));
    }
    roots
}

fn outside_temp(path: &Path, roots: &[PathBuf]) -> io::Result<()> {
    if roots.iter().any(|root| path.starts_with(root)) {
        return Err(io::Error::other(
            "The keychain helper cannot live in a temporary directory",
        ));
    }
    Ok(())
}

/// Owned by this user with the kind's mode: a parent nobody else can write, a 0700 directory, a
/// 0500 file.
#[cfg(unix)]
#[allow(unsafe_code)]
fn is_private(info: &std::fs::Metadata, kind: PathKind) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    // The effective user owns what this process creates.
    // SAFETY: geteuid takes no argument, cannot fail and touches no memory.
    let uid = unsafe { libc::geteuid() };
    let mode = info.mode() & 0o7777;
    info.uid() == uid
        && match kind {
            PathKind::Parent => mode & 0o022 == 0,
            PathKind::Directory => mode == 0o700,
            PathKind::File => mode == 0o500,
        }
}

/// No uid and no POSIX modes to check.
#[cfg(not(unix))]
fn is_private(_info: &std::fs::Metadata, _kind: PathKind) -> bool {
    true
}

/// `lstat`, so a link is never followed: it is neither the file nor the directory asked for.
fn private_path(path: &Path, kind: PathKind) -> io::Result<()> {
    let info = std::fs::symlink_metadata(path)?;
    let right_type = if kind == PathKind::File {
        info.is_file()
    } else {
        info.is_dir()
    };
    if !right_type || !is_private(&info, kind) {
        let name = kind.name();
        return Err(io::Error::other(format!(
            "Unsafe keychain helper {name}: expected a private user-owned {name}, not a link"
        )));
    }
    Ok(())
}

fn parent_of(path: &Path) -> io::Result<&Path> {
    path.parent()
        .ok_or_else(|| io::Error::other("The keychain helper path has no parent directory"))
}

fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// The pin directory of one user: under `OMO_HOME` when set, else under
/// `Library/Application Support/omo`. A home that is, or points into, a temporary directory is
/// refused before anything is created.
pub fn pin_dir_under(
    user_home: &Path,
    omo_home: Option<&str>,
    temp_dir: &Path,
) -> io::Result<PathBuf> {
    let root = match omo_home.map(str::trim).filter(|value| !value.is_empty()) {
        Some(custom) => crate::account_home::omo_home_from_env(user_home, Some(custom)),
        None => user_home
            .join("Library")
            .join("Application Support")
            .join("omo"),
    };
    if !root.is_absolute() {
        return Err(io::Error::other(
            "The keychain helper needs an absolute home directory",
        ));
    }
    // The check below resolves the nearest ancestor that exists, so a `..` behind a missing
    // directory would lead somewhere it never looked at. `OMO_HOME` is already normalized.
    if root
        .components()
        .any(|component| component == Component::ParentDir)
    {
        return Err(io::Error::other(
            "The keychain helper needs a home directory without `..`",
        ));
    }
    let forbidden = temp_roots(temp_dir);
    outside_temp(&root, &forbidden)?;
    // The nearest existing ancestor is checked before mkdir: even a home that does not exist yet
    // can point through a symlink.
    let mut existing = root.as_path();
    loop {
        match std::fs::canonicalize(existing) {
            Ok(real) => {
                outside_temp(&real, &forbidden)?;
                break;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => existing = parent_of(existing)?,
            Err(error) => return Err(error),
        }
    }
    create_private_dir(&root)?;
    private_path(&root, PathKind::Parent)?;
    let dir = root.join(FIXED_DIR);
    create_private_dir(&dir)?;
    Ok(dir)
}

fn default_pin_dir() -> io::Result<PathBuf> {
    let platform = if cfg!(windows) { "win32" } else { "linux" };
    let home = crate::account_home::user_home_dir(&|key| std::env::var(key).ok(), platform);
    pin_dir_under(
        Path::new(&home),
        std::env::var("OMO_HOME").ok().as_deref(),
        &std::env::temp_dir(),
    )
}

/// Re-checks the destination after the atomic replacement and immediately before a spawn.
pub fn check_pinned_path(path: &Path) -> io::Result<()> {
    let dir = parent_of(path)?;
    private_path(parent_of(dir)?, PathKind::Parent)?;
    private_path(dir, PathKind::Directory)?;
    private_path(path, PathKind::File)
}

/// The answer of a pin: the verified copy, or why there is none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinResult {
    Pinned { path: PathBuf },
    Invalid,
    Unavailable { reason: String },
}

impl PinResult {
    fn unavailable(reason: impl std::fmt::Display) -> Self {
        Self::Unavailable {
            reason: reason.to_string(),
        }
    }
}

fn write_copy(temporary: &Path, source: &Path) -> io::Result<()> {
    let bytes = std::fs::read(source)?;
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temporary)?;
    out.write_all(&bytes)?;
    out.sync_all()?;
    drop(out);
    // Only POSIX gets 0500. On Windows that mode means READONLY, which would block the next atomic
    // rename over this file.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(temporary, std::fs::Permissions::from_mode(0o500))?;
    }
    Ok(())
}

fn pin_into<F>(source: &Path, verify: &F, dir: &Path) -> io::Result<PinResult>
where
    F: Fn(&Path) -> SignatureVerdict,
{
    private_path(parent_of(dir)?, PathKind::Parent)?;
    private_path(dir, PathKind::Directory)?;
    let path = dir.join(FIXED_FILE);
    // Reuse the installed copy across processes, but never follow a link or accept a different
    // build by name.
    match private_path(&path, PathKind::File) {
        Ok(()) => {
            if std::fs::read(source)? == std::fs::read(&path)?
                && verify(&path) == SignatureVerdict::Valid
            {
                return Ok(PinResult::Pinned { path });
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let partial = dir.join(format!("{FIXED_FILE}.{}", uuid::Uuid::new_v4()));
    let installed = (|| -> io::Result<PinResult> {
        write_copy(&partial, source)?;
        if verify(&partial) != SignatureVerdict::Valid {
            return Ok(PinResult::Invalid);
        }
        std::fs::rename(&partial, &path)?;
        check_pinned_path(&path)?;
        Ok(PinResult::Pinned { path: path.clone() })
    })();
    match std::fs::remove_file(&partial) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => installed,
    }
}

/// The ACL names one path across releases. The private copy is verified and executed, never the
/// installer-owned source; a build that fails verification leaves the previous copy in place.
pub fn pin_verified_copy<F>(source: &Path, verify: &F, dir: Option<&Path>) -> PinResult
where
    F: Fn(&Path) -> SignatureVerdict,
{
    dir.map_or_else(default_pin_dir, |dir| Ok(dir.to_path_buf()))
        .and_then(|dir| pin_into(source, verify, &dir))
        .unwrap_or_else(PinResult::unavailable)
}
