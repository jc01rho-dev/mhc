//! Where the identity directories are, in every coordinate a walk may reach them through
//! (senpi `files/identity-walk.ts`, senpi#7528).
//!
//! A walk starts from a canonical path and compares every candidate against the identity directories
//! themselves, their canonical spellings, and - on Linux - the bind-mount aliases that reach the same
//! backing subtree under another realpath.

use std::path::{Path, PathBuf};

use unicode_normalization::UnicodeNormalization;

use crate::errors::{MachineOpError, OpErrorCode};
use crate::files::identity_access::{identity_directories, refused};
use crate::files::mount_table::unescape_octal;
use crate::node_path::resolve;
use crate::policy::filesystem::canonicalize_filesystem_path;

pub(crate) const CASE_INSENSITIVE_VOLUME: bool = !cfg!(target_os = "linux");

fn fold_path(path: &Path) -> PathBuf {
    PathBuf::from(
        path.to_string_lossy()
            .nfc()
            .collect::<String>()
            .to_lowercase(),
    )
}

pub(crate) fn path_equals_with_case(left: &Path, right: &Path, case_insensitive: bool) -> bool {
    if case_insensitive {
        fold_path(left) == fold_path(right)
    } else {
        left == right
    }
}

pub(crate) fn path_equals(left: &Path, right: &Path) -> bool {
    path_equals_with_case(left, right, CASE_INSENSITIVE_VOLUME)
}

pub(crate) fn inside_with_case(parent: &Path, path: &Path, case_insensitive: bool) -> bool {
    if parent.as_os_str().is_empty() {
        return false;
    }
    if case_insensitive {
        fold_path(path).strip_prefix(fold_path(parent)).is_ok()
    } else {
        path.strip_prefix(parent).is_ok()
    }
}

/// `path` is `parent` or lies below it. Both sides are already absolute and normalized.
pub(crate) fn inside(parent: &Path, path: &Path) -> bool {
    inside_with_case(parent, path, CASE_INSENSITIVE_VOLUME)
}

fn sorted_mounts(mountinfo: &str) -> Vec<(usize, MountCoordinate)> {
    let mut mounts: Vec<(usize, MountCoordinate)> = mountinfo
        .lines()
        .filter_map(MountCoordinate::parse)
        .enumerate()
        .collect();
    // The longest mount point first; on equal length, the later mountinfo line wins because Linux
    // appends over-mounts after the mount they shadow (for example an active rootfs over `0:2 / /`).
    mounts.sort_by(|(left_idx, left), (right_idx, right)| {
        (right.mount.as_os_str().len(), *right_idx).cmp(&(left.mount.as_os_str().len(), *left_idx))
    });
    mounts
}

/// A bind mount has a different realpath but the same backing filesystem and subtree. Translate the
/// protected roots into visible mount coordinates before launching helpers which only accept path
/// globs (senpi `mountedIdentityAliases`). `mountinfo` is the text of `/proc/self/mountinfo`.
pub fn mounted_identity_aliases(roots: &[PathBuf], mountinfo: &str) -> Vec<PathBuf> {
    let mounts = sorted_mounts(mountinfo);
    let mut aliases: Vec<PathBuf> = Vec::new();
    for root in roots {
        let Some((source_idx, source)) = mounts
            .iter()
            .find(|(_, mount)| inside_with_case(&mount.mount, root, false))
        else {
            continue;
        };
        let backing = resolve(&source.subtree, rest_after(&source.mount, root));
        for (idx, mount) in &mounts {
            if mount.device != source.device || idx == source_idx || mount == source {
                continue;
            }
            let alias = if inside_with_case(&mount.subtree, &backing, false) {
                resolve(&mount.mount, rest_after(&mount.subtree, &backing))
            } else if inside_with_case(&backing, &mount.subtree, false) {
                mount.mount.clone()
            } else {
                continue;
            };
            if !aliases.contains(&alias) {
                aliases.push(alias);
            }
        }
    }
    aliases
}

