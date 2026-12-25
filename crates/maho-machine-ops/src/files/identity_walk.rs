//! Where the identity directories are, in every coordinate a walk may reach them through
//! (senpi `files/identity-walk.ts`, senpi#7528).
//!
//! A walk starts from a canonical path and compares every candidate against the identity directories
//! themselves, their canonical spellings, and - on Linux - the bind-mount aliases that reach the same
//! backing subtree under another realpath.

use std::path::{Path, PathBuf};

use unicode_normalization::UnicodeNormalization;

use crate::cancel::CancellationToken;
use crate::errors::{MachineOpError, OpErrorCode};
use crate::files::filesystem_answer::{FILESYSTEM_ANSWER_DEADLINE_MS, filesystem_answer_ms};
use crate::files::identity_access::{
    IdentitySnapshot, canonicalize_answered, identity_directories, identity_names,
    is_symlink_loop_error, refused, shared_home, variant,
};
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
    pub loose: Vec<PathBuf>,
}

impl IdentityWalk {
    /// Whether `path` is one of the protected directories or lies inside one.
    pub fn hidden(&self, path: &Path) -> bool {
        self.dirs.iter().any(|dir| inside(dir, path))
    }

    /// Rooted, glob-escaped paths relative to `start` for every protected directory and loose identity file
    /// below `start` (senpi `identityWalk().globs`).
    pub fn globs(&self) -> Vec<String> {
        let mut globs: Vec<String> = Vec::new();
        for path in self.dirs.iter().chain(self.loose.iter()) {
            if !inside(&self.start, path) {
                continue;
            }
            let rest = rest_after(&self.start, path);
            if rest.as_os_str().is_empty() {
                continue;
            }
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
            if !globs.contains(&escaped) {
                globs.push(escaped);
            }
        }
        globs
    }
}

/// Identity names outside the protected directories (the loose files of `~/.omo`), including their rotation
/// siblings and canonical/bind-mount directory spellings, so a native search can exclude them without hiding the
/// directory. Runs in the async `identity_walk` step under the filesystem answer deadline; `globs()` stays pure.
async fn loose_identity_files(
    dirs: &[PathBuf],
    mountinfo: &str,
    signal: Option<&CancellationToken>,
    deadline_ms: u64,
) -> Result<Vec<PathBuf>, MachineOpError> {
    let mut files: Vec<PathBuf> = Vec::new();
    for base in identity_names() {
        let resolved = resolve(Path::new(""), &base);
        let (Some(dir), Some(name)) = (resolved.parent(), resolved.file_name()) else {
            continue;
        };
        let dir = dir.to_path_buf();
        let name = name.to_os_string();
        let base_name = name.to_string_lossy().into_owned();
        let mut candidates = vec![dir.join(&name)];
        if base_name.eq_ignore_ascii_case("device-identity.json") {
            candidates.push(dir.join("device-identity.pending"));
        }
        match filesystem_answer_ms(tokio::fs::read_dir(&dir), &dir, signal, deadline_ms).await {
            Ok(mut entries) => {
                while let Some(entry) =
                    filesystem_answer_ms(entries.next_entry(), &dir, signal, deadline_ms).await?
                {
                    let entry_name = entry.file_name();
                    if variant(&entry_name.to_string_lossy(), &base_name) {
                        let candidate = dir.join(entry_name);
                        if !candidates.contains(&candidate) {
                            candidates.push(candidate);
                        }
                    }
                }
            }
            Err(error)
                if error.is_filesystem_not_answering() || error.code == OpErrorCode::Aborted =>
            {
                return Err(error);
            }
            Err(_) => {}
        }
        let canonical_dir = match canonicalize_answered(&dir, signal, deadline_ms).await {
            Ok(path) => Some(path),
            Err(error)
                if error.is_filesystem_not_answering() || error.code == OpErrorCode::Aborted =>
            {
                return Err(error);
            }
            Err(_) => None,
        };
        for candidate in candidates {
            if dirs.iter().any(|dir| inside(dir, &candidate)) {
                continue;
            }
            if !files.contains(&candidate) {
                files.push(candidate.clone());
            }
            if let (Some(canonical_dir), Some(file_name)) =
                (canonical_dir.as_ref(), candidate.file_name())
            {
                let mut spellings = vec![canonical_dir.clone()];
                if cfg!(target_os = "linux") {
                    spellings.extend(mounted_directory_aliases(canonical_dir, mountinfo));
                }
                for spelling in spellings {
                    let canonical = spelling.join(file_name);
                    if !files.contains(&canonical) {
                        files.push(canonical);
                    }
                }
            }
        }
    }
    Ok(files)
}

