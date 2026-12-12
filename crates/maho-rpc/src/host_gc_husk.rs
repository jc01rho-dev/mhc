//! Collecting an endpoint directory nothing names - a husk (senpi `rpc/host-gc-husk.ts`, senpi#7564).
//! `list_host_endpoints` reports one with `socket: None`: the ensure lock is keyed by a longer hash of the socket than
//! the directory name, so no gc can take it and `gc_endpoint`'s locked evidence never applies. Unknown identity alone
//! never condemns a directory; a husk is collected only when ALL of these hold, read cheapest first:
//!
//! 1. nothing in it names a socket (`endpoint.json` / `settings.json` anywhere: then it is no husk, whatever it holds);
//! 2. its whole tree - every entry and the directory itself - is older than [`HUSK_HORIZON_MS`];
//! 3. every process record in it (each `*.pid`, `owner.json`, and every claim under `reservations/`) names a process
//!    that is not running; a record that cannot be read counts as live.
//!
//! Without a lock the removal is made atomic instead: the directory is renamed to `.reap-<name>-<pid>` (not 16-hex, so
//! no reader lists it), the evidence is read again inside the moved tree, and only then is it deleted. A tree that no
//! longer qualifies - an ensure registered the endpoint between the first read and the rename - is renamed back.
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// 14 days: the crash-report window, so a husk's `crashes.jsonl` is past the point where any record in it is sent.
pub const HUSK_HORIZON_MS: u64 = 14 * 24 * 60 * 60 * 1000;
const REAP_PREFIX: &str = ".reap-";

/// One process record a husk holds: the pid and, when recorded, its start time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HuskPidRecord {
    pub pid: u32,
    pub process_start_time: Option<String>,
}

/// The clock and the process liveness a husk is judged by; tests pass their own.
pub struct HuskProbe<'a> {
    pub now: &'a dyn Fn() -> SystemTime,
    pub pid_live: &'a dyn Fn(&HuskPidRecord) -> bool,
}

/// Live and still the recorded process; a live pid whose identity cannot be read counts as live.
pub fn process_record_live(record: &HuskPidRecord) -> bool {
    use crate::host_ensure_stop::PidFileOwnership;
    crate::host_ensure_stop::resolve_pid_file_ownership(
        &crate::host_ensure_stop::DaemonPidFile {
            pid: record.pid,
            process_start_time: record.process_start_time.clone(),
        },
        crate::host_reservations::read_process_start_time,
    ) != PidFileOwnership::Gone
}

/// Removes the husk at `dir` with the real clock and process liveness; see [`reap_husk_with`].
pub fn reap_husk(dir: &Path) -> std::io::Result<bool> {
    reap_husk_with(
        dir,
        &HuskProbe {
            now: &SystemTime::now,
            pid_live: &process_record_live,
        },
        |_| Ok(()),
    )
}

/// `true` when the husk at `dir` was removed, `false` when it is kept; `Err` only on a filesystem failure.
/// `after_move` runs between the rename and the second read of the evidence.
pub fn reap_husk_with(
    dir: &Path,
    probe: &HuskProbe<'_>,
    after_move: impl FnOnce(&Path) -> std::io::Result<()>,
) -> std::io::Result<bool> {
    if !collectable(dir, probe)? {
        return Ok(false);
    }
    let Some(name) = dir.file_name() else {
        return Ok(false);
    };
    let moved = dir.with_file_name(format!(
        "{REAP_PREFIX}{}-{}",
        name.to_string_lossy(),
        std::process::id()
    ));
    std::fs::rename(dir, &moved)?;
    match after_move(&moved).and_then(|()| collectable(&moved, probe)) {
        Ok(true) => {
            std::fs::remove_dir_all(&moved)?;
            Ok(true)
        }
        Ok(false) => {
            std::fs::rename(&moved, dir)?;
            Ok(false)
        }
        // A failure between the rename and the delete must not leave the endpoint files hidden in the reap tree: put
        // the directory back on a best-effort basis (an ensure may have created the name meanwhile) and say so when it
        // cannot be.
        Err(error) => {
            if let Err(restore) = std::fs::rename(&moved, dir) {
                eprintln!(
                    "senpi rpc host gc: could not restore {} to {}: {restore}",
                    moved.display(),
                    dir.display()
                );
            }
            Err(error)
        }
    }
}

/// [`reap_husk`] off the runtime's worker threads: it walks and deletes a whole tree.
pub async fn reap_husk_blocking(dir: PathBuf) -> std::io::Result<bool> {
    tokio::task::spawn_blocking(move || reap_husk(&dir))
        .await
        .map_err(std::io::Error::other)?
}