/// Bind-mount coordinates that reach `dir` itself (not strictly narrower subtrees below it), so
/// joining a protected file name onto each alias names the same backing file before it is opened.
pub(crate) fn mounted_directory_aliases(dir: &Path, mountinfo: &str) -> Vec<PathBuf> {
    let mounts = sorted_mounts(mountinfo);
    let Some((source_idx, source)) = mounts
        .iter()
        .find(|(_, mount)| inside_with_case(&mount.mount, dir, false))
    else {
        return Vec::new();
    };
    let backing = resolve(&source.subtree, rest_after(&source.mount, dir));
    let mut aliases: Vec<PathBuf> = Vec::new();
    for (idx, mount) in &mounts {
        if mount.device != source.device || idx == source_idx || mount == source {
            continue;
        }
        if !inside_with_case(&mount.subtree, &backing, false) {
            continue;
        }
        let alias = resolve(&mount.mount, rest_after(&mount.subtree, &backing));
        if !aliases.contains(&alias) {
            aliases.push(alias);
        }
    }
    aliases
}

fn rest_after<'a>(parent: &Path, path: &'a Path) -> &'a Path {
    path.strip_prefix(parent).unwrap_or(Path::new(""))
}

/// One line of `/proc/self/mountinfo`, the fields a bind-mount alias needs.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MountCoordinate {
    device: String,
    subtree: PathBuf,
    mount: PathBuf,
}

impl MountCoordinate {
    /// `id parent device subtree mount ...`: the mount point is the fifth field and both paths are
    /// octal-escaped.
    fn parse(line: &str) -> Option<Self> {
        let mut fields = line.split(' ');
        let _id = fields.next()?;
        let _parent = fields.next()?;
        let device = fields.next()?.to_owned();
        let subtree = fields.next()?;
        let mount = fields.next()?;
        if device.is_empty() || subtree.is_empty() || mount.is_empty() {
            return None;
        }
        Some(Self {
            device,
            subtree: PathBuf::from(unescape_octal(subtree)),
            mount: PathBuf::from(unescape_octal(mount)),
        })
    }
}

/// One walk's view of the identity directories: the canonical start, every protected directory, and the
/// judgement of a candidate path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityWalk {
    pub start: PathBuf,
    pub dirs: Vec<PathBuf>,
}

impl IdentityWalk {
    /// Whether `path` is one of the protected directories or lies inside one.
    pub fn hidden(&self, path: &Path) -> bool {
        self.dirs.iter().any(|dir| inside(dir, path))
    }

    /// Rooted, glob-escaped paths relative to `start` for every protected directory below `start`
    /// (senpi `identityWalk().globs`).
    pub fn globs(&self) -> Vec<String> {
        self.dirs
            .iter()
            .filter(|dir| inside(&self.start, dir))
            .map(|dir| (dir, rest_after(&self.start, dir)))
            .filter(|(_, rest)| !rest.as_os_str().is_empty())
            .map(|(_, rest)| {
                let mut escaped = String::from("/");
                for (index, component) in rest.components().enumerate() {
                    if index > 0 {
                        escaped.push('/');
                    }
                    for ch in component.as_os_str().to_string_lossy().chars() {
                        if matches!(ch, '\\' | '*' | '?' | '[' | ']' | '{' | '}' | '!') {
                            escaped.push('\\');
                        }
                        escaped.push(ch);
                    }
                }
                escaped
            })
            .collect()
    }
}

/// The walker's coordinate for `full`, reached from `root`: `path.resolve(walk.start, path.relative(root, full))`
/// (senpi `glob.ts`), so a walk never compares a path against directories it has not resolved.
pub(crate) fn walked(start: &Path, root: &Path, full: &Path) -> PathBuf {
    let relative = full.strip_prefix(root).unwrap_or(full);
    resolve(start, relative)
}

