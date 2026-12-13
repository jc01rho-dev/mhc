use regex::Regex;
use serde_json::{Map, Value};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
};

static REDACTION_PATTERN: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)((?:authorization\s*[:=]\s*(?:bearer|basic)\s+)|(?:bearer\s+)|(?:[?&](?:api[_-]?key|token|secret|password|auth(?:orization)?)=))[^\s&,"'}\]]+"#,
    )
});
/// senpi `pendingRetirements` (senpi#6351, #7263): the first-start removal in flight per canonical log path, so
/// two loggers starting on one agent dir in one process run one removal and the later one never deletes lines
/// the earlier one already wrote. Entries leave the table when the removal settles, so a failed removal runs again.
static PENDING_RETIREMENTS: LazyLock<Mutex<std::collections::HashSet<PathBuf>>> =
    LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));

/// The canonical key a retirement is claimed under: the realpath of the nearest existing ancestor plus the
/// remaining path, so `agent_dir` spelled through a symlink or with `.`/`..` is one retirement, not two.
fn canonical_retirement_key(path: &Path) -> PathBuf {
    let mut directory = path.parent().unwrap_or(path).to_path_buf();
    let suffix = path
        .file_name()
        .map_or_else(Vec::new, |name| vec![name.to_owned()]);
    let mut rest = suffix;
    loop {
        match fs::canonicalize(&directory) {
            Ok(real) => {
                let mut key = real;
                for part in rest.iter().rev() {
                    key.push(part);
                }
                return key;
            }
            Err(_) => {
                let parent = directory.parent().map(Path::to_path_buf);
                let Some(parent) = parent.filter(|p| p != &directory) else {
                    return path.to_path_buf();
                };
                if let Some(name) = directory.file_name() {
                    rest.push(name.to_owned());
                }
                directory = parent;
            }
        }
    }
}

/// Runs `retire` once per canonical `path` while it is in flight; later callers under another spelling wait for
/// nothing extra because the removal already removed the files, and their own writes are queued by the logger.
fn retire_once(path: &Path, retire: impl FnOnce()) {
    let key = canonical_retirement_key(path);
    {
        let mut pending = PENDING_RETIREMENTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !pending.insert(key.clone()) {
            return;
        }
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(retire));
    PENDING_RETIREMENTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&key);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// senpi `retireUnsharedRegistryGenerations` (senpi#6351): generations written before every logger in the
/// process shared one retirement are removed on the first start on an agent dir, and the marker keeps every
/// later start from touching them.
fn retire_unshared_registry_generations(path: &Path) {
    let Some(directory) = path.parent() else {
        return;
    };
    let marker = directory.join(".fallback-log-v2");
    if marker.exists() {
        return;
    }
    let _ = fs::remove_file(path.with_extension("log.1"));
    let _ = fs::remove_file(path);
    let _ = fs::create_dir_all(directory);
    #[cfg(unix)]
    let _ = fs::set_permissions(directory, fs::Permissions::from_mode(0o700));
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&marker)
    {
        Ok(_) => {
            #[cfg(unix)]
            let _ = fs::set_permissions(&marker, fs::Permissions::from_mode(0o600));
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => {}
    }
}

