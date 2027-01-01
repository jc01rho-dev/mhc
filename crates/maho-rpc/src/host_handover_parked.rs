//! The handoff-parked residency record (senpi `modes/rpc/host-handover-parked.ts`): the set of sessions a
//! predecessor host held resident and parked with `handoff_parked` (or its idle sweep), persisted so the
//! SUCCESSOR can reopen them by path with the same durable session id (senpi#3282).
//!
//! A `retain_on_disconnect` session must survive EVERY generation. Each parked session is ONE file
//! (`<daemonDir>/handover-parked/<sha>.json`) written atomically, so a successor removes exactly the entry it
//! reopened and nothing else: a predecessor that parks another session concurrently cannot be clobbered by that
//! removal, across processes. There is no shared list file to read-merge-write, so there is no lost update to
//! lock against. The predecessor appends an entry (awaited, in-process mutex so two parks in one host keep both);
//! the successor claims each entry by renaming its file to `<sha>.claimed` (still a park: a host that dies before
//! the reopen ends leaves it for the next one, which reads it as a park again), reopens it with the same durable
//! id and `retain_on_disconnect`, and deletes ONLY that claimed file after success (crash-safe, at most once,
//! never lost). A failed reopen renames the claimed file back and an explicit close removes it. An entry whose
//! session file is gone is dropped, never retried.
use crate::host_handover_reopen::{BoxFuture, HandoverParkedStore};
use crate::rpc_input_validation::{
    browser_engine_error, prompt_surface_error, retry_fallback_error, session_auto_title_error,
    session_context_error, session_kind_error,
};
use crate::session_context_patch::apply_context_patch;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

/// `HandoverParkedEntry.model`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParkedModel {
    pub provider: String,
    pub model_id: String,
}

/// One parked session. JSON field names are senpi's camelCase.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HandoverParkedEntry {
    pub session_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub durable_session_id: Option<String>,
    #[serde(default)]
    pub retain_on_disconnect: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ParkedModel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<String>,
    /// The session's launch-profile choices a client-less reopen has no other source for: without them the
    /// successor opens the session under the host defaults, and an `ask` session runs gated tools without
    /// asking (senpi#3364).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_preset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_surface: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_engine: Option<String>,
    /// The rest of the client's `open_session` choices (senpi#3368): its visibility class, the CLIENT part of
    /// its context (host-owned keys are the successor's own and re-merged on open), its auto-titling and its
    /// retry fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_context: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_overlay: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_title: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_fallback: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_env: Option<std::collections::BTreeMap<String, String>>,
    /// The session's standing telemetry answer (senpi#7446): a parked session keeps it across a handover, so a
    /// revocation that ended its worker is still in effect when the successor reopens it, with nobody answering
    /// again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry_consent: Option<maho_core::telemetry_consent::TelemetryConsent>,
    /// The session's instructions and tool policy (senpi#7570): a successor never reopens it with a wider tool surface.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persona: Option<crate::session_persona::SessionPersona>,
    /// The host instance that wrote the park. Its own reopen watch skips it: the park is for the NEXT
    /// generation (senpi#3485). Absent on entries an older generation wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked_by: Option<String>,
    /// senpi#7572: the run asked for a designated answerer; its successor reopens it with no answerer. The flag
    /// only - never the key or its digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub designated_answerer: Option<bool>,
    /// senpi#7020 / senpi#7776: the session was LOADED when its host ended, so it is this watch's to reopen. An
    /// absent flag is a park the host had already put away (an idle sweep, an unload): it stays parked on this
    /// generation and every later one, and loads when a client opens or prompts it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live: Option<bool>,
}

const PERMISSION_PRESET_NAMES: [&str; 7] = [
    "guarded",
    "full-access",
    "workspace",
    "accept-edits",
    "auto",
    "read-only",
    "ask",
];
fn record_dir(daemon_dir: &Path) -> PathBuf {
    daemon_dir.join("handover-parked")
}

/// senpi `handoverParkedDir`: where a host's parks live.
pub fn handover_parked_dir(daemon_dir: &Path) -> PathBuf {
    record_dir(daemon_dir)
}

fn entry_file(daemon_dir: &Path, session_path: &str) -> PathBuf {
    let key = normalized_session_key(session_path);
    let digest = Sha256::digest(key.as_bytes());
    let name: String = digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    record_dir(daemon_dir).join(format!("{name}.json"))
}

/// The one key every spelling of a session path converges to: the path resolved through its nearest
/// existing ancestor (see [`crate::session_registry::canonical_path`]), so write and clear agree even
/// when one side named the file through a symlinked temp root. On canonicalization failure the plain
/// spelling is used and the failure is recorded to stderr rather than silently diverging.
fn normalized_session_key(session_path: &str) -> String {
    match crate::session_registry::canonical_path(Path::new(session_path)) {
        Ok(path) => path.to_string_lossy().into_owned(),
        Err(error) => {
            eprintln!(
                "senpi rpc handover-parked: cannot canonicalize {session_path} for its park key ({error}); using the plain spelling"
            );
            session_path.to_owned()
        }
    }
}

/// The name a park is set aside under while its reopen runs.
fn claimed_file(file: &Path) -> PathBuf {
    file.with_extension("claimed")
}

