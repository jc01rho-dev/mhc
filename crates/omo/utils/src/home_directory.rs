//! Port of `packages/utils/src/home-directory.ts` (omo#17049): user home and `OMO_HOME` resolution.

use std::path::{Component, Path, PathBuf};

/// Names the directory that replaces `<home>/.omo` for one process and everything it starts (#17049).
pub const OMO_HOME_ENV: &str = "OMO_HOME";

/// Resolves `configured` to an absolute path and lexically collapses `.` / `..`.
pub fn resolve_omo_home_path(configured: &str) -> PathBuf {
    let absolute =
        std::path::absolute(Path::new(configured)).unwrap_or_else(|_| PathBuf::from(configured));
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// The omo home: `OMO_HOME` when set and non-blank (resolved to an absolute path), else `<home>/.omo`.
/// `HOME` itself stays untouched, so tools omo starts still see the user's real home.
pub fn omo_home_path_with(home: &Path, env_get: impl Fn(&str) -> Option<String>) -> PathBuf {
    match env_get(OMO_HOME_ENV)
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(configured) => resolve_omo_home_path(configured),
        None => home.join(".omo"),
    }
}

/// [`omo_home_path_with`] reading `OMO_HOME` from the process environment.
pub fn omo_home_path(home: &Path) -> PathBuf {
    omo_home_path_with(home, |key| std::env::var(key).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omo_home_uses_env_when_set_and_falls_back_to_dot_omo() {
        let home = std::env::temp_dir().join("home-alice");
        assert_eq!(omo_home_path_with(&home, |_| None), home.join(".omo"));
        assert_eq!(
            omo_home_path_with(&home, |_| Some("   ".to_owned())),
            home.join(".omo")
        );
        let explicit = std::env::temp_dir().join("app-omo");
        assert_eq!(
            omo_home_path_with(&home, |k| {
                (k == OMO_HOME_ENV).then(|| explicit.to_string_lossy().into_owned())
            }),
            explicit
        );
        let cwd = std::env::current_dir().expect("cwd");
        assert_eq!(
            omo_home_path_with(&home, |k| (k == OMO_HOME_ENV).then(|| "rel-omo".to_owned())),
            cwd.join("rel-omo")
        );
    }
}
