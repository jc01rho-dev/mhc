//! A terminal command never inherits the non-UTF-8 value of an engine-only name (senpi#7901), a host
//! hand-off name (senpi#5635) or a scrubbed secret, whether the launch takes this process's environment
//! or a map built elsewhere.
#[cfg(unix)]
#[test]
fn a_value_that_is_not_utf8_keeps_the_terminal_launch_withholding_rules() {
    use maho_ext_terminal::settings::ShellPolicy;
    use maho_ext_terminal::tools::spawn::{command_options, command_options_with_env};
    use maho_support::test_env::has_not_utf8_variables_with;
    use std::ffi::{OsStr, OsString};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    if !has_not_utf8_variables_with(
        concat!(
            module_path!(),
            "::a_value_that_is_not_utf8_keeps_the_terminal_launch_withholding_rules"
        ),
        &[
            ("X_SECRET_SOCKET", OsStr::from_bytes(b"sock\xff")),
            ("SENPI_RPC_HOST_INSTANCE_ID", OsStr::from_bytes(b"host\xff")),
        ],
    ) {
        return;
    }
    maho_tools::env_scrub::set_engine_only_env(
        vec![
            "X_SECRET_SOCKET".to_owned(),
            "SENPI_ENGINE_ONLY_ENV".to_owned(),
        ],
        true,
    );
    let policy = ShellPolicy::default();
    let names = |launch: &maho_ext_terminal::tools::spawn::ShellLaunch| -> Vec<String> {
        launch
            .options
            .non_utf8_env
            .iter()
            .map(|(name, _)| name.clone())
            .collect()
    };
    let inherited = command_options("true", None, &policy).expect("launch");
    let kept = names(&inherited);
    assert!(kept.iter().any(|name| name == "DATA"), "{kept:?}");
    for withheld in [
        "X_SECRET_SOCKET",
        "SENPI_RPC_HOST_INSTANCE_ID",
        "DB_PASSWORD",
    ] {
        assert!(
            !kept.iter().any(|name| name == withheld),
            "{withheld} must be withheld: {kept:?}"
        );
    }

    let explicit = command_options_with_env(
        "true",
        None,
        &policy,
        maho_core::utils::shell::get_shell_env(),
        vec![
            (
                "DATA".to_owned(),
                OsString::from_vec(b"/d/caf\xe9".to_vec()),
            ),
            (
                "X_SECRET_SOCKET".to_owned(),
                OsString::from_vec(b"sock\xff".to_vec()),
            ),
            (
                "SENPI_RPC_HOST_INSTANCE_ID".to_owned(),
                OsString::from_vec(b"host\xff".to_vec()),
            ),
            (
                "DB_PASSWORD".to_owned(),
                OsString::from_vec(b"p\xff".to_vec()),
            ),
        ],
    )
    .expect("launch");
    let kept = names(&explicit);
    assert_eq!(kept, vec!["DATA".to_owned()]);
}
