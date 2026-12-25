//! Repository backup/restore primitives for `/memfs`.
//! Port of `components/memory/commands/backup.ts` at pin 77f3067f1.

use std::{
    fs,
    path::{Path, PathBuf},
};

use super::types::{MemoryCommandDeps, MemoryCommandIdentity};

pub const BACKUP_PREFIX: &str = "memory-backup-";

pub fn backup_timestamp(epoch_ms: i64) -> String {
    match chrono::DateTime::from_timestamp_millis(epoch_ms) {
        Some(instant) => format!("{}-{}", instant.format("%Y%m%d"), instant.format("%H%M%S")),
        None => String::new(),
    }
}

fn backup_root(identity: &MemoryCommandIdentity) -> &Path {
    &identity.identity_paths.root
}

/// Copies the repository to a fresh sibling directory; never clobbers an existing backup.
pub fn create_repo_backup(
    deps: &MemoryCommandDeps,
    identity: &MemoryCommandIdentity,
) -> Result<PathBuf, String> {
    let stamp = backup_timestamp(deps.now_ms());
    let root = backup_root(identity);
    let mut candidate = root.join(format!("{BACKUP_PREFIX}{stamp}"));
    let mut suffix = 2u32;
    while candidate.exists() {
        candidate = root.join(format!("{BACKUP_PREFIX}{stamp}-{suffix}"));
        suffix += 1;
    }
    // The recall text store is a cache as large as twice the notes, and sessions replace its files
    // while this runs.
    let recall_texts = identity
        .identity_paths
        .repo
        .join(".git")
        .join(memory_core::recall::RECALL_TEXT_STORE_NAME);
    copy_dir_recursive(
        &identity.identity_paths.repo,
        &candidate,
        Some(&recall_texts),
    )
    .map_err(|error| error.to_string())?;
    Ok(candidate)
}

pub fn list_repo_backups(identity: &MemoryCommandIdentity) -> Vec<String> {
    let Ok(entries) = fs::read_dir(backup_root(identity)) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with(BACKUP_PREFIX))
        .collect();
    names.sort();
    names
}

pub struct RestoreResult {
    pub restored: String,
    pub safety_backup: Option<PathBuf>,
}

pub fn restore_repo_backup(
    deps: &MemoryCommandDeps,
    identity: &MemoryCommandIdentity,
    name: &str,
) -> Result<RestoreResult, String> {
    let source = backup_root(identity).join(name);
    let repo_dir = &identity.identity_paths.repo;
    // No recall term-store save may write into the repository while it is replaced.
    let safety_backup = memory_core::recall::with_recall_term_saves_excluded(
        repo_dir,
        || -> Result<Option<PathBuf>, String> {
            let safety_backup = if repo_dir.exists() {
                Some(create_repo_backup(deps, identity)?)
            } else {
                None
            };
            if let Err(error) = fs::remove_dir_all(repo_dir)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                return Err(error.to_string());
            }
            copy_dir_recursive(&source, repo_dir, None).map_err(|error| error.to_string())?;
            Ok(safety_backup)
        },
    )?;
    Ok(RestoreResult {
        restored: name.to_owned(),
        safety_backup,
    })
}