/// Mutations of one host run one at a time, so two parks in one host keep both.
static MUTATIONS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn absent_or(
    record: &serde_json::Map<String, Value>,
    key: &str,
    accepts: fn(&Value) -> bool,
) -> bool {
    record.get(key).is_none_or(accepts)
}

/// `isEntry` plus the typed read: `None` for a well-formed value this version does not understand.
pub fn parse_entry(value: &Value) -> Option<HandoverParkedEntry> {
    let record = value.as_object()?;
    let valid = record.get("sessionPath").is_some_and(Value::is_string)
        && record
            .get("retainOnDisconnect")
            .is_some_and(Value::is_boolean)
        && absent_or(record, "durableSessionId", Value::is_string)
        && absent_or(record, "cwd", Value::is_string)
        && absent_or(record, "parkedBy", Value::is_string)
        && absent_or(record, "thinkingLevel", Value::is_string)
        && absent_or(record, "permissionPreset", |preset| {
            preset
                .as_str()
                .is_some_and(|name| PERMISSION_PRESET_NAMES.contains(&name))
        })
        && prompt_surface_error(record.get("promptSurface")).is_none()
        && browser_engine_error(record.get("browserEngine")).is_none()
        && session_kind_error(record.get("sessionKind")).is_none()
        && session_context_error(record.get("sessionContext")).is_none()
        && record
            .get("contextOverlay")
            .is_none_or(|overlay| apply_context_patch(None, overlay).is_ok())
        && session_auto_title_error(record.get("autoTitle")).is_none()
        && retry_fallback_error(record.get("retryFallback")).is_none()
        && crate::session_caller_env::session_env_shape_error(record.get("sessionEnv")).is_none()
        // A park whose persona is malformed is not reopenable: the session never comes back without it (senpi#7570).
        && crate::session_persona::session_persona_error(record.get("persona")).is_none()
        && absent_or(record, "model", |model| {
            model.as_object().is_some_and(|model| {
                model.get("provider").is_some_and(Value::is_string)
                    && model.get("modelId").is_some_and(Value::is_string)
            })
        });
    if !valid {
        return None;
    }
    serde_json::from_value(value.clone()).ok()
}

/// The park a file holds, read back through the same typed parse as [`read_handover_parked_sessions`]: `None`
/// when the file is absent, unreadable, corrupt or not a park this version understands.
fn stored_entry(file: &Path) -> Option<HandoverParkedEntry> {
    let bytes = std::fs::read(file).ok()?;
    let value = serde_json::from_str::<Value>(&String::from_utf8_lossy(&bytes)).ok()?;
    parse_entry(&value)
}

