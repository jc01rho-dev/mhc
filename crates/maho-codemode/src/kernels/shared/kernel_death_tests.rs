//! senpi#8106 js-kernel-globals-ledger.test.ts and senpi#8167 kernel-load-path-memory.test.ts
//! notice-shape contracts.

use super::*;
use crate::tool::types::EvalLanguage;

#[test]
fn caps_named_lost_globals_at_50_and_reports_remaining_and_total_counts() {
    assert_eq!(NAMED_LOST_GLOBALS, 50);
    let lost = LostGlobals {
        names: (0..64).map(|i| format!("g{i:02}")).collect(),
        count: 70,
        loaded_paths: vec![],
    };
    let notice = restart_notice(EvalLanguage::Js, "forced restart", Some(&lost));
    let replaced = replaced_kernel_notice(EvalLanguage::Js, &lost);
    for text in [&notice, &replaced] {
        assert!(text.contains("g00") && text.contains("g49"), "{text}");
        assert!(!text.contains("g50"), "{text}");
        assert!(text.contains("and 20 more (70 total)"), "{text}");
    }
    assert_eq!(lost_global_names(Some(&lost)).len(), 50);
    assert!(is_replaced_kernel_notice(EvalLanguage::Js, &replaced));
    assert!(!is_replaced_kernel_notice(EvalLanguage::Js, &notice));
}

#[test]
fn a_notice_without_lost_state_names_nothing() {
    let lost = LostGlobals {
        names: vec!["alpha".into(), "beta".into(), "gamma".into()],
        count: 3,
        loaded_paths: vec![],
    };
    let replaced = replaced_kernel_notice(EvalLanguage::Js, &lost);
    assert!(
        replaced.ends_with(". Lost: alpha, beta, gamma]"),
        "{replaced}"
    );
    let bare = restart_notice(EvalLanguage::Js, "x", None);
    assert!(
        !bare.contains("Lost:") && !bare.contains("Loaded:"),
        "{bare}"
    );
}

#[test]
fn caps_remembered_load_paths_at_the_12_most_recent_in_recency_order() {
    assert_eq!(MAX_LOST_LOADED_PATHS, 12);
    let mut paths = Vec::new();
    for i in 1..=15 {
        paths = append_loaded_path(&paths, Some(format!("script-{i:02}.js").as_str()));
    }
    paths = append_loaded_path(&paths, Some("script-05.js"));
    paths = append_loaded_path(&paths, Some(""));
    paths = append_loaded_path(&paths, None);
    assert_eq!(paths.len(), 12);
    assert_eq!(paths[0], "script-04.js");
    assert_eq!(paths[11], "script-05.js");
    assert!(!paths.contains(&"script-03.js".to_owned()));

    let lost = LostGlobals {
        names: vec!["alpha".into(), "beta".into()],
        count: 2,
        loaded_paths: paths,
    };
    for text in [
        restart_notice(EvalLanguage::Js, "forced restart", Some(&lost)),
        replaced_kernel_notice(EvalLanguage::Js, &lost),
    ] {
        assert!(text.contains("Lost: alpha, beta"), "{text}");
        assert!(text.contains("Loaded: script-04.js"), "{text}");
        assert!(text.contains("script-15.js, script-05.js"), "{text}");
        assert!(!text.contains("script-03.js"), "{text}");
    }
}

#[test]
fn loaded_paths_alone_are_lost_state() {
    let lost = LostGlobals {
        names: vec![],
        count: 0,
        loaded_paths: vec!["init-only.js".into()],
    };
    assert!(has_lost_state(Some(&lost)));
    assert!(!has_lost_state(Some(&LostGlobals::default())));
    assert!(lost_global_names(Some(&lost)).is_empty());
    let notice = restart_notice(EvalLanguage::Js, "r", Some(&lost));
    assert!(notice.ends_with(". Loaded: init-only.js]"), "{notice}");
    assert!(!notice.contains("Lost:"), "{notice}");
}
