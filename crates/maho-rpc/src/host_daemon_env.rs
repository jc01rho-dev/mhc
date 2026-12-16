use std::collections::{BTreeMap, BTreeSet};

const TRANSIENT_ENV_NAMES: &[&str] = &[
    "PI_SESSION_ID",
    "PI_SESSION_FILE",
    "PI_SESSION_CWD",
    "PI_GOAL_STORE_FILE",
    "PI_PROVIDER",
    "PI_MODEL",
    "PI_REASONING_LEVEL",
    "OMO_BROWSER_ENGINE",
    "PI_PROMPT_CACHE_SAFE_WAIT_SECONDS",
    "SENPI_PY_KERNEL_PARENT_PID",
    "SENPI_RPC_HOST_WATCH_FD",
    "SENPI_RPC_HOST_WATCH_PPID",
    "SENPI_RPC_HOST_WATCH_PSTART",
    "SENPI_RPC_HOST_WATCH_PSTART_TICKS",
    "SENPI_RPC_HOST_LIFETIME_FIFO",
    "SENPI_RPC_HOST_SCRATCH_DIR",
    "SENPI_RPC_HOST_CLEANUP_PATHS",
    "SENPI_RPC_HOST_PUBLIC_SOCKET",
    "SENPI_RPC_HOST_INSTANCE_ID",
    "SENPI_RPC_HOST_GENERATION",
    "SENPI_RPC_HOST_DAEMON_DIR",
    "SENPI_RPC_HOST_EXPECTED_RUNTIME_BUILD_ID",
    "SENPI_RPC_HOST_STARTUP_EVENTS",
    "SENPI_RPC_SOCKET_SECRET_FILE",
    "SENPI_RPC_ORIGIN_HOST_INSTANCE",
    "SENPI_RPC_CLIENT_CAPABILITIES",
    "SENPI_ENGINE_TRUST",
    "SENPI_ENGINE_TRUST_HOP",
];

pub fn is_transient_daemon_env_name(name: &str) -> bool {
    // mhc reads every setting under its own `MAHO_` brand prefix as well (`maho_core::brand::env_value`), so the
    // `MAHO_` alias of a transient name identifies the same session or host and is dropped with it.
    TRANSIENT_ENV_NAMES.contains(&name)
        || name
            .strip_prefix("MAHO_")
            .or_else(|| name.strip_prefix("SENPI_"))
            .is_some_and(|suffix| {
                suffix.starts_with("RPC_INTERNAL_KEY")
                    || TRANSIENT_ENV_NAMES.iter().any(|transient| {
                        transient
                            .split_once('_')
                            .is_some_and(|(_, rest)| rest == suffix)
                    })
            })
}

