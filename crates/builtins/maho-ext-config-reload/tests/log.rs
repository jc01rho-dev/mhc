use maho_ext_config_reload::log::{ConfigReloadLogger, LogEvent, LogLevel};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

#[test]
#[cfg(unix)]
fn writes_parseable_jsonl_entries_and_private_permissions() {
    let root = tempfile::tempdir().unwrap();
    let mut logger = ConfigReloadLogger::new(root.path(), None).unwrap();
    let status = logger.log(
        LogLevel::Info,
        LogEvent::ChangeDetected {
            registration_id: "settings",
            paths: &["/workspace/settings.json".into()],
            deferred: false,
        },
    );
    assert!(status.written && !status.paused);
    let path = root.path().join("logs/config-reload.log");
    let content = fs::read_to_string(&path).unwrap();
    let entry: serde_json::Value = serde_json::from_str(content.trim()).unwrap();
    assert_eq!(entry["level"], "info");
    assert_eq!(entry["event"], "change_detected");
    assert_eq!(
        entry["paths"],
        serde_json::json!(["/workspace/settings.json"])
    );
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}
#[test]
fn rotates_previous_entry_when_size_cap_would_be_exceeded() {
    let root = tempfile::tempdir().unwrap();
    let mut logger = ConfigReloadLogger::new(root.path(), Some(130)).unwrap();
    logger.log(
        LogLevel::Info,
        LogEvent::RegistrationAdded {
            id: "first-registration",
        },
    );
    logger.log(
        LogLevel::Info,
        LogEvent::RegistrationAdded {
            id: "second-registration",
        },
    );
    let old: serde_json::Value = serde_json::from_str(
        fs::read_to_string(root.path().join("logs/config-reload.log.1"))
            .unwrap()
            .trim(),
    )
    .unwrap();
    let new: serde_json::Value = serde_json::from_str(
        fs::read_to_string(root.path().join("logs/config-reload.log"))
            .unwrap()
            .trim(),
    )
    .unwrap();
    assert_eq!(old["id"], "first-registration");
    assert_eq!(new["id"], "second-registration");
}
#[test]
fn write_failure_disables_future_attempts() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("logs"), "blocks directory").unwrap();
    let mut logger = ConfigReloadLogger::new(root.path(), None).unwrap();
    let first = logger.log(
        LogLevel::Warn,
        LogEvent::WatcherStarted { target_count: 1.0 },
    );
    let next = logger.log(
        LogLevel::Warn,
        LogEvent::WatcherStarted { target_count: 2.0 },
    );
    assert!(!first.written && first.paused);
    assert_eq!(first, next);
}
#[test]
fn sensitive_paths_are_omitted_and_text_is_redacted() {
    let root = tempfile::tempdir().unwrap();
    let mut logger = ConfigReloadLogger::new(root.path(), None).unwrap();
    logger.log(
        LogLevel::Error,
        LogEvent::WatcherError {
            path: "/workspace/auth.json",
            message: "Authorization: Bearer fixture-not-a-credential",
        },
    );
    let entry: serde_json::Value = serde_json::from_str(
        fs::read_to_string(root.path().join("logs/config-reload.log"))
            .unwrap()
            .trim(),
    )
    .unwrap();
    assert!(entry.get("path").is_none());
    assert_eq!(entry["message"], "Authorization: Bearer [redacted]");
}
#[test]
fn numeric_fields_use_javascript_integer_and_zero_spelling() {
    let root = tempfile::tempdir().unwrap();
    let mut logger = ConfigReloadLogger::new(root.path(), None).unwrap();
    for target_count in [2.0, -0.0, f64::INFINITY] {
        logger.log(LogLevel::Info, LogEvent::WatcherStarted { target_count });
    }
    let values: Vec<serde_json::Value> =
        fs::read_to_string(root.path().join("logs/config-reload.log"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
    assert_eq!(
        values
            .iter()
            .map(|entry| entry["targetCount"].as_i64())
            .collect::<Vec<_>>(),
        [Some(2), Some(0), Some(0)]
    );
}
#[test]
fn numeric_fields_use_javascript_exponent_thresholds() {
    let root = tempfile::tempdir().unwrap();
    let mut logger = ConfigReloadLogger::new(root.path(), None).unwrap();
    for target_count in [1e20, 1e21, 1e-7] {
        logger.log(LogLevel::Info, LogEvent::WatcherStarted { target_count });
    }
    let text = fs::read_to_string(root.path().join("logs/config-reload.log")).unwrap();
    let numbers: Vec<_> = text
        .lines()
        .map(|line| {
            line.split("\"targetCount\":")
                .nth(1)
                .unwrap()
                .trim_end_matches('}')
        })
        .collect();
    assert_eq!(numbers, ["100000000000000000000", "1e+21", "1e-7"]);
}

/// senpi test/suite/regressions/6337-log-writers-registered-secrets.test.ts (config-reload.log case): a value a
/// config reference resolved to reaches a reason and a watcher error message, and every line carries the redacted
/// text. The value is assembled at runtime and has no credential shape, so only the registry can catch it.
#[test]
fn registered_resolved_values_are_redacted_in_reasons_and_watcher_messages() {
    let resolved = format!("zq7~{}-value", "7".repeat(6));
    maho_core::config_reference_redaction::remember_resolved_reference_value(&resolved);
    let root = tempfile::tempdir().unwrap();
    let requested = format!("settings changed: apiKey \"{resolved}\"");
    let deferred = format!("{}{resolved}", "x".repeat(190));
    let message = format!("bad value {resolved}");
    let settings = root
        .path()
        .join("settings.json")
        .to_string_lossy()
        .into_owned();
    let mut logger = ConfigReloadLogger::new(root.path(), None).unwrap();
    logger.log(
        LogLevel::Info,
        LogEvent::ReloadRequested {
            reason: &requested,
            paths: &[],
        },
    );
    logger.log(
        LogLevel::Warn,
        LogEvent::ReloadDeferred { reason: &deferred },
    );
    logger.log(
        LogLevel::Error,
        LogEvent::WatcherError {
            path: &settings,
            message: &message,
        },
    );
    let text = fs::read_to_string(root.path().join("logs/config-reload.log")).unwrap();
    assert!(!text.contains(&resolved), "{text}");
    // Redaction runs before truncation: a cut must not leave a prefix the registry no longer matches.
    assert!(!text.contains("zq7"), "{text}");
    assert!(text.contains("[redacted]"), "{text}");
    assert_eq!(text.trim().split('\n').count(), 3, "{text}");
}

/// The same regression's last case: ordinary text survives the config-reload writer unchanged.
#[test]
fn ordinary_text_is_written_unchanged() {
    let ordinary = "settings changed: theme dark, model sonnet";
    let root = tempfile::tempdir().unwrap();
    let mut logger = ConfigReloadLogger::new(root.path(), None).unwrap();
    logger.log(
        LogLevel::Info,
        LogEvent::ReloadDeferred { reason: ordinary },
    );
    let entry: serde_json::Value = serde_json::from_str(
        fs::read_to_string(root.path().join("logs/config-reload.log"))
            .unwrap()
            .trim(),
    )
    .unwrap();
    assert_eq!(entry["reason"], ordinary);
}

/// The resolver's own registration path (senpi test/suite/regressions/6335-worker-realm-log-writers.test.ts): a
/// value resolved through `resolve_config_reference` is redacted by the writer in the realm that resolved it, even
/// though it has no credential shape.
#[test]
fn a_value_resolved_through_the_resolver_is_redacted() {
    use serde_json::json;
    use std::collections::HashMap;
    let value = format!("resolved~{}-value", "5".repeat(6));
    let env = HashMap::from([("SENPI_LOG_RESOLVER".to_owned(), value.clone())]);
    let mut reference: maho_core::config_reference_resolver::ConfigValue =
        serde_json::from_value(json!({ "$env": "SENPI_LOG_RESOLVER" })).unwrap();
    maho_core::config_reference_resolver::remember_config_reference_origin(
        &mut reference,
        maho_core::config_reference_resolver::ConfigReferenceContext::trusted(
            "/cfg/models.json",
            "providers.synthetic.apiKey",
        ),
    );
    let resolved = maho_core::config_reference_resolver::resolve_config_reference(
        &reference,
        None,
        Some(&env),
    )
    .unwrap();
    assert_eq!(resolved, value);
    let root = tempfile::tempdir().unwrap();
    let request = format!("provider rejected key {resolved}");
    let mut logger = ConfigReloadLogger::new(root.path(), None).unwrap();
    logger.log(
        LogLevel::Warn,
        LogEvent::ReloadDeferred { reason: &request },
    );
    let text = fs::read_to_string(root.path().join("logs/config-reload.log")).unwrap();
    assert!(!text.contains(&value), "{text}");
    assert!(text.contains("provider rejected key [redacted]"), "{text}");
}

#[test]
fn watch_limit_reached_logs_the_warning_event() {
    let root = tempfile::tempdir().unwrap();
    let mut logger = ConfigReloadLogger::new(root.path(), None).unwrap();
    logger.log(
        LogLevel::Warn,
        LogEvent::WatchLimitReached {
            path: "/workspace/settings.json",
            message: "ENOSPC: OS file watch limit reached.",
        },
    );
    let entry: serde_json::Value = serde_json::from_str(
        fs::read_to_string(root.path().join("logs/config-reload.log"))
            .unwrap()
            .trim(),
    )
    .unwrap();
    assert_eq!(entry["level"], "warn");
    assert_eq!(entry["event"], "watch_limit_reached");
    assert_eq!(entry["path"], "/workspace/settings.json");
}
