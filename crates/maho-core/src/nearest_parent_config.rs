//! Port of senpi `packages/coding-agent/src/nearest-parent-config.ts`.

use std::path::{Component, Path, PathBuf};

fn normalize(path: &str) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in Path::new(path).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if normalized.file_name().is_some_and(|name| name != "..") {
                    normalized.pop();
                } else if !normalized.has_root() {
                    normalized.push("..");
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    if normalized.as_os_str().is_empty() {
        normalized.push(".");
    }
    normalized
}

pub const MAX_PARENT_CONFIG_SEARCH_DEPTH: usize = 100;

fn is_directory(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|metadata| metadata.is_dir())
        .unwrap_or(false)
}

fn is_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|metadata| metadata.is_file())
        .unwrap_or(false)
}

#[cfg(unix)]
fn real_account_home_dir() -> Option<PathBuf> {
    let user = nix::unistd::User::from_uid(nix::unistd::Uid::current())
        .ok()
        .flatten()?;
    let path = user.dir.to_string_lossy();
    (!path.is_empty()).then(|| normalize(&path))
}

#[cfg(not(unix))]
fn real_account_home_dir() -> Option<PathBuf> {
    std::env::var("USERPROFILE")
        .ok()
        .filter(|path| !path.is_empty())
        .map(|path| normalize(&path))
}

static ACCOUNT_HOME_DIR: std::sync::LazyLock<Option<PathBuf>> =
    std::sync::LazyLock::new(real_account_home_dir);

