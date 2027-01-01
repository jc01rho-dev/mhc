//! Port of senpi packages/coding-agent/src/core/session-holder-records.ts (senpi#3658).
//!
//! Reading the holder records of one session: which processes hold it right now. A record of a
//! dead or reused pid is reclaimed on the way, and so is one whose pid is alive but unprovable once
//! the caller has positive evidence that its host generation ended.

use std::path::Path;

use serde_json::Value;

use crate::schedule::Result;
use crate::schedule::runner_lease::{
    LockState, ProcessProbes, break_stale_lock, read_lease_text, reclaim_lock_state,
};
use crate::schedule::store::names;

/// One process holding a session (senpi `SessionHolder`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionHolder {
    pub pid: u32,
    pub cwd: Option<String>,
    pub host_socket: Option<String>,
    pub host_instance: Option<String>,
    pub unproven: bool,
}

/// The host generation a holder record names, as written by `hold_session_file`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HolderGeneration {
    pub host_instance: Option<String>,
    pub host_daemon_dir: Option<String>,
}

/// `LockProbes` plus `holder_ended`.
#[async_trait::async_trait]
pub trait SessionHolderProbes: ProcessProbes {
    /// Positive evidence that the holder's host generation has ended. Asked only about a holder whose
    /// pid is alive but whose start time cannot be compared, so a reused pid is not mistaken for it forever.
    async fn holder_ended(&self, _generation: &HolderGeneration) -> bool {
        false
    }
}

/// A record changed or removed between the identity probe and its read is evaluated again, never
/// reported without the endpoint it carried (senpi#9943).
const HOLDER_READ_ATTEMPTS: usize = 3;

fn string_field(parsed: &Value, key: &str) -> Option<String> {
    parsed.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn holder_generation(parsed: &Value) -> HolderGeneration {
    HolderGeneration {
        host_instance: string_field(parsed, "host_instance"),
        host_daemon_dir: string_field(parsed, "host_daemon_dir"),
    }
}

/// `fence_session` advances the session file's write fence (senpi#3652). A holder released on
/// `holder_ended` may only be frozen, so it is released only after the fence moved: if it resumes, its
/// writes are refused. Without a fence, or when it cannot be written, the holder stands.
pub async fn live_holders(
    dir: &Path,
    probes: &dyn SessionHolderProbes,
    fence_session: Option<&(dyn Fn() -> std::io::Result<()> + Sync)>,
) -> Result<Vec<SessionHolder>> {
    let mut holders = Vec::new();
    for name in names(dir)? {
        if !name
            .strip_suffix(".json")
            .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|byte| byte.is_ascii_digit()))
        {
            continue;
        }
        let path = dir.join(&name);
        let mut last_held: Option<(u32, bool)> = None;
        for _ in 0..HOLDER_READ_ATTEMPTS {
            let before = read_lease_text(&path)?;
            let state = reclaim_lock_state(&path, probes).await?;
            let (pid, unproven) = match state {
                LockState::Stale(raw) => {
                    break_stale_lock(&path, &raw)?;
                    last_held = None;
                    break;
                }
                LockState::Free | LockState::Held(None, _) => {
                    last_held = None;
                    break;
                }
                LockState::Held(Some(holder), unproven) => (holder.pid, unproven),
            };
            // A record changed or removed between the identity probe and its read is evaluated again,
            // never reported without the endpoint it carried (a holder without `host_instance` is taken
            // for a standalone terminal). A record that is gone on the last attempt is no holder at all.
            let Some(raw) = read_lease_text(&path)? else {
                last_held = None;
                continue;
            };
            last_held = Some((pid, unproven));
            if before.as_deref() != Some(raw.as_str()) {
                continue;
            }
            let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            if unproven
                && probes.holder_ended(&holder_generation(&parsed)).await
                && fence_session.is_some_and(|fence| fence().is_ok())
            {
                break_stale_lock(&path, &raw)?;
                last_held = None;
                break;
            }
            let host_instance = string_field(&parsed, "host_instance");
            let host_socket = host_instance
                .as_ref()
                .and_then(|_| string_field(&parsed, "host_socket"));
            holders.push(SessionHolder {
                pid,
                cwd: string_field(&parsed, "cwd"),
                host_socket,
                host_instance,
                unproven,
            });
            last_held = None;
            break;
        }
        // A record that kept changing for every attempt is still a live holder: report it as main did,
        // with its pid and without the endpoint labels we could not confirm.
        if let Some((pid, unproven)) = last_held {
            holders.push(SessionHolder {
                pid,
                unproven,
                ..Default::default()
            });
        }
    }
    Ok(holders)
}

