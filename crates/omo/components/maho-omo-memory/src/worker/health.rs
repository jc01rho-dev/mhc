use memory_core::reflection::machine::ReflectionOutcome;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

pub const REFLECTION_HEALTH_STALE_MS: i64 = 7 * 24 * 60 * 60_000;
#[derive(Clone, Debug)]
pub struct LastFailure {
    pub reason: String,
    pub detail: Option<String>,
    pub finished_at: String,
}
#[derive(Clone, Debug)]
pub struct LastOutcome {
    pub run_id: String,
    pub outcome: ReflectionOutcome,
    pub reason: Option<String>,
    pub finished_at: String,
}
#[derive(Clone, Debug, Default)]
pub struct HealthCounts {
    pub merged: usize,
    pub no_changes: usize,
    pub failed: usize,
    pub timed_out: usize,
}
#[derive(Clone, Debug, Default)]
pub struct ReflectionHealth {
    pub streak: usize,
    pub all_dropped_streak: usize,
    pub all_dropped_run_ids: Vec<String>,
    pub streak_run_ids: Vec<String>,
    pub fingerprint: String,
    pub last_failure: Option<LastFailure>,
    pub last_success_at: Option<String>,
    pub last_outcome: Option<LastOutcome>,
    pub counts: HealthCounts,
    pub pending_count: usize,
    pub recent_failure_fingerprints: Vec<String>,
    pub streak_since_iso: Option<String>,
}
#[derive(Clone)]
struct HealthRecord {
    run_id: Option<String>,
    outcome: ReflectionOutcome,
    dropped_count: usize,
    reason: Option<String>,
    detail: Option<String>,
    finished_at: String,
    delivery: Option<serde_json::Value>,
}
fn is_all_dropped(record: &HealthRecord) -> bool {
    record.outcome == ReflectionOutcome::NoChanges && record.dropped_count > 0
}
fn is_success(record: &HealthRecord) -> bool {
    record.outcome == ReflectionOutcome::Merged
        || (record.outcome == ReflectionOutcome::NoChanges && !is_all_dropped(record))
}
fn read_health_record(bytes: &[u8]) -> Option<HealthRecord> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let value = value.as_object()?;
    Some(HealthRecord {
        run_id: value
            .get("runId")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        outcome: serde_json::from_value(value.get("outcome")?.clone()).ok()?,
        dropped_count: value
            .get("droppedCount")
            .and_then(serde_json::Value::as_u64)
            .and_then(|count| usize::try_from(count).ok())
            .unwrap_or(0),
        reason: value
            .get("reason")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        detail: value
            .get("detail")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        finished_at: value.get("finishedAt")?.as_str()?.into(),
        delivery: value
            .get("delivery")
            .filter(|value| value.is_object())
            .cloned(),
    })
}
fn timestamp(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|time| time.timestamp_millis())
}
pub fn reflection_failure_fingerprint(reason: Option<&str>, detail: Option<&str>) -> String {
    let excerpt = String::from_utf16_lossy(
        &detail
            .unwrap_or("")
            .encode_utf16()
            .take(60)
            .collect::<Vec<_>>(),
    );
    format!("{}:{excerpt}", reason.unwrap_or("failed"))
}
#[cfg(test)]
thread_local! {
    static FILE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn note_file_read() {
    #[cfg(test)]
    FILE_READS.with(|reads| reads.set(reads.get() + 1));
}

/// The stat that identifies one version of a completion file. Writers replace the file, which changes it.
#[derive(Clone, PartialEq, Eq)]
struct FileVersion {
    len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime: (i64, i64),
}

#[derive(Clone)]
struct CachedRecord {
    version: FileVersion,
    record: Arc<HealthRecord>,
}

/// Parsed records per completions directory, by file name. Retention keeps 30 days of them and every answer reads
/// them, so a file is parsed again only when it is new or its stat changed.
static RECORDS_BY_DIR: Mutex<BTreeMap<PathBuf, BTreeMap<String, CachedRecord>>> =
    Mutex::new(BTreeMap::new());

fn file_version(path: &Path) -> Option<FileVersion> {
    let metadata = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    let (ino, ctime) = {
        use std::os::unix::fs::MetadataExt;
        (metadata.ino(), (metadata.ctime(), metadata.ctime_nsec()))
    };
    Some(FileVersion {
        len: metadata.len(),
        modified: metadata.modified().ok(),
        #[cfg(unix)]
        ino,
        #[cfg(unix)]
        ctime,
    })
}

fn record_is_pending(record: &HealthRecord) -> bool {
    record
        .delivery
        .as_ref()
        .and_then(|value| value.get("status"))
        .and_then(serde_json::Value::as_str)
        == Some("pending")
}

/// Whether each completion record health could read is still pending delivery, by file name.
pub(super) fn cached_pending_by_name(completions_dir: &Path) -> BTreeMap<String, bool> {
    cached_records_by_name(completions_dir)
        .into_iter()
        .map(|(name, record)| (name, record_is_pending(&record)))
        .collect()
}

/// Every readable completion record in `completions_dir` by file name; none when the directory cannot be listed.
fn cached_records_by_name(completions_dir: &Path) -> BTreeMap<String, Arc<HealthRecord>> {
    let cache = || {
        RECORDS_BY_DIR
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    };
    let Ok(entries) = std::fs::read_dir(completions_dir) else {
        cache().remove(completions_dir);
        return BTreeMap::new();
    };
    let paths: Vec<(String, PathBuf)> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .filter_map(|path| Some((path.file_name()?.to_string_lossy().into_owned(), path)))
        .collect();
    let known = cache().get(completions_dir).cloned().unwrap_or_default();
    let mut current = BTreeMap::new();
    let mut read_any = false;
    for (name, path) in paths {
        // The stat is taken before the read: a record replaced in between is kept under the old version and read again.
        let Some(version) = file_version(&path) else {
            continue;
        };
        if let Some(cached) = known.get(&name).filter(|cached| cached.version == version) {
            current.insert(name, cached.clone());
            continue;
        }
        read_any = true;
        note_file_read();
        // A record that could not be read is not kept, so a transient read error does not hide it for good.
        if let Some(record) = std::fs::read(&path)
            .ok()
            .and_then(|bytes| read_health_record(&bytes))
        {
            let record = Arc::new(record);
            current.insert(name, CachedRecord { version, record });
        }
    }
    let records: BTreeMap<String, Arc<HealthRecord>> = current
        .iter()
        .map(|(name, cached)| (name.clone(), cached.record.clone()))
        .collect();
    if current.is_empty() {
        cache().remove(completions_dir);
    } else if read_any || current.len() != known.len() {
        cache().insert(completions_dir.to_path_buf(), current);
    }
    records
}

/// Every readable completion record in `completions_dir`, unordered; none when the directory cannot be listed.
fn cached_records(completions_dir: &Path) -> Vec<Arc<HealthRecord>> {
    cached_records_by_name(completions_dir)
        .into_values()
        .collect()
}

/// The `finishedAt` of the newest `merged` completion, read through the same cache.
pub fn last_merged_finished_at(completions_dir: &Path) -> Option<String> {
    cached_records(completions_dir)
        .into_iter()
        .filter(|record| record.outcome == ReflectionOutcome::Merged)
        .filter_map(|record| Some((timestamp(&record.finished_at)?, record.finished_at.clone())))
        .max_by_key(|(time, _)| *time)
        .map(|(_, finished_at)| finished_at)
}

pub fn read_reflection_health(completions_dir: &Path, limit: usize, now: i64) -> ReflectionHealth {
    let mut records = cached_records(completions_dir);
    records.sort_by(|left, right| {
        match (timestamp(&right.finished_at), timestamp(&left.finished_at)) {
            (Some(right), Some(left)) => right.cmp(&left),
            _ => std::cmp::Ordering::Equal,
        }
    });
    records.truncate(limit);
    let mut health = ReflectionHealth::default();
    for record in &records {
        match record.outcome {
            ReflectionOutcome::Merged => health.counts.merged += 1,
            ReflectionOutcome::NoChanges => health.counts.no_changes += 1,
            ReflectionOutcome::Failed => health.counts.failed += 1,
            ReflectionOutcome::TimedOut => health.counts.timed_out += 1,
            ReflectionOutcome::ParentDirty
            | ReflectionOutcome::MergeConflict
            | ReflectionOutcome::DirtyUncommitted => {}
        }
        if record_is_pending(record) {
            health.pending_count += 1;
        }
    }
    let failures: Vec<&HealthRecord> = records
        .iter()
        .map(Arc::as_ref)
        .take_while(|record| !is_success(record))
        .filter(|record| record.outcome == ReflectionOutcome::Failed)
        .collect();
    let stale = failures
        .first()
        .and_then(|record| timestamp(&record.finished_at))
        .is_some_and(|time| now.saturating_sub(time) > REFLECTION_HEALTH_STALE_MS);
    if !stale {
        health.streak = failures.len();
        health.streak_run_ids = failures
            .iter()
            .filter_map(|record| record.run_id.clone())
            .collect();
        health.streak_since_iso = failures.last().map(|record| record.finished_at.clone());
        health.recent_failure_fingerprints = failures
            .iter()
            .take(3)
            .map(|record| {
                reflection_failure_fingerprint(record.reason.as_deref(), record.detail.as_deref())
            })
            .collect();
        let mut counts = BTreeMap::new();
        for fingerprint in &health.recent_failure_fingerprints {
            *counts.entry(fingerprint.clone()).or_insert(0usize) += 1;
        }
        let collator =
            icu_collator::CollatorBorrowed::try_new(Default::default(), Default::default())
                .expect("compiled collation data is available");
        health.fingerprint = counts
            .into_iter()
            .max_by(|(left, a), (right, b)| a.cmp(b).then_with(|| collator.compare(right, left)))
            .map(|(fingerprint, _)| fingerprint)
            .unwrap_or_default();
    }
    if records
        .first()
        .and_then(|record| timestamp(&record.finished_at))
        .is_some_and(|time| now.saturating_sub(time) <= REFLECTION_HEALTH_STALE_MS)
    {
        let all_dropped: Vec<&HealthRecord> = records
            .iter()
            .map(Arc::as_ref)
            .take_while(|record| is_all_dropped(record))
            .collect();
        health.all_dropped_streak = all_dropped.len();
        health.all_dropped_run_ids = all_dropped
            .iter()
            .filter_map(|record| record.run_id.clone())
            .collect();
    }
    health.last_failure = records
        .iter()
        .find(|record| record.outcome == ReflectionOutcome::Failed)
        .map(|record| LastFailure {
            reason: record.reason.clone().unwrap_or_else(|| "failed".into()),
            detail: record.detail.clone(),
            finished_at: record.finished_at.clone(),
        });
    health.last_success_at = records
        .iter()
        .find(|record| is_success(record))
        .map(|record| record.finished_at.clone());
    health.last_outcome = records.first().map(|record| LastOutcome {
        run_id: record.run_id.clone().unwrap_or_default(),
        outcome: record.outcome,
        reason: record.reason.clone(),
        finished_at: record.finished_at.clone(),
    });
    health
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn equal_failure_counts_break_ties_by_locale_collation() {
        let root = tempfile::tempdir().unwrap();
        for (id, detail) in [("upper", "A"), ("lower", "a")] {
            write(
                root.path(),
                id,
                "2026-08-12T00:00:00.000Z",
                "failed",
                detail,
                false,
            );
        }
        let health = read_reflection_health(
            root.path(),
            100,
            timestamp("2026-08-12T01:00:00.000Z").unwrap(),
        );
        assert_eq!(health.streak, 2);
        assert_eq!(health.fingerprint, "child_exit:a");
    }
    #[test]
    fn malformed_optional_fields_preserve_valid_health_record() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("record.json"),serde_json::to_vec(&serde_json::json!({"runId":12,"outcome":"failed","reason":false,"detail":[],"finishedAt":"2026-08-12T00:00:00Z","delivery":{"status":"pending"}})).unwrap()).unwrap();
        let health = read_reflection_health(root.path(), 100, 0);
        assert_eq!(health.streak, 1);
        assert_eq!(health.counts.failed, 1);
        assert_eq!(health.pending_count, 1);
        assert_eq!(health.fingerprint, "failed:");
        assert_eq!(health.last_outcome.unwrap().run_id, "");
        assert_eq!(health.last_failure.unwrap().detail, None);
    }
    fn write(root: &Path, id: &str, finished: &str, outcome: &str, detail: &str, pending: bool) {
        std::fs::write(root.join(format!("{id}.json")), serde_json::to_vec(&serde_json::json!({"runId": id, "outcome": outcome, "reason": "child_exit", "detail": detail, "finishedAt": finished, "delivery": {"status": if pending {"pending"} else {"consumed"}}})).unwrap()).unwrap();
    }
    #[test]
    fn unordered_and_corrupt_records_derive_streak() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            "success",
            "2026-08-12T00:00:00.000Z",
            "merged",
            "",
            false,
        );
        for hour in 1..=4 {
            write(
                root.path(),
                &format!("failure-{hour}"),
                &format!("2026-08-12T0{hour}:00:00.000Z"),
                "failed",
                if hour == 3 { "different" } else { "same" },
                hour == 1,
            );
        }
        write(
            root.path(),
            "timeout",
            "2026-08-11T23:00:00.000Z",
            "timed_out",
            "slow",
            false,
        );
        std::fs::write(root.path().join("corrupt.json"), "{").unwrap();
        let health = read_reflection_health(
            root.path(),
            100,
            timestamp("2026-08-12T05:00:00.000Z").unwrap(),
        );
        assert_eq!(health.streak, 4);
        assert_eq!(health.fingerprint, "child_exit:same");
        assert_eq!(health.counts.failed, 4);
        assert_eq!(health.counts.merged, 1);
        assert_eq!(health.counts.timed_out, 1);
        assert_eq!(health.pending_count, 1);
        assert_eq!(health.last_outcome.unwrap().run_id, "failure-4");
    }
    #[test]
    fn derivation_leaves_bytes_unchanged() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            "one",
            "2026-08-12T00:00:00.000Z",
            "failed",
            "stable",
            false,
        );
        let before = std::fs::read(root.path().join("one.json")).unwrap();
        read_reflection_health(root.path(), 100, 0);
        assert_eq!(std::fs::read(root.path().join("one.json")).unwrap(), before);
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }
    #[test]
    fn no_writes_even_for_alert_threshold() {
        let root = tempfile::tempdir().unwrap();
        for hour in 0..3 {
            write(
                root.path(),
                &format!("{hour}"),
                &format!("2026-08-12T0{hour}:00:00.000Z"),
                "failed",
                "stable",
                false,
            );
        }
        assert_eq!(read_reflection_health(root.path(), 100, 0).streak, 3);
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 3);
    }
    #[test]
    fn newer_success_breaks_streak() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            "old",
            "2026-08-12T01:00:00.000Z",
            "failed",
            "boom",
            false,
        );
        write(
            root.path(),
            "new",
            "2026-08-12T02:00:00.000Z",
            "merged",
            "",
            false,
        );
        let health = read_reflection_health(root.path(), 100, 0);
        assert_eq!(health.streak, 0);
        assert_eq!(health.last_outcome.unwrap().run_id, "new");
    }
    #[test]
    fn unchanged_records_are_not_read_again_on_each_answer() {
        let root = tempfile::tempdir().unwrap();
        for hour in 0..5 {
            write(
                root.path(),
                &format!("run-{hour}"),
                &format!("2026-08-12T0{hour}:00:00.000Z"),
                "merged",
                "",
                false,
            );
        }
        let reads = || FILE_READS.with(std::cell::Cell::get);
        let before = reads();
        read_reflection_health(root.path(), 100, 0);
        assert_eq!(
            reads() - before,
            5,
            "the first answer parses each record once"
        );
        let before = reads();
        let health = read_reflection_health(root.path(), 100, 0);
        assert_eq!(reads(), before, "a later answer reads no completion record");
        assert_eq!(health.counts.merged, 5);
        // A record that a writer replaces is read again, once, and the new content is what counts.
        write(
            root.path(),
            "replacement",
            "2026-08-12T09:00:00.000Z",
            "failed",
            "boom",
            false,
        );
        std::fs::rename(
            root.path().join("replacement.json"),
            root.path().join("run-0.json"),
        )
        .unwrap();
        let before = reads();
        let health = read_reflection_health(root.path(), 100, 0);
        assert_eq!(reads() - before, 1);
        assert_eq!(health.counts.failed, 1);
        assert_eq!(health.counts.merged, 4);
    }
    #[test]
    fn the_newest_merge_is_answered_from_the_same_cache_and_deleted_records_leave_it() {
        let root = tempfile::tempdir().unwrap();
        for (id, finished, outcome) in [
            ("old-merge", "2026-08-12T01:00:00.000Z", "merged"),
            ("new-merge", "2026-08-12T02:00:00.000Z", "merged"),
            ("newer-failure", "2026-08-12T03:00:00.000Z", "failed"),
        ] {
            write(root.path(), id, finished, outcome, "", false);
        }
        read_reflection_health(root.path(), 100, 0);
        let reads = || FILE_READS.with(std::cell::Cell::get);
        let before = reads();
        assert_eq!(
            last_merged_finished_at(root.path()).as_deref(),
            Some("2026-08-12T02:00:00.000Z")
        );
        std::fs::remove_file(root.path().join("new-merge.json")).unwrap();
        assert_eq!(
            last_merged_finished_at(root.path()).as_deref(),
            Some("2026-08-12T01:00:00.000Z")
        );
        assert_eq!(read_reflection_health(root.path(), 100, 0).counts.merged, 1);
        assert_eq!(reads(), before, "nothing unchanged is read again");
        let cached = || {
            RECORDS_BY_DIR
                .lock()
                .unwrap()
                .get(root.path())
                .map(BTreeMap::len)
        };
        assert_eq!(cached(), Some(2));
        for id in ["old-merge", "newer-failure"] {
            std::fs::remove_file(root.path().join(format!("{id}.json"))).unwrap();
        }
        assert_eq!(last_merged_finished_at(root.path()), None);
        assert_eq!(cached(), None);
    }
    #[test]
    fn missing_directory_zeroes_health() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(
            read_reflection_health(&root.path().join("missing"), 100, 0).streak,
            0
        );
    }
    #[test]
    fn stale_failures_keep_history_not_streak() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            "old",
            "2026-08-08T00:00:00.000Z",
            "failed",
            "stable",
            false,
        );
        let health = read_reflection_health(
            root.path(),
            100,
            timestamp("2026-08-17T00:00:00.000Z").unwrap(),
        );
        assert_eq!(health.streak, 0);
        assert!(health.fingerprint.is_empty());
        assert_eq!(health.counts.failed, 1);
        assert!(health.last_failure.is_some());
    }
    #[test]
    fn exact_stale_boundary_counts() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            "edge",
            "2026-08-10T00:00:00.000Z",
            "failed",
            "stable",
            false,
        );
        assert_eq!(
            read_reflection_health(
                root.path(),
                100,
                timestamp("2026-08-17T00:00:00.000Z").unwrap()
            )
            .streak,
            1
        );
    }
    #[test]
    fn fresh_failure_resumes_entire_streak() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            "old",
            "2026-08-08T00:00:00.000Z",
            "failed",
            "stable",
            false,
        );
        write(
            root.path(),
            "fresh",
            "2026-08-17T00:00:00.000Z",
            "failed",
            "stable",
            false,
        );
        assert_eq!(
            read_reflection_health(
                root.path(),
                100,
                timestamp("2026-08-17T12:00:00.000Z").unwrap()
            )
            .streak,
            2
        );
    }
}