pub fn daemon_env_is_allowed(name: &str, platform: &str) -> bool {
    let upper;
    let name = if platform == "win32" {
        upper = name.to_uppercase();
        upper.as_str()
    } else {
        name
    };
    if is_transient_daemon_env_name(name) {
        return false;
    }
    if platform == "win32"
        && [
            "SYSTEMROOT",
            "SYSTEMDRIVE",
            "WINDIR",
            "COMSPEC",
            "PATHEXT",
            "TEMP",
            "TMP",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "PROGRAMFILES",
            "PROGRAMFILES(X86)",
            "PROGRAMDATA",
            "HOMEDRIVE",
            "HOMEPATH",
            "NUMBER_OF_PROCESSORS",
            "PROCESSOR_ARCHITECTURE",
            "OS",
        ]
        .contains(&name)
    {
        return true;
    }
    [
        "PATH",
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "TMPDIR",
        "TERM",
        "LANG",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
        "BSK_HOME",
        "BSK_BIN",
        // SAFETY-DIVERGENCE(senpi host-daemon-env.ts): upstream passes none of these to a task host; mhc keeps exactly
        // the names the OmOMeow worker extension (`maho-ext-omomeow`) reads, so it finds its config, API key file and
        // proxy endpoint there, as process children (which inherit the whole parent environment) already do.
        "OMOCAT_CONFIG",
        "OMOMEOW_BUN",
        "OMOMEOW_FLEET_RUN",
        "OMOMEOW_HOME",
        "OMOMEOW_LANE_STATE",
        "OMOMEOW_PROVIDER_BASE_URL",
        "OMOMEOW_STATE_DIRECTORY",
        "OMOMEOW_TASK_ID",
    ]
    .contains(&name)
        || [
            "LC_",
            "XDG_",
            "MAHO_",
            "SENPI_",
            "OMO_",
            "PI_",
            "ANTHROPIC_",
            "OPENAI_",
            "GOOGLE_",
            "GEMINI_",
            "AZURE_",
            "AWS_",
            "OPENROUTER_",
            "XAI_",
            "MISTRAL_",
            "DEEPSEEK_",
            "GROQ_",
            "CEREBRAS_",
            "MINIMAX_",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
        || name.strip_suffix("_API_KEY").is_some_and(|prefix| {
            !prefix.is_empty()
                && prefix
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
        })
}
pub fn daemon_env_overrides(
    process_env: &BTreeMap<String, Option<String>>,
    spec_env: &BTreeMap<String, String>,
    platform: &str,
) -> BTreeMap<String, Option<String>> {
    let mut overrides = process_env
        .keys()
        .filter(|name| !daemon_env_is_allowed(name, platform))
        .map(|name| (name.clone(), None))
        .collect::<BTreeMap<_, _>>();
    overrides.extend(
        spec_env
            .iter()
            .filter(|(name, _)| daemon_env_is_allowed(name, platform))
            .map(|(name, value)| (name.clone(), Some(value.clone()))),
    );
    overrides
}
pub fn daemon_env_keys(
    process_env: &BTreeMap<String, Option<String>>,
    spec_env: &BTreeMap<String, String>,
    platform: &str,
) -> Vec<String> {
    process_env
        .keys()
        .filter(|name| daemon_env_is_allowed(name, platform))
        .chain(
            spec_env
                .keys()
                .filter(|name| daemon_env_is_allowed(name, platform)),
        )
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}
pub fn write_daemon_env_keys(
    paths: &crate::host_daemon_paths::HostDaemonPaths,
    keys: &[String],
) -> Result<(), crate::host_daemon_paths::HostDaemonStateError> {
    crate::host_daemon_state::write_state_file(
        &paths.dir.join("env-keys.json"),
        &serde_json::json!({"env_keys":keys}),
    )
}
pub fn read_daemon_env_keys(
    paths: &crate::host_daemon_paths::HostDaemonPaths,
) -> std::io::Result<Vec<String>> {
    let text = crate::host_daemon_state::read_file_or_undefined(&paths.dir.join("env-keys.json"))?;
    let parsed = crate::host_daemon_state::parse_json(text.as_deref());
    Ok(parsed
        .as_ref()
        .and_then(|record| record.get("env_keys"))
        .and_then(serde_json::Value::as_array)
        .map(|keys| {
            keys.iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn persisted_keys_ignore_non_strings() {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::host_daemon_paths::create_host_daemon_paths("socket", temp.path());
        crate::host_daemon_paths::create_daemon_directories(&paths).unwrap();
        assert!(read_daemon_env_keys(&paths).unwrap().is_empty());
        write_daemon_env_keys(&paths, &["PATH".into()]).unwrap();
        assert_eq!(read_daemon_env_keys(&paths).unwrap(), vec!["PATH"]);
        crate::host_daemon_state::write_state_file(
            &paths.dir.join("env-keys.json"),
            &serde_json::json!({"env_keys":[false,"HOME",1]}),
        )
        .unwrap();
        assert_eq!(read_daemon_env_keys(&paths).unwrap(), vec!["HOME"]);
    }
    #[test]
    fn posix_is_case_sensitive_and_windows_keeps_wiring() {
        assert!(!daemon_env_is_allowed("Path", "linux"));
        assert!(daemon_env_is_allowed("Path", "win32"));
        assert!(daemon_env_is_allowed("SystemRoot", "win32"));
        assert!(!daemon_env_is_allowed("SystemRoot", "linux"));
    }
    #[test]
    fn exact_provider_and_credential_patterns() {
        for name in [
            "SENPI_RPC_HOST",
            "OMO_X",
            "PI_X",
            "AWS_REGION",
            "CUSTOM_API_KEY",
            "LC_ALL",
            "XDG_DATA_HOME",
            "OMOCAT_CONFIG",
            "OMOMEOW_PROVIDER_BASE_URL",
        ] {
            assert!(daemon_env_is_allowed(name, "linux"), "{name}");
        }
        for name in [
            "OMOMEOW_SECRET",
            "OMOCAT_TOKEN",
            "CI_TOKEN",
            "DATABASE_URL",
            "_API_KEY",
            "lower_API_KEY",
            "MOM_X",
            "OPENAIKEY",
        ] {
            assert!(!daemon_env_is_allowed(name, "linux"), "{name}");
        }
    }
    #[test]
    fn transient_session_and_host_variables_override_allowed_prefixes() {
        for name in [
            "PI_SESSION_ID",
            "PI_SESSION_FILE",
            "PI_SESSION_CWD",
            "PI_PROVIDER",
            "PI_MODEL",
            "OMO_BROWSER_ENGINE",
            "SENPI_RPC_HOST_WATCH_FD",
            "SENPI_RPC_HOST_DAEMON_DIR",
            "SENPI_RPC_HOST_WATCH_PSTART",
            "SENPI_RPC_HOST_WATCH_PSTART_TICKS",
            "SENPI_RPC_HOST_LIFETIME_FIFO",
            "SENPI_RPC_HOST_STARTUP_EVENTS",
            "SENPI_RPC_SOCKET_SECRET_FILE",
            "SENPI_RPC_ORIGIN_HOST_INSTANCE",
            "SENPI_RPC_CLIENT_CAPABILITIES",
            "SENPI_RPC_INTERNAL_KEY_STDIN",
            "MAHO_RPC_INTERNAL_KEY_FD",
        ] {
            assert!(!daemon_env_is_allowed(name, "linux"), "{name}");
            assert!(
                !daemon_env_is_allowed(&name.to_ascii_lowercase(), "win32"),
                "{name} on Windows"
            );
        }
    }
    #[test]
    fn explicit_spec_respects_the_same_allowlist_as_inherited_environment() {
        let process = BTreeMap::from([
            ("PATH".into(), Some("path".into())),
            ("CI_TOKEN".into(), Some("value".into())),
            ("DATABASE_URL".into(), None),
            ("SENPI_OFFLINE".into(), Some("0".into())),
        ]);
        let spec = BTreeMap::from([
            ("CI_TOKEN".into(), "explicit".into()),
            ("SENPI_OFFLINE".into(), "1".into()),
            ("SENPI_RPC_INTERNAL_KEY_STDIN".into(), "1".into()),
        ]);
        assert_eq!(
            daemon_env_overrides(&process, &spec, "linux"),
            BTreeMap::from([
                ("CI_TOKEN".into(), None),
                ("DATABASE_URL".into(), None),
                ("SENPI_OFFLINE".into(), Some("1".into())),
            ])
        );
        assert_eq!(
            daemon_env_keys(&process, &spec, "linux"),
            vec!["PATH", "SENPI_OFFLINE"]
        );
    }

    #[test]
    fn browser_install_paths_pass_but_unrelated_browser_secrets_do_not() {
        assert!(daemon_env_is_allowed("BSK_HOME", "linux"));
        assert!(daemon_env_is_allowed("BSK_BIN", "linux"));
        assert!(!daemon_env_is_allowed("BSK_TOKEN", "linux"));
    }
}
