//! The system directories a macOS host's PATH must reach, whoever launched the host (senpi#8030, fixes senpi#8027).
//!
//! Every child of the host - the bash tool, eval kernels, tool children - inherits the host's environment. A host
//! started by launchd or an app with a hand-built PATH (a LaunchAgent's
//! `$HOME/.bun/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin`) lacks `/usr/sbin` and `/sbin`, so `scutil`,
//! `sysctl` and `lsof` were "command not found" in every session on that host, while a host started from a login
//! shell had them: `path_helper(8)` had already run there.
//!
//! The host therefore applies path_helper's sources once at startup: `/etc/paths`, then every file in
//! `/etc/paths.d` in lexical order, one directory per line. Unlike path_helper, which puts those directories first,
//! the entries the launcher chose stay first and in their order: a missing system directory is appended, and one
//! already present is not repeated. No login shell runs per command.
//!
//! SAFETY-DIVERGENCE(senpi modes/rpc/host-system-path.ts): upstream assigns `process.env.PATH` once at host start.
//! This fork's CLI applies the same merge to the real process environment, while still single-threaded, before `run()`
//! starts any session or child ([`merged_process_path`]); a caller that builds a child environment by hand merges it
//! through [`merge_system_path`]. The result is the environment upstream's children inherit.
//!
//! The reads are injected ([`SystemPathFiles`]) and [`append_missing_system_paths`] is pure, so the merge is
//! testable on any host; only the `/etc` reads are gated on darwin.

use std::collections::BTreeMap;

pub const PATHS_FILE: &str = "/etc/paths";
pub const PATHS_DIR: &str = "/etc/paths.d";

/// The reads path_helper does, injected so the merge is testable without the machine's own files.
pub trait SystemPathFiles {
    /// The file's text, or `None` when it cannot be read (absent, a directory, no permission).
    fn read_file(&self, path: &str) -> Option<String>;
    /// The directory's entry names, or an empty list when it cannot be read.
    fn read_dir(&self, path: &str) -> Vec<String>;
}

/// A [`SystemPathFiles`] over the real filesystem (the production reader, which only darwin reads).
#[cfg(target_os = "macos")]
pub struct FsPathFiles;

#[cfg(target_os = "macos")]
impl SystemPathFiles for FsPathFiles {
    fn read_file(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }
    fn read_dir(&self, path: &str) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(path) else {
            return Vec::new();
        };
        entries
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect()
    }
}

