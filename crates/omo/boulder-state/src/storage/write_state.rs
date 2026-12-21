//! Writing and lifecycle transitions of the state document (`storage/write-state.ts`).

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

use crate::error::BoulderStateError;
use crate::js::{Js, JsObj};
use crate::records::BoulderState;
use crate::shared::{
    find_work, get_elapsed_ms, normalize_session_id, project_work_to_mirror, restore_demoted_work,
    spread_array, spread_or_empty, works_by_id,
};
use crate::storage::path::get_boulder_file_path;
use crate::storage::plan_progress::get_plan_name;
use crate::storage::read_state::{read_boulder_state, work_docs};
use crate::time::now_iso_string;
use crate::types::{BoulderWorkInput, CompleteBoulderInput, WorkOwner};

const GITIGNORE_CONTENT: &str = "*\n!/rules/\n!/rules/**\n";

/// Temp names to try before giving up on leftovers from reused pids.
const TEMPORARY_NAME_ATTEMPTS: u64 = 16;

pub fn try_write_boulder_state(directory: &Path, state: &BoulderState) -> bool {
    write_boulder_state(directory, state).is_ok()
}

pub fn try_clear_boulder_state(directory: &Path) -> bool {
    clear_boulder_state(directory).is_ok()
}

/// Persist `state` as `JSON.stringify(state, null, 2)`, first syncing the active work
/// entry from the root mirror. Creating `.omo/` also writes its self-ignoring
/// `.gitignore`.
///
/// The document is replaced through a temp file and a rename, so a failed write (a full
/// disk) leaves the previous `boulder.json` byte for byte.
pub fn write_boulder_state(
    directory: &Path,
    state: &BoulderState,
) -> Result<(), BoulderStateError> {
    let path = get_boulder_file_path(directory);
    let write_error = |path: &Path| {
        let path = path.to_path_buf();
        move |source| BoulderStateError::Write { path, source }
    };
    if let Some(dir) = path.parent()
        && !dir.exists()
    {
        std::fs::create_dir_all(dir).map_err(write_error(dir))?;
        let gitignore = dir.join(".gitignore");
        std::fs::write(&gitignore, GITIGNORE_CONTENT).map_err(write_error(&gitignore))?;
    }

    let mut state_to_write = state.doc.clone();
    let active_work_id = state_to_write.field("active_work_id");
    if state_to_write.field("works").truthy() && active_work_id.truthy() {
        let key = active_work_id.to_js_string();
        if let Some(active_work) = state_to_write
            .get_obj("works")
            .and_then(|works| works.get_obj(&key))
        {
            let synced =
                sync_work_from_mirror(&state_to_write, active_work.clone()).ok_or_else(|| {
                    BoulderStateError::InvalidShape {
                        path: path.clone(),
                        reason: "`session_ids` of the state is not an array",
                    }
                })?;
            let mut works = state_to_write.field("works").spread();
            works.set(&key, Js::Object(synced));
            state_to_write.set("works", Js::Object(works));
        }
    }

    write_state_atomically(&path, state_to_write.stringify_pretty().as_bytes())
        .map_err(write_error(&path))
}

/// Writes through a temp file and a rename, so a failed write never leaves a truncated
/// `boulder.json`: the previous file survives byte for byte.
fn write_state_atomically(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_state_atomically_with(path, bytes, &write_temp_file, &remove_temp_file)
}

/// The production temp-file write: every byte, then flushed to the filesystem, so the
/// rename publishes a complete document or nothing at all.
fn write_temp_file(file: &mut std::fs::File, bytes: &[u8]) -> io::Result<()> {
    file.write_all(bytes)?;
    file.sync_all()
}

fn remove_temp_file(path: &Path) -> io::Result<()> {
    std::fs::remove_file(path)
}

