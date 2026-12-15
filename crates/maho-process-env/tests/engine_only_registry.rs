//! senpi#7901, ledger row 52: the CLI producer (`crates/maho-cli/src/cli/runtime.rs`) registers the launch's
//! engine-only names once, and every spawn path then withholds them through `withhold_registered` without
//! knowing the list.
//!
//! A separate integration binary on purpose: the registry is process-global and cannot be reset, so a test
//! that registers a list would change what every other test in its binary observes. This binary runs only this
//! test, which starts from the empty registry a fresh process has.
use maho_process_env::env_scrub::{
    engine_only_env_is_active, engine_only_names, set_engine_only_env, withhold_registered,
};
use std::collections::BTreeMap;

fn env(keys: &[&str]) -> BTreeMap<String, String> {
    keys.iter()
        .map(|key| ((*key).to_owned(), "v".to_owned()))
        .collect()
}

#[test]
fn the_registered_launch_list_withholds_through_the_central_path() {
    assert!(!engine_only_env_is_active());
    assert!(engine_only_names().is_empty());
    let untouched = env(&["X_SECRET_SOCKET", "PATH"]);
    let mut untouched_env = untouched.clone();
    withhold_registered(&mut untouched_env);
    assert_eq!(
        untouched_env, untouched,
        "nothing registered, nothing withheld"
    );

    set_engine_only_env(
        vec![
            "X_SECRET_SOCKET".to_owned(),
            "SENPI_ENGINE_ONLY_ENV".to_owned(),
        ],
        true,
    );
    // A second registration cannot shorten the list (senpi's shared registry reads it once).
    set_engine_only_env(Vec::new(), false);
    assert!(engine_only_env_is_active());
    assert_eq!(
        engine_only_names(),
        ["X_SECRET_SOCKET", "SENPI_ENGINE_ONLY_ENV"]
    );
    let mut registered = env(&["X_SECRET_SOCKET", "SENPI_ENGINE_ONLY_ENV", "KEEP"]);
    withhold_registered(&mut registered);
    assert_eq!(
        registered.keys().map(String::as_str).collect::<Vec<_>>(),
        ["KEEP"]
    );
}
