//! omo `keychain-helper/pin.test.ts`: one stable, private helper copy that a new build replaces.

use std::fs;
use std::path::{Path, PathBuf};

use account_core::keychain_helper::pin::{PinResult, pin_verified_copy};
use account_core::keychain_helper::signature::SignatureVerdict;

fn valid(_: &Path) -> SignatureVerdict {
    SignatureVerdict::Valid
}

fn private_root() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let root = tempfile::tempdir().expect("root");
    let source = root.path().join("source");
    let pins = root.path().join("pins");
    fs::create_dir(&pins).expect("pins");
    #[cfg(unix)]
    {
        set_mode(root.path(), 0o700);
        set_mode(&pins, 0o700);
    }
    (root, source, pins)
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("mode");
}

fn names(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .expect("read dir")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

#[test]
fn a_new_build_replaces_the_copy_at_the_same_path() {
    let (_root, source, pins) = private_root();
    let target = pins.join("omo-keychain");
    for build in ["first build", "second build"] {
        fs::write(&source, build).expect("source");
        assert_eq!(
            pin_verified_copy(&source, &valid, Some(&pins)),
            PinResult::Pinned {
                path: target.clone()
            }
        );
        assert_eq!(fs::read_to_string(&target).expect("target"), build);
        assert_eq!(names(&pins), vec!["omo-keychain".to_string()]);
    }
}

#[test]
fn a_failed_upgrade_keeps_the_verified_previous_build() {
    let (_root, source, pins) = private_root();
    fs::write(&source, "original").expect("source");
    pin_verified_copy(&source, &valid, Some(&pins));
    fs::write(&source, "unsigned").expect("source");
    let result = pin_verified_copy(&source, &|_| SignatureVerdict::Invalid, Some(&pins));
    assert_eq!(result, PinResult::Invalid);
    assert_eq!(names(&pins), vec!["omo-keychain".to_string()]);
    assert_eq!(
        fs::read_to_string(pins.join("omo-keychain")).expect("target"),
        "original"
    );
}

#[cfg(unix)]
mod posix {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    use account_core::keychain_helper::pin::pin_dir_under;

    use super::*;

    fn unavailable(result: PinResult) -> bool {
        matches!(result, PinResult::Unavailable { .. })
    }

    #[test]
    fn the_copy_is_read_and_execute_for_its_owner_only() {
        let (_root, source, pins) = private_root();
        fs::write(&source, "helper").expect("source");
        pin_verified_copy(&source, &valid, Some(&pins));
        let info = fs::metadata(pins.join("omo-keychain")).expect("target");
        assert_eq!(info.permissions().mode() & 0o7777, 0o500);
    }

    #[test]
    fn a_linked_or_open_directory_is_refused() {
        let (root, source, pins) = private_root();
        fs::write(&source, "helper").expect("source");
        let link = root.path().join("link");
        symlink(&pins, &link).expect("link");
        assert!(unavailable(pin_verified_copy(&source, &valid, Some(&link))));
        set_mode(&pins, 0o755);
        assert!(unavailable(pin_verified_copy(&source, &valid, Some(&pins))));
        assert!(names(&pins).is_empty());
    }

    #[test]
    fn a_linked_target_is_refused_and_its_referent_is_untouched() {
        let (root, source, pins) = private_root();
        let other = root.path().join("other");
        fs::write(&other, "do not replace").expect("other");
        symlink(&other, pins.join("omo-keychain")).expect("link");
        fs::write(&source, "helper").expect("source");
        assert!(unavailable(pin_verified_copy(&source, &valid, Some(&pins))));
        assert_eq!(fs::read_to_string(&other).expect("other"), "do not replace");
    }

    #[test]
    fn the_default_directory_is_one_stable_path_and_never_a_temporary_one() {
        let outside = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("home");
        let temp = tempfile::tempdir().expect("temp");
        let dir = pin_dir_under(outside.path(), None, temp.path()).expect("default dir");
        assert_eq!(
            dir,
            outside
                .path()
                .join("Library/Application Support/omo/keychain-helper")
        );
        let custom = temp.path().join("omo-home");
        assert!(pin_dir_under(outside.path(), custom.to_str(), temp.path()).is_err());
        let alias = outside.path().join("alias");
        symlink(temp.path(), &alias).expect("alias");
        let aliased = alias.join("not-created");
        assert!(pin_dir_under(outside.path(), aliased.to_str(), temp.path()).is_err());
        assert!(names(temp.path()).is_empty());
    }
}
