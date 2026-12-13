//! senpi#8106 / senpi#8167 ledger contracts (kernel-load-path-memory.test.ts).

use super::*;

fn ok(names: &[&str]) -> Value {
    json!({"type":"result","cellId":"c","ok":true,"durationMs":1,"globalNames":names,"globalCount":names.len()})
}

#[test]
fn caps_remembered_load_paths_at_the_12_most_recent_ignoring_failed_loads_and_ordinary_cells() {
    let mut ledger = KernelGlobalsLedger::in_memory();
    for i in 1..=15 {
        ledger.observe(&ok(&[]), Some(format!("script-{i:02}.js").as_str()));
    }
    ledger.observe(
        &json!({"type":"result","cellId":"fail","ok":false,"error":{"message":"boom"},"durationMs":1}),
        Some("broken.js"),
    );
    ledger.observe(&ok(&["alpha"]), Some("script-05.js"));
    ledger.observe(&ok(&["alpha", "beta"]), None);

    let lost = ledger.take_lost();
    assert_eq!(lost.loaded_paths.len(), 12);
    assert_eq!(lost.loaded_paths[0], "script-04.js");
    assert_eq!(lost.loaded_paths[11], "script-05.js");
    assert!(!lost.loaded_paths.iter().any(|path| path == "broken.js"));
    assert_eq!(lost.names, ["alpha", "beta"]);
    assert_eq!(lost.count, 2);
    assert!(!has_lost_state(Some(&ledger.take_lost())));
}

#[test]
fn a_later_generation_inherits_what_the_file_holds_once_and_a_reset_clears_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut first = KernelGlobalsLedger::open(Some(dir.path()), EvalLanguage::Js);
    first.observe(&ok(&["alpha", "beta", "gamma"]), Some("setup.js"));
    assert!(dir.path().join("kernels/js-globals.json").is_file());

    let mut second = KernelGlobalsLedger::open(Some(dir.path()), EvalLanguage::Js);
    let inherited = second.take_inherited();
    assert_eq!(inherited.names, ["alpha", "beta", "gamma"]);
    assert_eq!(inherited.loaded_paths, ["setup.js"]);
    assert!(!has_lost_state(Some(&second.take_inherited())));
    second.observe(&ok(&["temp"]), None);
    second.clear();

    let mut third = KernelGlobalsLedger::open(Some(dir.path()), EvalLanguage::Js);
    assert!(!has_lost_state(Some(&third.take_inherited())));
}

#[test]
fn clears_persisted_loaded_paths_when_take_inherited_runs_after_an_observe_without_global_names() {
    let dir = tempfile::tempdir().unwrap();
    let mut session1 = KernelGlobalsLedger::open(Some(dir.path()), EvalLanguage::Js);
    session1.observe(
        &json!({"type":"result","cellId":"r1","ok":true,"durationMs":1}),
        Some("helper.js"),
    );

    let mut session2 = KernelGlobalsLedger::open(Some(dir.path()), EvalLanguage::Js);
    session2.observe(
        &json!({"type":"result","cellId":"r2","ok":true,"durationMs":1}),
        None,
    );
    assert_eq!(session2.take_inherited().loaded_paths, ["helper.js"]);

    let mut session3 = KernelGlobalsLedger::open(Some(dir.path()), EvalLanguage::Js);
    let inherited3 = session3.take_inherited();
    assert!(inherited3.loaded_paths.is_empty());
    assert_eq!(inherited3.count, 0);
}

#[test]
fn an_unreadable_ledger_file_inherits_nothing() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("kernels")).unwrap();
    std::fs::write(dir.path().join("kernels/js-globals.json"), "not json").unwrap();
    let mut ledger = KernelGlobalsLedger::open(Some(dir.path()), EvalLanguage::Js);
    assert!(!has_lost_state(Some(&ledger.take_inherited())));
}
