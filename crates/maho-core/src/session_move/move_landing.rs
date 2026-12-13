//! Landing metadata and reconciliation for a move's single commit point.
use super::move_ledger::{FailReason, MoveRecord, MoveStatus};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LandingOutcome {
    Absent,
    MovedIn,
    Revoked,
}
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Landing {
    pub target: Option<String>,
    pub cwd: Option<String>,
    pub committing: bool,
}
pub fn parse_landing(value: &Value) -> Landing {
    Landing {
        target: value
            .get("target")
            .and_then(Value::as_str)
            .map(str::to_owned),
        cwd: value.get("cwd").and_then(Value::as_str).map(str::to_owned),
        committing: value.get("committing").and_then(Value::as_bool) == Some(true),
    }
}
pub fn settled_at(landing: &Landing, target: &str) -> Landing {
    Landing {
        target: Some(target.to_owned()),
        cwd: landing.cwd.clone(),
        committing: false,
    }
}
pub fn move_folder(cwd: Option<&std::path::Path>) -> Option<String> {
    cwd.map(|p| {
        super::session_lock::real_session_path(p)
            .to_string_lossy()
            .into_owned()
    })
}
pub fn held_elsewhere(landing: &Landing) -> String {
    format!(
        "it was readied for {} and lands only there",
        landing.cwd.as_deref().unwrap_or("another folder")
    )
}
pub fn settled_landing(
    record: Option<&MoveRecord>,
    committing: bool,
    outcome: LandingOutcome,
) -> Option<MoveRecord> {
    match record {
        Some(MoveRecord::Status(MoveStatus::Receiving)) if committing => {
            Some(MoveRecord::Status(match outcome {
                LandingOutcome::Absent => MoveStatus::Failed {
                    reason: FailReason::ImportFailed,
                },
                LandingOutcome::MovedIn => MoveStatus::Accepted,
                LandingOutcome::Revoked => MoveStatus::AcceptedRevoked,
            }))
        }
        Some(MoveRecord::Status(MoveStatus::Accepted)) if outcome == LandingOutcome::Revoked => {
            Some(MoveRecord::Status(MoveStatus::AcceptedRevoked))
        }
        _ => None,
    }
}
/// Whether an import into `target` may proceed: only a receiving move whose commit has not begun, into its
/// target as `same_target` compares two spellings of it (senpi#4016).
pub fn lands_at(
    record: Option<&MoveRecord>,
    landing: &Landing,
    target: &str,
    same_target: &dyn Fn(&str, &str) -> bool,
) -> bool {
    matches!(record, Some(MoveRecord::Status(MoveStatus::Receiving)))
        && !landing.committing
        && landing
            .target
            .as_ref()
            .is_some_and(|recorded| same_target(recorded, target))
}
pub fn landed_elsewhere(record: Option<&MoveRecord>, landing: &Landing) -> String {
    if matches!(
        record,
        Some(MoveRecord::Status(MoveStatus::AcceptedRevoked))
    ) {
        return "it was revoked here and never lands again".into();
    }
    if landing.committing {
        return "an import stopped mid-commit; only its landed file is accepted".into();
    }
    if matches!(record, Some(MoveRecord::Status(MoveStatus::Accepted))) {
        return "it already landed here once; a move lands once".into();
    }
    landing.target.as_ref().map_or_else(
        || "its landing target is unknown".into(),
        |target| format!("it lands only as {target}"),
    )
}
