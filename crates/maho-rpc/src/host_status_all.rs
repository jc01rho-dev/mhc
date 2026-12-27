//! `host status --all`: one status row per endpoint an agent directory holds state for (senpi `host-status-all.ts`).
//!
//! Enumeration is the daemon directory (`list_host_endpoints`) and every row is the single-socket report read
//! with `prune: false`, so this answer removes NOTHING. A directory that names no socket still gets a row
//! (`socket: null`) built from the directory alone. Every row carries `endpoint_kind` and the liveness verdict as
//! `alive` plus `reason` when it is not routable; a `tui` row also carries `owner`. A host row also carries
//! `stale_old_engine`: whether `host gc` would stop it as a stale older-engine leftover (`host_stale_engine`,
//! senpi #3268), judged with observing reads only and only for a routable `rpc_host` endpoint.
use crate::host_endpoints::{
    EndpointKind, HostEndpointEntry, endpoint_probe_timeout_ms, judge_endpoint_liveness,
    list_host_endpoints,
};
use crate::host_status::{HostSessionCounts, generation_status_rows, probe_host_status};
use futures::{StreamExt, stream};
use serde_json::{Value, json};
use std::path::Path;

/// Endpoints read at once, so hundreds of hung hosts never exhaust descriptors.
pub const STATUS_ALL_MAX_IN_FLIGHT: usize = 64;

