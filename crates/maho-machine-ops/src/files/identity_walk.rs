//! Where the identity directories are, in every coordinate a walk may reach them through
//! (senpi `files/identity-walk.ts`, senpi#7528).
//!
//! A walk starts from a canonical path and compares every candidate against the identity directories
//! themselves, their canonical spellings, and - on Linux - the bind-mount aliases that reach the same
//! backing subtree under another realpath.

use std::path::{Path, PathBuf};

use crate::errors::MachineOpError;
use crate::files::identity_access::{identity_directories, refused};
use crate::files::mount_table::unescape_octal;
use crate::node_path::resolve;
use crate::policy::filesystem::canonicalize_filesystem_path;

/// `path` is `parent` or lies below it. Both sides are already absolute and normalized.
pub(crate) fn inside(parent: &Path, path: &Path) -> bool {
    path.strip_prefix(parent).is_ok()
}

/// A bind mount has a different realpath but the same backing filesystem and subtree. Translate the
/// protected roots into visible mount coordinates before launching helpers which only accept path
/// globs (senpi `mountedIdentityAliases`). `mountinfo` is the text of `/proc/self/mountinfo`.
pub fn mounted_identity_aliases(roots: &[PathBuf], mountinfo: &str) -> Vec<PathBuf> {
    let mut mounts: Vec<MountCoordinate> = mountinfo
        .lines()
        .filter_map(MountCoordinate::parse)
        .collect();
    // The longest mount point first: it is the most specific coordinate of a path.
    mounts.sort_by(|left, right| {
        right
            .mount
            .as_os_str()
            .len()
            .cmp(&left.mount.as_os_str().len())
    });
    let mut aliases: Vec<PathBuf> = Vec::new();
    for root in roots {
        let Some(source) = mounts.iter().find(|mount| inside(&mount.mount, root)) else {
            continue;
        };
        let backing = resolve(&source.subtree, rest_after(&source.mount, root));
        for mount in &mounts {
            if mount.device != source.device || mount == source {
                continue;
            }
            let alias = if inside(&mount.subtree, &backing) {
                resolve(&mount.mount, rest_after(&mount.subtree, &backing))
            } else if inside(&backing, &mount.subtree) {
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
}

/// The walker's coordinate for `full`, reached from `root`: `path.resolve(walk.start, path.relative(root, full))`
/// (senpi `glob.ts`), so a walk never compares a path against directories it has not resolved.
pub(crate) fn walked(start: &Path, root: &Path, full: &Path) -> PathBuf {
    let relative = full.strip_prefix(root).unwrap_or(full);
    resolve(start, relative)
}

/// Resolve the identity directories for a walk starting at `root`, refusing a root inside one
/// (senpi `identityWalk`).
pub async fn identity_walk(root: &Path) -> Result<IdentityWalk, MachineOpError> {
    let originals = identity_directories();
    let mut canonical: Vec<PathBuf> = Vec::new();
    for dir in &originals {
        canonical.push(canonicalize_filesystem_path(dir).await?);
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
    let start = canonicalize_filesystem_path(root).await?;
    if let Some(denied) = dirs.iter().find(|dir| inside(dir, &start)) {
        return Err(refused(denied));
    }
    Ok(IdentityWalk { start, dirs })
}
