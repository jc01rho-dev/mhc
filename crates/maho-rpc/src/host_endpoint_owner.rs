//! Who owns an endpoint's public socket name, and what may start from its drain (senpi `host-endpoint-owner.ts`,
//! senpi#7044).
//!
//! The fork has no cross-process fence around the public entry (that node grew with senpi#4602's lock-based owner
//! token); what a successor must know is one thing this record keeps: the generation that served the endpoint, and
//! once it drains, what may start after it.
//!
//! - A drain no admission backs (`host stop --drain`, or any writer of the drain request file) carries no `admission`,
//!   and then no successor adopts the public name from it: the generation leaves, and the next start is a fresh one.
//! - A drain of a handoff the host admitted carries that grant: only a successor running the admitted engine adopts,
//!   only until the grant expires, and its adoption replaces the record, so the admission is used once.
use maho_core::engine_build_identity::{EngineBuildIdentity, engine_identity_of};
use serde::{Deserialize, Serialize};
use std::io;

const OWNER_FILE: &str = "endpoint-owner.json";

/// What a draining owner lets start after it (senpi#7044). A drain no admission backs carries no `admission`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointRetirement {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admission: Option<EndpointAdmission>,
}

/// The grant a drain was admitted by, as the owner record keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointAdmission {
    pub id: String,
    /// Epoch ms after which the admission no longer licenses an adoption.
    pub until: i64,
    /// The engine admitted; absent only for an operator's downgrade whose binary stated none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<EndpointEngine>,
}

/// An engine build as the owner record states it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointEngine {
    pub text: String,
    pub ordinal: [i64; 5],
}

impl EndpointEngine {
    pub fn of(engine: &EngineBuildIdentity) -> Self {
        Self {
            text: engine.text.clone(),
            ordinal: engine.ordinal,
        }
    }

    pub fn identity(&self) -> EngineBuildIdentity {
        engine_identity_of(&self.text, self.ordinal.map(|part| part as f64))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EndpointOwnerRecord {
    #[serde(rename = "instanceId")]
    instance_id: String,
    pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retiring: Option<EndpointRetirement>,
}

fn owner_file(paths: &crate::host_daemon_paths::HostDaemonPaths) -> std::path::PathBuf {
    paths.dir.join(OWNER_FILE)
}

fn read_owner(
    paths: &crate::host_daemon_paths::HostDaemonPaths,
) -> io::Result<Option<EndpointOwnerRecord>> {
    let text = crate::host_daemon_state::read_file_or_undefined(&owner_file(paths))?;
    let Some(record) = crate::host_daemon_state::parse_json(text.as_deref()) else {
        return Ok(None);
    };
    let Some(instance_id) = record.get("instanceId").and_then(|value| value.as_str()) else {
        return Ok(None);
    };
    let retiring = match record.get("retiring") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => match serde_json::from_value::<EndpointRetirement>(value.clone()) {
            Ok(retirement) => Some(retirement),
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "endpoint-owner.json retiring field is present but malformed",
                ));
            }
        },
    };
    Ok(Some(EndpointOwnerRecord {
        instance_id: instance_id.to_owned(),
        pid: record
            .get("pid")
            .and_then(|value| value.as_u64())
            .and_then(|pid| u32::try_from(pid).ok())
            .unwrap_or(0),
        retiring,
    }))
}

fn write_owner(
    paths: &crate::host_daemon_paths::HostDaemonPaths,
    record: &EndpointOwnerRecord,
) -> io::Result<()> {
    crate::host_daemon_state::write_state_file(&owner_file(paths), record)
        .map_err(|error| io::Error::other(error.to_string()))
}

/// Claims the endpoint for `instance_id`: a new owner adopts a clean record, so a predecessor's retirement never
/// carries over to it.
pub fn claim_endpoint(
    paths: &crate::host_daemon_paths::HostDaemonPaths,
    instance_id: &str,
) -> io::Result<()> {
    write_owner(
        paths,
        &EndpointOwnerRecord {
            instance_id: instance_id.to_owned(),
            pid: std::process::id(),
            retiring: None,
        },
    )
}