pub async fn read_all_host_status(
    agent_dir: &Path,
    include_workers: bool,
    timeout_ms: Option<u64>,
) -> std::io::Result<Vec<Value>> {
    read_all_host_status_with(
        agent_dir,
        include_workers,
        timeout_ms,
        &crate::host_gc::StaleEngineRequest::default(),
    )
    .await
}
/// `read_all_host_status` with the stale-engine judge's options (senpi `StatusAllOptions.staleEngine`); the
/// default judges against this build.
pub async fn read_all_host_status_with(
    agent_dir: &Path,
    include_workers: bool,
    timeout_ms: Option<u64>,
    stale_engine: &crate::host_gc::StaleEngineRequest,
) -> std::io::Result<Vec<Value>> {
    let endpoints = list_host_endpoints(agent_dir);
    let mut rows: Vec<_> = stream::iter(endpoints)
        .enumerate()
        .map(|(index, endpoint)| async move {
            (
                index,
                endpoint_status(
                    &endpoint,
                    agent_dir,
                    include_workers,
                    timeout_ms,
                    stale_engine,
                )
                .await,
            )
        })
        .buffer_unordered(STATUS_ALL_MAX_IN_FLIGHT)
        .collect()
        .await;
    rows.sort_unstable_by_key(|(index, _)| *index);
    rows.into_iter().map(|(_, row)| row).collect()
}
async fn endpoint_status(
    endpoint: &HostEndpointEntry,
    agent_dir: &Path,
    include_workers: bool,
    timeout_ms: Option<u64>,
    stale_engine: &crate::host_gc::StaleEngineRequest,
) -> std::io::Result<Value> {
    let paths = crate::host_daemon_paths::host_daemon_directory_paths(&endpoint.dir);
    let (mut report, answered, listing) = match &endpoint.socket {
        Some(socket) => {
            let timeout = endpoint_probe_timeout_ms(endpoint.endpoint_kind, timeout_ms);
            let probe =
                probe_host_status(socket, agent_dir, include_workers, false, timeout).await?;
            (probe.report, probe.answered, probe.listing)
        }
        None => {
            let generations = crate::host_generations::read_generation_rows_with(
                &paths,
                crate::host_generations::GenerationRowOptions { include_dead: true },
            )?;
            // Without the socket no generation can be proven to serve it, so nothing is elected or offered. The rows
            // include dead generations: one the pointer still names is not the current owner (senpi#4139).
            let pointer = generations
                .iter()
                .find(|row| row.current && row.alive)
                .map_or_else(
                    || crate::host_pointer_election::HostPointerState::missing(Vec::new()),
                    |row| {
                        crate::host_pointer_election::HostPointerState::current(
                            row.instance_id.clone(),
                        )
                    },
                );
            let claims_live = crate::host_status_rows::read_claim_rows(&paths, &generations)
                .iter()
                .filter(|claim| claim.live)
                .count();
            let crashes = crate::host_crash_record::read_host_crash_records(&paths.dir)
                .iter()
                .filter(|record| crate::host_crash_record::is_host_crash(record))
                .count();
            (
                json!({"reachable":false,"refusal":null,"lifecycle":null,"socket":null,"pid":null,"processStartTime":null,"instanceId":null,"generation":null,"engineVersion":null,"capabilities":[],"launchProfile":null,"runtimeBuildId":null,"binaryPath":null,"installPresent":null,"handover":null,"sessions":HostSessionCounts::default(),"zombies":null,"rss_mb":null,"host_rss_mb":null,"host_footprint_mb":null,"open_fds":null,"memory_pressure":null,"env_keys":[],"generations":generation_status_rows(&generations),"pointer":pointer,"crashes":crashes,"shard":null,"session_rows":[],"claims_live":claims_live,"claims":[]}),
                None,
                Vec::new(),
            )
        }
    };
    // A host that answered but could not be proven is alive, never `dead`; it named no instance anyone could trust
    // (senpi#7568).
    let verdict = judge_endpoint_liveness(
        &paths,
        if report["refusal"].is_null() {
            answered.as_ref().map(|host| host.instance_id.as_deref())
        } else {
            Some(None)
        },
    );
    let tui = endpoint.endpoint_kind == EndpointKind::Tui;
    let owner = if tui {
        let pid = report["generations"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["current"] == true))
            .and_then(|row| row["pid"].as_u64());
        match listing.first() {
            Some(row) => json!({
                "pid":pid,
                "cwd":row.cwd.as_deref(),
                "session":{"id":row.id,"path":row.session_path,"name":row.name},
            }),
            None => recorded_tui_owner(&paths, pid),
        }
    } else {
        Value::Null
    };
    report["dir"] = json!(endpoint.dir);
    report["identity"] = endpoint.identity.into();
    report["endpoint_kind"] = endpoint.endpoint_kind.as_str().into();
    report["alive"] = (verdict == crate::host_endpoints::EndpointLiveness::Routable).into();
    report["reason"] = if verdict == crate::host_endpoints::EndpointLiveness::Routable {
        Value::Null
    } else {
        verdict.as_str().into()
    };
    report["owner"] = owner;
    let stale = match &endpoint.socket {
        Some(socket)
            if endpoint.endpoint_kind == EndpointKind::RpcHost
                && verdict == crate::host_endpoints::EndpointLiveness::Routable =>
        {
            matches!(
                stale_engine.judge(socket, agent_dir).await,
                crate::host_stale_engine::StaleEngineVerdict::Stale { .. }
            )
        }
        _ => false,
    };
    report["stale_old_engine"] = stale.into();
    // senpi `host-status-all.ts` (#8645): a routable `rpc_host` endpoint whose supervisor named `reclaim_reason:
    // "owner_gone" on a ready protocol report says so on its status row; the report never authorizes stopping it.
    if endpoint.endpoint_kind == EndpointKind::RpcHost
        && verdict == crate::host_endpoints::EndpointLiveness::Routable
        && answered
            .as_ref()
            .and_then(|host| host.reclaim_reason.as_deref())
            == Some(crate::host_admission::RECLAIM_REASON_OWNER_GONE)
    {
        report["reclaimable"] = true.into();
        report["reclaim_reason"] = crate::host_admission::RECLAIM_REASON_OWNER_GONE.into();
    }
    Ok(report)
}

