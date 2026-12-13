//! Folders a walk never enters unless it started at or inside one (senpi `files/privacy-protected.ts`, senpi#7562).
//!
//! macOS asks the user before a process reads any of these (TCC): the home folders below (Mail, Messages, Safari and
//! other apps live under `~/Library`), the removable and network volumes under `/Volumes` and `/Network`, and
//! `/System/Volumes`, the data volume's second path to all of them. A search that walks into one raises a prompt on the
//! searching process's behalf, again for every new binary of it (omo#15240).
//!
//! deviation: upstream also spells the excluded folders as `fd --exclude` arguments; this crate has only the in-process
//! walker, so only the directory judgement is carried.

use std::path::{Path, PathBuf};

const DARWIN_HOME_FOLDERS: [&str; 7] = [
    "Desktop",
    "Documents",
    "Downloads",
    "Library",
    "Movies",
    "Music",
    "Pictures",
];
const DARWIN_SYSTEM_FOLDERS: [&str; 3] = ["/Network", "/System/Volumes", "/Volumes"];

/// Folders a walk never enters unless it started at or inside one; compared the way the platform's volume does.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProtectedDirs {
    pub paths: Vec<PathBuf>,
    pub case_insensitive: bool,
}

/// The folders `platform` protects below `home`: none off macOS, like the platform itself.
pub fn privacy_protected_dirs(platform: &str, home: &Path) -> ProtectedDirs {
    if platform != "darwin" {
        return ProtectedDirs::default();
    }
    let mut paths: Vec<PathBuf> = DARWIN_HOME_FOLDERS
        .iter()
        .map(|name| home.join(name))
        .collect();
    paths.extend(DARWIN_SYSTEM_FOLDERS.iter().map(PathBuf::from));
    ProtectedDirs {
        paths,
        case_insensitive: true,
    }
}

/// [`privacy_protected_dirs`] for this process, from `$HOME`.
pub fn current_privacy_protected_dirs() -> ProtectedDirs {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    privacy_protected_dirs(std::env::consts::OS, &home)
}

/// The protected folders strictly below one walk's start, compared through `dirs`' fold.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WalkGuard {
    case_insensitive: bool,
    skipped: Vec<PathBuf>,
}

impl WalkGuard {
    /// Whether this directory met during the walk is left unentered.
    pub fn skips(&self, dir: &Path) -> bool {
        let folded = fold(dir, self.case_insensitive);
        self.skipped.iter().any(|known| *known == folded)
    }
}

fn fold(path: &Path, case_insensitive: bool) -> PathBuf {
    if !case_insensitive {
        return path.to_path_buf();
    }
    #[cfg(target_os = "macos")]
    let normalized = {
        use unicode_normalization::UnicodeNormalization;
        let text = path.to_string_lossy().nfc().collect::<String>();
        PathBuf::from(text)
    };
    // Elsewhere NFC and its lowercased form are the same bytes for these ASCII folder names.
    #[cfg(not(target_os = "macos"))]
    let normalized = path.to_path_buf();
    let text = normalized.to_string_lossy().to_lowercase();
    PathBuf::from(text)
}

/// The guard of one walk from `search_path`: a protected folder is skipped only when it lies strictly below the
/// start, so a search started inside `~/Library` still reads it (senpi `walkGuard`).
pub fn walk_guard(search_path: &Path, dirs: &ProtectedDirs) -> WalkGuard {
    let start = if search_path.is_absolute() {
        search_path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(search_path))
            .unwrap_or_else(|_| search_path.to_path_buf())
    };
    let mut skipped = Vec::new();
    for dir in &dirs.paths {
        let Ok(relative) = dir.strip_prefix(&start) else {
            continue;
        };
        // Equal to the start is not below it: the walk was asked for that folder.
        if relative.components().next().is_none() {
            continue;
        }
        skipped.push(fold(dir, dirs.case_insensitive));
    }
    WalkGuard {
        case_insensitive: dirs.case_insensitive,
        skipped,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(dirs: &ProtectedDirs) -> Vec<String> {
        dirs.paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn only_darwin_protects_folders() {
        let home = Path::new("/Users/someone");
        assert_eq!(
            privacy_protected_dirs("linux", home),
            ProtectedDirs::default()
        );
        assert_eq!(
            paths(&privacy_protected_dirs("darwin", home)),
            [
                "/Users/someone/Desktop",
                "/Users/someone/Documents",
                "/Users/someone/Downloads",
                "/Users/someone/Library",
                "/Users/someone/Movies",
                "/Users/someone/Music",
                "/Users/someone/Pictures",
                "/Network",
                "/System/Volumes",
                "/Volumes",
            ]
        );
    }

    #[test]
    fn a_walk_from_home_skips_every_protected_folder_below_it() {
        let dirs = privacy_protected_dirs("darwin", Path::new("/Users/someone"));
        let guard = walk_guard(Path::new("/Users/someone"), &dirs);
        assert!(guard.skips(Path::new("/Users/someone/Downloads")));
        assert!(guard.skips(Path::new("/Users/someone/Library")));
        // The platform's volume is case-insensitive, so a differently cased spelling of the same folder is too.
        assert!(guard.skips(Path::new("/Users/someone/downloads")));
        assert!(!guard.skips(Path::new("/Users/someone/projects")));
        // A sibling is not below the start.
        assert!(!guard.skips(Path::new("/Users/other/Downloads")));
    }

    #[test]
    fn a_walk_started_inside_a_protected_folder_still_reads_it() {
        let dirs = privacy_protected_dirs("darwin", Path::new("/Users/someone"));
        let dirs = privacy_protected_dirs("darwin", Path::new("/Users/someone"));
        let guard = walk_guard(Path::new("/Users/someone/Library/Mail"), &dirs);
        assert!(!guard.skips(Path::new("/Users/someone/Library")));
        assert!(!guard.skips(Path::new("/Users/someone/Library/Mail")));
        assert!(
            !walk_guard(Path::new("/Users/someone/Downloads"), &dirs)
                .skips(Path::new("/Users/someone/Downloads"))
        );
    }
}
