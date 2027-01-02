//! omo `keychain-helper/dedicated-store.test.ts` and the unreadable case of
//! `dedicated-switch.test.ts` (#17315).

use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use account_core::keychain_helper::access::{HelperAccess, HelperCallFn};
use account_core::keychain_helper::client::{
    HelperCall, HelperError, HelperLease, HelperProtocolError, HelperReply, HelperVerb,
};
use account_core::keychain_helper::darwin_backend::{EmptySecrets, KeychainHelperOptions};
use account_core::keychain_helper::dedicated_store::{
    DedicatedStoreState, dedicated_store_root, dedicated_store_state,
};
use account_core::keychain_helper::dedicated_switch::{StoreSwitch, StoreSwitchDeps};
use account_core::keychain_helper::store_binding::{BindInput, bind_keychain_helper};

#[test]
fn only_a_missing_folder_or_marker_reads_as_absent_or_inactive() {
    let home = tempfile::tempdir().expect("home");
    let home_text = home.path().to_string_lossy().into_owned();
    let root = dedicated_store_root(&home_text);
    assert_eq!(
        dedicated_store_state(&home_text),
        DedicatedStoreState::Absent
    );
    fs::create_dir_all(&root).expect("root");
    assert_eq!(
        dedicated_store_state(&home_text),
        DedicatedStoreState::Inactive
    );
    fs::write(root.join("active"), "").expect("marker");
    assert_eq!(
        dedicated_store_state(&home_text),
        DedicatedStoreState::Active
    );
}

// A file where the folder belongs: the marker lookup fails with something other than "not found"
// even for root, which a mode change would not.
#[cfg(unix)]
#[test]
fn a_lookup_that_fails_otherwise_is_unreadable() {
    let home = tempfile::tempdir().expect("home");
    let home_text = home.path().to_string_lossy().into_owned();
    let root = dedicated_store_root(&home_text);
    fs::create_dir_all(root.parent().expect("parent")).expect("parent");
    fs::write(&root, "").expect("root");
    assert_eq!(
        dedicated_store_state(&home_text),
        DedicatedStoreState::Unreadable
    );
}

// The reported case (#17315): the store folder, or the folder above it, was changed to mode 000. Root
// searches it anyway, so there the same store still reads as active.
#[cfg(unix)]
#[test]
fn an_active_store_this_user_cannot_search_is_unreadable_until_access_returns() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().expect("home");
    let home_text = home.path().to_string_lossy().into_owned();
    let root = dedicated_store_root(&home_text);
    fs::create_dir_all(&root).expect("root");
    let marker = root.join("active");
    fs::write(&marker, "").expect("marker");
    for locked in [root.as_path(), root.parent().expect("parent")] {
        fs::set_permissions(locked, fs::Permissions::from_mode(0o000)).expect("lock");
        let searchable = marker.symlink_metadata().is_ok();
        let state = dedicated_store_state(&home_text);
        fs::set_permissions(locked, fs::Permissions::from_mode(0o700)).expect("unlock");
        let expected = if searchable {
            DedicatedStoreState::Active
        } else {
            DedicatedStoreState::Unreadable
        };
        assert_eq!(state, expected, "{}", locked.display());
        assert_eq!(
            dedicated_store_state(&home_text),
            DedicatedStoreState::Active
        );
    }
}

// A link is not the helper's folder: what it leads to never answers for the marker.
#[cfg(unix)]
#[test]
fn a_linked_folder_is_unreadable_and_never_falls_back() {
    let home = tempfile::tempdir().expect("home");
    let home_text = home.path().to_string_lossy().into_owned();
    let root = dedicated_store_root(&home_text);
    fs::create_dir_all(root.parent().expect("parent")).expect("parent");
    let elsewhere = home.path().join("elsewhere");
    std::os::unix::fs::symlink(&elsewhere, &root).expect("link");
    assert_eq!(
        dedicated_store_state(&home_text),
        DedicatedStoreState::Unreadable
    );
    fs::create_dir(&elsewhere).expect("target");
    assert_eq!(
        dedicated_store_state(&home_text),
        DedicatedStoreState::Unreadable
    );
}

#[test]
fn a_binding_refuses_an_unreadable_store_and_names_its_own_home() {
    let binding = bind_keychain_helper(BindInput {
        platform: "darwin".to_string(),
        namespace: "omo-cli".to_string(),
        secrets: Arc::new(EmptySecrets),
        service: "svc".to_string(),
        name: "acct".to_string(),
        background: false,
        origin: "https://accounts.example.com".to_string(),
        notice: Arc::new(|_: &str| {}),
        module_file: "/mod/file.rs".into(),
        injected_secrets: false,
        options: Some(KeychainHelperOptions {
            access: Some(Arc::new(|| HelperAccess::Missing)),
            home: Some("/homes/given".to_string()),
            dedicated_store: Some(Arc::new(|| DedicatedStoreState::Unreadable)),
            ..KeychainHelperOptions::default()
        }),
    });
    let Err(error) = binding.backend() else {
        panic!("an unreadable store has no backend");
    };
    let folder = dedicated_store_root("/homes/given");
    assert!(
        error.to_string().contains(&folder.display().to_string()),
        "{error}"
    );
}

struct Lease;

impl HelperLease for Lease {
    fn hand_over(&self, _: u32) -> Result<(), String> {
        Ok(())
    }

    fn restore(&self) -> Result<(), String> {
        Ok(())
    }
}

#[test]
fn an_unreadable_store_is_neither_enabled_nor_disabled_and_no_helper_call_is_made() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    let call: Arc<HelperCallFn> = Arc::new(move |_: &HelperCall, _: Option<&dyn HelperLease>| {
        counted.fetch_add(1, Ordering::SeqCst);
        Err(HelperProtocolError("not expected".to_string()))
    });
    let deps = StoreSwitchDeps {
        access: HelperAccess::Ready {
            path: "/pinned/omo-keychain".into(),
            call,
        },
        account: "account".to_string(),
        lease: Box::new(Lease),
        state: Box::new(|| DedicatedStoreState::Unreadable),
    };
    let switch = StoreSwitch::new(&deps);
    assert!(switch.enable().is_err());
    assert!(switch.disable(true).is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn a_login_keychain_that_refuses_the_copy_leaves_the_store_active() {
    for (error, locked) in [(HelperError::Locked, true), (HelperError::Store, false)] {
        let verbs = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&verbs);
        let call: Arc<HelperCallFn> =
            Arc::new(move |call: &HelperCall, _: Option<&dyn HelperLease>| {
                seen.lock().expect("verbs").push(call.verb);
                Ok(match call.verb {
                    HelperVerb::Read => HelperReply {
                        value: Some("sign-in".to_string()),
                        ..HelperReply::default()
                    },
                    _ => HelperReply {
                        error: Some(error),
                        ..HelperReply::default()
                    },
                })
            });
        let deps = StoreSwitchDeps {
            access: HelperAccess::Ready {
                path: "/pinned/omo-keychain".into(),
                call,
            },
            account: "account".to_string(),
            lease: Box::new(Lease),
            state: Box::new(|| DedicatedStoreState::Active),
        };
        let refusal = StoreSwitch::new(&deps)
            .disable(false)
            .expect_err("the copy back was refused");
        assert_eq!(refusal.0.contains("is locked"), locked, "{refusal}");
        // Nothing was deactivated, removed or erased.
        assert_eq!(
            *verbs.lock().expect("verbs"),
            [HelperVerb::Read, HelperVerb::Write]
        );
    }
}
