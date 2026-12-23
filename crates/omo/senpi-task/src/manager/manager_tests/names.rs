//! `names.test.ts`

use crate::manager::names::{NameRegistry, names_for_state_dir};
use crate::state::{TaskRecord, TaskRecordInput, create_task_record};

#[test]
fn given_a_fresh_name_when_registered_then_it_is_used_verbatim_with_no_warning() {
    let mut registry = NameRegistry::default();
    let result = registry.register("parent-a", Some("reviewer"), None);
    assert_eq!(result.name, "reviewer");
    assert_eq!(result.warning, None);
}

#[test]
fn given_a_colliding_name_in_the_same_parent_when_registered_then_a_2_suffix_and_a_warning_are_returned()
 {
    let mut registry = NameRegistry::default();
    registry.register("parent-a", Some("reviewer"), None);
    let result = registry.register("parent-a", Some("reviewer"), None);
    assert_eq!(result.name, "reviewer-2");
    assert!(result.warning.expect("warning").contains("reviewer"));
}

#[test]
fn given_two_prior_collisions_when_registered_again_then_the_suffix_increments_to_3() {
    let mut registry = NameRegistry::default();
    registry.register("parent-a", Some("reviewer"), None);
    registry.register("parent-a", Some("reviewer"), None);
    let result = registry.register("parent-a", Some("reviewer"), None);
    assert_eq!(result.name, "reviewer-3");
}

#[test]
fn given_the_same_name_under_a_different_parent_when_registered_then_there_is_no_collision() {
    let mut registry = NameRegistry::default();
    registry.register("parent-a", Some("reviewer"), None);
    let result = registry.register("parent-b", Some("reviewer"), None);
    assert_eq!(result.name, "reviewer");
    assert_eq!(result.warning, None);
}

#[test]
fn given_no_requested_name_when_registered_then_an_auto_name_is_generated_and_reserved() {
    let mut registry = NameRegistry::default();
    let first = registry.register("parent-a", None, Some("st_00000001"));
    let second = registry.register("parent-a", None, Some("st_00000002"));
    assert_ne!(first.name, second.name);
}

#[test]
fn given_a_registered_name_when_released_and_re_registered_then_the_bare_name_is_available() {
    let mut registry = NameRegistry::default();
    registry.register("parent-a", Some("reviewer"), None);
    registry.release("parent-a", "reviewer");
    let result = registry.register("parent-a", Some("reviewer"), None);
    assert_eq!(result.name, "reviewer");
    assert_eq!(result.warning, None);
}

#[test]
fn given_an_unknown_name_when_released_then_registration_is_unchanged() {
    let mut registry = NameRegistry::default();
    registry.release("parent-a", "reviewer");
    let result = registry.register("parent-a", Some("reviewer"), None);
    assert_eq!(result.name, "reviewer");
    assert_eq!(result.warning, None);
}

#[test]
fn given_names_in_separate_parents_when_one_is_released_then_the_other_remains_reserved() {
    let mut registry = NameRegistry::default();
    registry.register("parent-a", Some("reviewer"), None);
    registry.register("parent-b", Some("reviewer"), None);
    registry.release("parent-a", "reviewer");
    let result = registry.register("parent-b", Some("reviewer"), None);
    assert_eq!(result.name, "reviewer-2");
    assert!(result.warning.expect("warning").contains("reviewer"));
}

fn record_for(task_id: &str, parent: &str, name: Option<&str>) -> TaskRecord {
    let mut record = create_task_record(
        crate::state::TaskRecordInput {
            name: name.map(str::to_string),
            parent_session_id: parent.to_string(),
            root_session_id: parent.to_string(),
            depth: 1,
            execution_mode: "in-process".to_string(),
            model: "model".to_string(),
            ..TaskRecordInput::default()
        },
        Some(1),
    )
    .expect("task record");
    record.task_id = task_id.to_string();
    record
}

#[test]
fn given_a_bound_name_when_its_record_settles_then_only_that_record_releases_it() {
    let mut registry = NameRegistry::default();
    let first = registry.register("parent-a", Some("reviewer"), None);
    registry.bind("parent-a", &first.name, "st_00000001");
    let second = registry.register("parent-a", Some("reviewer"), None);
    registry.bind("parent-a", &second.name, "st_00000002");
    // Another record settling under the same name must leave the bound name alone.
    let stranger = record_for("st_00000009", "parent-a", Some(&first.name));
    registry.release_task(&stranger);
    assert!(!registry.is_available("parent-a", &first.name));
    // The record that holds it frees it, and it becomes claimable again.
    let owner = record_for("st_00000001", "parent-a", Some(&first.name));
    registry.release_task(&owner);
    assert!(registry.is_available("parent-a", &first.name));
    assert!(!registry.is_available("parent-a", &second.name));
}

#[test]
fn given_no_bound_owner_when_a_record_settles_then_the_name_stays_reserved() {
    let mut registry = NameRegistry::default();
    registry.register("parent-a", Some("reviewer"), None);
    let record = record_for("st_00000001", "parent-a", Some("reviewer"));
    registry.release_task(&record);
    assert!(!registry.is_available("parent-a", "reviewer"));
}

#[test]
fn registries_are_shared_while_owned_and_released_when_their_owners_drop() {
    let dir = tempfile::tempdir().expect("state directory");
    let first = names_for_state_dir(dir.path());
    first
        .lock()
        .expect("registry")
        .register("parent-a", Some("reviewer"), None);
    let second = names_for_state_dir(dir.path());
    assert!(
        !second
            .lock()
            .expect("registry")
            .is_available("parent-a", "reviewer")
    );

    let weak = std::sync::Arc::downgrade(&first);
    drop(first);
    drop(second);
    assert!(weak.upgrade().is_none());
    assert!(
        names_for_state_dir(dir.path())
            .lock()
            .expect("registry")
            .is_available("parent-a", "reviewer")
    );
}