/// The directories path_helper would list, in its order: `/etc/paths`, then `/etc/paths.d/*` by name.
pub fn system_path_entries(files: &dyn SystemPathFiles) -> Vec<String> {
    let mut names = files.read_dir(PATHS_DIR);
    names.sort();
    let mut sources = vec![PATHS_FILE.to_owned()];
    sources.extend(names.iter().map(|name| format!("{PATHS_DIR}/{name}")));
    sources
        .iter()
        .flat_map(|path| {
            files
                .read_file(path)
                .unwrap_or_default()
                .split('\n')
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Appends `entries` that `current` lacks, in order and once each, after the entries it already has.
pub fn append_missing_system_paths(current: &str, entries: &[String]) -> String {
    let mut present: std::collections::HashSet<&str> = current.split(':').collect();
    let mut missing: Vec<&str> = Vec::new();
    for entry in entries {
        if entry.is_empty() || present.contains(entry.as_str()) {
            continue;
        }
        present.insert(entry.as_str());
        missing.push(entry.as_str());
    }
    if missing.is_empty() {
        return current.to_owned();
    }
    if current.is_empty() {
        missing.join(":")
    } else {
        format!("{current}:{}", missing.join(":"))
    }
}

/// The merged `PATH` for `current` on `platform`, or `None` when it must stay exactly as it is (a complete PATH, or
/// any platform but darwin, whose files are then never read).
pub fn merged_system_path(
    platform: &str,
    current: Option<&str>,
    files: &dyn SystemPathFiles,
) -> Option<String> {
    if platform != "darwin" {
        return None;
    }
    let current = current.unwrap_or_default();
    let merged = append_missing_system_paths(current, &system_path_entries(files));
    let changed = merged != current || (current.is_empty() && !merged.is_empty());
    changed.then_some(merged)
}

/// The machine's system directories, read once per process.
#[cfg(target_os = "macos")]
fn cached_system_entries() -> &'static [String] {
    static ENTRIES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    ENTRIES.get_or_init(|| system_path_entries(&FsPathFiles))
}

/// The `PATH` this process's children must inherit on darwin: the launcher's entries, then path_helper's system
/// directories it lacks (senpi#8027 - `scutil`, `sysctl` and `lsof` live in `/usr/sbin`). `None` on any other platform
/// and when the PATH already reaches them. The files are read once per process.
pub fn merged_process_path(current: Option<&str>) -> Option<String> {
    #[cfg(target_os = "macos")]
    let entries: &[String] = cached_system_entries();
    // Every other platform has no path_helper: nothing is read and nothing is appended.
    #[cfg(not(target_os = "macos"))]
    let entries: &[String] = &[];
    merged_system_path_from(current, entries)
}

/// [`merged_process_path`] over an already-read entry list, so the darwin rule runs in tests on any host.
pub fn merged_system_path_from(current: Option<&str>, entries: &[String]) -> Option<String> {
    if entries.is_empty() {
        return None;
    }
    let current = current.unwrap_or_default();
    let merged = append_missing_system_paths(current, entries);
    let changed = merged != current || (current.is_empty() && !merged.is_empty());
    changed.then_some(merged)
}

/// Merges [`merged_process_path`] into `env`'s PATH, for a caller that builds a child environment from the process
/// environment rather than rewriting it in place.
pub fn merge_system_path(env: &mut BTreeMap<String, String>) {
    let current = env.get("PATH").cloned();
    if let Some(merged) = merged_process_path(current.as_deref()) {
        env.insert("PATH".to_owned(), merged);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A [`SystemPathFiles`] over a fixed file map, whose directory listing is the map's own keys.
    struct Files(BTreeMap<String, String>);

    impl SystemPathFiles for Files {
        fn read_file(&self, path: &str) -> Option<String> {
            self.0.get(path).cloned()
        }
        fn read_dir(&self, path: &str) -> Vec<String> {
            let prefix = format!("{path}/");
            self.0
                .keys()
                .filter_map(|file| file.strip_prefix(&prefix))
                .filter(|name| !name.contains('/'))
                .map(str::to_owned)
                .collect()
        }
    }

    fn files(entries: &[(&str, &str)]) -> Files {
        Files(
            entries
                .iter()
                .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
                .collect(),
        )
    }

    /// A reader that panics when asked anything: a non-darwin host must not read path_helper's files.
    struct Unreadable;

    impl SystemPathFiles for Unreadable {
        fn read_file(&self, path: &str) -> Option<String> {
            panic!("a non-darwin host must not read {path}");
        }
        fn read_dir(&self, path: &str) -> Vec<String> {
            panic!("a non-darwin host must not read {path}");
        }
    }

    #[test]
    fn appends_the_missing_paths_entries_after_the_launchers_own_once_each() {
        let files = files(&[
            (
                "/etc/paths",
                "/usr/local/bin\n/usr/bin\n/bin\n/usr/sbin\n/sbin\n",
            ),
            ("/etc/paths.d/20-late", "/opt/late\n"),
            (
                "/etc/paths.d/10-early",
                "  /opt/early  \n\n/usr/sbin\n/opt/late\n",
            ),
        ]);
        assert_eq!(
            merged_system_path("darwin", Some("/usr/bin:/bin"), &files).as_deref(),
            Some("/usr/bin:/bin:/usr/local/bin:/usr/sbin:/sbin:/opt/early:/opt/late")
        );
    }

    #[test]
    fn a_host_launched_without_path_gets_the_system_directories_and_a_complete_path_is_kept() {
        let files = files(&[("/etc/paths", "/usr/bin\n/bin\n/usr/sbin\n/sbin\n")]);
        assert_eq!(
            merged_system_path("darwin", None, &files).as_deref(),
            Some("/usr/bin:/bin:/usr/sbin:/sbin")
        );
        assert_eq!(
            merged_system_path("darwin", Some(""), &files).as_deref(),
            Some("/usr/bin:/bin:/usr/sbin:/sbin")
        );
        let complete = "/sbin:/usr/sbin:/bin:/usr/bin";
        assert_eq!(
            merged_system_path("darwin", Some(complete), &files),
            None,
            "a complete PATH is left exactly as it was"
        );
    }

    #[test]
    fn a_launchd_style_path_reaches_usr_sbin_and_sbin() {
        // The issue's PATH: a LaunchAgent's own directories, with no system sbin anywhere.
        const LAUNCH: &str = "/Users/me/.bun/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin";
        let files = files(&[(
            "/etc/paths",
            "/usr/local/bin\n/usr/bin\n/bin\n/usr/sbin\n/sbin\n",
        )]);
        let merged = merged_system_path("darwin", Some(LAUNCH), &files).expect("merged");
        assert!(
            merged.starts_with(LAUNCH),
            "the launcher's entries stay first"
        );
        assert_eq!(
            merged.split(':').collect::<Vec<_>>(),
            vec![
                "/Users/me/.bun/bin",
                "/opt/homebrew/bin",
                "/usr/local/bin",
                "/usr/bin",
                "/bin",
                "/usr/sbin",
                "/sbin",
            ]
        );
    }

    #[test]
    fn leaves_every_other_platform_untouched_without_reading_its_files() {
        for platform in ["linux", "win32", "freebsd"] {
            assert_eq!(
                merged_system_path(platform, Some("/usr/bin:/bin"), &Unreadable),
                None,
                "{platform}"
            );
        }
        // The production merge reads nothing on a non-darwin host and leaves the PATH exactly as it was. It keys
        // off the real host, so on macOS it merges the runner's own system directories by design.
        #[cfg(not(target_os = "macos"))]
        {
            let mut env = BTreeMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]);
            merge_system_path(&mut env);
            assert_eq!(env.get("PATH").map(String::as_str), Some("/usr/bin:/bin"));
        }
    }

    #[test]
    fn the_merge_over_an_entry_list_appends_only_what_the_path_lacks() {
        let entries = [
            "/usr/sbin".to_owned(),
            "/usr/bin".to_owned(),
            "/sbin".to_owned(),
        ];
        assert_eq!(
            merged_system_path_from(Some("/usr/bin:/bin"), &entries).as_deref(),
            Some("/usr/bin:/bin:/usr/sbin:/sbin")
        );
        assert_eq!(
            merged_system_path_from(None, &entries).as_deref(),
            Some("/usr/sbin:/usr/bin:/sbin")
        );
        assert_eq!(
            merged_system_path_from(Some("/sbin:/usr/sbin"), &entries).as_deref(),
            Some("/sbin:/usr/sbin:/usr/bin")
        );
        assert_eq!(merged_system_path_from(Some("/usr/bin"), &[]), None);
    }

    #[test]
    fn the_entries_come_from_etc_paths_then_the_paths_d_files_in_lexical_order() {
        let files = files(&[
            ("/etc/paths", "/etc\n"),
            ("/etc/paths.d/20-b", "/b\n"),
            ("/etc/paths.d/10-a", "/a\n"),
        ]);
        assert_eq!(
            system_path_entries(&files),
            vec!["/etc".to_owned(), "/a".to_owned(), "/b".to_owned()]
        );
    }
}