/// Live processes that have `session_file` open right now (stale records of dead or reused pids are
/// reclaimed on the way). A caller about to start another writer uses it to wait instead of racing one.
pub async fn live_session_holders(
    session_file: &Path,
    session_id: &str,
    probes: &dyn SessionHolderProbes,
) -> Result<Vec<SessionHolder>> {
    let dir = crate::schedule::runner_lease::session_holders_dir(session_file, session_id)?;
    let file = session_file.to_string_lossy().into_owned();
    let fence = move || crate::session_write_fence::advance_session_fence(&file);
    live_holders(&dir, probes, Some(&fence)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::runner_lease::{
        SessionHolderEndpoint, hold_session_file, hold_session_file_with_endpoint,
    };
    use crate::schedule::store::RunnerIdentity;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Probes {
        ended: bool,
        boot_at_ms: u64,
    }

    #[async_trait::async_trait]
    impl ProcessProbes for Probes {
        fn own_identity(&self) -> RunnerIdentity {
            RunnerIdentity {
                pid: u32::MAX,
                process_started_at_ms: 1,
            }
        }
        fn boot_at_ms(&self) -> u64 {
            self.boot_at_ms
        }
        fn now(&self) -> u64 {
            0
        }
        fn pid_alive(&self, _: u32) -> Result<bool> {
            Ok(true)
        }
        fn delivery_group_alive(&self, _: u32) -> Result<bool> {
            Ok(false)
        }
        async fn process_start_ms(&self, _: u32) -> Result<Option<u64>> {
            Ok(None)
        }
    }

    #[async_trait::async_trait]
    impl SessionHolderProbes for Probes {
        async fn holder_ended(&self, _generation: &HolderGeneration) -> bool {
            self.ended
        }
    }

    struct ChangingProbes {
        boot_at_ms: u64,
        on_probe: Box<dyn Fn() + Send + Sync>,
    }

    #[async_trait::async_trait]
    impl ProcessProbes for ChangingProbes {
        fn own_identity(&self) -> RunnerIdentity {
            RunnerIdentity {
                pid: u32::MAX,
                process_started_at_ms: 1,
            }
        }
        fn boot_at_ms(&self) -> u64 {
            self.boot_at_ms
        }
        fn now(&self) -> u64 {
            0
        }
        fn pid_alive(&self, _: u32) -> Result<bool> {
            Ok(true)
        }
        fn delivery_group_alive(&self, _: u32) -> Result<bool> {
            Ok(false)
        }
        async fn process_start_ms(&self, _: u32) -> Result<Option<u64>> {
            (self.on_probe)();
            Ok(None)
        }
    }

    #[async_trait::async_trait]
    impl SessionHolderProbes for ChangingProbes {}

    fn holder_record(file: &Path) -> Result<(std::path::PathBuf, u64)> {
        let record = crate::schedule::runner_lease::session_holders_dir(file, "s")?
            .join(format!("{}.json", std::process::id()));
        let written: Value = serde_json::from_str(&std::fs::read_to_string(&record)?)?;
        let boot_at_ms = written
            .get("bootAtMs")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        Ok((record, boot_at_ms))
    }

    /// senpi#9943: a record that changes on every read attempt is still a live holder, reported with
    /// its pid and without the endpoint labels it could not confirm.
    #[tokio::test]
    async fn a_holder_whose_record_changes_on_every_read_is_reported_with_its_pid_only()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.jsonl");
        let _hold = hold_session_file_with_endpoint(
            &file,
            "s",
            "/work",
            false,
            Some(&SessionHolderEndpoint {
                host_instance: Some("host-before".into()),
                host_socket: Some("/host.sock".into()),
                host_daemon_dir: None,
            }),
        )?;
        let (record, boot_at_ms) = holder_record(&file)?;
        let original: Value = serde_json::from_str(&std::fs::read_to_string(&record)?)?;
        let changes = Arc::new(AtomicUsize::new(0));
        let changes_for_probe = Arc::clone(&changes);
        let probes = ChangingProbes {
            boot_at_ms,
            on_probe: Box::new(move || {
                let count = changes_for_probe.fetch_add(1, Ordering::SeqCst) + 1;
                let mut changed = original.clone();
                changed["changingRead"] = Value::from(count);
                let _ = std::fs::write(&record, changed.to_string());
            }),
        };
        let holders = live_session_holders(&file, "s", &probes).await?;
        assert!(changes.load(Ordering::SeqCst) >= HOLDER_READ_ATTEMPTS);
        assert_eq!(holders.len(), 1);
        assert_eq!(holders[0].pid, std::process::id());
        assert_eq!(holders[0].host_instance, None);
        assert_eq!(holders[0].host_socket, None);
        assert_eq!(holders[0].cwd, None);
        Ok(())
    }

    /// senpi#9943: a record that changes once during the probe is re-read and reported with the
    /// endpoint labels it settled on, not with the labels read before it changed.
    #[tokio::test]
    async fn a_holder_whose_record_changed_once_is_reported_with_its_settled_endpoint() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.jsonl");
        let _hold = hold_session_file_with_endpoint(
            &file,
            "s",
            "/work",
            false,
            Some(&SessionHolderEndpoint {
                host_instance: Some("host-before".into()),
                host_socket: Some("/before.sock".into()),
                host_daemon_dir: None,
            }),
        )?;
        let (record, boot_at_ms) = holder_record(&file)?;
        let original: Value = serde_json::from_str(&std::fs::read_to_string(&record)?)?;
        let changes = Arc::new(AtomicUsize::new(0));
        let changes_for_probe = Arc::clone(&changes);
        let probes = ChangingProbes {
            boot_at_ms,
            on_probe: Box::new(move || {
                if changes_for_probe.fetch_add(1, Ordering::SeqCst) == 0 {
                    let mut changed = original.clone();
                    changed["host_instance"] = Value::from("host-after");
                    changed["host_socket"] = Value::from("/after.sock");
                    changed["cwd"] = Value::from("/after");
                    let _ = std::fs::write(&record, changed.to_string());
                }
            }),
        };
        let holders = live_session_holders(&file, "s", &probes).await?;
        assert_eq!(changes.load(Ordering::SeqCst), 2);
        assert_eq!(holders.len(), 1);
        assert_eq!(holders[0].pid, std::process::id());
        assert_eq!(holders[0].host_instance.as_deref(), Some("host-after"));
        assert_eq!(holders[0].host_socket.as_deref(), Some("/after.sock"));
        assert_eq!(holders[0].cwd.as_deref(), Some("/after"));
        Ok(())
    }

    /// senpi#9943: a record released during the identity probe is no holder at all.
    #[tokio::test]
    async fn a_holder_whose_record_was_released_during_the_probe_is_not_reported() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.jsonl");
        let _hold = hold_session_file(&file, "s", "/work", false)?;
        let (record, boot_at_ms) = holder_record(&file)?;
        let probes = ChangingProbes {
            boot_at_ms,
            on_probe: Box::new(move || {
                let _ = std::fs::remove_file(&record);
            }),
        };
        assert!(live_session_holders(&file, "s", &probes).await?.is_empty());
        Ok(())
    }

    /// senpi#9943: a record that changes for the first two attempts and is released during the last
    /// probe is gone, not a holder reported without its endpoint labels.
    #[tokio::test]
    async fn a_holder_whose_record_is_released_on_the_last_probe_is_not_reported() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.jsonl");
        let _hold = hold_session_file(&file, "s", "/work", false)?;
        let (record, boot_at_ms) = holder_record(&file)?;
        let original: Value = serde_json::from_str(&std::fs::read_to_string(&record)?)?;
        let changes = Arc::new(AtomicUsize::new(0));
        let changes_for_probe = Arc::clone(&changes);
        let probes = ChangingProbes {
            boot_at_ms,
            on_probe: Box::new(move || {
                let count = changes_for_probe.fetch_add(1, Ordering::SeqCst) + 1;
                if count < HOLDER_READ_ATTEMPTS {
                    let mut changed = original.clone();
                    changed["changingRead"] = Value::from(count);
                    let _ = std::fs::write(&record, changed.to_string());
                } else {
                    let _ = std::fs::remove_file(&record);
                }
            }),
        };
        let holders = live_session_holders(&file, "s", &probes).await?;
        assert_eq!(changes.load(Ordering::SeqCst), HOLDER_READ_ATTEMPTS);
        assert!(holders.is_empty());
        Ok(())
    }

    /// A record that stays put still carries its endpoint labels to the caller.
    #[tokio::test]
    async fn a_stable_holder_keeps_its_endpoint_labels() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.jsonl");
        let _hold = hold_session_file_with_endpoint(
            &file,
            "s",
            "/work",
            false,
            Some(&SessionHolderEndpoint {
                host_instance: Some("host-before".into()),
                host_socket: Some("/host.sock".into()),
                host_daemon_dir: None,
            }),
        )?;
        let (_, boot_at_ms) = holder_record(&file)?;
        let holders = live_session_holders(
            &file,
            "s",
            &Probes {
                ended: false,
                boot_at_ms,
            },
        )
        .await?;
        assert_eq!(holders.len(), 1);
        assert_eq!(holders[0].host_instance.as_deref(), Some("host-before"));
        assert_eq!(holders[0].host_socket.as_deref(), Some("/host.sock"));
        assert_eq!(holders[0].cwd.as_deref(), Some("/work"));
        Ok(())
    }

    #[tokio::test]
    async fn an_unprovable_holder_stands_unless_its_generation_ended_and_the_fence_moved()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.jsonl");
        let _hold = hold_session_file(&file, "s", "/work", false)?;
        // The probes must agree with the record on the boot instant, or the record reads as stale.
        let record = crate::schedule::runner_lease::session_holders_dir(&file, "s")?
            .join(format!("{}.json", std::process::id()));
        let written: Value = serde_json::from_str(&std::fs::read_to_string(record)?)?;
        let boot_at_ms = written
            .get("bootAtMs")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        let standing = live_session_holders(
            &file,
            "s",
            &Probes {
                ended: false,
                boot_at_ms,
            },
        )
        .await?;
        assert_eq!(standing.len(), 1);
        assert!(
            crate::session_write_fence::read_session_fence(&file.to_string_lossy())?.is_empty()
        );
        let reclaimed = live_session_holders(
            &file,
            "s",
            &Probes {
                ended: true,
                boot_at_ms,
            },
        )
        .await?;
        assert!(reclaimed.is_empty());
        assert!(
            !crate::session_write_fence::read_session_fence(&file.to_string_lossy())?.is_empty(),
            "the fence moves before the lease is released"
        );
        Ok(())
    }
}
