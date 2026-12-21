use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::internal::validate::{Node, nonnegative_integer, optional, strict_object};
use crate::loader::loader::LoadOmoConfigResult;
use crate::loader::types::{
    DIAGNOSTIC_INVALID_VALUE, DIAGNOSTIC_PARSE, DIAGNOSTIC_PROFILE, DIAGNOSTIC_READ,
    DIAGNOSTIC_VALIDATION,
};

/// Retention when `evidence.retention_days` is not set.
pub const DEFAULT_EVIDENCE_RETENTION_DAYS: u64 = 30;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OmoEvidenceSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention_days: Option<u64>,
}

/// QA evidence the agents write under the project's `.omo/evidence/`. At session start, folders
/// whose newest file is older than `retention_days` are deleted; `0` turns the sweep off.
pub fn omo_evidence_settings_schema() -> Node {
    strict_object(vec![optional("retention_days", nonnegative_integer())])
}

/// `evidence.retention_days` from one config load. The sweep deletes files, so a load that dropped
/// a file or a value is an error naming the failures instead of falling back to the default
/// (omo #10799); only an absent setting gets [`DEFAULT_EVIDENCE_RETENTION_DAYS`].
pub fn resolve_evidence_retention_days(loaded: &LoadOmoConfigResult) -> Result<u64, String> {
    let failures: Vec<&str> = loaded
        .diagnostics
        .iter()
        .filter(|diagnostic| {
            matches!(
                diagnostic.kind,
                DIAGNOSTIC_INVALID_VALUE
                    | DIAGNOSTIC_PARSE
                    | DIAGNOSTIC_PROFILE
                    | DIAGNOSTIC_READ
                    | DIAGNOSTIC_VALIDATION
            )
        })
        .map(|diagnostic| diagnostic.message.as_str())
        .collect();
    if !failures.is_empty() {
        return Err(failures.join("; "));
    }
    Ok(loaded
        .config
        .get("evidence")
        .and_then(|section| section.get("retention_days"))
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_EVIDENCE_RETENTION_DAYS))
}