/// True when `path` is a folder any local user may write to (its mode's others-write bit), which makes an ancestor
/// `<cfg>` inside it untrustworthy: anyone could have created it (senpi `projectSettingsDirectory`). Follows
/// symlinks, so a lexical path through a link to a shared folder (macOS `/tmp`) is judged by its target.
#[cfg(unix)]
pub(crate) fn is_world_writable_dir(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|metadata| metadata.is_dir() && metadata.permissions().mode() & 0o002 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
pub(crate) fn is_world_writable_dir(_path: &Path) -> bool {
    false
}

/// [`is_world_writable_dir`] for a stored path string, so the skill walk need not rebuild a `Path`.
pub(crate) fn is_world_writable_dir_str(path: &str) -> bool {
    is_world_writable_dir(Path::new(path))
}

pub fn find_nearest_parent_config_dir(
    cwd: &str,
    home_dir: &str,
    config_dir_name: &str,
    required_child_dir: Option<&str>,
    required_child_file: Option<&str>,
) -> Option<String> {
    find_nearest_parent_config_dir_with(
        cwd,
        home_dir,
        config_dir_name,
        required_child_dir,
        required_child_file,
        false,
    )
}

/// The project settings folder (senpi `resolveProjectSettingsDirectory`): like
/// [`find_nearest_parent_config_dir`], but an ancestor `<cfg>` inside a world-writable folder (such as `/tmp`) is
/// ignored, since any local user can create it. The cwd's own `<cfg>` always counts.
pub fn find_nearest_project_config_dir(
    cwd: &str,
    home_dir: &str,
    config_dir_name: &str,
    required_child_dir: Option<&str>,
    required_child_file: Option<&str>,
) -> Option<String> {
    find_nearest_parent_config_dir_with(
        cwd,
        home_dir,
        config_dir_name,
        required_child_dir,
        required_child_file,
        true,
    )
}

fn find_nearest_parent_config_dir_with(
    cwd: &str,
    home_dir: &str,
    config_dir_name: &str,
    required_child_dir: Option<&str>,
    required_child_file: Option<&str>,
    skip_world_writable_ancestors: bool,
) -> Option<String> {
    let normalized_home_dir = normalize(home_dir);
    let account_home_dir = ACCOUNT_HOME_DIR
        .as_ref()
        .filter(|dir| dir.parent().is_some_and(|parent| parent != dir.as_path()));
    let mut current_dir = normalize(cwd);
    let start_dir = current_dir.clone();

    for _ in 0..=MAX_PARENT_CONFIG_SEARCH_DEPTH {
        if current_dir == normalized_home_dir
            || account_home_dir.is_some_and(|account| &current_dir == account)
        {
            return None;
        }

        let config_dir = current_dir.join(config_dir_name);
        let has_required_child = match required_child_file {
            Some(required_child_file) => is_file(&config_dir.join(required_child_file)),
            None => required_child_dir
                .map(|required_child_dir| is_directory(&config_dir.join(required_child_dir)))
                .unwrap_or(true),
        };
        let world_writable_ancestor = skip_world_writable_ancestors
            && current_dir != start_dir
            && is_world_writable_dir(&current_dir);
        if is_directory(&config_dir) && has_required_child && !world_writable_ancestor {
            return Some(config_dir.to_string_lossy().into_owned());
        }

        let parent_dir = current_dir.parent()?.to_path_buf();
        if parent_dir == current_dir {
            return None;
        }
        current_dir = parent_dir;
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_home_is_excluded_before_matching() {
        // Given
        let root = tempfile::tempdir().expect("tempdir");
        let home = root.path().join("home");
        std::fs::create_dir_all(home.join(".omo/agent")).expect("config");
        // When
        let found = find_nearest_parent_config_dir(
            &home.join("absent/..").to_string_lossy(),
            &home.join("./").to_string_lossy(),
            ".omo",
            Some("agent"),
            None,
        );
        // Then
        assert!(found.is_none());
        assert_eq!(normalize("../../child/.."), PathBuf::from("../.."));
    }

    #[test]
    fn finds_the_nearest_project_config_dir_and_returns_the_config_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let project = tmp.path().join("proj");
        let nested = project.join("a/b");
        std::fs::create_dir_all(project.join(".omo/agent")).expect("mkdir");
        std::fs::create_dir_all(&nested).expect("mkdir");
        std::fs::create_dir_all(&home).expect("mkdir");
        let found = find_nearest_parent_config_dir(
            &nested.to_string_lossy(),
            &home.to_string_lossy(),
            ".omo",
            Some("agent"),
            None,
        );
        assert_eq!(
            found.as_deref(),
            Some(project.join(".omo").to_string_lossy().as_ref())
        );
    }

    #[test]
    fn stops_at_home_and_returns_none_without_a_match() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let nested = home.join("a/b");
        std::fs::create_dir_all(&nested).expect("mkdir");
        assert!(
            find_nearest_parent_config_dir(
                &nested.to_string_lossy(),
                &home.to_string_lossy(),
                ".omo",
                Some("agent"),
                None
            )
            .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_config_dir_is_not_a_match() {
        let tmp = crate::test_support::isolated_tempdir();
        let home = tmp.path().join("home");
        let project = tmp.path().join("proj");
        let nested = project.join("a");
        std::fs::create_dir_all(&home).expect("mkdir");
        std::fs::create_dir_all(&nested).expect("mkdir");
        std::fs::create_dir_all(home.join("real/.omo/agent")).expect("mkdir");
        std::os::unix::fs::symlink(home.join("real/.omo"), project.join(".omo")).expect("symlink");
        assert!(
            find_nearest_parent_config_dir(
                &nested.to_string_lossy(),
                &home.to_string_lossy(),
                ".omo",
                Some("agent"),
                None
            )
            .is_none()
        );
    }

    #[test]
    fn a_flat_layout_needs_the_sentinel_file() {
        // Under /tmp: a TMPDIR inside the real home would walk up into ~/.omo/settings.json.
        let tmp = crate::test_support::isolated_tempdir();
        let home = tmp.path().join("home");
        let project = tmp.path().join("proj");
        let nested = project.join("a");
        std::fs::create_dir_all(project.join(".omo")).expect("mkdir");
        std::fs::create_dir_all(&nested).expect("mkdir");
        std::fs::create_dir_all(&home).expect("mkdir");
        assert!(
            find_nearest_parent_config_dir(
                &nested.to_string_lossy(),
                &home.to_string_lossy(),
                ".omo",
                None,
                Some("settings.json")
            )
            .is_none()
        );
        std::fs::write(project.join(".omo/settings.json"), "{}").expect("write");
        assert_eq!(
            find_nearest_parent_config_dir(
                &nested.to_string_lossy(),
                &home.to_string_lossy(),
                ".omo",
                None,
                Some("settings.json")
            )
            .as_deref(),
            Some(project.join(".omo").to_string_lossy().as_ref())
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_ancestor_config_dir_in_a_world_writable_folder_is_ignored() {
        use std::os::unix::fs::PermissionsExt;
        // senpi `projectSettingsDirectory`: the mode checked is the one of the folder holding the `<cfg>`. Any local
        // user could have created the `<cfg>` of a world-writable ancestor (such as /tmp); the folder's own one
        // still counts.
        let tmp = crate::test_support::isolated_tempdir();
        let home = tmp.path().join("home");
        let shared = home.join("shared");
        let cwd = shared.join("work");
        std::fs::create_dir_all(shared.join(".omo")).expect("mkdir");
        std::fs::create_dir_all(&cwd).expect("mkdir");
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).expect("chmod");
        let home_text = home.to_string_lossy().into_owned();
        let shared_config = shared.join(".omo").to_string_lossy().into_owned();
        let find = |dir: &std::path::Path| {
            find_nearest_project_config_dir(&dir.to_string_lossy(), &home_text, ".omo", None, None)
        };
        assert_eq!(find(&cwd), None);
        assert_eq!(find(&shared), Some(shared_config.clone()));
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        assert_eq!(find(&cwd), Some(shared_config));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_to_a_world_writable_folder_is_world_writable_for_the_gate() {
        use std::os::unix::fs::PermissionsExt;
        // The walk checks lexical ancestors, so a link to a shared folder must be judged by its target: link
        // metadata would say "not a directory" and let the ancestor's `<cfg>` through.
        let tmp = crate::test_support::isolated_tempdir();
        let home = tmp.path().join("home");
        let shared = home.join("shared");
        std::fs::create_dir_all(shared.join(".omo")).expect("mkdir");
        std::fs::create_dir_all(shared.join("work")).expect("mkdir");
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).expect("chmod");
        let link = home.join("link");
        std::os::unix::fs::symlink(&shared, &link).expect("symlink");
        assert!(
            std::fs::symlink_metadata(&link)
                .expect("link meta")
                .file_type()
                .is_symlink(),
            "the fixture must be a symlink"
        );
        assert!(
            is_world_writable_dir(&link),
            "the link resolves to a world-writable folder"
        );
        assert!(
            !is_world_writable_dir(&home),
            "a plain folder stays unwritable here"
        );
        // Reached through the link, the shared folder's `<cfg>` is still an ancestor any local user could have
        // created, so the project settings walk skips it and stops at home.
        assert_eq!(
            find_nearest_project_config_dir(
                &link.join("work").to_string_lossy(),
                &home.to_string_lossy(),
                ".omo",
                None,
                None
            ),
            None
        );
    }

    #[test]
    fn stops_at_real_account_home_even_when_home_env_is_redirected() {
        let Some(real_home) = ACCOUNT_HOME_DIR
            .as_ref()
            .filter(|dir| dir.parent().is_some_and(|parent| parent != dir.as_path()))
        else {
            return;
        };
        let fake_home = tempfile::tempdir().expect("tempdir");
        assert!(
            find_nearest_parent_config_dir(
                &real_home.to_string_lossy(),
                &fake_home.path().to_string_lossy(),
                ".omo",
                None,
                None,
            )
            .is_none()
        );
    }
}
