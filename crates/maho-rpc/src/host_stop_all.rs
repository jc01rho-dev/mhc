//! `host stop --all` (senpi `host-stop-all.ts`): every live generation of one endpoint, not only the one the pointer
//! names (senpi#8511).
//!
//! After a handoff under load a predecessor can outlive its drain beside the successor, holding gigabytes of sessions
//! no client reaches. A plain stop proves and signals the pointer's generation, so on the incident host it stopped the
//! fresh successor and left the predecessor running. This stop reads every generation record, proves each one the same
//! way a plain stop proves its owner (pid + recorded start time, this endpoint), and signals each proven one. A record
//! nobody can prove is never signalled; it is reported as `unproven` so the operator sees what is left.
use crate::host_daemon_paths::HostDaemonPaths;
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StoppedGeneration {
    pub instance_id: String,
    pub pid: u32,
    /// The generation the pointer named: the one serving the public socket when the stop began.
    pub current: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnprovenGeneration {
    pub instance_id: String,
    pub pid: u32,
}

/// senpi `StopAllResult` without its constant `action: "stopped_all"`, which the answer adds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StopAllResult {
    /// Every generation that was signalled, oldest first.
    pub stopped: Vec<StoppedGeneration>,
    /// Live generations whose identity could not be proven: left running, never signalled.
    pub unproven: Vec<UnprovenGeneration>,
}

/// The occupancy gate of an unforced `stop --all`: every target generation must be PROVEN empty, or the stop refuses.
///
/// A published claim proves a generation occupied (`sessions_live`). Nothing proves one empty except the current
/// generation answering a count of zero through the public socket: claims are best-effort (an open proceeds when its
/// publication fails, and an unreadable `reservations/` reads as no claims), and a superseded generation cannot be
/// asked at all. So a superseded generation, or a current one that does not answer, is `sessions_unknown` - never
/// empty. Only `force` stops what cannot be proven empty.
pub fn all_generations_occupancy(
    rows: &[crate::host_generations::HostGenerationRow],
    current_answered: bool,
    current_sessions: Option<usize>,
) -> Option<&'static str> {
    if rows.iter().any(|row| row.sessions > 0) || current_sessions.unwrap_or(0) > 0 {
        return Some("sessions_live");
    }
    if rows.iter().any(|row| !row.current) {
        return Some("sessions_unknown");
    }
    if !current_answered || current_sessions.is_none() {
        return (!rows.is_empty()).then_some("sessions_unknown");
    }
    None
}

