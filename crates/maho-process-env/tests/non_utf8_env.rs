//! A variable whose value is not UTF-8 follows the same withholding rules as the text environment: a
//! session name, a host hand-off name (senpi#5635), a launch's engine-only name (senpi#7901) and a
//! secret-shaped name the passthrough does not keep never reach a child through it.

#[cfg(unix)]
#[test]
fn a_value_that_is_not_utf8_is_withheld_by_the_same_rules_as_the_text_map() {
    use maho_support::test_env::has_not_utf8_variables_with;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    if !has_not_utf8_variables_with(
        concat!(
            module_path!(),
            "::a_value_that_is_not_utf8_is_withheld_by_the_same_rules_as_the_text_map"
        ),
        &[
            ("X_SECRET_SOCKET", OsStr::from_bytes(b"sock\xff")),
            ("SENPI_RPC_HOST_INSTANCE_ID", OsStr::from_bytes(b"host\xff")),
            ("PI_SESSION_ID", OsStr::from_bytes(b"session\xff")),
        ],
    ) {
        return;
    }
    maho_process_env::env_scrub::set_engine_only_env(
        vec![
            "X_SECRET_SOCKET".to_owned(),
            "SENPI_ENGINE_ONLY_ENV".to_owned(),
        ],
        true,
    );

    let names = |passthrough: Option<&[String]>| -> Vec<String> {
        maho_process_env::env_scrub::non_utf8_env(passthrough)
            .into_iter()
            .map(|(name, _)| name)
            .collect()
    };
    let kept = names(Some(&[]));
    assert!(kept.iter().any(|name| name == "DATA"), "{kept:?}");
    assert!(kept.iter().any(|name| name == "LC_X"), "{kept:?}");
    for withheld in [
        "X_SECRET_SOCKET",
        "SENPI_RPC_HOST_INSTANCE_ID",
        "PI_SESSION_ID",
        "DB_PASSWORD",
    ] {
        assert!(
            !kept.iter().any(|name| name == withheld),
            "{withheld} must be withheld: {kept:?}"
        );
    }
    let passthrough = names(Some(&["DB_PASSWORD".to_owned()]));
    assert!(
        passthrough.iter().any(|name| name == "DB_PASSWORD"),
        "{passthrough:?}"
    );
    let unscubbed = names(None);
    assert!(
        unscubbed.iter().any(|name| name == "DB_PASSWORD"),
        "{unscubbed:?}"
    );
}