fn safe_text(value: &str) -> Result<String, regex::Error> {
    let pattern = REDACTION_PATTERN.as_ref().map_err(Clone::clone)?;
    // senpi `redactSecrets(text, "[redacted]")`: the session rules (environment assignments, resolved config
    // references, credential shapes) after the key regex.
    let keyed = pattern.replace_all(value, "${1}[redacted]");
    let session = crate::sensitive_output::redact_sensitive_output(
        &crate::config_reference_redaction::redact_resolved_reference_values(&keyed, "[redacted]"),
    )
    .replace("[REDACTED]", "[redacted]");
    let redacted = maho_ai::utils::secret_redaction::redact_secrets_with(&session, "[redacted]");
    if redacted.encode_utf16().count() <= 200 {
        Ok(redacted)
    } else {
        Ok(format!(
            "{}...",
            redacted.chars().take(197).collect::<String>()
        ))
    }
}
fn blocked(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "__proto__"
            | "constructor"
            | "prototype"
            | "header"
            | "headers"
            | "env"
            | "environment"
            | "authorization"
            | "credential"
            | "credentials"
            | "password"
            | "secret"
            | "token"
            | "apikey"
            | "api_key"
            | "clientsecret"
            | "client_secret"
    )
}
fn serialize_value(value: &Value) -> Result<Value, regex::Error> {
    match value {
        Value::String(value) => safe_text(value).map(Value::String),
        Value::Array(values) => values
            .iter()
            .map(serialize_value)
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        Value::Object(values) => values
            .iter()
            .filter(|(key, _)| !blocked(key))
            .map(|(key, value)| serialize_value(value).map(|value| (key.clone(), value)))
            .collect::<Result<Map<_, _>, _>>()
            .map(Value::Object),
        Value::Null | Value::Bool(_) | Value::Number(_) => Ok(value.clone()),
    }
}
pub fn format_line(
    timestamp: &str,
    level: &str,
    event: &str,
    data: Option<&Map<String, Value>>,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let mut entry = Map::new();
    entry.insert("ts".into(), timestamp.into());
    entry.insert("level".into(), level.into());
    entry.insert("event".into(), safe_text(event)?.into());
    for (key, value) in data.into_iter().flatten() {
        if [
            "selector",
            "candidate",
            "currentSelector",
            "originalSelector",
            "from",
            "to",
            "model",
            "provider",
            "chainKey",
            "reason",
            "skipReason",
            "classification",
            "thinkingLevel",
            "durationMs",
            "retryAfterMs",
            "error",
            "errorMessage",
            "warning",
            "trigger",
        ]
        .contains(&key.as_str())
            && !blocked(key)
        {
            entry.insert(key.clone(), serialize_value(value)?);
        }
    }
    Ok(serde_json::to_string(&entry)?)
}
pub struct FallbackLogger {
    path: PathBuf,
    max_bytes: u64,
    reported_write_failure: bool,
}
impl FallbackLogger {
    pub fn new(agent_dir: &Path, max_bytes: Option<u64>) -> Self {
        let path = agent_dir.join("logs/fallback.log");
        // senpi#6351 (#7263): the first-start generation removal runs once per agent dir in this process, keyed on
        // the canonical path so a symlink spelling cannot delete lines from the logger that started first.
        retire_once(&path, || retire_unshared_registry_generations(&path));
        Self {
            path,
            max_bytes: max_bytes.filter(|v| *v > 0).unwrap_or(5 * 1024 * 1024),
            reported_write_failure: false,
        }
    }
    pub fn log(
        &mut self,
        timestamp: &str,
        level: &str,
        event: &str,
        data: Option<&Map<String, Value>>,
    ) {
        if let Err(error) = self.write(timestamp, level, event, data)
            && !self.reported_write_failure
        {
            self.reported_write_failure = true;
            crate::output_guard::maho_write_stderr(&format!(
                "Unable to write retry fallback debug log {error}\n"
            ));
        }
    }
    pub fn warn(&mut self, event: &str, data: Option<&Map<String, Value>>) {
        let ts = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        self.log(&ts, "warn", event, data);
    }
    pub fn info(&mut self, event: &str, data: Option<&Map<String, Value>>) {
        let ts = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        self.log(&ts, "info", event, data);
    }
    pub fn debug(&mut self, event: &str, data: Option<&Map<String, Value>>) {
        let ts = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        self.log(&ts, "debug", event, data);
    }
    fn write(
        &self,
        timestamp: &str,
        level: &str,
        event: &str,
        data: Option<&Map<String, Value>>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let text = format!("{}\n", format_line(timestamp, level, event, data)?);
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
            #[cfg(unix)]
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
        }
        match fs::metadata(&self.path) {
            Ok(meta) if meta.len() + text.len() as u64 > self.max_bytes => {
                let rotated = self.path.with_extension("log.1");
                match fs::remove_file(&rotated) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
                fs::rename(&self.path, &rotated)?;
                #[cfg(unix)]
                fs::set_permissions(rotated, fs::Permissions::from_mode(0o600))?;
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&self.path)?;
        file.write_all(text.as_bytes())?;
        #[cfg(unix)]
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// senpi test/suite/retry-fallback-log-retired-generations.test.ts (row 255, senpi#6351): two sessions in
    /// one process preserve both sessions' fallback log lines during first-start cleanup, even through a
    /// symlinked spelling of the agent dir.
    #[test]
    fn two_loggers_on_one_agent_dir_preserve_each_others_lines() {
        let root = tempfile::tempdir().expect("tempdir");
        let agent = root.path().join("agent");
        std::fs::create_dir_all(agent.join("logs")).expect("logs dir");
        // Lines from before the marker write: the first start retires them once.
        std::fs::write(agent.join("logs/fallback.log"), "pre-existing\n").expect("seed");
        let mut first = FallbackLogger::new(&agent, None);
        first.info("first_session", None);
        // A symlinked spelling of the same dir must not re-run the removal and delete the first line.
        let link = root.path().join("agent-link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&agent, &link).expect("symlink");
        #[cfg(not(unix))]
        std::os::windows::fs::symlink_dir(&agent, &link).expect("symlink");
        let mut second = FallbackLogger::new(&link, None);
        second.info("second_session", None);
        let body = std::fs::read_to_string(agent.join("logs/fallback.log")).expect("read later");
        assert!(body.contains("first_session"), "{body}");
        assert!(body.contains("second_session"), "{body}");
        assert!(!body.contains("pre-existing"), "{body}");
        assert!(agent.join("logs/.fallback-log-v2").exists());
    }

    #[test]
    fn logs_scrub_nested_secrets_and_bearer_text() {
        let data = serde_json::json!({"headers":{"key":"secret"},"error":{"token":"hidden","detail":"Bearer test-secret"},"selector":"p/m"});
        let line = format_line("fixed", "info", "event", data.as_object()).expect("format");
        let parsed: Value = serde_json::from_str(&line).expect("parse");
        assert!(parsed.get("headers").is_none());
        assert!(parsed["error"].get("token").is_none());
        assert_eq!(parsed["selector"], "p/m");
        assert!(!line.contains("test-secret"));
    }
    /// senpi test/suite/retry-fallback-log.test.ts: `provider` is logged and credential shapes are redacted.
    #[test]
    fn logs_keep_provider_and_redact_credential_shapes() {
        let data = serde_json::json!({"provider":"openai","error":"failed with ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123"});
        let line = format_line("fixed", "info", "event", data.as_object()).expect("format");
        let parsed: Value = serde_json::from_str(&line).expect("parse");
        assert_eq!(parsed["provider"], "openai");
        assert!(
            !line.contains("ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123"),
            "{line}"
        );
    }
}