/// The protected identity directories as written, canonical, and (on Linux) through every bind mount.
pub async fn protected_directories() -> Result<Vec<PathBuf>, MachineOpError> {
    let originals = identity_directories();
    let mut canonical: Vec<PathBuf> = Vec::new();
    for dir in &originals {
        match canonicalize_filesystem_path(dir).await {
            Ok(path) => canonical.push(path),
            Err(error) if error.code == OpErrorCode::PermissionDenied => {}
            Err(error) => return Err(error),
        }
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    for dir in originals.into_iter().chain(canonical.iter().cloned()) {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    if cfg!(target_os = "linux") {
        let mountinfo = tokio::fs::read_to_string("/proc/self/mountinfo")
            .await
            .unwrap_or_default();
        for alias in mounted_identity_aliases(&canonical, &mountinfo) {
            if !dirs.contains(&alias) {
                dirs.push(alias);
            }
        }
    }
    Ok(dirs)
}

/// Resolve the identity directories for a walk starting at `root`, refusing a root inside one
/// (senpi `identityWalk`).
pub async fn identity_walk(root: &Path) -> Result<IdentityWalk, MachineOpError> {
    let dirs = protected_directories().await?;
    let start = canonicalize_filesystem_path(root).await?;
    if let Some(denied) = dirs.iter().find(|dir| inside(dir, &start)) {
        return Err(refused(denied));
    }
    Ok(IdentityWalk { start, dirs })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_coordinate_parses_octal_escapes_and_rejects_incomplete_lines() {
        let line =
            r"42 1 8:1 /home/my\040user/.omo /mnt/my\040mirror rw,relatime - ext4 /dev/sda1 rw";
        assert_eq!(
            MountCoordinate::parse(line),
            Some(MountCoordinate {
                device: "8:1".to_owned(),
                subtree: PathBuf::from("/home/my user/.omo"),
                mount: PathBuf::from("/mnt/my mirror"),
            })
        );
        assert_eq!(MountCoordinate::parse(""), None);
        assert_eq!(MountCoordinate::parse("1 2 8:1 /"), None);
        assert_eq!(MountCoordinate::parse("1 2  / /"), None);
    }

    #[cfg(unix)]
    #[test]
    fn mounted_identity_aliases_picks_active_overmount_over_shadowed_rootfs() {
        let mountinfo = concat!(
            "1 1 0:2 / / rw - rootfs rootfs rw\n",
            "25 1 8:1 / / rw,relatime - ext4 /dev/sda1 rw\n",
            "26 25 8:1 /home/alice /mnt/home rw,relatime - ext4 /dev/sda1 rw\n",
            "27 25 8:1 /home/alice/.omo/device-service /mnt/ds rw,relatime - ext4 /dev/sda1 rw\n",
            "28 25 9:9 /home/alice /mnt/other-dev rw,relatime - ext4 /dev/sdb1 rw\n",
        );
        let aliases = mounted_identity_aliases(&[PathBuf::from("/home/alice/.omo")], mountinfo);
        assert_eq!(
            aliases,
            vec![PathBuf::from("/mnt/home/.omo"), PathBuf::from("/mnt/ds")]
        );
    }

    #[cfg(unix)]
    #[test]
    fn mounted_directory_aliases_excludes_narrower_subtrees() {
        let mountinfo = concat!(
            "1 1 0:2 / / rw - rootfs rootfs rw\n",
            "25 1 8:1 / / rw,relatime - ext4 /dev/sda1 rw\n",
            "26 25 8:1 /home/alice /mnt/home rw,relatime - ext4 /dev/sda1 rw\n",
            "27 25 8:1 /home/alice/.omo/plans /mnt/plans rw,relatime - ext4 /dev/sda1 rw\n",
        );
        let aliases = mounted_directory_aliases(Path::new("/home/alice/.omo"), mountinfo);
        assert_eq!(aliases, vec![PathBuf::from("/mnt/home/.omo")]);
    }

    #[test]
    fn globs_returns_escaped_rooted_paths_for_protected_subdirectories() {
        let walk = IdentityWalk {
            start: PathBuf::from("/tmp/tree"),
            dirs: vec![
                PathBuf::from("/tmp/tree/private[1]/device-service"),
                PathBuf::from("/tmp/outside/.omo"),
            ],
        };
        assert_eq!(walk.globs(), vec!["/private\\[1\\]/device-service"]);
    }

    #[test]
    fn inside_and_path_equals_fold_case_and_nfc_when_case_insensitive() {
        let parent = Path::new("/Users/Alice/.omo");
        let child = Path::new("/users/alice/.OMO/device-identity.json");
        assert!(inside_with_case(parent, child, true));
        assert!(!inside_with_case(parent, child, false));
        assert!(!inside_with_case(Path::new(""), child, true));
        assert!(!inside_with_case(Path::new(""), child, false));

        let decomposed = Path::new("/Users/e\u{301}/.omo/device-identity.json");
        let composed = Path::new("/users/\u{e9}/.OMO/DEVICE-IDENTITY.JSON");
        assert!(path_equals_with_case(decomposed, composed, true));
        assert!(!path_equals_with_case(decomposed, composed, false));
    }

    #[cfg(unix)]
    #[test]
    fn walked_resolves_relative_to_canonical_start() {
        assert_eq!(
            walked(
                Path::new("/private/tmp/work"),
                Path::new("/tmp/work"),
                Path::new("/tmp/work/sub/file.txt")
            ),
            PathBuf::from("/private/tmp/work/sub/file.txt")
        );
    }
}
