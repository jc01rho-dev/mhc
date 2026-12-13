use crate::{
    host_daemon_paths::{HostDaemonPaths, generation_paths},
    host_daemon_state::{parse_json, read_file_or_undefined},
    host_process_metrics::read_host_process_metrics,
    host_reservations::{
        ClaimIdentity, SessionPathOwner, claim_owner_identity, process_is_live,
        read_session_path_claims,
    },
};
use serde::Serialize;
use std::{collections::HashSet, fs};
/// The engine host child of a generation: the process its supervisor spawned (where extensions run), as the
/// supervisor recorded it from its own spawn handle (senpi#7925). `os_start` is the OS start clock
/// `host_child_observation::observe_process` reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostChildRow {
    pub pid: u32,
    pub os_start: String,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostGenerationRow {
    pub instance_id: String,
    pub generation: f64,
    pub pid: u32,
    pub engine_version: Option<String>,
    /// Resident memory of that generation's process tree, `None` where the platform hides it.
    #[serde(rename = "rss_mb")]
    pub rss_mb: Option<i64>,
    /// Resident memory of that generation's own supervisor and host processes, without their tools.
    #[serde(rename = "host_rss_mb")]
    pub host_rss_mb: Option<i64>,
    pub sessions: usize,
    pub current: bool,
    pub alive: bool,
    /// Present only while the recorded host child is live, not a zombie, still the child of this row's supervisor
    /// `pid`, and its OS start re-read now equals the recorded one. Absent otherwise, and from engines that predate it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<HostChildRow>,
}
/// The host child the generation's supervisor recorded, only while one fresh observation proves the record still names
/// it: its parent is the supervisor `supervisor_pid`, it has not exited, and its OS start equals the recorded
/// `osStart`. A reused pid, a reparented or exited child, or a record without `osStart` yields nothing.
fn live_host_child(
    generation: &crate::host_daemon_paths::HostGenerationPaths,
    supervisor_pid: u32,
) -> Option<HostChildRow> {
    let raw = read_file_or_undefined(&generation.child_pid_file)
        .ok()
        .flatten();
    let record = parse_json(raw.as_deref())?;
    let pid = record
        .get("pid")
        .and_then(serde_json::Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid > 0)?;
    let os_start = record.get("osStart")?.as_str()?;
    match crate::host_child_observation::observe_process(pid) {
        crate::host_child_observation::ProcessObservation::Present {
            ppid,
            os_start: observed,
        } if ppid == supervisor_pid && observed == os_start => Some(HostChildRow {
            pid,
            os_start: observed,
        }),
        _ => None,
    }
}
#[derive(Debug, Default, PartialEq)]
pub struct PrunedDaemonState {
    pub generations: Vec<String>,
    pub claims: Vec<String>,
    pub pointer: bool,
}
fn current_id(paths: &HostDaemonPaths) -> Option<String> {
    let raw = read_file_or_undefined(&paths.pointer_file).ok().flatten();
    parse_json(raw.as_deref())?
        .get("instance_id")?
        .as_str()
        .map(str::to_owned)
}
fn ids(paths: &HostDaemonPaths) -> Vec<String> {
    fs::read_dir(&paths.generations_dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect()
}
/// Senpi `PruneOptions`: `before_pointer_removal` is the deterministic race seam that runs after the pointer
/// was read and before it is removed.
#[derive(Default)]
pub struct PruneOptions<'a> {
    pub before_pointer_removal: Option<&'a dyn Fn()>,
}
pub fn prune_dead_generations(paths: &HostDaemonPaths) -> std::io::Result<PrunedDaemonState> {
    prune_dead_generations_with(paths, &PruneOptions::default())
}
pub fn prune_dead_generations_with(
    paths: &HostDaemonPaths,
    options: &PruneOptions<'_>,
) -> std::io::Result<PrunedDaemonState> {
    recover_staged_pointers(paths);
    let pointer_text = read_file_or_undefined(&paths.pointer_file).ok().flatten();
    let pointed = parse_json(pointer_text.as_deref())
        .and_then(|pointer| pointer.get("instance_id")?.as_str().map(str::to_owned));
    let mut pruned = PrunedDaemonState::default();
    for id in ids(paths) {
        let generation = generation_paths(paths, &id);
        let raw = read_file_or_undefined(&generation.pid_file)?;
        let Some(record) = parse_json(raw.as_deref()) else {
            continue;
        };
        let Some(pid) = record
            .get("pid")
            .and_then(serde_json::Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok())
        else {
            continue;
        };
        if process_is_live(pid) {
            continue;
        }
        // A supervisor that died while its host child still runs is not an ended generation (#3054).
        if crate::host_stalled_evidence::host_child_alive(&generation, |line| {
            crate::host_supervisor_log::supervisor_log(&line)
        }) == Some(true)
        {
            continue;
        }
        pruned.generations.push(id);
    }
    // Claims end before the directories go: a prune cut short in between must not leave a claim whose generation
    // (and heartbeat) no longer exists to explain it.
    let ended: HashSet<String> = pruned.generations.iter().cloned().collect();
    pruned.claims = end_claims_of_ended_generations(paths, &ended);
    for id in &pruned.generations {
        let _ = fs::remove_dir_all(generation_paths(paths, id).dir);
    }
    // The pointer outliving its generation is what makes a client probe a socket nobody serves.
    let names_dead = pointed.is_some_and(|id| pruned.generations.contains(&id));
    pruned.pointer = match pointer_text {
        Some(read) if names_dead => {
            if let Some(hook) = options.before_pointer_removal {
                hook();
            }
            remove_pointer_if_unchanged(paths, &read)
        }
        _ => false,
    };
    Ok(pruned)
}
/// Settles the staging files a prune or an election left when its process died between its rename and its link-back
/// (senpi#4139). A prune parks the pointer it read before deciding, so a parked pointer goes back when none stands:
/// this prune then judges it like any other. A prune removes the dead generation's directory before it parks, so a
/// parked pointer whose generation record is gone named that removed generation and is dropped, not restored: no
/// later prune could see that generation to remove the pointer again. A registration writes its generation record
/// before its pointer, so a pointer it renamed in always names a record that exists. A live writer's file is its
/// own, still in flight, and stays.
fn recover_staged_pointers(paths: &HostDaemonPaths) {
    let (Some(dir), Some(pointer)) = (paths.pointer_file.parent(), paths.pointer_file.file_name())
    else {
        return;
    };
    let prefix = format!("{}.", pointer.to_string_lossy());
    for entry in fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some((step, writer)) = staged_pointer(&name, &prefix) else {
            continue;
        };
        if process_is_live(writer) {
            continue;
        }
        let file = dir.join(&name);
        if step == "prune" && names_recorded_generation(paths, &file) {
            // A pointer that already stands wins: the link refuses to replace it.
            let _ = fs::hard_link(&file, &paths.pointer_file);
        }
        let _ = fs::remove_file(&file);
    }
}