/// The owning generation marks its record as it drains; a generation that no longer owns the public name (a successor
/// took it already: the ordinary handoff) leaves the record alone. Returns whether it marked.
pub fn retire_endpoint(
    paths: &crate::host_daemon_paths::HostDaemonPaths,
    instance_id: &str,
    retiring: EndpointRetirement,
) -> io::Result<bool> {
    let Some(mut record) = read_owner(paths)? else {
        return Ok(false);
    };
    if record.instance_id != instance_id {
        return Ok(false);
    }
    record.retiring = Some(retiring);
    write_owner(paths, &record)?;
    Ok(true)
}

/// Why a successor may not adopt from the record's `retiring`, or `None` when the admission it carries licenses this
/// one (or no generation retired).
pub fn retirement_refusal(
    paths: &crate::host_daemon_paths::HostDaemonPaths,
    successor_engine: &EngineBuildIdentity,
    now_ms: i64,
) -> io::Result<Option<String>> {
    let Some(record) = read_owner(paths)? else {
        return Ok(None);
    };
    let Some(retiring) = record.retiring else {
        return Ok(None);
    };
    let Some(admission) = retiring.admission else {
        return Ok(Some(format!(
            "generation {} was drained without an admission, so no successor starts from that drain",
            record.instance_id
        )));
    };
    if now_ms > admission.until {
        return Ok(Some(format!(
            "generation {} was drained for admission {}, which has expired",
            record.instance_id, admission.id
        )));
    }
    let Some(admitted) = admission.engine else {
        return Ok(None);
    };
    let engine = admitted.identity();
    let same = engine.text == successor_engine.text && engine.ordinal == successor_engine.ordinal;
    if same {
        Ok(None)
    } else {
        Ok(Some(format!(
            "generation {} admitted engine {} for its drain, not this successor's {}",
            record.instance_id, admitted.text, successor_engine.text
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths() -> (tempfile::TempDir, crate::host_daemon_paths::HostDaemonPaths) {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("host.sock");
        let paths = crate::host_daemon_paths::create_host_daemon_paths(
            socket.to_str().unwrap(),
            dir.path(),
        );
        crate::host_daemon_paths::create_daemon_directories(&paths).unwrap();
        (dir, paths)
    }

    #[test]
    fn a_drain_without_an_admission_licenses_no_successor() {
        let (_dir, paths) = paths();
        let engine = engine_identity_of("1.2.0", [2026.0, 12.0, 1.0, 0.0, 0.0]);
        claim_endpoint(&paths, "g1").unwrap();
        assert!(retirement_refusal(&paths, &engine, 0).unwrap().is_none());
        assert!(retire_endpoint(&paths, "g1", EndpointRetirement { admission: None }).unwrap());
        assert!(retirement_refusal(&paths, &engine, 0).unwrap().is_some());
    }

    #[test]
    fn an_admitted_retirement_licenses_only_the_admitted_engine_and_expires() {
        let (_dir, paths) = paths();
        let engine = engine_identity_of("1.2.0", [2026.0, 12.0, 1.0, 0.0, 0.0]);
        let other = engine_identity_of("1.3.0", [2026.0, 12.0, 20.0, 0.0, 0.0]);
        claim_endpoint(&paths, "g1").unwrap();
        let retirement = EndpointRetirement {
            admission: Some(EndpointAdmission {
                id: "a".into(),
                until: 100,
                engine: Some(EndpointEngine::of(&engine)),
            }),
        };
        assert!(retire_endpoint(&paths, "g1", retirement).unwrap());
        assert!(retirement_refusal(&paths, &engine, 50).unwrap().is_none());
        assert!(retirement_refusal(&paths, &other, 50).unwrap().is_some());
        assert!(retirement_refusal(&paths, &engine, 101).unwrap().is_some());
    }
}