/// Signals every proven live generation of this endpoint. The caller holds the ensure lock and has already refused an
/// occupied endpoint (every generation, not only the current one) unless forced. `signal` sends SIGTERM to one pid
/// and answers `false` when that process was already gone.
pub fn stop_all_generations(
    paths: &HostDaemonPaths,
    socket: &str,
    immediate: bool,
    signal: impl Fn(u32) -> std::io::Result<bool>,
) -> std::io::Result<StopAllResult> {
    let mut result = StopAllResult::default();
    for row in crate::host_generations::read_generation_rows(paths)? {
        let registered =
            crate::host_daemon_registration::read_generation_registration(paths, &row.instance_id)?;
        let Some(owner) =
            crate::host_daemon_registration::proven_owner(registered.as_ref(), socket)
        else {
            result.unproven.push(UnprovenGeneration {
                instance_id: row.instance_id,
                pid: row.pid,
            });
            continue;
        };
        crate::host_stop_intent::write_stop_intent(
            &crate::host_daemon_paths::generation_paths(paths, &owner.instance_id),
            &crate::host_stop_intent::HostStopIntent {
                sender: crate::host_stop_intent::HostStopSender {
                    pid: std::process::id(),
                    kind: "stop".into(),
                    generation: None,
                },
                chain: None,
                target_pid: owner.pid,
                reason: "operator_stop_all".into(),
                signal: "SIGTERM".into(),
                at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                immediate,
            },
            |line| crate::host_supervisor_log::write_stderr_line(&line),
        );
        // As for a single stop: only a generation that was already gone has its records released here.
        if !signal(owner.pid)? {
            crate::host_daemon_registration::release_generation(
                paths,
                &owner.instance_id,
                owner.pid,
            )?;
        }
        result.stopped.push(StoppedGeneration {
            instance_id: owner.instance_id.clone(),
            pid: owner.pid,
            current: row.current,
        });
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(current: bool, sessions: usize) -> crate::host_generations::HostGenerationRow {
        crate::host_generations::HostGenerationRow {
            instance_id: "g".into(),
            generation: 0.0,
            pid: 1,
            engine_version: None,
            rss_mb: None,
            host_rss_mb: None,
            sessions,
            current,
            alive: true,
            host: None,
        }
    }

    #[test]
    fn unforced_stop_all_refuses_unprovable_or_occupied_generations() {
        assert_eq!(all_generations_occupancy(&[], true, Some(0)), None);
        assert_eq!(
            all_generations_occupancy(&[row(true, 1)], true, Some(1)),
            Some("sessions_live")
        );
        assert_eq!(
            all_generations_occupancy(&[row(true, 0)], true, Some(0)),
            None
        );
        assert_eq!(
            all_generations_occupancy(&[row(true, 0), row(false, 0)], true, Some(0)),
            Some("sessions_unknown")
        );
        assert_eq!(
            all_generations_occupancy(&[row(true, 0)], false, None),
            Some("sessions_unknown")
        );
    }

    /// An endpoint "s" with a proven superseded generation, two generations nobody can prove (a reused pid and another
    /// endpoint's record), and a proven current one. All of them name this live test process.
    fn endpoint() -> (tempfile::TempDir, HostDaemonPaths) {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::host_daemon_paths::create_host_daemon_paths("s", temp.path());
        crate::host_daemon_paths::create_daemon_directories(&paths).unwrap();
        let own = std::process::id();
        let started = crate::host_reservations::read_process_start_time(own);
        assert!(started.is_some());
        for (generation, (id, start, socket)) in [
            ("old", started.clone(), "s"),
            ("reused", Some("not-this-process".to_owned()), "s"),
            ("foreign", started.clone(), "other"),
            ("current", started, "s"),
        ]
        .into_iter()
        .enumerate()
        {
            crate::host_daemon_registration::write_host_registration(
                &paths,
                &crate::host_daemon_registration::HostRegistration {
                    pid: own,
                    process_start_time: start,
                    socket: socket.into(),
                    instance_id: id.into(),
                    generation: generation as f64,
                    launch_profile_id: String::new(),
                    build: None,
                },
            )
            .unwrap();
        }
        (temp, paths)
    }

    fn generation(
        paths: &HostDaemonPaths,
        id: &str,
    ) -> crate::host_daemon_paths::HostGenerationPaths {
        crate::host_daemon_paths::generation_paths(paths, id)
    }

    // senpi#8511: every proven generation is signalled, oldest first, with its stop intent; an unproven one is only
    // named, and a signalled one keeps its records for its own exit to release.
    #[test]
    fn stop_all_signals_every_proven_generation_and_names_the_unproven() {
        let (_temp, paths) = endpoint();
        let own = std::process::id();
        let signalled = std::cell::RefCell::new(Vec::new());
        let result = stop_all_generations(&paths, "s", true, |pid| {
            signalled.borrow_mut().push(pid);
            Ok(true)
        })
        .unwrap();
        let stopped = |id: &str, current| StoppedGeneration {
            instance_id: id.into(),
            pid: own,
            current,
        };
        let unproven = |id: &str| UnprovenGeneration {
            instance_id: id.into(),
            pid: own,
        };
        assert_eq!(
            result,
            StopAllResult {
                stopped: vec![stopped("old", false), stopped("current", true)],
                unproven: vec![unproven("reused"), unproven("foreign")],
            }
        );
        assert_eq!(*signalled.borrow(), [own, own]);
        let now = chrono::Utc::now().timestamp_millis();
        for (id, intended) in [
            ("old", true),
            ("reused", false),
            ("foreign", false),
            ("current", true),
        ] {
            let intent =
                crate::host_stop_intent::read_stop_intent(&generation(&paths, id), now, None);
            assert_eq!(
                intent.is_some_and(|intent| intent.immediate),
                intended,
                "{id}"
            );
            assert!(generation(&paths, id).pid_file.exists(), "{id}");
        }
    }

    #[test]
    fn stop_all_releases_only_the_records_of_generations_already_gone() {
        let (_temp, paths) = endpoint();
        let result = stop_all_generations(&paths, "s", false, |_| Ok(false)).unwrap();
        assert_eq!(result.stopped.len(), 2);
        for (id, kept) in [
            ("old", false),
            ("reused", true),
            ("foreign", true),
            ("current", false),
        ] {
            assert_eq!(generation(&paths, id).dir.exists(), kept, "{id}");
        }
        assert!(!paths.pointer_file.exists());
    }
}