/// `<pointer>.prune-<pid>-<id>.tmp` or `<pointer>.elect-<pid>-<id>.tmp`: the step that staged it, and its writer.
fn staged_pointer<'a>(name: &'a str, prefix: &str) -> Option<(&'a str, u32)> {
    let staged = name.strip_prefix(prefix)?.strip_suffix(".tmp")?;
    let (step, rest) = staged.split_once('-')?;
    let (writer, id) = rest.split_once('-')?;
    if !matches!(step, "prune" | "elect")
        || id.is_empty()
        || writer.is_empty()
        || !writer.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Some((step, writer.parse().ok()?))
}

fn names_recorded_generation(paths: &HostDaemonPaths, pointer_file: &std::path::Path) -> bool {
    let raw = read_file_or_undefined(pointer_file).ok().flatten();
    let Some(instance_id) = parse_json(raw.as_deref())
        .and_then(|pointer| pointer.get("instance_id")?.as_str().map(str::to_owned))
    else {
        return false;
    };
    read_file_or_undefined(&generation_paths(paths, &instance_id).pid_file)
        .ok()
        .flatten()
        .is_some()
}
/// Removes the pointer only while it is still the one this prune read (senpi#1911). Prune runs outside the
/// ensure lock (`host status`), so a registration may have renamed a new pointer in since: the file is moved
/// aside atomically, compared, and a replacement is linked back unless an even newer one landed.
fn remove_pointer_if_unchanged(paths: &HostDaemonPaths, read: &str) -> bool {
    let parked = std::path::PathBuf::from(format!(
        "{}.prune-{}-{}.tmp",
        paths.pointer_file.display(),
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    if fs::rename(&paths.pointer_file, &parked).is_err() {
        return false;
    }
    let unchanged = read_file_or_undefined(&parked).ok().flatten().as_deref() == Some(read);
    if !unchanged {
        let _ = fs::hard_link(&parked, &paths.pointer_file);
    }
    let _ = fs::remove_file(&parked);
    unchanged
}
/// Removes every claim whose owner is gone, and every claim of a generation in `ended` (being removed by the caller)
/// whose owner identity cannot be proven. Returns the session paths released. Every path that removes a generation
/// directory calls this first, so no generation leaves claims behind that its directory no longer explains.
pub fn end_claims_of_ended_generations(
    paths: &HostDaemonPaths,
    ended: &HashSet<String>,
) -> Vec<String> {
    let mut claims = Vec::new();
    for claim in read_session_path_claims(&paths.reservations_dir) {
        if !claim_ended(&claim.owner, ended) {
            continue;
        }
        let _ = fs::remove_file(claim.file);
        claims.push(claim.owner.session_path);
    }
    claims
}
/// A claim ends with its owner's pid, or with the generation just removed when the owner's identity cannot be
/// proven (desktop#3157). Such an owner might only be frozen, so its session file is fenced first; a fence that
/// cannot be written keeps the claim.
fn claim_ended(owner: &SessionPathOwner, ended: &HashSet<String>) -> bool {
    match claim_owner_identity(owner) {
        ClaimIdentity::Gone => true,
        ClaimIdentity::Proven => false,
        ClaimIdentity::Unproven => {
            ended.contains(&owner.instance_id) && advance_session_fence(&owner.session_path).is_ok()
        }
    }
}
/// Gives the session file a new write-fence token (`<session file>.fence`), so a writer that opened it before this
/// call and re-reads the token refuses its next write (senpi `advanceSessionFence`).
fn advance_session_fence(session_file: &str) -> std::io::Result<()> {
    let file = format!("{session_file}.fence");
    let temporary = format!(
        "{file}.{}.{}.tmp",
        std::process::id(),
        &uuid::Uuid::new_v4().to_string()[..8]
    );
    let result = (|| {
        #[cfg(unix)]
        use std::os::unix::fs::OpenOptionsExt;
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        options.mode(0o600);
        std::io::Write::write_all(
            &mut options.open(&temporary)?,
            format!("{}\n", uuid::Uuid::new_v4()).as_bytes(),
        )?;
        fs::rename(&temporary, &file)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}
/// senpi `readGenerationRows` options: `include_dead` is for the reader that must not prune (`host status --all`),
/// which reports a dead record as an `alive: false` row instead of dropping it.
#[derive(Debug, Default, Clone, Copy)]
pub struct GenerationRowOptions {
    pub include_dead: bool,
}
fn platform() -> &'static str {
    if cfg!(windows) {
        "win32"
    } else {
        std::env::consts::OS
    }
}
/// Every generation of this daemon that is still running (the supervisor's pid, or its host child), oldest first.
pub fn read_generation_rows(paths: &HostDaemonPaths) -> std::io::Result<Vec<HostGenerationRow>> {
    read_generation_rows_with(paths, GenerationRowOptions::default())
}
pub fn read_generation_rows_with(
    paths: &HostDaemonPaths,
    options: GenerationRowOptions,
) -> std::io::Result<Vec<HostGenerationRow>> {
    let current = current_id(paths);
    let claims = read_session_path_claims(&paths.reservations_dir);
    let mut rows = Vec::new();
    for instance_id in ids(paths) {
        let raw = read_file_or_undefined(&generation_paths(paths, &instance_id).pid_file)?;
        let Some(record) = parse_json(raw.as_deref()) else {
            continue;
        };
        let Some(pid) = record
            .get("pid")
            .and_then(serde_json::Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok())
        else {
            continue;
        };
        let alive = process_is_live(pid)
            || crate::host_stalled_evidence::host_child_alive(
                &generation_paths(paths, &instance_id),
                |line| crate::host_supervisor_log::supervisor_log(&line),
            ) == Some(true);
        if !alive && !options.include_dead {
            continue;
        }
        let host = if alive {
            live_host_child(&generation_paths(paths, &instance_id), pid)
        } else {
            None
        };
        let metrics = if alive {
            read_host_process_metrics(pid, platform())
        } else {
            crate::host_process_metrics::HostProcessMetrics::default()
        };
        rows.push(HostGenerationRow {
            generation: record
                .get("generation")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.),
            pid,
            engine_version: record
                .get("engineVersion")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            rss_mb: metrics.rss_mb,
            host_rss_mb: metrics.host_rss_mb,
            sessions: claims
                .iter()
                .filter(|claim| claim.owner.instance_id == instance_id)
                .count(),
            current: current.as_ref() == Some(&instance_id),
            instance_id,
            alive,
            host,
        });
    }
    rows.sort_by(|a, b| a.generation.total_cmp(&b.generation));
    Ok(rows)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn claims_of_an_ended_generation_end_when_unproven_and_proven_claims_stay() {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::host_daemon_paths::create_host_daemon_paths("socket", temp.path());
        crate::host_daemon_paths::create_daemon_directories(&paths).unwrap();
        let write = |name: &str, instance: &str, pid: u32, start: Option<String>| {
            let session = temp.path().join(name).to_string_lossy().into_owned();
            fs::write(crate::host_reservations::reservation_file(&paths.reservations_dir,&session),serde_json::json!({"instanceId":instance,"pid":pid,"processStartTime":start,"sessionPath":session}).to_string()).unwrap();
            session
        };
        let own = std::process::id();
        let proven = write(
            "proven.jsonl",
            "gen",
            own,
            crate::host_reservations::read_process_start_time(own),
        );
        let unproven = write("unproven.jsonl", "gen", own, None);
        let other = write("other.jsonl", "other", own, None);
        let gone = write("gone.jsonl", "gen", u32::MAX, None);
        let ended = std::collections::HashSet::from(["gen".to_owned()]);
        let mut released = end_claims_of_ended_generations(&paths, &ended);
        released.sort();
        let mut expected = vec![unproven.clone(), gone];
        expected.sort();
        assert_eq!(released, expected);
        assert!(
            !fs::read_to_string(format!("{unproven}.fence"))
                .unwrap()
                .trim()
                .is_empty()
        );
        let left = read_session_path_claims(&paths.reservations_dir)
            .into_iter()
            .map(|claim| claim.owner.session_path)
            .collect::<HashSet<_>>();
        assert_eq!(left, HashSet::from([proven, other]));
    }
    #[test]
    fn prune_preserves_live_and_malformed_records() {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::host_daemon_paths::create_host_daemon_paths("socket", temp.path());
        crate::host_daemon_paths::create_daemon_directories(&paths).unwrap();
        for id in ["dead", "live", "partial"] {
            crate::host_daemon_paths::create_generation_directory(&generation_paths(&paths, id))
                .unwrap();
        }
        fs::write(generation_paths(&paths, "dead").pid_file, r#"{"pid":0}"#).unwrap();
        fs::write(
            generation_paths(&paths, "live").pid_file,
            serde_json::json!({"pid":std::process::id(),"generation":2}).to_string(),
        )
        .unwrap();
        fs::write(generation_paths(&paths, "partial").pid_file, "{").unwrap();
        fs::write(&paths.pointer_file, r#"{"instance_id":"dead"}"#).unwrap();
        let pruned = prune_dead_generations(&paths).unwrap();
        assert_eq!(pruned.generations, vec!["dead"]);
        assert!(pruned.pointer);
        assert!(generation_paths(&paths, "partial").dir.exists());
        let rows = read_generation_rows(&paths).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].instance_id, "live");
        assert!(!rows[0].current);
    }
    /// The child record of a generation whose supervisor died, naming this live process.
    fn live_child(paths: &HostDaemonPaths, id: &str) {
        let generation = generation_paths(paths, id);
        crate::host_daemon_paths::create_generation_directory(&generation).unwrap();
        fs::write(&generation.pid_file, r#"{"pid":0,"generation":1}"#).unwrap();
        let own = std::process::id();
        fs::write(
            &generation.child_pid_file,
            serde_json::json!({"pid":own,"processStartTime":crate::host_reservations::read_process_start_time(own)}).to_string(),
        )
        .unwrap();
    }
    // senpi#3054: a generation whose supervisor died but whose host child still runs is not pruned, and is alive.
    #[test]
    fn prune_keeps_a_generation_whose_host_child_is_alive_and_rows_report_it_alive() {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::host_daemon_paths::create_host_daemon_paths("socket", temp.path());
        crate::host_daemon_paths::create_daemon_directories(&paths).unwrap();
        live_child(&paths, "child");
        fs::write(&paths.pointer_file, r#"{"instance_id":"child"}"#).unwrap();
        let pruned = prune_dead_generations(&paths).unwrap();
        assert!(pruned.generations.is_empty());
        assert!(!pruned.pointer);
        assert!(generation_paths(&paths, "child").pid_file.exists());
        let rows = read_generation_rows(&paths).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].alive && rows[0].current);
        // A dead child releases it.
        fs::write(
            generation_paths(&paths, "child").child_pid_file,
            serde_json::json!({"pid":u32::MAX}).to_string(),
        )
        .unwrap();
        assert_eq!(
            prune_dead_generations(&paths).unwrap().generations,
            vec!["child"]
        );
    }
    // senpi#7925: a generation row names its host child `{ pid, osStart }` only while a fresh observation proves the
    // record: the child of that row's supervisor, live, with the recorded OS start. Anything else leaves it out.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_row_names_its_host_child_only_while_the_record_is_proven() {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::host_daemon_paths::create_host_daemon_paths("socket", temp.path());
        crate::host_daemon_paths::create_daemon_directories(&paths).unwrap();
        let generation = generation_paths(&paths, "gen");
        crate::host_daemon_paths::create_generation_directory(&generation).unwrap();
        // This test process plays the supervisor; its own child is the host child.
        let own = std::process::id();
        fs::write(
            &generation.pid_file,
            serde_json::json!({"pid":own,"generation":1}).to_string(),
        )
        .unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        let os_start = crate::host_child_observation::child_os_start(pid, own).unwrap();
        let record = |value: serde_json::Value| {
            fs::write(&generation.child_pid_file, value.to_string()).unwrap();
            read_generation_rows(&paths).unwrap().remove(0)
        };

        let row = record(serde_json::json!({"pid":pid,"processStartTime":null,"osStart":os_start}));
        assert_eq!(
            row.host,
            Some(HostChildRow {
                pid,
                os_start: os_start.clone()
            })
        );
        assert_eq!(
            serde_json::to_value(&row).unwrap()["host"],
            serde_json::json!({"pid":pid,"osStart":os_start})
        );
        // A record whose start no longer matches (a reused pid), one without osStart (an older engine), and one that
        // names a process this supervisor did not spawn are all left out.
        let reused = record(serde_json::json!({"pid":pid,"osStart":"1"}));
        assert_eq!(reused.host, None);
        assert!(serde_json::to_value(&reused).unwrap().get("host").is_none());
        assert_eq!(record(serde_json::json!({"pid":pid})).host, None);
        let foreign = crate::host_child_observation::observe_process(1);
        if let crate::host_child_observation::ProcessObservation::Present { os_start, .. } = foreign
        {
            assert_eq!(
                record(serde_json::json!({"pid":1,"osStart":os_start})).host,
                None
            );
        }
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(
            record(serde_json::json!({"pid":pid,"osStart":os_start})).host,
            None
        );
    }
    // senpi `readGenerationRows(paths, { includeDead })`: a dead record is an `alive: false` row with no memory.
    #[test]
    fn rows_include_dead_records_only_when_asked() {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::host_daemon_paths::create_host_daemon_paths("socket", temp.path());
        crate::host_daemon_paths::create_daemon_directories(&paths).unwrap();
        for (id, pid, generation) in [("gone", 0, 0), ("live", std::process::id(), 1)] {
            crate::host_daemon_paths::create_generation_directory(&generation_paths(&paths, id))
                .unwrap();
            fs::write(
                generation_paths(&paths, id).pid_file,
                serde_json::json!({"pid":pid,"generation":generation}).to_string(),
            )
            .unwrap();
        }
        let default = read_generation_rows(&paths).unwrap();
        assert_eq!(
            default
                .iter()
                .map(|row| row.instance_id.as_str())
                .collect::<Vec<_>>(),
            vec!["live"]
        );
        let all =
            read_generation_rows_with(&paths, GenerationRowOptions { include_dead: true }).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].instance_id, "gone");
        assert!(!all[0].alive);
        assert_eq!((all[0].rss_mb, all[0].host_rss_mb), (None, None));
        assert!(all[1].alive);
        let json = serde_json::to_value(&all[0]).unwrap();
        assert!(
            json.get("host_rss_mb")
                .is_some_and(serde_json::Value::is_null)
        );
    }
    #[test]
    fn prune_keeps_a_pointer_a_registration_replaced_after_it_was_read() {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::host_daemon_paths::create_host_daemon_paths("socket", temp.path());
        crate::host_daemon_paths::create_daemon_directories(&paths).unwrap();
        crate::host_daemon_paths::create_generation_directory(&generation_paths(&paths, "dead"))
            .unwrap();
        fs::write(generation_paths(&paths, "dead").pid_file, r#"{"pid":0}"#).unwrap();
        fs::write(&paths.pointer_file, r#"{"instance_id":"dead"}"#).unwrap();
        let replacement = r#"{"instance_id":"fresh"}"#;
        let replace = || fs::write(&paths.pointer_file, replacement).unwrap();
        let pruned = prune_dead_generations_with(
            &paths,
            &PruneOptions {
                before_pointer_removal: Some(&replace),
            },
        )
        .unwrap();
        assert_eq!(pruned.generations, vec!["dead"]);
        assert!(!pruned.pointer);
        assert_eq!(
            fs::read_to_string(&paths.pointer_file).unwrap(),
            replacement
        );
        let leftovers = fs::read_dir(&paths.dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".prune-"))
            .count();
        assert_eq!(leftovers, 0);
    }

    /// A writer whose pid no process can have: a prune or election that died mid-step.
    const DEAD_WRITER: u32 = u32::MAX;

    fn staging_file(
        paths: &HostDaemonPaths,
        step: &str,
        writer: u32,
        id: &str,
    ) -> std::path::PathBuf {
        std::path::PathBuf::from(format!(
            "{}.{step}-{writer}-{id}.tmp",
            paths.pointer_file.display()
        ))
    }

    fn write_pointer(file: &std::path::Path, instance_id: &str) {
        fs::write(
            file,
            serde_json::json!({"layout":2,"instance_id":instance_id}).to_string(),
        )
        .unwrap();
    }

    fn live_generation(paths: &HostDaemonPaths, id: &str) {
        crate::host_daemon_paths::create_generation_directory(&generation_paths(paths, id))
            .unwrap();
        fs::write(
            generation_paths(paths, id).pid_file,
            serde_json::json!({"pid":std::process::id(),"generation":1}).to_string(),
        )
        .unwrap();
    }

    fn staging_leftovers(paths: &HostDaemonPaths) -> Vec<String> {
        let prefix = format!(
            "{}.",
            paths.pointer_file.file_name().unwrap().to_string_lossy()
        );
        let mut names: Vec<String> = fs::read_dir(&paths.dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(&prefix) && name.ends_with(".tmp"))
            .collect();
        names.sort();
        names
    }

    // senpi 1911-prune-pointer-election (#4139): a prune or election that died between its staging rename and its
    // link-back leaves a tmp pointer; the next prune gives a parked pointer back when none stands.
    #[test]
    fn restores_the_pointer_a_prune_parked_before_it_died_and_removes_the_leftovers() {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::host_daemon_paths::create_host_daemon_paths("socket", temp.path());
        crate::host_daemon_paths::create_daemon_directories(&paths).unwrap();
        live_generation(&paths, "live");
        write_pointer(&staging_file(&paths, "prune", DEAD_WRITER, "0000"), "live");
        write_pointer(&staging_file(&paths, "elect", DEAD_WRITER, "0001"), "live");

        prune_dead_generations(&paths).unwrap();

        assert_eq!(current_id(&paths).as_deref(), Some("live"));
        assert_eq!(staging_leftovers(&paths), Vec::<String>::new());
    }

    #[test]
    fn keeps_a_standing_pointer_and_a_live_writers_staged_file() {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::host_daemon_paths::create_host_daemon_paths("socket", temp.path());
        crate::host_daemon_paths::create_daemon_directories(&paths).unwrap();
        live_generation(&paths, "live");
        write_pointer(&paths.pointer_file, "live");
        write_pointer(&staging_file(&paths, "prune", DEAD_WRITER, "0000"), "gone");
        let own = staging_file(&paths, "elect", std::process::id(), "0002");
        write_pointer(&own, "live");

        prune_dead_generations(&paths).unwrap();

        assert_eq!(current_id(&paths).as_deref(), Some("live"));
        assert_eq!(
            staging_leftovers(&paths),
            vec![own.file_name().unwrap().to_string_lossy().into_owned()]
        );
    }

    // senpi#4139: the dead prune had already removed the generation its parked pointer names, so restoring it would
    // leave a pointer no later prune could ever see a generation to remove.
    #[test]
    fn drops_a_parked_pointer_whose_generation_the_dead_prune_had_already_removed() {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::host_daemon_paths::create_host_daemon_paths("socket", temp.path());
        crate::host_daemon_paths::create_daemon_directories(&paths).unwrap();
        write_pointer(&staging_file(&paths, "prune", DEAD_WRITER, "0000"), "gone");

        for pass in 0..2 {
            prune_dead_generations(&paths).unwrap();
            assert!(!paths.pointer_file.exists(), "pass {pass}");
            assert_eq!(
                crate::host_pointer_election::elect_pointer(&paths, "socket", false),
                crate::host_pointer_election::HostPointerState::missing(Vec::new()),
                "pass {pass}"
            );
        }
        assert_eq!(staging_leftovers(&paths), Vec::<String>::new());
    }
}
