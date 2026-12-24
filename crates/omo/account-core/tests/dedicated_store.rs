//! omo `keychain-helper/dedicated-store.test.ts` and the unreadable case of
//! `dedicated-switch.test.ts` (#17315).

use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use account_core::keychain_helper::access::{HelperAccess, HelperCallFn};
use account_core::keychain_helper::client::{HelperCall, HelperLease, HelperProtocolError};
use account_core::keychain_helper::dedicated_store::{
    DedicatedStoreState, dedicated_store_root, dedicated_store_state,
};
use account_core::keychain_helper::dedicated_switch::{StoreSwitch, StoreSwitchDeps};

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