/// A `.reap-<name>-<pid>` tree its reaper left by dying between the rename and the delete: deleted when it still
/// qualifies, otherwise renamed back to `<name>` when that is free. A live reaper's is never touched.
pub fn sweep_reap_leftovers(flat_dir: &Path, probe: &HuskProbe<'_>) {
    let Ok(entries) = std::fs::read_dir(flat_dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some((original, pid)) = reap_leftover_name(&name) else {
            continue;
        };
        if (probe.pid_live)(&HuskPidRecord {
            pid,
            process_start_time: None,
        }) {
            continue;
        }
        let leftover = flat_dir.join(&name);
        // A leftover that cannot be judged or removed now is judged again by the next sweep.
        if collectable(&leftover, probe).unwrap_or(false) {
            drop(std::fs::remove_dir_all(&leftover));
        } else if !flat_dir.join(original).exists() {
            drop(std::fs::rename(&leftover, flat_dir.join(original)));
        }
    }
}

/// `.reap-<16 hex>-<pid>`: the endpoint name and the reaper's pid.
fn reap_leftover_name(name: &str) -> Option<(&str, u32)> {
    let rest = name.strip_prefix(REAP_PREFIX)?;
    let (original, pid) = rest.split_once('-')?;
    let hex = original.len() == 16
        && original
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    let pid = pid
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| pid.parse::<u32>().ok())
        .flatten()?;
    hex.then_some((original, pid))
}

fn collectable(dir: &Path, probe: &HuskProbe<'_>) -> std::io::Result<bool> {
    let evidence = read_evidence(dir)?;
    let horizon = Duration::from_millis(HUSK_HORIZON_MS);
    let old = (probe.now)()
        .duration_since(evidence.newest_mtime)
        .is_ok_and(|age| age > horizon);
    if evidence.named || !old {
        return Ok(false);
    }
    Ok(evidence.records.iter().all(|record| {
        record
            .as_ref()
            .is_some_and(|record| !(probe.pid_live)(record))
    }))
}

struct HuskEvidence {
    named: bool,
    newest_mtime: SystemTime,
    /// `None` is a record that names no pid: it counts as live.
    records: Vec<Option<HuskPidRecord>>,
}

fn read_evidence(dir: &Path) -> std::io::Result<HuskEvidence> {
    let mut evidence = HuskEvidence {
        named: false,
        newest_mtime: std::fs::symlink_metadata(dir)?.modified()?,
        records: Vec::new(),
    };
    visit(dir, dir, false, &mut evidence)?;
    Ok(evidence)
}

fn visit(
    root: &Path,
    path: &Path,
    claims: bool,
    evidence: &mut HuskEvidence,
) -> std::io::Result<()> {
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let child: PathBuf = entry.path();
        let metadata = std::fs::symlink_metadata(&child)?;
        evidence.newest_mtime = evidence.newest_mtime.max(metadata.modified()?);
        let name = entry.file_name().to_string_lossy().into_owned();
        if metadata.is_dir() {
            visit(
                root,
                &child,
                path == root && name == "reservations",
                evidence,
            )?;
            continue;
        }
        if name == "endpoint.json" || name == "settings.json" {
            evidence.named = true;
        }
        if name.ends_with(".pid") || name == "owner.json" || (claims && name.ends_with(".json")) {
            evidence
                .records
                .push(process_record_of(&std::fs::read_to_string(&child)?));
        }
    }
    Ok(())
}