/// [`write_state_atomically`] with the two fallible steps supplied, so a test can fail the
/// write part-way (a full disk) or the cleanup the way the real filesystem would.
fn write_state_atomically_with(
    path: &Path,
    bytes: &[u8],
    write_temp: &dyn Fn(&mut std::fs::File, &[u8]) -> io::Result<()>,
    remove_temp: &dyn Fn(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let (temporary, mut file) = create_temporary(path)?;
    let written = write_temp(&mut file, bytes);
    drop(file);
    match written.and_then(|()| replace_file(&temporary, path)) {
        Ok(()) => Ok(()),
        Err(error) => Err(cleanup_after_failure(error, &temporary, remove_temp)),
    }
}

/// Removes the temp file this attempt created, keeping the write error as the failure and
/// folding in the cleanup failure when the file could not be removed, so a leftover is
/// never reported as success. A temp file that is already gone is not a cleanup failure.
fn cleanup_after_failure(
    error: io::Error,
    temporary: &Path,
    remove_temp: &dyn Fn(&Path) -> io::Result<()>,
) -> io::Error {
    match remove_temp(temporary) {
        Ok(()) => error,
        Err(cleanup) if cleanup.kind() == io::ErrorKind::NotFound => error,
        // `kind()` is preserved so a full disk still reads as a full disk.
        Err(cleanup) => io::Error::new(
            error.kind(),
            format!(
                "{error}; the temporary file {} could not be removed: {cleanup}",
                temporary.display()
            ),
        ),
    }
}

/// Creates the temp file for one replace, exclusively.
///
/// `create_new` is `O_CREAT | O_EXCL`: a path that already exists — a leftover of a reused
/// pid, or a symlink someone planted — is never opened, so it can neither be truncated nor
/// followed. A taken name moves on to the next one instead of reusing it.
fn create_temporary(path: &Path) -> io::Result<(PathBuf, std::fs::File)> {
    let file_name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let mut last_error = None;
    for _ in 0..TEMPORARY_NAME_ATTEMPTS {
        match create_temporary_at(path, &file_name, next_temporary_nonce()) {
            Ok(created) => return Ok(created),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                last_error = Some(error);
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "no free temporary file name beside the boulder state",
        )
    }))
}

/// `<file>.<pid>.<nonce>.tmp`, beside the destination so the rename stays inside one
/// filesystem.
fn create_temporary_at(
    path: &Path,
    file_name: &str,
    nonce: u64,
) -> io::Result<(PathBuf, std::fs::File)> {
    let temporary = path.with_file_name(format!("{file_name}.{}.{nonce}.tmp", std::process::id()));
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    Ok((temporary, file))
}

fn next_temporary_nonce() -> u64 {
    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);
    NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed)
}

/// Replaces `to` with `from`.
///
/// `std::fs::rename` is `MoveFileExW(..., MOVEFILE_REPLACE_EXISTING)` on Windows, where it
/// fails while another process still holds the destination open without `FILE_SHARE_DELETE`
/// (editors, antivirus, `tail`) or while a delete of it is still pending. Those are
/// transient, so retry briefly. The destination is never removed first, because a failed
/// rename after a delete would leave no state file at all.
fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    // The retry budget is zero on every platform but Windows, where the destination may be
    // held open by another process for a moment.
    let attempts = if cfg!(windows) { 5 } else { 1 };
    let mut attempt: u32 = 0;
    loop {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(error) => {
                attempt += 1;
                let retryable = cfg!(windows)
                    && matches!(
                        error.kind(),
                        io::ErrorKind::PermissionDenied | io::ErrorKind::WouldBlock
                    );
                if !retryable || attempt >= attempts {
                    return Err(error);
                }
                std::thread::sleep(std::time::Duration::from_millis(10 * u64::from(attempt)));
            }
        }
    }
}

#[cfg(test)]
mod atomic_write_tests {
    use std::io;

    use crate::error::BoulderStateError;

    use super::{remove_temp_file, write_state_atomically_with};

