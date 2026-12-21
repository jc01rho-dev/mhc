//! Reads Git checkout metadata (worktree root + branch) from the filesystem without spawning Git
//! (senpi `session-worktree.ts`).
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionWorktree {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

fn metadata_line(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let mut file = std::fs::File::open(path).ok()?;
    let mut buf = vec![0u8; 4097];
    use std::io::Read;
    let mut n = 0usize;
    while n < buf.len() {
        match file.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(_) => return None,
        }
    }
    if n == buf.len() {
        return None;
    }
    let value = String::from_utf8_lossy(&buf[..n]).to_string();
    let value = if let Some(v) = value.strip_suffix('\n') {
        v.strip_suffix('\r').unwrap_or(v)
    } else {
        value.as_str()
    };
    if value.contains('\r') || value.contains('\n') || value.contains('\0') {
        return None;
    }
    Some(value.to_owned())
}

fn is_hex(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_hexdigit())
}

fn read_head(root: &Path, git: &Path) -> SessionWorktree {
    let Some(head) = metadata_line(&git.join("HEAD")) else {
        return SessionWorktree::default();
    };
    let worktree = root.to_string_lossy().into_owned();
    // detached HEAD: 40 or 64 hex chars
    if (head.len() == 40 || head.len() == 64) && is_hex(&head) {
        return SessionWorktree {
            worktree: Some(worktree),
            branch: None,
        };
    }
    let prefix = "ref: refs/heads/";
    if !head.starts_with(prefix) {
        return SessionWorktree::default();
    }
    let branch = &head[prefix.len()..];
    if branch == ".invalid" {
        return SessionWorktree {
            worktree: Some(worktree),
            branch: None,
        };
    }
    if branch.is_empty()
        || branch.starts_with('-')
        || branch.ends_with('.')
        || branch.contains("..")
        || branch.contains("@{")
        || branch
            .chars()
            .any(|c| c.is_control() || " \t\n\r\0~^:?*[]\\".contains(c))
        || branch
            .split('/')
            .any(|part| part.is_empty() || part.starts_with('.') || part.ends_with(".lock"))
    {
        return SessionWorktree::default();
    }
    SessionWorktree {
        worktree: Some(worktree),
        branch: Some(branch.to_owned()),
    }
}

fn normalize_join(dir: &Path, target: &str) -> PathBuf {
    let p = if Path::new(target).is_absolute() {
        PathBuf::from(target)
    } else {
        dir.join(target)
    };
    // Lexical normalization, matching Node path.resolve.
    let mut out = PathBuf::new();
    for component in p.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

fn inspect(dir: &Path, cache: &mut BTreeMap<PathBuf, SessionWorktree>) -> SessionWorktree {
    let marker = dir.join(".git");
    let stat = match std::fs::symlink_metadata(&marker) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let Some(parent) = dir.parent() else {
                return SessionWorktree::default();
            };
            if parent == dir {
                return SessionWorktree::default();
            }
            return lookup(parent, cache);
        }
        Err(_) => return SessionWorktree::default(),
    };
    if stat.file_type().is_symlink() {
        return SessionWorktree::default();
    }
    if stat.is_dir() {
        return read_head(dir, &marker);
    }
    if stat.is_file() {
        let Some(target) = metadata_line(&marker) else {
            return SessionWorktree::default();
        };
        match regex_gitdir(&target) {
            Some(t) => {
                let git = normalize_join(dir, &t);
                read_head(dir, &git)
            }
            None => SessionWorktree::default(),
        }
    } else {
        SessionWorktree::default()
    }
}

fn regex_gitdir(s: &str) -> Option<String> {
    // upstream regex /^gitdir: (.+)$/ applied to metadataLine(marker) (already no newline)
    let prefix = "gitdir: ";
    let rest = s.strip_prefix(prefix)?;
    if rest.is_empty() {
        return None;
    }
    Some(rest.to_owned())
}

fn lookup(dir: &Path, cache: &mut BTreeMap<PathBuf, SessionWorktree>) -> SessionWorktree {
    if let Some(v) = cache.get(dir) {
        return v.clone();
    }
    let value = inspect(dir, cache);
    cache.insert(dir.to_path_buf(), value.clone());
    value
}

pub fn session_worktrees_sync<I, S>(cwds: I) -> BTreeMap<String, SessionWorktree>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let cwds: Vec<String> = cwds.into_iter().map(|s| s.as_ref().to_owned()).collect();
    let mut result = BTreeMap::new();
    let mut unique = std::collections::BTreeSet::new();
    for c in cwds {
        unique.insert(c.clone());
    }
    let mut cache: BTreeMap<PathBuf, SessionWorktree> = BTreeMap::new();
    let remaining: Vec<String> = unique.into_iter().collect();
    for cwd in &remaining {
        if !Path::new(cwd).is_absolute() {
            continue;
        }
        let realpath = match std::fs::canonicalize(cwd).map(maho_core::paths::strip_verbatim_prefix)
        {
            Ok(p) => p,
            Err(_) => {
                result.insert(cwd.clone(), SessionWorktree::default());
                continue;
            }
        };
        let val = lookup(&realpath, &mut cache);
        result.insert(cwd.clone(), val);
    }
    result
}