/// Whether an enumerated entry must not be named: it lies in a protected directory, or it is an identity file,
/// by name, through a link or as a hard link. Unreadable entries are left out, while circular links are kept as
/// ordinary entries, matching the walkers' tolerance of a looping symlink.
pub(crate) async fn hides_entry(
    walk: &IdentityWalk,
    snapshot: &IdentitySnapshot,
    search_path: &Path,
    path: &Path,
    signal: Option<&CancellationToken>,
    deadline_ms: u64,
) -> Result<bool, MachineOpError> {
    if walk.hidden(path) || walk.hidden(&walked(&walk.start, search_path, path)) {
        return Ok(true);
    }
    match canonicalize_answered(path, signal, deadline_ms).await {
        Ok(canonical) => {
            if walk.hidden(&canonical) {
                return Ok(true);
            }
        }
        Err(error) if error.is_filesystem_not_answering() || error.code == OpErrorCode::Aborted => {
            return Err(error);
        }
        Err(error) if is_symlink_loop_error(&error) => return Ok(false),
        Err(_) => return Ok(true),
    }
    match snapshot
        .check_path_with_signal(path, signal, deadline_ms)
        .await
    {
        Ok(()) => Ok(false),
        Err(error) if error.code == OpErrorCode::PolicyDenied => Ok(true),
        Err(error) if error.is_filesystem_not_answering() || error.code == OpErrorCode::Aborted => {
            Err(error)
        }
        Err(error) if is_symlink_loop_error(&error) => Ok(false),
        Err(_) => Ok(true),
    }
}

/// The walker's coordinate for `full`, reached from `root`: `path.resolve(walk.start, path.relative(root, full))`
/// (senpi `glob.ts`), so a walk never compares a path against directories it has not resolved.
pub(crate) fn walked(start: &Path, root: &Path, full: &Path) -> PathBuf {
    let relative = full.strip_prefix(root).unwrap_or(full);
    resolve(start, relative)
}

/// The protected identity directories as written, canonical, and (on Linux) through every bind mount.
///
/// SAFETY-DIVERGENCE(packages/machine-ops/src/files/identity-walk.ts): upstream protects the whole parent of every
/// identity file, `~/.omo` included, which refuses ls, find and grep in the isolated worktrees below it. That one
/// directory is shared, so only its identity files are hidden, entry by entry (`hides_entry`); an override that
/// names it changes nothing.
pub async fn protected_directories() -> Result<Vec<PathBuf>, MachineOpError> {
    let shared = match shared_home() {
        Some(home) => match canonicalize_filesystem_path(&home).await {
            Ok(path) => Some(path),
            Err(error) if error.code == OpErrorCode::PermissionDenied => None,
            Err(error) => return Err(error),
        },
        None => None,
    };
    let mut originals: Vec<PathBuf> = Vec::new();
    let mut canonical: Vec<PathBuf> = Vec::new();
    for dir in identity_directories() {
        let resolved = match canonicalize_filesystem_path(&dir).await {
            Ok(path) => path,
            // Unresolvable for this user: it stays protected under the name it is written with.
            Err(error) if error.code == OpErrorCode::PermissionDenied => {
                if shared_home().as_ref() != Some(&dir) {
                    originals.push(dir);
                }
                continue;
            }
            Err(error) => return Err(error),
        };
        if shared.as_ref() == Some(&resolved) {
            continue;
        }
        originals.push(dir);
        canonical.push(resolved);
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
    let start = match canonicalize_filesystem_path(root).await {
        Ok(start) => start,
        Err(error) if error.code == OpErrorCode::PermissionDenied => {
            let written = resolve(Path::new(""), root);
            if let Some(denied) = dirs.iter().find(|dir| inside(dir, &written)) {
                return Err(refused(denied));
            }
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    if let Some(denied) = dirs.iter().find(|dir| inside(dir, &start)) {
        return Err(refused(denied));
    }
    let mountinfo = if cfg!(target_os = "linux") {
        filesystem_answer_ms(
            tokio::fs::read_to_string("/proc/self/mountinfo"),
            Path::new("/proc/self/mountinfo"),
            None,
            FILESYSTEM_ANSWER_DEADLINE_MS,
        )
        .await
        .unwrap_or_default()
    } else {
        String::new()
    };
    let loose =
        loose_identity_files(&dirs, &mountinfo, None, FILESYSTEM_ANSWER_DEADLINE_MS).await?;
    Ok(IdentityWalk { start, dirs, loose })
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
            loose: Vec::new(),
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
