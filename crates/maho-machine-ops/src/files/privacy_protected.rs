//! Folders a walk never enters unless it started at or inside one (senpi `files/privacy-protected.ts`, senpi#7562).
//!
//! macOS asks the user before a process reads any of these (TCC): the home folders below (Mail, Messages, Safari and
//! other apps live under `~/Library`), the removable and network volumes under `/Volumes` and `/Network`, and
//! `/System/Volumes`, the data volume's second path to all of them. A search that walks into one raises a prompt on the
//! searching process's behalf, again for every new binary of it (omo#15240).
//!
//! deviation: upstream also spells the excluded folders as `fd --exclude` arguments; this crate has only the in-process
//! walker, so only the directory judgement is carried.

use std::path::{Component, Path, PathBuf};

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

/// Whether `platform` is macOS, in either spelling Rust uses: `std::env::consts::OS` says `macos`, while senpi and the
/// rest of this crate's tests say `darwin`.
pub fn is_darwin(platform: &str) -> bool {
    matches!(platform, "darwin" | "macos")
}

/// The folders `platform` protects below `home`: none off macOS, like the platform itself.
pub fn privacy_protected_dirs(platform: &str, home: &Path) -> ProtectedDirs {
    if !is_darwin(platform) {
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
///
/// The platform comes from the build's own target, not from a string: `std::env::consts::OS` spells macOS `macos`, so a
/// check written only for `darwin` silently disabled the protection on the one platform that has it.
pub fn current_privacy_protected_dirs() -> ProtectedDirs {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    privacy_protected_dirs(host_platform(), &home)
}

/// This build's platform in `std::env::consts::OS`'s spelling.
pub const fn host_platform() -> &'static str {
    std::env::consts::OS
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
        let folded = fold(&absolute(dir), self.case_insensitive);
        self.skipped.iter().any(|known| *known == folded)
    }
}

/// An absolute, lexically normalized spelling of `path`: `.`/`..` and a doubled separator never decide a comparison.
pub fn absolute(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

fn fold(path: &Path, case_insensitive: bool) -> PathBuf {
    if !case_insensitive {
        return path.to_path_buf();
    }
    // The volume compares names the way it stores them: NFC-normalized on macOS, then case-folded.
    #[cfg(target_os = "macos")]
    let normalized = {
        use unicode_normalization::UnicodeNormalization;
        PathBuf::from(path.to_string_lossy().nfc().collect::<String>())
    };
    // Elsewhere NFC and these ASCII folder names are the same bytes.
    #[cfg(not(target_os = "macos"))]
    let normalized = path.to_path_buf();
    PathBuf::from(normalized.to_string_lossy().to_lowercase())
}

/// The guard of one walk from `search_path`: a protected folder is skipped only when it lies strictly below the
/// start, so a search started inside `~/Library` still reads it (senpi `walkGuard`). Both sides are absolute and
/// normalized, and on a case-insensitive volume they compare folded.
pub fn walk_guard(search_path: &Path, dirs: &ProtectedDirs) -> WalkGuard {
    let start = fold(&absolute(search_path), dirs.case_insensitive);
    let mut skipped = Vec::new();
    for dir in &dirs.paths {
        let protected = fold(&absolute(dir), dirs.case_insensitive);
        let Ok(relative) = protected.strip_prefix(&start) else {
            continue;
        };
        // Equal to the start is not below it: the walk was asked for that folder.
        if relative.components().next().is_none() {
            continue;
        }
        skipped.push(protected);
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
        // Rust's own spelling of the platform protects the same folders, so the process-wide lookup is never empty
        // on a Mac because of a name mismatch.
        assert_eq!(
            privacy_protected_dirs("macos", home),
            privacy_protected_dirs("darwin", home)
        );
    }

    #[test]
    fn the_process_wide_lookup_matches_this_builds_own_platform() {
        // senpi#7562 regression: `std::env::consts::OS` spells macOS `macos`, so a `darwin`-only check turned the
        // protection off exactly where it was needed.
        let home = Path::new("/Users/someone");
        assert_eq!(
            privacy_protected_dirs(host_platform(), home),
            privacy_protected_dirs(
                if cfg!(target_os = "macos") {
                    "darwin"
                } else {
                    "linux"
                },
                home
            )
        );
        assert_eq!(is_darwin(std::env::consts::OS), cfg!(target_os = "macos"));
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
    fn dot_and_dotdot_segments_and_a_trailing_separator_do_not_hide_a_protected_folder() {
        let dirs = privacy_protected_dirs("darwin", Path::new("/Users/someone"));
        let guard = walk_guard(Path::new("/Users/someone"), &dirs);
        for spelling in [
            "/Users/someone/./Downloads",
            "/Users/someone/Desktop/../Downloads",
            "/Users/someone/Downloads/",
            "/Users/someone//Downloads",
        ] {
            assert!(
                guard.skips(Path::new(spelling)),
                "{spelling} names the protected folder"
            );
        }
        // The same holds for the start: a walk begun through `..` still knows where it began.
        let roundabout = walk_guard(Path::new("/Users/someone/Desktop/../Desktop/.."), &dirs);
        assert!(roundabout.skips(Path::new("/Users/someone/Music")));
    }

    #[test]
    fn a_case_insensitive_start_still_matches_its_protected_folders() {
        let dirs = privacy_protected_dirs("darwin", Path::new("/Users/someone"));
        let guard = walk_guard(Path::new("/users/SOMEONE"), &dirs);
        assert!(guard.skips(Path::new("/Users/someone/Downloads")));
        // A case-sensitive volume compares exactly, as before.
        let exact = ProtectedDirs {
            case_insensitive: false,
            ..dirs
        };
        assert!(
            !walk_guard(Path::new("/users/SOMEONE"), &exact)
                .skips(Path::new("/Users/someone/Downloads"))
        );
    }

    #[test]
    fn a_walk_started_inside_a_protected_folder_still_reads_it() {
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