fn write_entry_file(daemon_dir: &Path, entry: &HandoverParkedEntry) -> io::Result<()> {
    let dir = record_dir(daemon_dir);
    {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&dir)?;
    }
    let file = entry_file(daemon_dir, &entry.session_path);
    let tmp = file.with_extension(format!(
        "json.{}.{}.tmp",
        std::process::id(),
        TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let mut text = serde_json::to_string_pretty(entry).map_err(io::Error::other)?;
    text.push('\n');
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    {
        use std::io::Write;
        let mut handle = options.open(&tmp)?;
        if let Err(error) = handle.write_all(text.as_bytes()) {
            let _ = std::fs::remove_file(&tmp);
            return Err(error);
        }
    }
    std::fs::rename(&tmp, &file).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// `recordHandoverParkedSession`.
pub async fn record_handover_parked_session(
    daemon_dir: &Path,
    entry: &HandoverParkedEntry,
) -> io::Result<()> {
    let _guard = MUTATIONS.lock().await;
    write_entry_file(daemon_dir, entry)
}

/// One park file's entry. Only a genuinely corrupt payload (a JSON syntax error) is dropped: a well-formed value
/// that fails the shape check may be an entry a different-version generation wrote (a rollback handover) and is
/// left alone, and a read error (a race with a concurrent clear, EMFILE, EACCES) skips the entry for the next read.
fn read_park_file(file: &Path) -> Option<HandoverParkedEntry> {
    let bytes = std::fs::read(file).ok()?;
    match serde_json::from_str::<Value>(&String::from_utf8_lossy(&bytes)) {
        Ok(parsed) => parse_entry(&parsed),
        Err(_) => {
            let name = file
                .file_name()
                .map(|name| name.to_string_lossy().into_owned());
            maho_core::output_guard::maho_write_stderr(&format!(
                "senpi rpc handover-parked entry {} is corrupt; dropping it\n",
                name.unwrap_or_default()
            ));
            let _ = std::fs::remove_file(file);
            None
        }
    }
}

/// `readHandoverParkedSession`: one park revalidated against its atomic file without reading every other park
/// again (senpi#4791 review). A claimed park a host which died mid-reopen left behind is still a park here, as in
/// [`read_handover_parked_sessions`]. `None` when the file is absent, unreadable, corrupt or not a park this version
/// knows.
pub async fn read_handover_parked_session(
    daemon_dir: &Path,
    session_path: &str,
) -> Option<HandoverParkedEntry> {
    let file = entry_file(daemon_dir, session_path);
    read_park_file(&file).or_else(|| read_park_file(&claimed_file(&file)))
}

/// `readHandoverParkedSessions`. A claimed park (`<sha>.claimed`) that a host which died mid-reopen left behind is
/// a park again: it is read after the plain ones, and a plain park for the same path (written again since) wins.
pub async fn read_handover_parked_sessions(daemon_dir: &Path) -> Vec<HandoverParkedEntry> {
    let Ok(listing) = std::fs::read_dir(record_dir(daemon_dir)) else {
        return Vec::new();
    };
    let mut parked: Vec<PathBuf> = Vec::new();
    let mut claimed: Vec<PathBuf> = Vec::new();
    for path in listing.filter_map(Result::ok).map(|item| item.path()) {
        let is_claimed = match path.extension().and_then(|ext| ext.to_str()) {
            Some("json") => false,
            Some("claimed") => true,
            _ => continue,
        };
        if is_claimed {
            claimed.push(path);
        } else {
            parked.push(path);
        }
    }
    parked.sort();
    claimed.sort();
    let mut entries: Vec<HandoverParkedEntry> = Vec::new();
    for file in &parked {
        entries.extend(read_park_file(file));
    }
    for file in &claimed {
        if let Some(entry) = read_park_file(file)
            && entries
                .iter()
                .all(|park| park.session_path != entry.session_path)
        {
            entries.push(entry);
        }
    }
    entries
}

/// `clearHandoverParkedSession`: ENOENT is a normal race with a concurrent clear. A claimed park (its reopen in
/// flight) goes with the plain one, so an explicit close that lands during the reopen is never undone by a restore.
pub async fn clear_handover_parked_session(daemon_dir: &Path, session_path: &str) {
    let _guard = MUTATIONS.lock().await;
    let file = entry_file(daemon_dir, session_path);
    let _ = std::fs::remove_file(&file);
    let _ = std::fs::remove_file(claimed_file(&file));
}

/// Sets one park aside for its reopen only while it is still the park read: the stored record, read back through
/// the same typed parse as the read, must equal it, under the mutation lock (senpi#4791), so a park an explicit
/// close cleared, or one written again with different launch choices since the read, is never reopened from that
/// stale read. Comparing typed records keeps a field this version does not know from making the same park differ.
/// The park is renamed to `<sha>.claimed`, not deleted: a host that dies before the reopen ends leaves it for the
/// next one, which reads it as a park again and claims it, and an explicit close removes it.
pub async fn claim_handover_parked_session(daemon_dir: &Path, read: &HandoverParkedEntry) -> bool {
    let _guard = MUTATIONS.lock().await;
    let file = entry_file(daemon_dir, &read.session_path);
    let claimed = claimed_file(&file);
    if stored_entry(&file).as_ref() == Some(read) {
        return std::fs::rename(&file, &claimed).is_ok();
    }
    !file.exists() && stored_entry(&claimed).as_ref() == Some(read)
}

/// Ends the claim of a park whose reopen finished or was given up: the claimed park is gone for good, and a park
/// written again meanwhile stays.
pub async fn finish_handover_parked_claim(daemon_dir: &Path, session_path: &str) {
    let _guard = MUTATIONS.lock().await;
    let _ = std::fs::remove_file(claimed_file(&entry_file(daemon_dir, session_path)));
}

/// Puts a claimed park back as a park (a reopen that failed or was deferred). A claim an explicit close removed
/// meanwhile stays removed, and a park written again meanwhile replaces the claimed one.
pub async fn restore_handover_parked_claim(daemon_dir: &Path, session_path: &str) {
    let _guard = MUTATIONS.lock().await;
    let file = entry_file(daemon_dir, session_path);
    let claimed = claimed_file(&file);
    if file.exists() {
        let _ = std::fs::remove_file(&claimed);
    } else {
        let _ = std::fs::rename(&claimed, &file);
    }
}

/// `clearParkedSessionIfUnchanged`: clears the park `read` only while the entry on disk is still exactly `read`, so an
/// open that re-recorded the session in between (an explicit reopen of a retired session) keeps its new record
/// (senpi#8094 review). The mutations of one host run one at a time, as every other write here does. `true` when this
/// call removed the park (senpi#8554: a dormant close answers only once its park is gone).
pub async fn clear_parked_session_if_unchanged(
    daemon_dir: &Path,
    read: &HandoverParkedEntry,
) -> bool {
    let _guard = MUTATIONS.lock().await;
    let file = entry_file(daemon_dir, &read.session_path);
    let claimed = claimed_file(&file);
    // A claimed park a dead reopen left behind is also a valid park here, so check both spellings.
    let target = if file.exists() {
        Some(file.clone())
    } else if claimed.exists() {
        Some(claimed.clone())
    } else {
        None
    };
    let Some(target) = target else {
        return false;
    };
    let recorded = std::fs::read_to_string(&target)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    // Compared on the record as this version reads and writes it, so a file byte-spelling difference is not a rewrite.
    let unchanged = recorded
        .and_then(|recorded| {
            let read = serde_json::to_value(read).ok()?;
            Some(recorded == read)
        })
        .unwrap_or(false);
    if !unchanged {
        return false;
    }
    match std::fs::remove_file(&target) {
        Ok(()) => true,
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

/// `parkWithoutWork` (senpi#7776): rewrites a live park as the plain park a host that had already put the session
/// away leaves (no `live` flag), so this generation and every later one leave it parked until a client loads it. The
/// rewrite is conditional on the park still being the one the watch read, compared as typed records like the claim
/// is. A claimed park a host that died mid-reopen left behind is rewritten too: the plain park takes its place and
/// the claim ends, so it is not left claimed for ever.
pub async fn park_without_work(daemon_dir: &Path, read: &HandoverParkedEntry) -> bool {
    let _guard = MUTATIONS.lock().await;
    let file = entry_file(daemon_dir, &read.session_path);
    let claimed = claimed_file(&file);
    let claimed_is_read = !file.exists() && stored_entry(&claimed).as_ref() == Some(read);
    if stored_entry(&file).as_ref() != Some(read) && !claimed_is_read {
        return false;
    }
    let mut plain = read.clone();
    plain.live = None;
    if write_entry_file(daemon_dir, &plain).is_err() {
        return false;
    }
    if claimed_is_read {
        let _ = std::fs::remove_file(&claimed);
    }
    true
}

/// `dropHandoverParkedSessionIfFileGone`.
pub async fn drop_handover_parked_session_if_file_gone(daemon_dir: &Path, session_path: &str) {
    if Path::new(session_path).exists() {
        return;
    }
    clear_handover_parked_session(daemon_dir, session_path).await;
}

/// The file-backed [`HandoverParkedStore`] over `<daemonDir>/handover-parked/*.json` (`*.claimed` while a reopen runs).
#[derive(Debug, Clone)]
pub struct FileHandoverParkedStore {
    daemon_dir: PathBuf,
}

impl FileHandoverParkedStore {
    pub fn new(daemon_dir: impl Into<PathBuf>) -> Self {
        Self {
            daemon_dir: daemon_dir.into(),
        }
    }
}

impl HandoverParkedStore for FileHandoverParkedStore {
    fn read(&self) -> BoxFuture<'_, Vec<HandoverParkedEntry>> {
        Box::pin(read_handover_parked_sessions(&self.daemon_dir))
    }
    fn current(&self, session_path: &str) -> BoxFuture<'_, Option<HandoverParkedEntry>> {
        let dir = self.daemon_dir.clone();
        let session_path = session_path.to_owned();
        Box::pin(async move { read_handover_parked_session(&dir, &session_path).await })
    }
    fn clear(&self, session_path: &str) -> BoxFuture<'_, ()> {
        let session_path = session_path.to_owned();
        Box::pin(
            async move { clear_handover_parked_session(&self.daemon_dir, &session_path).await },
        )
    }
    fn claim(&self, read: &HandoverParkedEntry) -> BoxFuture<'_, bool> {
        let dir = self.daemon_dir.clone();
        let read = read.clone();
        Box::pin(async move { claim_handover_parked_session(&dir, &read).await })
    }
    fn drop_if_file_gone(&self, session_path: &str) -> BoxFuture<'_, ()> {
        let session_path = session_path.to_owned();
        Box::pin(async move {
            drop_handover_parked_session_if_file_gone(&self.daemon_dir, &session_path).await
        })
    }
    fn finish_claim(&self, read: &HandoverParkedEntry) -> BoxFuture<'_, ()> {
        let session_path = read.session_path.clone();
        Box::pin(async move { finish_handover_parked_claim(&self.daemon_dir, &session_path).await })
    }
    fn restore(&self, read: &HandoverParkedEntry) -> BoxFuture<'_, ()> {
        let session_path = read.session_path.clone();
        Box::pin(
            async move { restore_handover_parked_claim(&self.daemon_dir, &session_path).await },
        )
    }
    fn park_without_work(&self, read: &HandoverParkedEntry) -> BoxFuture<'_, bool> {
        let dir = self.daemon_dir.clone();
        let read = read.clone();
        Box::pin(async move { park_without_work(&dir, &read).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn file_of(dir: &Path, session_path: &str) -> PathBuf {
        entry_file(dir, session_path)
    }

    fn entry(path: &str) -> HandoverParkedEntry {
        HandoverParkedEntry {
            session_path: path.into(),
            retain_on_disconnect: true,
            ..Default::default()
        }
    }

    fn write_raw(dir: &Path, session_path: &str, body: &Value) -> PathBuf {
        let file = file_of(dir, session_path);
        std::fs::create_dir_all(record_dir(dir)).unwrap();
        std::fs::write(&file, format!("{body}\n")).unwrap();
        file
    }

    // A session path is absolute (`validate_profile_paths`); `/abc` keys as itself under the real `/`.
    #[cfg(unix)]
    #[test]
    fn entry_file_name_is_the_first_16_hex_chars_of_the_path_sha256() {
        let file = entry_file(Path::new("/d"), "/abc");
        assert_eq!(file, Path::new("/d/handover-parked/aaaea3613df9f409.json"));
    }

    #[tokio::test]
    async fn drops_a_corrupt_unparseable_entry_file_and_keeps_going() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = dir
            .path()
            .join("corrupt.jsonl")
            .to_string_lossy()
            .into_owned();
        let file = file_of(dir.path(), &session_path);
        std::fs::create_dir_all(record_dir(dir.path())).unwrap();
        std::fs::write(&file, "{ not json").unwrap();
        assert!(read_handover_parked_sessions(dir.path()).await.is_empty());
        assert!(!file.exists());
    }

    #[tokio::test]
    async fn keeps_a_well_formed_entry_written_by_another_version() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_raw(
            dir.path(),
            "/other.jsonl",
            &json!({"future":true,"sessionPath":42}),
        );
        assert!(read_handover_parked_sessions(dir.path()).await.is_empty());
        assert!(file.exists());
    }

    #[tokio::test]
    async fn round_trips_a_recorded_entry() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = dir
            .path()
            .join("session.jsonl")
            .to_string_lossy()
            .into_owned();
        let mut parked = entry(&session_path);
        parked.durable_session_id = Some("29510000-0000-4000-8000-000000000010".into());
        parked.cwd = Some(dir.path().to_string_lossy().into_owned());
        record_handover_parked_session(dir.path(), &parked)
            .await
            .unwrap();
        let entries = read_handover_parked_sessions(dir.path()).await;
        assert_eq!(entries, vec![parked]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_record_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        record_handover_parked_session(dir.path(), &entry("/s.jsonl"))
            .await
            .unwrap();
        let file_mode = std::fs::metadata(file_of(dir.path(), "/s.jsonl"))
            .unwrap()
            .permissions()
            .mode();
        let dir_mode = std::fs::metadata(record_dir(dir.path()))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(file_mode & 0o777, 0o600);
        assert_eq!(dir_mode & 0o777, 0o700);
    }

    #[tokio::test]
    async fn round_trips_the_preset_prompt_surface_and_browser_engine() {
        let dir = tempfile::tempdir().unwrap();
        let mut parked = entry("/preset.jsonl");
        parked.permission_preset = Some("ask".into());
        parked.prompt_surface = Some("app".into());
        parked.browser_engine = Some("builtin".into());
        record_handover_parked_session(dir.path(), &parked)
            .await
            .unwrap();
        assert_eq!(
            read_handover_parked_sessions(dir.path()).await,
            vec![parked]
        );
    }

    #[tokio::test]
    async fn round_trips_the_guarded_permission_preset() {
        let dir = tempfile::tempdir().expect("test");
        let mut parked = entry("/guarded.jsonl");
        parked.permission_preset = Some("guarded".into());
        record_handover_parked_session(dir.path(), &parked)
            .await
            .expect("test");
        assert_eq!(
            read_handover_parked_sessions(dir.path()).await,
            vec![parked]
        );
    }

    #[tokio::test]
    async fn keeps_but_does_not_return_an_entry_with_an_unknown_prompt_surface() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_raw(
            dir.path(),
            "/future.jsonl",
            &json!({"sessionPath":"/future.jsonl","retainOnDisconnect":true,"promptSurface":"hologram"}),
        );
        assert!(read_handover_parked_sessions(dir.path()).await.is_empty());
        assert!(file.exists());
    }

    #[tokio::test]
    async fn keeps_but_does_not_return_an_entry_with_an_unknown_permission_preset() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_raw(
            dir.path(),
            "/future-preset.jsonl",
            &json!({"sessionPath":"/future-preset.jsonl","retainOnDisconnect":true,"permissionPreset":"future-preset"}),
        );
        assert!(read_handover_parked_sessions(dir.path()).await.is_empty());
        assert!(file.exists());
    }

    #[tokio::test]
    async fn clears_the_one_it_read_and_keeps_a_record_rewritten_since() {
        let dir = tempfile::tempdir().unwrap();
        record_handover_parked_session(dir.path(), &entry("/unchanged.jsonl"))
            .await
            .unwrap();
        record_handover_parked_session(dir.path(), &entry("/rewritten.jsonl"))
            .await
            .unwrap();
        let read = read_handover_parked_sessions(dir.path()).await;
        let unchanged = read
            .iter()
            .find(|parked| parked.session_path == "/unchanged.jsonl")
            .unwrap()
            .clone();
        let rewritten = read
            .iter()
            .find(|parked| parked.session_path == "/rewritten.jsonl")
            .unwrap()
            .clone();
        // An explicit reopen re-records the session between the read and the clear.
        let mut reopened = rewritten.clone();
        reopened.cwd = Some("/elsewhere".into());
        record_handover_parked_session(dir.path(), &reopened)
            .await
            .unwrap();

        clear_parked_session_if_unchanged(dir.path(), &unchanged).await;
        clear_parked_session_if_unchanged(dir.path(), &rewritten).await;

        let left: Vec<HandoverParkedEntry> = read_handover_parked_sessions(dir.path())
            .await
            .into_iter()
            .filter(|parked| parked.session_path == "/rewritten.jsonl")
            .collect();
        assert_eq!(left, vec![reopened]);
        assert!(
            !read_handover_parked_sessions(dir.path())
                .await
                .iter()
                .any(|parked| parked.session_path == "/unchanged.jsonl")
        );
    }

    #[tokio::test]
    async fn conditional_clear_removes_an_unchanged_claim_but_keeps_a_newer_record() {
        let dir = tempfile::tempdir().unwrap();
        let parked = entry("/claimed.jsonl");
        record_handover_parked_session(dir.path(), &parked)
            .await
            .unwrap();
        assert!(claim_handover_parked_session(dir.path(), &parked).await);
        assert!(clear_parked_session_if_unchanged(dir.path(), &parked).await);
        assert!(read_handover_parked_sessions(dir.path()).await.is_empty());

        record_handover_parked_session(dir.path(), &parked)
            .await
            .unwrap();
        assert!(claim_handover_parked_session(dir.path(), &parked).await);
        let mut newer = parked.clone();
        newer.cwd = Some("/newer".into());
        record_handover_parked_session(dir.path(), &newer)
            .await
            .unwrap();
        assert!(!clear_parked_session_if_unchanged(dir.path(), &parked).await);
        assert_eq!(read_handover_parked_sessions(dir.path()).await, vec![newer]);
    }

    #[tokio::test]
    async fn clearing_one_entry_leaves_the_others_and_a_missing_one_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        record_handover_parked_session(dir.path(), &entry("/a.jsonl"))
            .await
            .unwrap();
        record_handover_parked_session(dir.path(), &entry("/b.jsonl"))
            .await
            .unwrap();
        clear_handover_parked_session(dir.path(), "/a.jsonl").await;
        clear_handover_parked_session(dir.path(), "/never.jsonl").await;
        let left: Vec<String> = read_handover_parked_sessions(dir.path())
            .await
            .into_iter()
            .map(|parked| parked.session_path)
            .collect();
        assert_eq!(left, vec!["/b.jsonl".to_owned()]);
    }

    /// Writes under the unresolved spelling and clears under the resolved one (and the reverse):
    /// both spellings converge on the one normalized key, so no orphan park remains.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_park_written_under_one_spelling_is_cleared_under_the_other() {
        let dir = tempfile::tempdir().unwrap();
        let real_root = dir.path().join("real");
        std::fs::create_dir_all(&real_root).unwrap();
        let link_root = dir.path().join("link");
        std::os::unix::fs::symlink(&real_root, &link_root).unwrap();
        let unresolved = link_root.join("s.jsonl").to_string_lossy().into_owned();
        let resolved = real_root.join("s.jsonl").to_string_lossy().into_owned();
        assert_ne!(unresolved, resolved);
        // Park unresolved, clear resolved.
        record_handover_parked_session(dir.path(), &entry(&unresolved))
            .await
            .unwrap();
        assert_eq!(read_handover_parked_sessions(dir.path()).await.len(), 1);
        clear_handover_parked_session(dir.path(), &resolved).await;
        assert!(read_handover_parked_sessions(dir.path()).await.is_empty());
        // Park resolved, clear unresolved, including a claimed park.
        record_handover_parked_session(dir.path(), &entry(&resolved))
            .await
            .unwrap();
        let read = read_handover_parked_sessions(dir.path()).await;
        assert!(claim_handover_parked_session(dir.path(), &read[0]).await);
        clear_handover_parked_session(dir.path(), &unresolved).await;
        assert!(read_handover_parked_sessions(dir.path()).await.is_empty());
    }

    /// A session path whose parent cannot be canonicalized still files and clears under the plain
    /// spelling (the fallback records the failure instead of diverging silently).
    #[tokio::test]
    async fn a_park_for_an_unresolvable_path_still_round_trips_and_clears() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("no-such-dir").join("s.jsonl");
        let gone = gone.to_string_lossy().into_owned();
        record_handover_parked_session(dir.path(), &entry(&gone))
            .await
            .unwrap();
        assert_eq!(read_handover_parked_sessions(dir.path()).await.len(), 1);
        clear_handover_parked_session(dir.path(), &gone).await;
        assert!(read_handover_parked_sessions(dir.path()).await.is_empty());
    }

    #[tokio::test]
    async fn drops_an_entry_only_when_its_session_file_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("live.jsonl");
        std::fs::write(&live, "").unwrap();
        let live = live.to_string_lossy().into_owned();
        let gone = dir.path().join("gone.jsonl").to_string_lossy().into_owned();
        let store = FileHandoverParkedStore::new(dir.path());
        record_handover_parked_session(dir.path(), &entry(&live))
            .await
            .unwrap();
        record_handover_parked_session(dir.path(), &entry(&gone))
            .await
            .unwrap();
        store.drop_if_file_gone(&live).await;
        store.drop_if_file_gone(&gone).await;
        let left: Vec<String> = store
            .read()
            .await
            .into_iter()
            .map(|parked| parked.session_path)
            .collect();
        assert_eq!(left, vec![live]);
    }

    fn claimed_of(dir: &Path, session_path: &str) -> PathBuf {
        claimed_file(&entry_file(dir, session_path))
    }

    // Re-review MEDIUM 1: the claim compares typed records, so a stored park carrying a field this version does not
    // know is still the park the pass read.
    #[tokio::test]
    async fn a_stored_park_with_a_field_this_version_does_not_know_is_still_claimed() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_raw(
            dir.path(),
            "/future.jsonl",
            &json!({"sessionPath":"/future.jsonl","retainOnDisconnect":true,"hologram":{"depth":3}}),
        );
        let read = read_handover_parked_sessions(dir.path()).await;
        assert_eq!(read.len(), 1);
        assert!(claim_handover_parked_session(dir.path(), &read[0]).await);
        assert!(!file.exists());
    }

    // Re-review MEDIUM 1: a park written again with other launch choices since the read is not claimed from the
    // stale read.
    #[tokio::test]
    async fn a_stored_park_rewritten_with_other_choices_is_not_claimed() {
        let dir = tempfile::tempdir().unwrap();
        let mut parked = entry("/w/s.jsonl");
        record_handover_parked_session(dir.path(), &parked)
            .await
            .unwrap();
        let read = read_handover_parked_sessions(dir.path()).await.remove(0);
        parked.thinking_level = Some("high".into());
        record_handover_parked_session(dir.path(), &parked)
            .await
            .unwrap();
        assert!(!claim_handover_parked_session(dir.path(), &read).await);
        assert_eq!(
            read_handover_parked_sessions(dir.path()).await,
            vec![parked]
        );
    }

    #[tokio::test]
    async fn a_park_an_explicit_close_cleared_after_the_read_is_not_claimed() {
        let dir = tempfile::tempdir().unwrap();
        let parked = entry("/w/s.jsonl");
        record_handover_parked_session(dir.path(), &parked)
            .await
            .unwrap();
        clear_handover_parked_session(dir.path(), "/w/s.jsonl").await;
        assert!(!claim_handover_parked_session(dir.path(), &parked).await);
    }

    // Re-review MEDIUM 2: a claimed park is set aside, not deleted, so it is still a park for the next host until
    // the claim ends.
    #[tokio::test]
    async fn a_claimed_park_stays_a_park_until_the_claim_ends() {
        let dir = tempfile::tempdir().unwrap();
        let parked = entry("/c.jsonl");
        record_handover_parked_session(dir.path(), &parked)
            .await
            .unwrap();
        assert!(claim_handover_parked_session(dir.path(), &parked).await);
        assert!(!file_of(dir.path(), "/c.jsonl").exists());
        assert_eq!(
            read_handover_parked_sessions(dir.path()).await,
            vec![parked.clone()]
        );
        // The host died here: the next one reads the claimed park, claims it again and ends the claim.
        assert!(claim_handover_parked_session(dir.path(), &parked).await);
        finish_handover_parked_claim(dir.path(), "/c.jsonl").await;
        assert!(read_handover_parked_sessions(dir.path()).await.is_empty());
    }

    // senpi#4791 review: the reopen rechecks only the park it is restoring, against that park's own file; another
    // park's corrupt file is not even opened, and a vanished park is None.
    #[tokio::test]
    async fn read_one_park_reads_only_that_park_and_holds_a_claimed_one_as_a_park() {
        let dir = tempfile::tempdir().unwrap();
        let parked = entry("/one.jsonl");
        let claimed = entry("/two.jsonl");
        record_handover_parked_session(dir.path(), &parked)
            .await
            .unwrap();
        record_handover_parked_session(dir.path(), &claimed)
            .await
            .unwrap();
        let broken = file_of(dir.path(), "/broken.jsonl");
        std::fs::write(&broken, "{ not json").unwrap();
        assert_eq!(
            read_handover_parked_session(dir.path(), "/one.jsonl").await,
            Some(parked.clone())
        );
        // Reading one park never even opens another park's file, so a corrupt one stays for the full read to drop.
        assert!(broken.exists());
        assert!(claim_handover_parked_session(dir.path(), &claimed).await);
        assert_eq!(
            read_handover_parked_session(dir.path(), "/two.jsonl").await,
            Some(claimed)
        );
        assert_eq!(
            read_handover_parked_session(dir.path(), "/missing.jsonl").await,
            None
        );
        clear_handover_parked_session(dir.path(), "/one.jsonl").await;
        assert_eq!(
            read_handover_parked_session(dir.path(), "/one.jsonl").await,
            None
        );
    }

    #[tokio::test]
    async fn restoring_a_claimed_park_puts_it_back_as_a_park() {
        let dir = tempfile::tempdir().unwrap();
        let parked = entry("/r.jsonl");
        record_handover_parked_session(dir.path(), &parked)
            .await
            .unwrap();
        assert!(claim_handover_parked_session(dir.path(), &parked).await);
        restore_handover_parked_claim(dir.path(), "/r.jsonl").await;
        assert!(file_of(dir.path(), "/r.jsonl").exists());
        assert!(!claimed_of(dir.path(), "/r.jsonl").exists());
        assert_eq!(
            read_handover_parked_sessions(dir.path()).await,
            vec![parked]
        );
    }

    // Re-review MEDIUM 2: an explicit close during the reopen removes the claimed park, so the restore after a failed
    // open cannot revive it.
    #[tokio::test]
    async fn an_explicit_close_removes_a_claimed_park_so_a_restore_cannot_revive_it() {
        let dir = tempfile::tempdir().unwrap();
        let parked = entry("/closed.jsonl");
        record_handover_parked_session(dir.path(), &parked)
            .await
            .unwrap();
        assert!(claim_handover_parked_session(dir.path(), &parked).await);
        clear_handover_parked_session(dir.path(), "/closed.jsonl").await;
        restore_handover_parked_claim(dir.path(), "/closed.jsonl").await;
        assert!(read_handover_parked_sessions(dir.path()).await.is_empty());
        assert!(!file_of(dir.path(), "/closed.jsonl").exists());
    }

    #[tokio::test]
    async fn a_park_written_again_during_the_claim_replaces_the_claimed_one_on_restore() {
        let dir = tempfile::tempdir().unwrap();
        let mut parked = entry("/again.jsonl");
        record_handover_parked_session(dir.path(), &parked)
            .await
            .unwrap();
        assert!(claim_handover_parked_session(dir.path(), &parked).await);
        parked.thinking_level = Some("high".into());
        record_handover_parked_session(dir.path(), &parked)
            .await
            .unwrap();
        restore_handover_parked_claim(dir.path(), "/again.jsonl").await;
        assert!(!claimed_of(dir.path(), "/again.jsonl").exists());
        assert_eq!(
            read_handover_parked_sessions(dir.path()).await,
            vec![parked]
        );
    }

    // senpi#7776: a live park with no work becomes the plain park an idle sweep leaves: no `live` flag, on disk too.
    #[tokio::test]
    async fn a_live_park_without_work_is_rewritten_as_a_plain_park() {
        let dir = tempfile::tempdir().unwrap();
        let mut parked = entry("/w/live.jsonl");
        parked.live = Some(true);
        record_handover_parked_session(dir.path(), &parked)
            .await
            .unwrap();
        let read = read_handover_parked_sessions(dir.path()).await.remove(0);
        assert_eq!(read.live, Some(true));
        assert!(park_without_work(dir.path(), &read).await);
        assert_eq!(
            read_handover_parked_sessions(dir.path()).await,
            vec![HandoverParkedEntry {
                live: None,
                ..parked
            }]
        );
        let text = std::fs::read_to_string(file_of(dir.path(), "/w/live.jsonl")).unwrap();
        assert!(
            !text.contains("\"live\""),
            "a plain park carries no flag: {text}"
        );
    }

    // A park written again, or removed by an explicit close, since the watch read it is not the park to rewrite.
    #[tokio::test]
    async fn a_park_that_changed_since_the_read_is_not_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let mut parked = entry("/w/changed.jsonl");
        parked.live = Some(true);
        record_handover_parked_session(dir.path(), &parked)
            .await
            .unwrap();
        let read = read_handover_parked_sessions(dir.path()).await.remove(0);
        parked.thinking_level = Some("high".into());
        record_handover_parked_session(dir.path(), &parked)
            .await
            .unwrap();
        assert!(!park_without_work(dir.path(), &read).await);
        assert_eq!(
            read_handover_parked_sessions(dir.path()).await,
            vec![parked]
        );
        clear_handover_parked_session(dir.path(), "/w/changed.jsonl").await;
        assert!(!park_without_work(dir.path(), &read).await);
        assert!(read_handover_parked_sessions(dir.path()).await.is_empty());
    }

    // The comparison is on typed records: a stored park with a field this version does not know is still the park read.
    #[tokio::test]
    async fn a_park_with_a_field_this_version_does_not_know_is_still_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_raw(
            dir.path(),
            "/future.jsonl",
            &json!({"sessionPath":"/future.jsonl","retainOnDisconnect":true,"live":true,"hologram":{"depth":3}}),
        );
        let read = read_handover_parked_sessions(dir.path()).await;
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].live, Some(true));
        assert!(park_without_work(dir.path(), &read[0]).await);
        assert_eq!(
            read_handover_parked_sessions(dir.path()).await[0].live,
            None
        );
        assert!(file.exists());
    }

    // A claimed park a host left behind when it died mid-reopen is rewritten as the plain park, and its claim ends.
    #[tokio::test]
    async fn a_claimed_park_without_work_becomes_a_plain_park_and_its_claim_ends() {
        let dir = tempfile::tempdir().unwrap();
        let mut parked = entry("/w/claimed.jsonl");
        parked.live = Some(true);
        record_handover_parked_session(dir.path(), &parked)
            .await
            .unwrap();
        assert!(claim_handover_parked_session(dir.path(), &parked).await);
        assert!(!file_of(dir.path(), "/w/claimed.jsonl").exists());
        let read = read_handover_parked_sessions(dir.path()).await.remove(0);
        assert!(park_without_work(dir.path(), &read).await);
        assert!(!claimed_of(dir.path(), "/w/claimed.jsonl").exists());
        assert!(file_of(dir.path(), "/w/claimed.jsonl").exists());
        assert_eq!(
            read_handover_parked_sessions(dir.path()).await,
            vec![HandoverParkedEntry {
                live: None,
                ..parked
            }]
        );
    }

    #[test]
    fn retry_fallback_shape_is_validated() {
        let ok = json!({"modelFallback":true,"fallbackChains":{"a":["b"]}});
        assert_eq!(retry_fallback_error(Some(&ok)), None);
        assert_eq!(retry_fallback_error(None), None);
        for good in [
            json!({"modelFallback":true,"fallbackChains":{"a":["b"]},"modelConfigFallback":true}),
            json!({"modelFallback":true,"fallbackChains":{},"modelConfigFallback":false}),
        ] {
            assert_eq!(retry_fallback_error(Some(&good)), None, "{good}");
        }
        for bad in [
            json!(null),
            json!([]),
            json!({"modelFallback":"yes","fallbackChains":{}}),
            json!({"modelFallback":true,"fallbackChains":[]}),
            json!({"modelFallback":true,"fallbackChains":{"a":[" "]}}),
            json!({"modelFallback":true,"fallbackChains":{" ":["a"]}}),
            json!({"modelFallback":true,"fallbackChains":{},"modelConfigFallback":"yes"}),
        ] {
            assert!(retry_fallback_error(Some(&bad)).is_some(), "{bad}");
        }
        let too_many: serde_json::Map<String, Value> = (0..33)
            .map(|index| (format!("k{index}"), json!(["a"])))
            .collect();
        assert_eq!(
            retry_fallback_error(Some(
                &json!({"modelFallback":true,"fallbackChains":too_many})
            ))
            .as_deref(),
            Some("retryFallback allows at most 32 chains.")
        );
        let long_chain = vec!["a"; 33];
        assert_eq!(
            retry_fallback_error(Some(
                &json!({"modelFallback":true,"fallbackChains":{"k":long_chain}})
            ))
            .as_deref(),
            Some("retryFallback allows at most 32 entries per chain.")
        );
    }
}
