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

    use std::process::Command;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use account_core::keychain_helper::access::resolve_helper_access;
    use account_core::keychain_helper::client::{
        HelperCall, HelperProcess, HelperProtocolError, HelperSpawner, HelperVerb,
    };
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

    /// macOS: `temp_dir()` answers a path through the `/var` link while the real one is under
    /// `/private/var`.
    #[test]
    fn a_temporary_directory_named_through_a_link_is_refused_by_its_real_path() {
        let outside = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("home");
        let real = outside.path().join("real");
        fs::create_dir(&real).expect("real");
        let linked = outside.path().join("linked");
        symlink(&real, &linked).expect("link");
        for home in [&real, &linked] {
            let custom = home.join("omo-home");
            assert!(pin_dir_under(outside.path(), custom.to_str(), &linked).is_err());
        }
        assert!(names(&real).is_empty());
    }

    #[test]
    fn a_home_that_climbs_out_of_a_missing_directory_is_refused() {
        let outside = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("home");
        let temp = outside.path().join("temp");
        fs::create_dir(&temp).expect("temp");
        let climbing = outside.path().join("missing/../temp");
        assert!(pin_dir_under(outside.path(), climbing.to_str(), &temp).is_err());
        assert!(pin_dir_under(&climbing, None, &temp).is_err());
        assert!(pin_dir_under(Path::new("relative"), None, &temp).is_err());
        assert_eq!(names(outside.path()), vec!["temp".to_string()]);
        assert!(names(&temp).is_empty());
    }

    #[test]
    fn an_identical_build_is_reused_and_an_open_copy_or_parent_is_refused() {
        use std::os::unix::fs::MetadataExt as _;

        let (root, source, pins) = private_root();
        let target = pins.join("omo-keychain");
        fs::write(&source, "helper").expect("source");
        pin_verified_copy(&source, &valid, Some(&pins));
        let first = fs::metadata(&target).expect("target").ino();
        pin_verified_copy(&source, &valid, Some(&pins));
        assert_eq!(fs::metadata(&target).expect("target").ino(), first);

        set_mode(&target, 0o644);
        assert!(unavailable(pin_verified_copy(&source, &valid, Some(&pins))));
        set_mode(&target, 0o500);
        set_mode(root.path(), 0o775);
        assert!(unavailable(pin_verified_copy(&source, &valid, Some(&pins))));
        set_mode(root.path(), 0o700);
    }

    struct CountingSpawner(Arc<AtomicUsize>);

    impl HelperSpawner for CountingSpawner {
        fn spawn(&self, _: &Path) -> Result<Box<dyn HelperProcess>, HelperProtocolError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(HelperProtocolError("spawned".to_string()))
        }
    }

    const CHILD: &str = "KEYCHAIN_PIN_CHILD_SOURCE";

    /// The default pin directory comes from the environment, so the body runs in a child process.
    #[test]
    fn a_copy_opened_up_after_the_pin_is_not_spawned() {
        let Some(source) = std::env::var_os(CHILD) else {
            let outside = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("home");
            let source = outside.path().join("source");
            fs::write(&source, "helper").expect("source");
            let output = Command::new(std::env::current_exe().expect("test binary"))
                .args([
                    "--exact",
                    "posix::a_copy_opened_up_after_the_pin_is_not_spawned",
                ])
                .env(CHILD, &source)
                .env("OMO_HOME", outside.path().join("omo-home"))
                .output()
                .expect("child");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{output:?}");
            assert!(stdout.contains("1 passed"), "{stdout}");
            return;
        };
        let spawns = Arc::new(AtomicUsize::new(0));
        let access = resolve_helper_access(
            &[PathBuf::from(source)],
            "test",
            Some(Arc::new(valid)),
            Some(Arc::new(CountingSpawner(spawns.clone()))),
            None,
        )
        .expect("a spawner was given");
        let path = access.ready_path().expect("ready").to_path_buf();
        let request = HelperCall::new(HelperVerb::Read, "account");
        let error = access.call(&request, None).expect_err("the fake spawner");
        assert_eq!(error.to_string(), "spawned");
        set_mode(&path, 0o755);
        assert!(access.call(&request, None).is_err());
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
    }
}
