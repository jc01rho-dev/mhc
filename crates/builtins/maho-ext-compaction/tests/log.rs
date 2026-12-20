use maho_ext_compaction::log::{CompactionLogger, format_line};
use serde_json::{Value, json};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

#[test]
fn javascript_log_graph_preserves_coercions_and_shared_identity() {
    use maho_ext_compaction::log::{LogValue, safe_graph_value};
    let values = vec![
        LogValue::Object(vec![
            ("tokens".into(), 1),
            ("origin".into(), 2),
            ("reason".into(), 3),
            ("count".into(), 4),
        ]),
        LogValue::BigInt("9007199254740993".into()),
        LogValue::Array(vec![5, 6, 7, 2, 0]),
        LogValue::Undefined,
        LogValue::Json(json!(42)),
        LogValue::Symbol("Symbol(route)".into()),
        LogValue::Function("function route() {}".into()),
        LogValue::Undefined,
    ];
    assert_eq!(
        safe_graph_value(&values, 0),
        Some(
            json!({"tokens":"9007199254740993","count":42,"origin":["Symbol(route)","function route() {}",null,"[Circular]","[Circular]"]})
        )
    );
    let line = maho_ext_compaction::log::format_graph_line(
        "fixed",
        "debug",
        "idle_trigger",
        &values,
        &[("origin".into(), 0), ("reason".into(), 0)],
    );
    let parsed: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(parsed["origin"], parsed["reason"]);
    assert!(parsed["origin"].is_object());
}

#[test]
fn allowlist_removes_nested_sensitive_fields() {
    let data =
        json!({"tokens":42,"secret":"credential","origin":{"route":"local","secret":"credential"}});
    let line = format_line(
        "2026-10-01T00:00:00.000Z",
        "debug",
        "idle_trigger",
        data.as_object(),
    );
    let parsed: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(parsed["tokens"], 42);
    assert_eq!(parsed["origin"], json!({"route":"local"}));
    assert!(parsed.get("secret").is_none());
}

#[test]
#[cfg(unix)]
fn logger_writes_jsonl_with_restricted_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let mut logger = CompactionLogger::new(Some(dir.path()), None, Some(false));
    logger.info("idle_trigger", None);
    let path = dir.path().join("logs/compaction.log");
    let text = fs::read_to_string(&path).unwrap();
    let parsed: Value = serde_json::from_str(text.trim_end()).unwrap();
    assert_eq!(parsed["event"], "idle_trigger");
    assert_eq!(parsed["level"], "info");
    assert!(text.ends_with('\n'));
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(dir.path().join("logs"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
}

#[test]
fn logger_rotates_before_appending_over_limit() {
    let dir = tempfile::tempdir().unwrap();
    let mut logger = CompactionLogger::new(Some(dir.path()), Some(1), Some(false));
    logger.debug("idle_trigger", None);
    logger.info("idle_applied", None);
    let first: Value = serde_json::from_str(
        fs::read_to_string(dir.path().join("logs/compaction.log.1"))
            .unwrap()
            .trim(),
    )
    .unwrap();
    let second: Value = serde_json::from_str(
        fs::read_to_string(dir.path().join("logs/compaction.log"))
            .unwrap()
            .trim(),
    )
    .unwrap();
    assert_eq!(first["event"], "idle_trigger");
    assert_eq!(second["event"], "idle_applied");
}

#[test]
fn missing_agent_directory_disables_sink_and_filesystem() {
    let mut logger = CompactionLogger::new(None, None, Some(false));
    logger.log(
        "debug",
        "idle_trigger",
        None,
        Some(&|_| panic!("sink invoked")),
    );
}

#[test]
fn unknown_events_are_not_written() {
    let dir = tempfile::tempdir().unwrap();
    let mut logger = CompactionLogger::new(Some(dir.path()), None, Some(false));
    logger.info("unknown", None);
    assert!(!dir.path().join("logs").exists());
}

#[test]
fn sink_observes_line_before_filesystem_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("logs/compaction.log");
    let called = std::cell::Cell::new(false);
    let mut logger = CompactionLogger::new(Some(dir.path()), None, Some(false));
    logger.log(
        "debug",
        "idle_trigger",
        None,
        Some(&|line| {
            assert!(!path.exists());
            assert_eq!(
                serde_json::from_str::<Value>(line).unwrap()["event"],
                "idle_trigger"
            );
            called.set(true);
        }),
    );
    assert!(called.get());
    assert!(path.exists());
}

/// Captures the process-wide stderr writer while it lives and restores it on drop, so a failing assertion cannot
/// leave the writer pointing at a dead capture.
struct StderrCapture {
    _serial: std::sync::MutexGuard<'static, ()>,
    seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl StderrCapture {
    fn start() -> Self {
        static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&seen);
        maho_core::output_guard::take_over_stderr(
            Some(std::sync::Arc::new(move |text: &str| {
                sink.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(text.to_owned());
            })),
            None,
        );
        Self {
            _serial: serial,
            seen,
        }
    }

