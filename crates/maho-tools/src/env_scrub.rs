//! Secret scrubbing for model-run bash environments; the implementation lives in
//! `maho-process-env` so `maho-codemode` can share it without depending on `maho-tools`.
pub use maho_process_env::env_scrub::{
    EnvMap, SESSION_ENV, engine_only_names, is_secret_key, non_utf8_env, retain_child_names,
    scrub_secrets, set_engine_only_env, withhold_names, withhold_names_on, withhold_registered,
};
pub use maho_process_env::host_identity_env::{
    HOST_CLEANUP_PATHS_ENV, HOST_DAEMON_DIR_ENV, HOST_EXPECTED_RUNTIME_BUILD_ID_ENV,
    HOST_GENERATION_ENV, HOST_INSTANCE_ID_ENV, HOST_PUBLIC_SOCKET_ENV, HOST_SCRATCH_DIR_ENV,
    HOST_STARTUP_EVENTS_ENV, HOST_WATCH_ENV_NAMES, HOST_WATCH_FD_ENV, HOST_WATCH_LIFETIME_FIFO_ENV,
    HOST_WATCH_PPID_ENV, HOST_WATCH_PSTART_ENV, HOST_WATCH_PSTART_TICKS_ENV, INTERNAL_KEY_FD_ENV,
    ORIGIN_HOST_INSTANCE_ENV, RPC_CLIENT_CAPABILITIES_ENV, SOCKET_SECRET_FILE_ENV,
    child_environment_of, is_host_handoff_env_name,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn reexport_scrubs_secrets_and_honors_passthrough() {
        let mut env: BTreeMap<String, String> =
            [("GITHUB_TOKEN", "a"), ("NPM_TOKEN", "b"), ("KEEP", "c")]
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .collect();
        scrub_secrets(&mut env, &["NPM_TOKEN".to_owned()]);
        assert_eq!(
            env.keys().map(String::as_str).collect::<Vec<_>>(),
            ["KEEP", "NPM_TOKEN"]
        );
        assert!(is_secret_key("MY_API_KEY", &[]));
    }
}