/// A record names a pid (its start time read when present); one naming no pid is unreadable.
fn process_record_of(text: &str) -> Option<HuskPidRecord> {
    let record: Value = serde_json::from_str(text).ok()?;
    let pid = record
        .get("pid")?
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid > 0)?;
    Some(HuskPidRecord {
        pid,
        process_start_time: record
            .get("processStartTime")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const NAME: &str = "0123456789abcdef";
    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    /// A husk whose every entry was last written at `written`; the clock reads `written + age`.
    fn husk(flat: &Path, files: &[(&str, &str)]) -> PathBuf {
        let dir = flat.join(NAME);
        for (relative, content) in files {
            let path = dir.join(relative);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(path, content).expect("write");
        }
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    fn probe_at<'a>(
        now: &'a dyn Fn() -> SystemTime,
        live: &'a dyn Fn(&HuskPidRecord) -> bool,
    ) -> HuskProbe<'a> {
        HuskProbe {
            now,
            pid_live: live,
        }
    }

    fn later(days: u64) -> impl Fn() -> SystemTime {
        let start = SystemTime::now();
        move || start + DAY * days as u32
    }

    // senpi#7564: a directory nothing names, unchanged past the horizon and recording no running process, is removed.
    #[test]
    fn an_old_husk_with_dead_records_is_removed() {
        let flat = tempfile::tempdir().expect("tempdir");
        let dir = husk(
            flat.path(),
            &[
                ("generations/g/pid", "{}"),
                ("generations/g/host-child.pid", r#"{"pid":4242}"#),
                (
                    "reservations/a.json",
                    r#"{"pid":4243,"processStartTime":"1"}"#,
                ),
                ("crashes.jsonl", "{}\n"),
            ],
        );
        let now = later(15);
        let dead = |_: &HuskPidRecord| false;
        assert!(reap_husk_with(&dir, &probe_at(&now, &dead), |_| Ok(())).expect("reap"));
        assert!(!dir.exists());
        assert_eq!(std::fs::read_dir(flat.path()).expect("list").count(), 0);
    }

    // senpi#7564: each of the three conditions alone keeps the husk.
    #[test]
    fn a_young_named_or_live_husk_is_kept() {
        let flat = tempfile::tempdir().expect("tempdir");
        let dead = |_: &HuskPidRecord| false;
        let live = |_: &HuskPidRecord| true;
        let dir = husk(
            flat.path(),
            &[("generations/g/host-child.pid", r#"{"pid":4242}"#)],
        );
        let young = later(13);
        assert!(!reap_husk_with(&dir, &probe_at(&young, &dead), |_| Ok(())).expect("young"));
        let old = later(15);
        assert!(!reap_husk_with(&dir, &probe_at(&old, &live), |_| Ok(())).expect("live"));
        std::fs::write(dir.join("generations/g/owner.json"), "not json").expect("write");
        assert!(!reap_husk_with(&dir, &probe_at(&old, &dead), |_| Ok(())).expect("unreadable"));
        std::fs::remove_file(dir.join("generations/g/owner.json")).expect("rm");
        std::fs::write(dir.join("settings.json"), "{}").expect("write");
        assert!(!reap_husk_with(&dir, &probe_at(&old, &dead), |_| Ok(())).expect("named"));
        assert!(dir.exists());
    }

    // senpi#7564: an ensure that registers the endpoint between the first read and the rename gets its directory back.
    #[test]
    fn a_husk_named_after_the_move_is_renamed_back() {
        let flat = tempfile::tempdir().expect("tempdir");
        let dir = husk(flat.path(), &[("crashes.jsonl", "{}\n")]);
        let old = later(15);
        let dead = |_: &HuskPidRecord| false;
        let seen = RefCell::new(None);
        let kept = reap_husk_with(&dir, &probe_at(&old, &dead), |moved| {
            *seen.borrow_mut() = Some(moved.to_path_buf());
            std::fs::write(moved.join("endpoint.json"), r#"{"socket":"/s"}"#)
        })
        .expect("reap");
        assert!(!kept);
        assert!(dir.join("endpoint.json").exists());
        assert!(seen.borrow().as_ref().is_some_and(|moved| !moved.exists()));
    }

    // A failure between the rename and the delete puts the directory back instead of leaving its endpoint files hidden
    // in the reap tree, and is still reported.
    #[test]
    fn a_failure_after_the_move_restores_the_directory_and_is_reported() {
        let flat = tempfile::tempdir().expect("tempdir");
        let dir = husk(flat.path(), &[("crashes.jsonl", "{}\n")]);
        let old = later(15);
        let dead = |_: &HuskPidRecord| false;
        let failed = reap_husk_with(&dir, &probe_at(&old, &dead), |_| {
            Err(std::io::Error::other("after-move check failed"))
        })
        .expect_err("the failure is reported");
        assert_eq!(failed.to_string(), "after-move check failed");
        assert!(dir.join("crashes.jsonl").exists(), "restored to its name");
        let leftovers = std::fs::read_dir(flat.path())
            .expect("list")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(REAP_PREFIX))
            .count();
        assert_eq!(leftovers, 0);
    }

    // senpi#7564: a reaper that died between the rename and the delete leaves a tree the next sweep settles; a live
    // reaper's is never touched.
    #[test]
    fn a_dead_reapers_leftover_is_deleted_or_renamed_back() {
        let flat = tempfile::tempdir().expect("tempdir");
        let old = later(15);
        let dead = |_: &HuskPidRecord| false;
        let live = |_: &HuskPidRecord| true;
        let leftover = flat.path().join(format!(".reap-{NAME}-4242"));
        std::fs::create_dir_all(leftover.join("generations")).expect("mkdir");
        sweep_reap_leftovers(flat.path(), &probe_at(&old, &live));
        assert!(leftover.exists());
        sweep_reap_leftovers(flat.path(), &probe_at(&old, &dead));
        assert!(!leftover.exists() && !flat.path().join(NAME).exists());

        std::fs::create_dir_all(&leftover).expect("mkdir");
        std::fs::write(leftover.join("endpoint.json"), "{}").expect("write");
        sweep_reap_leftovers(flat.path(), &probe_at(&old, &dead));
        assert!(flat.path().join(NAME).join("endpoint.json").exists());
        assert_eq!(reap_leftover_name("other"), None);
    }
}