    fn text(&self) -> String {
        self.seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .join("")
    }
}

impl Drop for StderrCapture {
    fn drop(&mut self) {
        maho_core::output_guard::restore_stderr();
    }
}

/// senpi test/suite/regressions/6337-log-writers-registered-secrets.test.ts (compaction.log case): a value a config
/// reference resolved to reaches origin, reason, route and variant, and the file, the sink and the stderr mirror all
/// carry the redacted line. The value is assembled at runtime and has no credential shape, so only the registry can
/// catch it.
#[test]
fn registered_resolved_values_are_redacted_in_the_file_the_sink_and_the_mirror() {
    let resolved = format!("zq7~{}-value", "7".repeat(6));
    maho_core::config_reference_redaction::remember_resolved_reference_value(&resolved);
    let dir = tempfile::tempdir().unwrap();
    let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = std::sync::Arc::clone(&lines);
    let capture = StderrCapture::start();
    let data = json!({
        "origin": format!("summary text quoting {resolved}"),
        "reason": format!("provider said {resolved}"),
        "route": resolved.clone(),
        "variant": resolved.clone(),
    });
    let mut logger = CompactionLogger::new(Some(dir.path()), None, Some(true));
    logger.log(
        "info",
        "summary_failed",
        data.as_object(),
        Some(&move |line| {
            seen.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(line.to_owned())
        }),
    );
    let file = fs::read_to_string(dir.path().join("logs/compaction.log")).unwrap();
    let sink = lines
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .join("\n");
    let mirror = capture.text();
    for text in [&file, &sink, &mirror] {
        assert!(!text.is_empty());
        assert!(!text.contains(&resolved), "{text}");
        // Redaction runs before truncation: a cut must not leave a prefix the registry no longer matches.
        assert!(!text.contains("zq7"), "{text}");
        assert!(text.contains("[redacted]"), "{text}");
    }
    let entry: Value = serde_json::from_str(file.trim()).unwrap();
    assert_eq!(entry["route"], "[redacted]");
}

/// The same regression's last case: ordinary text survives the compaction writer unchanged.
#[test]
fn ordinary_text_is_written_unchanged() {
    let ordinary = "settings changed: theme dark, model sonnet";
    let dir = tempfile::tempdir().unwrap();
    let data = json!({"reason": ordinary});
    let mut logger = CompactionLogger::new(Some(dir.path()), None, Some(false));
    logger.info("skip_cap", data.as_object());
    let entry: Value = serde_json::from_str(
        fs::read_to_string(dir.path().join("logs/compaction.log"))
            .unwrap()
            .trim(),
    )
    .unwrap();
    assert_eq!(entry["reason"], ordinary);
}

/// The recursive graph path (senpi `safeValueOf` over an object graph) redacts every string leaf too, including a
/// nested one. A bigint, symbol or function is coerced to text without the redaction pass, exactly as upstream's
/// `safeValueOf` does: none of them can hold a value a config reference resolved to.
#[test]
fn graph_string_leaves_are_redacted() {
    use maho_ext_compaction::log::{LogValue, safe_graph_value};
    let resolved = format!("graph~{}-value", "8".repeat(6));
    maho_core::config_reference_redaction::remember_resolved_reference_value(&resolved);
    let values = vec![
        LogValue::Object(vec![
            ("origin".into(), 1),
            ("reason".into(), 2),
            ("route".into(), 3),
        ]),
        LogValue::Json(json!(format!("quoted {resolved}"))),
        LogValue::Json(json!({"route": resolved.clone()})),
        LogValue::BigInt("9007199254740993".into()),
    ];
    let value = safe_graph_value(&values, 0).unwrap();
    assert_eq!(value["origin"], "quoted [redacted]");
    assert_eq!(value["reason"], json!({"route": "[redacted]"}));
    assert_eq!(value["route"], "9007199254740993");
    assert!(!value.to_string().contains(&resolved), "{value}");
}

/// The resolver's own registration path (senpi test/suite/regressions/6335-worker-realm-log-writers.test.ts): a
/// value resolved through `resolve_config_reference` is redacted by the writer in the realm that resolved it, even
/// though it has no credential shape.
#[test]
fn a_value_resolved_through_the_resolver_is_redacted() {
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
    let dir = tempfile::tempdir().unwrap();
    let message = format!("provider rejected key {resolved}");
    let data = json!({ "reason": message });
    let mut logger = CompactionLogger::new(Some(dir.path()), None, Some(false));
    logger.info("summary_failed", data.as_object());
    let text = fs::read_to_string(dir.path().join("logs/compaction.log")).unwrap();
    assert!(!text.contains(&value), "{text}");
    assert!(text.contains("provider rejected key [redacted]"), "{text}");
}