/// A terminal that does not answer is named by the session record its registration wrote - and only when that
/// record's pid and processStartTime match the current generation, so a socket path a new terminal reuses never
/// inherits the session the previous one held (senpi#2680).
fn recorded_tui_owner(
    paths: &crate::host_daemon_paths::HostDaemonPaths,
    pid: Option<u64>,
) -> Value {
    let registered = crate::host_daemon_registration::read_host_registration(paths)
        .ok()
        .flatten();
    let record = registered
        .as_ref()
        .and_then(|_| crate::host_tui_session_record::read_tui_session_record(paths));
    match (registered, record) {
        (Some(registered), Some(record))
            if crate::host_tui_session_record::tui_session_record_matches(
                &record,
                registered.pid,
                registered.process_start_time.as_deref(),
            ) =>
        {
            let session = record.session;
            json!({
                "pid":pid,
                "cwd":session.cwd,
                "session":{"id":session.id,"path":session.path,"name":session.name},
            })
        }
        _ => json!({"pid":pid,"cwd":null,"session":null}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // senpi 4139-status-all-dead-current: `status --all` on an endpoint whose socket is not recorded reads every
    // generation row, the dead ones included; a pointer that still names a dead one does not make it the owner.
    #[tokio::test]
    async fn a_dead_pointed_at_generation_is_not_reported_as_current() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("dead.sock").to_string_lossy().into_owned();
        let paths = crate::host_daemon_paths::create_host_daemon_paths(&socket, temp.path());
        crate::host_daemon_paths::create_daemon_directories(&paths).unwrap();
        let generation = crate::host_daemon_paths::generation_paths(&paths, "gone");
        crate::host_daemon_paths::create_generation_directory(&generation).unwrap();
        std::fs::write(
            &generation.pid_file,
            json!({"pid":0,"processStartTime":null,"instance_id":"gone","generation":0,"socket":socket})
                .to_string(),
        )
        .unwrap();
        std::fs::write(
            &paths.pointer_file,
            json!({"layout":2,"instance_id":"gone","generation_dir":"generations/gone"})
                .to_string(),
        )
        .unwrap();
        std::fs::remove_file(&paths.endpoint_file).unwrap();

        let rows = read_all_host_status(temp.path(), true, None).await.unwrap();

        assert_eq!(rows.len(), 1);
        let generations = rows[0]["generations"].as_array().unwrap();
        assert_eq!(generations.len(), 1);
        assert_eq!(
            (
                generations[0]["instanceId"].clone(),
                generations[0]["alive"].clone(),
                generations[0]["current"].clone()
            ),
            (json!("gone"), json!(false), json!(true))
        );
        assert_ne!(rows[0]["pointer"]["state"], json!("current"));
    }

    #[tokio::test]
    async fn an_absent_host_row_is_dead_and_a_nameless_directory_still_gets_a_row() {
        let temp = tempfile::tempdir().unwrap();
        assert!(
            read_all_host_status(temp.path(), false, None)
                .await
                .unwrap()
                .is_empty()
        );
        let socket = temp.path().join("gone.sock").to_string_lossy().into_owned();
        let paths = crate::host_daemon_paths::create_host_daemon_paths(&socket, temp.path());
        crate::host_daemon_paths::create_daemon_directories(&paths).unwrap();
        std::fs::write(&paths.endpoint_file, json!({"socket":socket}).to_string()).unwrap();
        std::fs::create_dir_all(temp.path().join("rpc-host-daemon").join("0123456789abcdef"))
            .unwrap();
        let rows = read_all_host_status(temp.path(), false, Some(200))
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        let named = rows
            .iter()
            .find(|row| row["socket"] == json!(socket))
            .unwrap();
        assert_eq!(
            (
                named["alive"].clone(),
                named["reason"].clone(),
                named["endpoint_kind"].clone()
            ),
            (json!(false), json!("dead"), json!("rpc_host"))
        );
        let nameless = rows.iter().find(|row| row["socket"].is_null()).unwrap();
        assert_eq!(
            (nameless["identity"].clone(), nameless["reachable"].clone()),
            (json!("unknown"), json!(false))
        );
        for field in [
            "lifecycle",
            "runtimeBuildId",
            "handover",
            "crashes",
            "shard",
            "session_rows",
            "claims",
        ] {
            assert!(nameless.get(field).is_some(), "{field}");
        }
        assert_eq!(nameless["claims_live"], 0);
        assert_eq!(nameless["session_rows"], json!([]));
        assert_eq!(nameless["claims"], json!([]));
        assert!(paths.dir.exists(), "status --all must remove nothing");
    }

    #[cfg(unix)]
    const GENERATION_START: &str = "2026-01-01T00:00:00.000Z";

    /// senpi 2680-dead-tui-endpoint-owns-session.test.ts `deadTuiEndpoint`: a `tui` endpoint directory whose terminal
    /// exited without unregistering.
    #[cfg(unix)]
    fn dead_tui_endpoint(
        agent_dir: &Path,
        label: &str,
    ) -> (crate::host_daemon_paths::HostDaemonPaths, u32) {
        let socket = agent_dir
            .join("rpc/tui")
            .join(format!("{label}.sock"))
            .to_string_lossy()
            .into_owned();
        let paths = crate::host_daemon_paths::create_host_daemon_paths(&socket, agent_dir);
        let mut exited = std::process::Command::new("true").spawn().unwrap();
        let pid = exited.id();
        exited.wait().unwrap();
        crate::host_daemon_paths::create_daemon_directories_as(&paths, Some(EndpointKind::Tui))
            .unwrap();
        crate::host_daemon_registration::write_host_registration(
            &paths,
            &crate::host_daemon_registration::HostRegistration {
                pid,
                process_start_time: Some(GENERATION_START.into()),
                socket,
                instance_id: "gen-a".into(),
                generation: 0.0,
                launch_profile_id: "fixture".into(),
                build: None,
            },
        )
        .unwrap();
        (paths, pid)
    }

    #[cfg(unix)]
    fn write_session_record(
        paths: &crate::host_daemon_paths::HostDaemonPaths,
        id: &str,
        cwd: &str,
        pid: u32,
        start: &str,
    ) {
        crate::host_tui_session_record::write_tui_session_record(
            paths,
            &crate::host_tui_session_record::TuiEndpointSession {
                id: id.into(),
                path: Some(format!("/sessions/{id}.jsonl")),
                name: Some("the-name".into()),
                cwd: Some(cwd.into()),
            },
            pid,
            Some(start),
        )
        .unwrap();
    }

    /// senpi#2680 "reports the recorded session on a dead row".
    #[cfg(unix)]
    #[tokio::test]
    async fn a_dead_tui_row_reports_the_recorded_session() {
        let temp = tempfile::tempdir().unwrap();
        let (paths, pid) = dead_tui_endpoint(temp.path(), "gone");
        write_session_record(&paths, "s-dead", "/w/dead", pid, GENERATION_START);
        let rows = read_all_host_status(temp.path(), false, Some(500))
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(
            (
                row["endpoint_kind"].clone(),
                row["dir"].clone(),
                row["alive"].clone()
            ),
            (json!("tui"), json!(paths.dir), json!(false))
        );
        assert_eq!(
            row["owner"],
            json!({"pid":pid,"cwd":"/w/dead","session":{"id":"s-dead","path":"/sessions/s-dead.jsonl","name":"the-name"}})
        );
    }

    /// senpi#2680 "never uses a record whose pid belongs to another generation" and "never uses a record whose
    /// processStartTime differs from the current generation".
    #[cfg(unix)]
    #[tokio::test]
    async fn a_record_of_another_pid_or_start_names_no_session() {
        for (label, pid_offset, start) in [
            ("gone", 1, GENERATION_START),
            ("reused", 0, "2000-01-01T00:00:00.000Z"),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let (paths, pid) = dead_tui_endpoint(temp.path(), label);
            write_session_record(&paths, "s-other", "/w/other", pid + pid_offset, start);
            let rows = read_all_host_status(temp.path(), false, Some(500))
                .await
                .unwrap();
            assert_eq!(rows[0]["dir"], json!(paths.dir));
            assert_eq!(rows[0]["alive"], false);
            assert_eq!(
                rows[0]["owner"],
                json!({"pid":pid,"cwd":null,"session":null}),
                "{label}"
            );
        }
    }

    /// senpi#2680 "keeps a dead endpoint that names a session in the registration sweep; host gc still removes it".
    #[cfg(unix)]
    #[tokio::test]
    async fn the_sweep_keeps_a_dead_endpoint_naming_a_session_and_host_gc_removes_it() {
        let temp = tempfile::tempdir().unwrap();
        let (paths, pid) = dead_tui_endpoint(temp.path(), "gone");
        write_session_record(&paths, "s-dead", "/w/dead", pid, GENERATION_START);
        let sweep = crate::host_gc::gc_host_endpoints(
            temp.path(),
            &crate::host_gc::HostGcOptions {
                kinds: Some(vec![EndpointKind::Tui]),
                keep_dead_naming_sessions: true,
                ..Default::default()
            },
        )
        .await;
        assert!(sweep.removed.is_empty());
        assert_eq!(
            sweep
                .kept
                .iter()
                .map(|entry| (entry.dir.clone(), entry.reason.clone()))
                .collect::<Vec<_>>(),
            vec![(paths.dir.clone(), "session_record".to_owned())]
        );
        let removed = crate::host_gc::gc_host_endpoints(
            temp.path(),
            &crate::host_gc::HostGcOptions::default(),
        )
        .await;
        assert_eq!(
            removed
                .removed
                .iter()
                .map(|entry| entry.dir.clone())
                .collect::<Vec<_>>(),
            vec![paths.dir.clone()]
        );
        assert!(
            read_all_host_status(temp.path(), false, Some(500))
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// senpi#7568: a host that answered but could not be proven is `reachable` with its `refusal`, judged alive
    /// (`live_unresponsive`), never `dead`; a handoff of it is a typed refusal, never a thrown error.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unproven_host_reports_its_refusal_and_is_judged_alive() {
        let temp = tempfile::tempdir().unwrap();
        let socket_path = temp.path().join("rpc.sock");
        let (serve, _) = crate::host_probe::tests::challenging_host(
            tokio::net::UnixListener::bind(&socket_path).unwrap(),
            crate::host_probe::tests::CHALLENGE_LAUNCH,
        );
        let socket = socket_path.to_string_lossy().into_owned();
        let paths = crate::host_daemon_paths::create_host_daemon_paths(&socket, temp.path());
        crate::host_daemon_paths::create_daemon_directories(&paths).unwrap();
        let key_root = temp.path().join("no-keys-here");
        let rows = crate::host_probe::with_rpc_key_root(
            key_root.clone(),
            read_all_host_status(temp.path(), false, Some(2_000)),
        )
        .await
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["reachable"], true);
        assert_eq!(rows[0]["refusal"]["code"], "host_identity_unproven");
        assert_eq!(rows[0]["alive"], false);
        assert_eq!(rows[0]["reason"], "live_unresponsive");
        let handoff = crate::host_probe::with_rpc_key_root(
            key_root,
            crate::host_handoff::prepare_handoff(&socket, temp.path(), "linux"),
        )
        .await
        .unwrap();
        let Err(refusal) = handoff else {
            panic!("an unproven host is refused");
        };
        assert_eq!(refusal.reason, "host_identity_unproven");
        assert!(!refusal.upgradeable);
        serve.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn answering_tui_without_instance_is_not_routable_and_reports_owner() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("t.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let socket = socket.to_str().unwrap();
        let paths = crate::host_daemon_paths::create_host_daemon_paths(socket, temp.path());
        crate::host_daemon_paths::create_daemon_directories(&paths).unwrap();
        std::fs::write(
            &paths.endpoint_file,
            json!({"socket":socket,"endpoint_kind":"tui"}).to_string(),
        )
        .unwrap();
        std::fs::write(&paths.pointer_file, r#"{"instance_id":"recorded"}"#).unwrap();
        let generation = crate::host_daemon_paths::generation_paths(&paths, "recorded");
        std::fs::create_dir_all(&generation.dir).unwrap();
        std::fs::write(
            &generation.pid_file,
            json!({"pid":std::process::id(),"generation":1}).to_string(),
        )
        .unwrap();
        let (stop, mut stopped) = tokio::sync::oneshot::channel::<()>();
        let protocol_reads = Arc::new(AtomicUsize::new(0));
        let listing_reads = Arc::new(AtomicUsize::new(0));
        let protocol_reads_server = Arc::clone(&protocol_reads);
        let listing_reads_server = Arc::clone(&listing_reads);
        let serve = tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    _ = &mut stopped => break,
                    accepted = listener.accept() => accepted.unwrap(),
                };
                let mut socket = tokio::io::BufReader::new(accepted.0);
                let mut line = String::new();
                while socket.read_line(&mut line).await.unwrap() != 0 {
                    let request: Value = serde_json::from_str(&line).unwrap();
                    assert_eq!(request["observe"], true);
                    let data = match request["type"].as_str() {
                        Some("get_protocol_info") => {
                            protocol_reads_server.fetch_add(1, Ordering::SeqCst);
                            json!({"protocolVersion":1,"serverVersion":"test","capabilities":[]})
                        }
                        Some("list_sessions") => {
                            listing_reads_server.fetch_add(1, Ordering::SeqCst);
                            json!({"sessions":[{"sessionId":"mine","sessionPath":"/session.jsonl","name":"Title","cwd":"/project"}]})
                        }
                        command => panic!("unexpected status probe: {command:?}"),
                    };
                    socket
                        .write_all(
                            format!(
                                "{}\n",
                                json!({"id":request["id"],"success":true,"data":data})
                            )
                            .as_bytes(),
                        )
                        .await
                        .unwrap();
                    line.clear();
                }
            }
        });
        let statuses = read_all_host_status(temp.path(), false, Some(1500))
            .await
            .unwrap();
        let row = &statuses[0];
        assert_eq!(row["reachable"], true);
        assert_eq!(row["instanceId"], "recorded");
        assert_eq!(row["alive"], false);
        assert_eq!(row["reason"], "live_unresponsive");
        assert_eq!(row["session_rows"], json!([]));
        assert_eq!(
            row["owner"],
            json!({"pid":std::process::id(),"cwd":"/project","session":{"id":"mine","path":"/session.jsonl","name":"Title"}})
        );
        stop.send(()).unwrap();
        serve.await.unwrap();
        assert_eq!(protocol_reads.load(Ordering::SeqCst), 2);
        assert_eq!(listing_reads.load(Ordering::SeqCst), 1);
    }
}