    #[test]
    fn partial_temp_write_keeps_previous_state_and_removes_temporary_file() {
        // given
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("boulder.json");
        let previous = b"previous state, unchanged";
        std::fs::write(&path, previous).expect("seed previous state");

        // when
        let error = write_state_atomically_with(
            &path,
            b"replacement state",
            &|file, bytes| {
                std::io::Write::write_all(file, &bytes[..bytes.len() / 2])?;
                Err(io::Error::new(io::ErrorKind::StorageFull, "no space left"))
            },
            &remove_temp_file,
        )
        .expect_err("injected partial write must fail");

        // then
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        assert_eq!(std::fs::read(&path).expect("read previous state"), previous);
        let leftovers: Vec<String> = std::fs::read_dir(directory.path())
            .expect("read directory")
            .map(|entry| {
                entry
                    .expect("directory entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(leftovers, ["boulder.json"]);
        let reported = BoulderStateError::Write {
            path: path.clone(),
            source: error,
        };
        assert!(
            reported
                .to_string()
                .contains("Free disk space, then retry."),
            "{reported}"
        );
    }
}

fn sync_work_from_mirror(state: &JsObj, mut work: JsObj) -> Option<JsObj> {
    for key in [
        "active_plan",
        "plan_name",
        "status",
        "started_at",
        "ended_at",
        "elapsed_ms",
        "updated_at",
    ] {
        work.set(key, state.field(key));
    }
    let session_ids = spread_array(state.get("session_ids"))?;
    work.set("session_ids", Js::Value(Value::Array(session_ids)));
    work.set(
        "session_origins",
        spread_or_empty(&state.field("session_origins")),
    );
    work.set("agent", state.field("agent"));
    work.set("worktree_path", state.field("worktree_path"));
    work.set(
        "task_sessions",
        spread_or_empty(&state.field("task_sessions")),
    );
    Some(work)
}

/// Remove the state file; a missing file is success.
pub fn clear_boulder_state(directory: &Path) -> Result<(), BoulderStateError> {
    let path = get_boulder_file_path(directory);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(BoulderStateError::Remove { path, source }),
    }
}

/// `<slug>-<8 hex digits>`, where the slug is the lower-cased plan name with every run of
/// non `[a-z0-9]` characters collapsed to `-` (or `work` when nothing remains).
pub fn generate_work_id(plan_name: &str) -> String {
    let lowered = plan_name.trim().to_lowercase();
    let mut slug = String::with_capacity(lowered.len());
    for character in lowered.chars() {
        if character.is_ascii_lowercase() || character.is_ascii_digit() {
            slug.push(character);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "work" } else { slug };
    format!("{slug}-{:08x}", random_u32_below_max())
}

/// `Math.floor(Math.random() * 0xffffffff)`: uniform in `0..0xffffffff`.
fn random_u32_below_max() -> u32 {
    let mut hasher = RandomState::new().build_hasher();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    hasher.write_u128(nanos);
    let bits = hasher.finish();
    u32::try_from(bits % u64::from(u32::MAX)).unwrap_or_default()
}

fn new_work(
    work_id: &str,
    plan_path: &str,
    session_id: &str,
    owner: &WorkOwner,
    started_at: &str,
) -> JsObj {
    let mut work = JsObj::from_entries([
        ("work_id".to_string(), Js::string(work_id)),
        ("active_plan".to_string(), Js::string(plan_path)),
        (
            "plan_name".to_string(),
            Js::string(&get_plan_name(plan_path)),
        ),
        ("status".to_string(), Js::string("active")),
        ("started_at".to_string(), Js::string(started_at)),
        ("updated_at".to_string(), Js::string(started_at)),
        (
            "session_ids".to_string(),
            Js::Value(Value::Array(vec![Value::String(session_id.to_string())])),
        ),
        ("session_origins".to_string(), direct_origin(session_id)),
    ]);
    set_owner(&mut work, owner);
    work.set("task_sessions", Js::Object(JsObj::default()));
    work
}

fn direct_origin(session_id: &str) -> Js {
    Js::Object(JsObj::from_entries([(
        session_id.to_string(),
        Js::string("direct"),
    )]))
}

fn set_owner(target: &mut JsObj, owner: &WorkOwner) {
    if let Some(agent) = &owner.agent {
        target.set("agent", Js::string(agent));
    }
    if let Some(worktree_path) = &owner.worktree_path {
        target.set("worktree_path", Js::string(worktree_path));
    }
}

/// A fresh schema-v2 state with one active work for `plan_path`. Nothing is written.
pub fn create_boulder_state(plan_path: &str, session_id: &str, owner: &WorkOwner) -> BoulderState {
    let started_at = now_iso_string();
    let session_id = normalize_session_id(session_id);
    let work_id = generate_work_id(&get_plan_name(plan_path));
    let work = new_work(&work_id, plan_path, &session_id, owner, &started_at);
    let mut state = JsObj::from_entries([
        ("schema_version".to_string(), Js::int(2)),
        ("active_work_id".to_string(), Js::string(&work_id)),
        (
            "works".to_string(),
            Js::Object(JsObj::from_entries([(work_id.clone(), Js::Object(work))])),
        ),
        ("active_plan".to_string(), Js::string(plan_path)),
        ("started_at".to_string(), Js::string(&started_at)),
        ("status".to_string(), Js::string("active")),
        ("updated_at".to_string(), Js::string(&started_at)),
        (
            "session_ids".to_string(),
            Js::Value(Value::Array(vec![Value::String(session_id.clone())])),
        ),
        ("session_origins".to_string(), direct_origin(&session_id)),
        (
            "plan_name".to_string(),
            Js::string(&get_plan_name(plan_path)),
        ),
        ("task_sessions".to_string(), Js::Object(JsObj::default())),
    ]);
    set_owner(&mut state, owner);
    BoulderState::from_doc(state)
}

/// Make `work_id` the active work and persist; `Ok(None)` when there is no state or no
/// such work.
pub fn select_active_work(
    directory: &Path,
    work_id: &str,
) -> Result<Option<BoulderState>, BoulderStateError> {
    let Some(state) = read_boulder_state(directory)? else {
        return Ok(None);
    };
    let works = work_docs(&state.doc);
    let Some(selected_work) = find_work(&works, &Js::string(work_id)).cloned() else {
        return Ok(None);
    };
    let next_work = restore_demoted_work(&selected_work);
    let mut all_works = works_by_id(&works);
    all_works.set(work_id, Js::Object(next_work.clone()));
    let mut next_state = state.doc;
    next_state.set("schema_version", Js::int(2));
    next_state.set("active_work_id", Js::string(work_id));
    next_state.set("works", Js::Object(all_works));
    project_work_to_mirror(&mut next_state, &next_work);
    let next_state = BoulderState::from_doc(next_state);
    Ok(try_write_boulder_state(directory, &next_state).then_some(next_state))
}

/// Add a new active work for `input.plan_path` next to the existing works and persist;
/// `Ok(None)` when there is no state to add to.
pub fn add_boulder_work(
    directory: &Path,
    input: &BoulderWorkInput,
) -> Result<Option<BoulderState>, BoulderStateError> {
    let Some(state) = read_boulder_state(directory)? else {
        return Ok(None);
    };
    let work_id = generate_work_id(&get_plan_name(&input.plan_path));
    let started_at = input.started_at.clone().unwrap_or_else(now_iso_string);
    let session_id = normalize_session_id(&input.session_id);
    let next_work = new_work(
        &work_id,
        &input.plan_path,
        &session_id,
        &input.owner,
        &started_at,
    );

    let mut works = works_by_id(&work_docs(&state.doc));
    works.set(&work_id, Js::Object(next_work.clone()));
    let mut next_state = state.doc;
    next_state.set("schema_version", Js::int(2));
    next_state.set("works", Js::Object(works));
    next_state.set("active_work_id", Js::string(&work_id));
    project_work_to_mirror(&mut next_state, &next_work);
    let next_state = BoulderState::from_doc(next_state);
    Ok(try_write_boulder_state(directory, &next_state).then_some(next_state))
}

/// Where a work lives inside the document.
pub(crate) enum WorkSlot {
    /// Under this key of the `works` map.
    Stored(String),
    /// Synthesised from a legacy (pre-v2) root mirror.
    Legacy(JsObj),
}

/// `state.works?.[workId] ?? getBoulderWorks(state).find((w) => w.work_id === workId)`.
pub(crate) fn locate_work(state: &JsObj, work_id: &Js) -> Option<WorkSlot> {
    let key = work_id.to_js_string();
    if let Some(works) = state.get_obj("works") {
        if works.get_obj(&key).is_some() {
            return Some(WorkSlot::Stored(key));
        }
        return works
            .iter()
            .find(|(_, work)| {
                work.as_object()
                    .is_some_and(|work| work.field("work_id").strict_eq(work_id))
            })
            .map(|(key, _)| WorkSlot::Stored(key.to_string()));
    }
    work_docs(state)
        .into_iter()
        .find(|work| work.field("work_id").strict_eq(work_id))
        .map(WorkSlot::Legacy)
}

/// Mark a work completed (default: the active work) and persist. An already completed
/// work with `ended_at` and `elapsed_ms` is returned unchanged without writing.
pub fn complete_boulder(
    directory: &Path,
    input: &CompleteBoulderInput,
) -> Result<Option<BoulderState>, BoulderStateError> {
    let Some(state) = read_boulder_state(directory)? else {
        return Ok(None);
    };
    let mut doc = state.doc;
    let target_work_id = match &input.work_id {
        Some(work_id) => Js::string(work_id),
        None => doc.field("active_work_id"),
    };
    if !target_work_id.truthy() {
        return Ok(None);
    }
    let Some(slot) = locate_work(&doc, &target_work_id) else {
        return Ok(None);
    };
    let mut work = match &slot {
        WorkSlot::Stored(key) => doc
            .get_obj("works")
            .and_then(|works| works.get_obj(key))
            .cloned()
            .unwrap_or_default(),
        WorkSlot::Legacy(work) => work.clone(),
    };

    let already_complete = work.get_str("status") == Some("completed")
        && !matches!(work.field("ended_at"), Js::Undefined)
        && !matches!(work.field("elapsed_ms"), Js::Undefined);
    if already_complete {
        return Ok(Some(BoulderState::from_doc(doc)));
    }

    let ended_at = input.ended_at.clone().unwrap_or_else(now_iso_string);
    let elapsed = get_elapsed_ms(work.get("started_at"), &ended_at);
    work.set("ended_at", Js::string(&ended_at));
    work.set("elapsed_ms", elapsed);
    work.set("status", Js::string("completed"));
    work.set("updated_at", Js::string(&now_iso_string()));

    if let WorkSlot::Stored(key) = &slot
        && let Some(works) = doc.get_obj_mut("works")
    {
        works.set(key, Js::Object(work.clone()));
    }
    if doc.field("active_work_id").strict_eq(&target_work_id) {
        project_work_to_mirror(&mut doc, &work);
    }
    let state = BoulderState::from_doc(doc);
    Ok(try_write_boulder_state(directory, &state).then_some(state))
}