pub async fn session_worktrees<I, S>(cwds: I) -> BTreeMap<String, SessionWorktree>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let cwds: Vec<String> = cwds.into_iter().map(|s| s.as_ref().to_owned()).collect();
    tokio::task::spawn_blocking(move || session_worktrees_sync(&cwds))
        .await
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_shared_checkout_and_nested() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = maho_core::paths::strip_verbatim_prefix(
            std::fs::canonicalize(temp.path()).expect("canonicalize temp"),
        );
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join("first")).unwrap();
        std::fs::create_dir_all(dir.join("second").join("nested").join(".git")).unwrap();
        std::fs::create_dir_all(dir.join("broken")).unwrap();
        std::fs::write(dir.join(".git").join("HEAD"), "ref: refs/heads/team/main\n").unwrap();
        std::fs::write(
            dir.join("second").join("nested").join(".git").join("HEAD"),
            "b".repeat(64),
        )
        .unwrap();
        std::fs::write(dir.join("broken").join(".git"), "not a git pointer").unwrap();
        let first = dir.join("first").to_string_lossy().to_string();
        let second = dir.join("second").to_string_lossy().to_string();
        let nested = dir
            .join("second")
            .join("nested")
            .to_string_lossy()
            .to_string();
        let missing = dir.join("missing").to_string_lossy().to_string();
        let broken = dir.join("broken").to_string_lossy().to_string();
        let locations = session_worktrees_sync([
            first.clone(),
            first.clone(),
            second.clone(),
            nested.clone(),
            missing.clone(),
            broken.clone(),
        ]);
        assert_eq!(locations.len(), 5);
        assert_eq!(
            locations.get(&first),
            Some(&SessionWorktree {
                worktree: Some(dir.to_string_lossy().to_string()),
                branch: Some("team/main".to_owned()),
            })
        );
        assert_eq!(locations.get(&first), locations.get(&second));
        assert_eq!(
            locations.get(&nested),
            Some(&SessionWorktree {
                worktree: Some(nested.clone()),
                branch: None,
            })
        );
        assert_eq!(locations.get(&missing), Some(&SessionWorktree::default()));
        assert_eq!(locations.get(&broken), Some(&SessionWorktree::default()));
    }

    #[test]
    fn invalid_branches_report_nothing() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = maho_core::paths::strip_verbatim_prefix(
            std::fs::canonicalize(temp.path()).expect("canonicalize temp"),
        );
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join("first")).unwrap();
        let head = dir.join(".git").join("HEAD");
        let first = dir.join("first").to_string_lossy().to_string();
        let oversized = "x".repeat(8192);
        let invalid_values = [
            "ref: refs/heads/../a",
            "ref: refs/heads/one\nmore",
            oversized.as_str(),
        ];
        for invalid in invalid_values {
            std::fs::write(&head, invalid).unwrap();
            let loc = session_worktrees_sync([first.clone()]);
            assert_eq!(loc.get(&first), Some(&SessionWorktree::default()));
        }
        std::fs::write(&head, "ref: refs/heads/.invalid\n").unwrap();
        let loc = session_worktrees_sync([first.clone()]);
        assert_eq!(
            loc.get(&first),
            Some(&SessionWorktree {
                worktree: Some(dir.to_string_lossy().to_string()),
                branch: None,
            })
        );
    }

    #[tokio::test]
    async fn async_session_worktrees_resolves_off_thread() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = maho_core::paths::strip_verbatim_prefix(
            std::fs::canonicalize(temp.path()).expect("canonicalize temp"),
        );
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let cwd = dir.to_string_lossy().to_string();
        let locations = session_worktrees([cwd.as_str()]).await;
        assert_eq!(
            locations.get(&cwd),
            Some(&SessionWorktree {
                worktree: Some(cwd.clone()),
                branch: Some("main".to_owned()),
            })
        );
    }

    #[test]
    fn linked_worktree_gitdir_file_resolves_root_and_branch() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = maho_core::paths::strip_verbatim_prefix(
            std::fs::canonicalize(temp.path()).expect("canonicalize temp"),
        );
        let gitdir = dir.join("repo.git").join("worktrees").join("wt-1");
        let linked = dir.join("wt-1");
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::create_dir_all(linked.join("sub")).unwrap();
        std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/feature/wt\n").unwrap();
        std::fs::write(linked.join(".git"), "gitdir: ../repo.git/worktrees/wt-1\n").unwrap();
        let sub = linked.join("sub").to_string_lossy().to_string();
        let locations = session_worktrees_sync([sub.as_str()]);
        assert_eq!(
            locations.get(&sub),
            Some(&SessionWorktree {
                worktree: Some(linked.to_string_lossy().to_string()),
                branch: Some("feature/wt".to_owned()),
            })
        );
    }
}
