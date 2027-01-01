//! Port of the protected-store half of test/permission/6509-unresolvable-external-path.test.ts (senpi#6509):
//! a network-root target is never canonicalized, so it is compared by text and by the store's file name.
//! The decision-level "remote share allows, localhost share denies, nothing is probed" case forces the
//! platform to Windows at run time and records probes on the walk; neither is expressible in Rust here, so
//! the text comparison behind it is exercised directly on any host.

use super::*;

#[test]
fn a_network_root_is_compared_by_text_and_by_the_store_file_name() {
    let store = Path::new("/agent/permissions/approved/0123abcd.jsonl");
    // An administrative or loopback share reaches the local store, so its file name still protects it.
    assert!(target_is_protected_store_with(
        "//localhost/c$/agent/0123ABCD.jsonl",
        store,
        true
    ));
    assert!(target_is_protected_store_with(
        "//LOCALHOST/c$/agent/0123abcd.jsonl",
        store,
        true
    ));
    assert!(target_is_protected_store_with(
        "/agent/permissions/approved/0123abcd.jsonl",
        store,
        true
    ));
    assert!(!target_is_protected_store_with(
        "//192.0.2.1/share/probe.txt",
        store,
        true
    ));
}

#[test]
fn the_store_path_itself_is_protected_without_a_network_root() {
    let dir = tempfile::tempdir().expect("agent tempdir");
    let agent_dir = dir.path();
    let project_dir = agent_dir.join("project");
    std::fs::create_dir(&project_dir).expect("project");
    let store = crate::storage::approved_store_path(agent_dir, &project_dir);
    std::fs::create_dir_all(store.parent().expect("parent")).expect("approved dir");
    std::fs::write(&store, "").expect("store file");

    assert!(target_is_protected_store(&store.to_string_lossy(), &store));
    assert!(!target_is_protected_store(
        &project_dir.join("other.txt").to_string_lossy(),
        &store
    ));
}

#[test]
fn answers_the_store_took_leave_the_session_and_a_removed_rule_asks_again() {
    let dir = tempfile::tempdir().expect("tempdir");
    let agent = dir.path().join("agent");
    let project = dir.path().join("project");
    std::fs::create_dir_all(&project).expect("project");
    let mut service = PermissionService::new(vec![], vec![], PermissionEventEmitter::default())
        .with_store_paths(&agent, &project);
    let allow = Rule {
        preset: false,
        narrow_only: false,
        permission: "bash".into(),
        pattern: "git status".into(),
        action: Action::Allow,
    };
    service.approved.borrow_mut().push(allow.clone());
    let stored = crate::storage::append_approved(&agent, &project, std::slice::from_ref(&allow))
        .expect("append");
    assert_eq!(stored, vec![allow.clone()]);
    service.answers_stored(&stored);
    assert!(service.session_approved().is_empty());
    assert_eq!(
        service
            .decide("bash", "git status", &DecisionOptions::default())
            .action,
        Action::Allow
    );
    crate::storage::remove_remembered_permissions(
        &agent,
        &project,
        &crate::storage::RememberedPermissionRemoval::All,
    )
    .expect("remove");
    assert_eq!(
        service
            .decide("bash", "git status", &DecisionOptions::default())
            .action,
        Action::Ask
    );
}

#[test]
fn an_answer_the_store_cannot_hold_stays_in_the_session() {
    let dir = tempfile::tempdir().expect("tempdir");
    let agent = dir.path().join("agent");
    let project = dir.path().join("project");
    std::fs::create_dir_all(&project).expect("project");
    let mut service = PermissionService::new(vec![], vec![], PermissionEventEmitter::default())
        .with_store_paths(&agent, &project);
    let allow = Rule {
        preset: false,
        narrow_only: false,
        permission: "bash".into(),
        pattern: "two\nlines".into(),
        action: Action::Allow,
    };
    service.approved.borrow_mut().push(allow.clone());
    let stored = crate::storage::append_approved(&agent, &project, std::slice::from_ref(&allow))
        .expect("append");
    assert!(stored.is_empty());
    service.answers_stored(&stored);
    assert_eq!(service.session_approved(), vec![allow]);
    assert_eq!(
        service
            .decide("bash", "two\nlines", &DecisionOptions::default())
            .action,
        Action::Allow
    );
}