/// Copy a directory tree. Symlinks are copied as links and never followed, so a link loop or a
/// link to a large directory outside the tree cannot make a backup recurse without end or copy
/// unrelated data.
///
/// `destination` must be a new path: both callers copy into a fresh backup directory or into a
/// repository directory they just removed. An entry already there is not merged; a link fails the
/// copy with `AlreadyExists`. `skip` is a path under `source` that is left out.
fn copy_dir_recursive(
    source: &Path,
    destination: &Path,
    skip: Option<&Path>,
) -> std::io::Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        if skip == Some(entry.path().as_path()) {
            continue;
        }
        let target = destination.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            copy_link(&entry.path(), &file_type, &target)?;
        } else if file_type.is_dir() {
            copy_dir_recursive(&entry.path(), &target, skip)?;
        } else {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Recreate the symlink `source` at `target` with the same link text. `file_type` is the link's
/// own type (never its target's), so a dangling link or a link loop is copied like any other.
#[cfg_attr(not(windows), allow(unused_variables))]
fn copy_link(source: &Path, file_type: &fs::FileType, target: &Path) -> std::io::Result<()> {
    let link = fs::read_link(source)?;
    #[cfg(unix)]
    let made = std::os::unix::fs::symlink(&link, target);
    #[cfg(windows)]
    let made = if std::os::windows::fs::FileTypeExt::is_symlink_dir(file_type) {
        std::os::windows::fs::symlink_dir(&link, target)
    } else {
        std::os::windows::fs::symlink_file(&link, target)
    };
    #[cfg(not(any(unix, windows)))]
    let made: std::io::Result<()> = Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "symlinks are not supported here",
    ));
    made
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{FakeDepsOverrides, fake_deps, temp_identity};
    use super::*;

    #[test]
    fn a_backup_leaves_the_recall_text_cache_out_and_keeps_the_repository() {
        let (_root, identity) = temp_identity();
        let git = identity.identity_paths.repo.join(".git");
        let cache = git.join(memory_core::recall::RECALL_TEXT_STORE_NAME);
        fs::create_dir_all(&cache).expect("cache dir");
        fs::write(cache.join("a.seg"), "cache").expect("segment");
        fs::write(git.join("HEAD"), "ref: refs/heads/main\n").expect("head");
        let fake = fake_deps(Some(identity.clone()), FakeDepsOverrides::default());

        let backup = create_repo_backup(&fake.deps, &identity).expect("backup");

        assert!(backup.join(".git/HEAD").is_file());
        assert!(
            !backup
                .join(".git")
                .join(memory_core::recall::RECALL_TEXT_STORE_NAME)
                .exists()
        );
    }

    /// Given a repository tree with a directory link back to itself, a link outside the tree, a
    /// dangling link, a file link and a mutual link loop, when it is backed up, then the copy
    /// finishes and every link is copied as a link with the same link text.
    #[cfg(unix)]
    #[test]
    fn copy_dir_recursive_keeps_symlinks_as_links_and_survives_a_loop() {
        let dir = tempfile::tempdir().expect("dir");
        let from = dir.path().join("repo");
        let outside = dir.path().join("outside");
        fs::create_dir_all(from.join("notes")).expect("notes");
        fs::create_dir_all(&outside).expect("outside");
        fs::write(outside.join("big.bin"), "not memory").expect("outside file");
        fs::write(from.join("notes/a.md"), "a").expect("note");
        std::os::unix::fs::symlink(".", from.join("notes/loop")).expect("loop");
        std::os::unix::fs::symlink(&outside, from.join("home")).expect("home");
        std::os::unix::fs::symlink("missing.md", from.join("notes/gone")).expect("dangling");
        std::os::unix::fs::symlink("a.md", from.join("notes/b.md")).expect("file link");
        std::os::unix::fs::symlink("y", from.join("x")).expect("x");
        std::os::unix::fs::symlink("x", from.join("y")).expect("y");
        let to = dir.path().join("copy");

        copy_dir_recursive(&from, &to, None).expect("copy");

        assert_eq!(fs::read_to_string(to.join("notes/a.md")).expect("a"), "a");
        let looped = fs::symlink_metadata(to.join("notes/loop")).expect("loop");
        assert!(looped.file_type().is_symlink());
        assert_eq!(
            fs::read_link(to.join("notes/loop")).expect("link"),
            Path::new(".")
        );
        // The link is recreated as a link to the same target, not as a copy of the target's
        // contents: a directory copy would make `home` a real directory here.
        let home = fs::symlink_metadata(to.join("home")).expect("home");
        assert!(home.file_type().is_symlink(), "link target is not copied");
        assert_eq!(fs::read_link(to.join("home")).expect("home link"), outside);
        for (name, link) in [
            ("notes/gone", "missing.md"),
            ("notes/b.md", "a.md"),
            ("x", "y"),
            ("y", "x"),
        ] {
            let copied = fs::symlink_metadata(to.join(name)).expect("copied link");
            assert!(
                copied.file_type().is_symlink(),
                "{name} is copied as a link"
            );
            assert_eq!(
                fs::read_link(to.join(name)).expect("link text"),
                Path::new(link)
            );
        }
    }
}
