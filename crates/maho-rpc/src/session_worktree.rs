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

fn metadata_line(path: &str) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let mut file = std::fs::File::open(path).ok()?;
    let mut buf = vec![0u8; 4097];
    use std::io::Read;
    let n = file.read(&mut buf).ok()?;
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

fn read_head(root: &str, git: &str) -> SessionWorktree {
    let head = match metadata_line(&format!("{}/HEAD", git.trim_end_matches('/'))) {
        Some(s) => s,
        None => return SessionWorktree::default(),
    };
    let head = head.trim().to_owned();
    // detached HEAD: 40 or 64 hex chars
    if (head.len() == 40 || head.len() == 64) && is_hex(&head) {
        return SessionWorktree {
            worktree: Some(root.to_owned()),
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
            worktree: Some(root.to_owned()),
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
            .any(|c| c.is_control() || " \t\n\r\0~^:?*[\\".contains(c))
        || branch
            .split('/')
            .any(|part| part.is_empty() || part.starts_with('.') || part.ends_with(".lock"))
    {
        return SessionWorktree::default();
    }
    SessionWorktree {
        worktree: Some(root.to_owned()),
        branch: Some(branch.to_owned()),
    }
}

fn normalize_join(dir: &Path, target: &str) -> PathBuf {
    let p = Path::new(target);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        dir.join(target)
    }
}

fn inspect(dir: &str, cache: &mut BTreeMap<String, SessionWorktree>) -> SessionWorktree {
    let marker = format!("{}/.git", dir.trim_end_matches('/'));
    let stat = std::fs::symlink_metadata(&marker);
    let stat = match stat {
        Ok(m) => m,
        Err(_) => {
            // ENOENT -> parent traversal; other errors -> no metadata
            let parent = Path::new(dir)
                .parent()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            if parent.is_empty() || parent == dir {
                return SessionWorktree::default();
            }
            // We don't know if ENOENT; attempt parent traversal anyway (matches upstream ENOENT path).
            return lookup(&parent, cache);
        }
    };
    if stat.file_type().is_symlink() {
        return SessionWorktree::default();
    }
    if stat.is_dir() {
        return read_head(dir, &marker);
    }
    if stat.is_file() {
        let target = match metadata_line(&marker) {
            Some(s) => s,
            None => return SessionWorktree::default(),
        };
        let caps = regex_gitdir(&target);
        match caps {
            Some(t) => {
                let git = normalize_join(Path::new(dir), &t);
                read_head(dir, &git.to_string_lossy())
            }
            None => SessionWorktree::default(),
        }
    } else {
        SessionWorktree::default()
    }
}

fn regex_gitdir(s: &str) -> Option<String> {
    // parse "gitdir: (.+)"
    let trimmed = s.trim();
    // upstream regex /^gitdir: (.+)$/ applied to metadataLine(marker) (already no newline)
    let prefix = "gitdir: ";
    if let Some(rest) = trimmed.strip_prefix(prefix) {
        Some(rest.to_owned())
    } else {
        None
    }
}

fn lookup(dir: &str, cache: &mut BTreeMap<String, SessionWorktree>) -> SessionWorktree {
    if let Some(v) = cache.get(dir) {
        return v.clone();
    }
    let value = inspect(dir, cache);
    cache.insert(dir.to_owned(), value.clone());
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
    let mut cache: BTreeMap<String, SessionWorktree> = BTreeMap::new();
    let remaining: Vec<String> = unique.into_iter().collect();
    for cwd in &remaining {
        if !Path::new(cwd).is_absolute() {
            continue;
        }
        let realpath = match std::fs::canonicalize(cwd) {
            Ok(p) => p,
            Err(_) => {
                result.insert(cwd.clone(), SessionWorktree::default());
                continue;
            }
        };
        let val = lookup(&realpath.to_string_lossy(), &mut cache);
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
        let dir = std::env::temp_dir().join("mhc-wt-test");
        let _ = std::fs::remove_dir_all(&dir);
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
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_branches_report_nothing() {
        let dir = std::env::temp_dir().join("mhc-wt-invalid");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join("first")).unwrap();
        let head = dir.join(".git").join("HEAD");
        let first = dir.join("first").to_string_lossy().to_string();
        for invalid in ["ref: refs/heads/../a", "ref: refs/heads/one\nmore"] {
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
        let _ = std::fs::remove_dir_all(&dir);
    }
}
