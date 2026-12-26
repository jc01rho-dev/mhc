//! Retained sessions parked on this endpoint and not loaded (senpi `modes/rpc/session-router-dormant.ts` and
//! `session-dormant-handles.ts`, senpi#7609): a restart's park, an idle-sweep park, an unload, and an inherited live
//! park the restore has not reopened yet all end here alike. `list_sessions` keeps listing each one as a `dormant`
//! row, so a client that finds sessions through the listing still reaches it.
//!
//! Two guarantees the listing shape carries:
//! - A retired session is never a dormant row, and its stale park is dropped where the parks are read (senpi#8094).
//!   A park whose retirement marker is UNREADABLE refuses the listing typed (`retirement_marker_unavailable`); any
//!   other failure to read one park (its session file unreadable) only leaves that park out, logged and never woken
//!   unproven, so the other parks are still listed (senpi#8102).
//! - A listing is one snapshot: [`listable_parks`] reads the parks and their files, and [`dormant_rows`] merges them
//!   with the loaded rows the listing publishes in one synchronous step. A session whose open registers while the
//!   parks are read (the restore's, a client's wake) is therefore listed once, by its loaded row (senpi#7615).
use crate::host_handover_parked::{
    HandoverParkedEntry, clear_parked_session_if_unchanged, read_handover_parked_sessions,
};
use crate::session_path_key::canonical_session_path;
use maho_core::session_retirement::{RetirementFault, read_session_retirement};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// `faults: "throw" | "skip"`: whether a park whose retirement cannot be read refuses the caller (the listing
/// answers it typed) or is only left out (the wake paths, which must not fail on one park).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParkFaults {
    Throw,
    Skip,
}

/// A park with its session file on disk, read ahead of the listing that decides whether it is dormant.
#[derive(Clone, Debug, PartialEq)]
pub struct ListablePark {
    pub park: HandoverParkedEntry,
    pub mtime_ms: f64,
    /// The session header's `timestamp` in ISO 8601, when it names a valid one: the creation time, never a rehost.
    pub created_at: Option<String>,
}

/// Why one park could not be judged as kept or retired.
#[derive(Debug)]
enum ParkFault {
    /// The retirement marker (or the store) could not be read: typed, and the listing answers it.
    Retirement(Box<RetirementFault>),
    /// The park's own session file could not be read, so its durable id is unknown: left out, logged.
    Unreadable(String),
}

/// What one read of a park's session header found (senpi `inspectPark`).
struct InspectedPark {
    /// The durable id the file names (the park's own when the file names none), when that session is retired.
    retired_id: Option<String>,
    /// The header's creation time, never the rehost time.
    created_at: Option<String>,
}

/// The two header fields a listing reads (senpi `ListedHeader`, senpi#8730): the file version they were read at,
/// the durable id and the creation timestamp. Never a park, writer verdict or retirement.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ListedHeader {
    version: String,
    id: String,
    timestamp: Option<String>,
}

/// One host's listing headers across polls (senpi `listedHeaders`, senpi#8730), keyed by the park's session path.
/// Each listing replaces the map so removed sessions do not accumulate on a long-lived host.
#[derive(Clone, Debug, Default)]
pub struct ListedHeaderCache {
    headers: BTreeMap<String, ListedHeader>,
    header_reads: usize,
}

impl ListedHeaderCache {
    /// How many session headers this cache read from disk: a listing of unchanged files reads none.
    pub fn header_reads(&self) -> usize {
        self.header_reads
    }
}

/// The session header a park's listing check uses (senpi `sessionHeaderFromFile`'s id and timestamp).
struct ParkHeader {
    id: String,
    timestamp: Option<String>,
}

/// The headers one listing poll reads against: the previous poll's headers and the ones this poll keeps.
struct ListingHeaders<'a> {
    previous: &'a BTreeMap<String, ListedHeader>,
    next: &'a mut BTreeMap<String, ListedHeader>,
    reads: usize,
}

fn park_header_of(header: &serde_json::Value) -> Option<ParkHeader> {
    Some(ParkHeader {
        id: header["id"].as_str()?.to_owned(),
        timestamp: header["timestamp"].as_str().map(str::to_owned),
    })
}

/// The version a listing compares a session file by: a different inode, size, modification or change time is a
/// different file, so its header is read again (senpi `listingHeader`'s dev:ino:size:mtimeNs:ctimeNs, senpi#8730).
#[cfg(unix)]
fn file_version(_path: &str, metadata: &std::fs::Metadata) -> std::io::Result<String> {
    use std::os::unix::fs::MetadataExt;
    Ok(format!(
        "{}:{}:{}:{}:{}:{}:{}",
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec()
    ))
}

/// Stable `std::fs::Metadata` has no file index on Windows, so the volume and index come from an open handle.
#[cfg(windows)]
fn file_version(path: &str, metadata: &std::fs::Metadata) -> std::io::Result<String> {
    use std::os::windows::fs::MetadataExt;
    let (volume, index) = maho_machine_ops::windows_file_id(&std::fs::File::open(path)?)?;
    Ok(format!(
        "{volume}:{index}:{}:{}:{}",
        metadata.file_size(),
        metadata.last_write_time(),
        metadata.creation_time()
    ))
}

#[cfg(not(any(unix, windows)))]
fn file_version(_path: &str, metadata: &std::fs::Metadata) -> std::io::Result<String> {
    Ok(metadata.len().to_string())
}

/// The header of `path` for a listing (senpi `listingHeader`, senpi#8730): a file whose version matches the
/// previous listing's reuses that header once it is still readable, and anything else reads the transcript again.
fn listing_header(
    path: &str,
    listing: &mut ListingHeaders<'_>,
) -> std::io::Result<Option<ParkHeader>> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() {
        return Ok(None);
    }
    let version = file_version(path, &metadata)?;
    if let Some(previous) = listing
        .previous
        .get(path)
        .filter(|previous| previous.version == version)
        .cloned()
    {
        // The cached header still stands only while the file stays readable (senpi `access(path, R_OK)`).
        std::fs::File::open(path)?;
        listing.next.insert(path.to_owned(), previous.clone());
        return Ok(Some(ParkHeader {
            id: previous.id,
            timestamp: previous.timestamp,
        }));
    }
    listing.reads += 1;
    let Some(header) = maho_core::foreign_session_holders::session_header_from_file(path)?
        .and_then(|header| park_header_of(&header))
    else {
        return Ok(None);
    };
    listing.next.insert(
        path.to_owned(),
        ListedHeader {
            version,
            id: header.id.clone(),
            timestamp: header.timestamp.clone(),
        },
    );
    Ok(Some(header))
}

/// senpi `inspectPark` (senpi#16767): the header read for retirement also supplies the creation time. A park whose
/// file cannot be read is a fault of its own, never a silent "no id": the listing leaves that park out, logged, and
/// never wakes it unproven (senpi#8102).
fn inspect_park(
    agent_dir: Option<&Path>,
    park: &HandoverParkedEntry,
    listing: Option<&mut ListingHeaders<'_>>,
) -> Result<InspectedPark, ParkFault> {
    let header = match listing {
        Some(listing) => match listing_header(&park.session_path, listing) {
            Ok(header) => header,
            Err(error) => return Err(ParkFault::Unreadable(error.to_string())),
        },
        None => {
            match maho_core::foreign_session_holders::session_header_from_file(&park.session_path) {
                Ok(header) => header.and_then(|header| park_header_of(&header)),
                Err(error) => return Err(ParkFault::Unreadable(error.to_string())),
            }
        }
    };
    let id = header
        .as_ref()
        .map(|header| header.id.clone())
        .or_else(|| park.durable_session_id.clone());
    if let (Some(agent_dir), Some(id)) = (agent_dir, id) {
        match read_session_retirement(agent_dir, &id) {
            Ok(Some(_)) => {
                return Ok(InspectedPark {
                    retired_id: Some(id),
                    created_at: None,
                });
            }
            Ok(None) => {}
            Err(fault) => return Err(ParkFault::Retirement(Box::new(fault))),
        }
    }
    let created_at = header
        .as_ref()
        .and_then(|header| header.timestamp.as_deref())
        .and_then(|timestamp| chrono::DateTime::parse_from_rfc3339(timestamp).ok())
        .map(|created| {
            created
                .with_timezone(&chrono::Utc)
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        });
    Ok(InspectedPark {
        retired_id: None,
        created_at,
    })
}

fn kept_closed(park: &HandoverParkedEntry, why: &str) {
    maho_core::output_guard::maho_write_stderr(&format!(
        "senpi rpc kept parked session {} closed: {why}\n",
        park.session_path
    ));
}

/// Every park a listing may name as dormant, with its session file read. A retired session's park is stale, so it
/// is cleared here, where the listing and both wake paths read parks (senpi#8094). With `listing_headers`, the
/// headers a listing read are kept for the next poll and reused while the session file's version holds (senpi#8730).
pub async fn listable_parks(
    daemon_dir: Option<&Path>,
    agent_dir: Option<&Path>,
    draining: bool,
    faults: ParkFaults,
    listing_headers: Option<&std::sync::Mutex<ListedHeaderCache>>,
) -> Result<Vec<ListablePark>, RetirementFault> {
    let previous = listing_headers.map_or_else(BTreeMap::new, |cache| {
        cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .headers
            .clone()
    });
    let Some(daemon_dir) = daemon_dir.filter(|_| !draining) else {
        if let Some(cache) = listing_headers {
            cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .headers
                .clear();
        }
        return Ok(Vec::new());
    };
    let mut listable = Vec::new();
    let mut next = BTreeMap::new();
    let listing_reads = {
        let mut listing = ListingHeaders {
            previous: &previous,
            next: &mut next,
            reads: 0,
        };
        let cache_listing = listing_headers.is_some();
        for park in read_handover_parked_sessions(daemon_dir).await {
            let created_at = match inspect_park(
                agent_dir,
                &park,
                if cache_listing {
                    Some(&mut listing)
                } else {
                    None
                },
            ) {
                Ok(InspectedPark {
                    retired_id: Some(_id),
                    ..
                }) => {
                    // Only while the record on disk is still the one read: an explicit reopen that re-recorded the
                    // session in between keeps its new record (senpi#8094 review).
                    clear_parked_session_if_unchanged(daemon_dir, &park).await;
                    continue;
                }
                Ok(InspectedPark { created_at, .. }) => created_at,
                Err(ParkFault::Retirement(fault)) if faults == ParkFaults::Throw => {
                    return Err(*fault);
                }
                Err(ParkFault::Retirement(fault)) => {
                    kept_closed(&park, &format!("{} {}", fault.code(), fault.detail()));
                    continue;
                }
                Err(ParkFault::Unreadable(why)) => {
                    kept_closed(&park, &why);
                    continue;
                }
            };
            let Ok(file) = std::fs::metadata(&park.session_path) else {
                continue;
            };
            if !file.is_file() {
                continue;
            }
            let mtime_ms = file
                .modified()
                .ok()
                .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0.0, |since| since.as_secs_f64() * 1000.0);
            listable.push(ListablePark {
                park,
                mtime_ms,
                created_at,
            });
        }
        listing.reads
    };
    if let Some(cache) = listing_headers {
        let mut stored = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        stored.headers = next;
        stored.header_reads += listing_reads;
    }
    Ok(listable)
}

/// The keys the dormant handles are bound under: one key for every spelling of one file.
fn path_key(session_path: &str) -> PathBuf {
    canonical_session_path(Path::new(session_path))
}

/// The handles a generation gave the parked sessions it lists (senpi `session-dormant-handles.ts`): a parked
/// session's row names a handle reserved from the registry, and the open that loads it uses that handle, so the
/// session a client listed keeps the handle it was listed under. A handle serves one open: once that open ends the
/// binding is gone and the handle is never handed out again.
#[derive(Debug, Default)]
pub struct DormantHandles {
    by_path: BTreeMap<PathBuf, Bound>,
    by_handle: BTreeMap<String, PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Bound {
    handle: String,
    /// Opening and removing a park are mutually exclusive (senpi#8554).
    state: BoundState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoundState {
    Listed,
    Opening,
    Closing,
}

/// What [`DormantHandles::claim_close`] answered for a listed handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DormantCloseClaim {
    /// This close holds the listing until [`DormantHandles::finish_close`].
    Claimed,
    /// An open of the park is in flight: `session_busy`.
    Busy,
    /// Another close holds it, or the handle no longer names this park: `session_closing`.
    Closing,
}

/// An unloaded park a `close_session` / `unload_session` names by its listed handle, and the registry rows read with
/// it (senpi `DormantEnd`): the command ends the park without starting its runtime.
#[derive(Clone, Debug)]
pub struct DormantEnd {
    pub path: PathBuf,
    pub park: HandoverParkedEntry,
    pub rows: Vec<Value>,
}

impl DormantHandles {
    fn bind(&mut self, key: PathBuf, handle: String) {
        self.by_handle.insert(handle.clone(), key.clone());
        self.by_path.insert(
            key,
            Bound {
                handle,
                state: BoundState::Listed,
            },
        );
    }

    /// An open of `session_path` starts (senpi `openUnderDormantHandle`): `false` when a close holds its listing,
    /// which refuses the open `session_closing`.
    pub fn begin_open(&mut self, session_path: &str) -> bool {
        match self.by_path.get_mut(&path_key(session_path)) {
            Some(bound) if bound.state == BoundState::Closing => false,
            Some(bound) => {
                bound.state = BoundState::Opening;
                true
            }
            None => true,
        }
    }

    /// senpi `dormantClosing`: a close holds the listing of `session_path`.
    pub fn closing(&self, session_path: &str) -> bool {
        self.by_path
            .get(&path_key(session_path))
            .is_some_and(|bound| bound.state == BoundState::Closing)
    }

    /// senpi `claimDormantClose`: reserve the listing of `session_path` under `handle` against a concurrent open or a
    /// second close. Only a completed close consumes the handle.
    pub fn claim_close(&mut self, session_path: &str, handle: &str) -> DormantCloseClaim {
        match self.by_path.get_mut(&path_key(session_path)) {
            Some(bound) if bound.handle == handle && bound.state == BoundState::Listed => {
                bound.state = BoundState::Closing;
                DormantCloseClaim::Claimed
            }
            Some(bound) if bound.handle == handle && bound.state == BoundState::Opening => {
                DormantCloseClaim::Busy
            }
            _ => DormantCloseClaim::Closing,
        }
    }

    /// The close [`Self::claim_close`] admitted ended: a cleared park forgets its handle, any other outcome lists it
    /// again under the same handle.
    pub fn finish_close(&mut self, session_path: &str, handle: &str, cleared: bool) {
        let key = path_key(session_path);
        let Some(bound) = self.by_path.get_mut(&key) else {
            return;
        };
        if bound.handle != handle {
            return;
        }
        if cleared {
            self.by_path.remove(&key);
            self.by_handle.remove(handle);
        } else {
            bound.state = BoundState::Listed;
        }
    }

    /// The handle `session_path` is listed under, when the listing bound one; a wake an open under it keeps. Public
    /// so the host does not have to reserve a second one for the same parked session.
    pub fn listed_handle(&self, session_path: &str) -> Option<String> {
        self.by_path
            .get(&path_key(session_path))
            .map(|bound| bound.handle.clone())
    }

    /// The handle a dormant row of `session_path` is listed under, the one an open in flight loads it under
    /// included; `None` when the registry refused a reservation.
    pub fn handle_for(
        &mut self,
        session_path: &str,
        reserve: impl FnOnce() -> Option<String>,
    ) -> Option<String> {
        self.handle_for_key(path_key(session_path), reserve)
    }

    /// [`Self::handle_for`] under the canonical path a listing already resolved (senpi#8730), so the handle
    /// reservation does not resolve it a second time.
    pub fn handle_for_key(
        &mut self,
        key: PathBuf,
        reserve: impl FnOnce() -> Option<String>,
    ) -> Option<String> {
        if let Some(bound) = self.by_path.get(&key) {
            return Some(bound.handle.clone());
        }
        let handle = reserve()?;
        self.bind(key, handle.clone());
        Some(handle)
    }

    /// The session path a listed handle names, while that binding stands.
    pub fn path_of(&self, handle: &str) -> Option<&Path> {
        self.by_handle.get(handle).map(PathBuf::as_path)
    }

    /// The open of `session_path` ended, loaded or refused: the binding goes and the handle is never handed out
    /// again.
    pub fn release_path(&mut self, session_path: &str) {
        let key = path_key(session_path);
        if let Some(bound) = self.by_path.remove(&key) {
            self.by_handle.remove(&bound.handle);
        }
    }
}

/// `clearRetiredParks`: `retire_session` drops the park of the session it retired at once, whichever path spelling
/// the park was recorded under (it is matched by the id its file names), so no listing or wake reads it again.
pub async fn clear_retired_parks(
    daemon_dir: Option<&Path>,
    agent_dir: Option<&Path>,
    durable_session_id: &str,
) {
    let (Some(daemon_dir), Some(agent_dir)) = (daemon_dir, agent_dir) else {
        return;
    };
    for park in read_handover_parked_sessions(daemon_dir).await {
        // A park whose retirement cannot be read here is not this one's to clear; the listing reports it.
        if matches!(
            inspect_park(Some(agent_dir), &park, None),
            Ok(InspectedPark { retired_id: Some(id), .. }) if id == durable_session_id
        ) {
            clear_parked_session_if_unchanged(daemon_dir, &park).await;
        }
    }
}

fn park_context(park: &HandoverParkedEntry) -> Value {
    let base: BTreeMap<String, String> = park
        .session_context
        .as_ref()
        .and_then(Value::as_object)
        .map(|context| {
            context
                .iter()
                .filter_map(|(key, value)| {
                    value.as_str().map(|value| (key.clone(), value.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default();
    let overlay = park
        .context_overlay
        .as_ref()
        .and_then(Value::as_object)
        .cloned();
    Value::Object(crate::session_context_patch::published_session_context(
        &base,
        overlay.as_ref(),
    ))
}

/// `dormantRow`: one parked session as the listing publishes it.
fn dormant_row(
    park: &HandoverParkedEntry,
    session_id: &str,
    idle_ms: f64,
    context: &Value,
) -> Value {
    let mut row = json!({
        "sessionId": session_id,
        "sessionPath": park.session_path,
        "cwd": park.cwd.clone().unwrap_or_default(),
        "status": "open",
        "attachments": 0,
        "retain_on_disconnect": park.retain_on_disconnect,
        "kind": park.session_kind.clone().unwrap_or_else(|| "interactive".to_owned()),
        "context": context.clone(),
        "idleMs": idle_ms.max(0.0),
        "tool_child": {"state": "none"},
        "activity": "idle",
        "dormant": true,
    });
    if let Some(id) = &park.durable_session_id {
        row["durableSessionId"] = id.clone().into();
    }
    if let Some(model) = &park.model {
        row["model"] = json!({"provider": model.provider, "id": model.model_id});
    }
    row
}

/// The dormant rows of `parks` beside the loaded `rows` of the same listing: synchronous, so both are one snapshot
/// (senpi#7615). A park a loaded row already names is that session's, never a dormant one.
pub fn dormant_rows(
    parks: &[ListablePark],
    rows: &[Value],
    handles: &mut DormantHandles,
    mut reserve: impl FnMut() -> Option<String>,
) -> Vec<Value> {
    if parks.is_empty() {
        return Vec::new();
    }
    // Each loaded path is resolved once per listing, not once per park (senpi#16767).
    let loaded: BTreeSet<PathBuf> = rows
        .iter()
        .filter_map(|row| row["sessionPath"].as_str())
        .map(path_key)
        .collect();
    let mut out = Vec::new();
    for ListablePark {
        park,
        mtime_ms,
        created_at,
    } in parks
    {
        let key = path_key(&park.session_path);
        if loaded.contains(&key) {
            continue;
        }
        let Some(handle) = handles.handle_for_key(key, &mut reserve) else {
            continue;
        };
        let idle_ms = crate::connection_handler::now_ms() - mtime_ms;
        let context = park_context(park);
        let mut row = dormant_row(park, &handle, idle_ms, &context);
        if let Some(created_at) = created_at {
            row["createdAt"] = created_at.clone().into();
        }
        if let Some(updated) =
            chrono::DateTime::<chrono::Utc>::from_timestamp_millis(mtime_ms.trunc() as i64)
        {
            row["updatedAt"] = updated
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
                .into();
        }
        out.push(row);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_handover_parked::record_handover_parked_session;
    use serde_json::json;

    const ID: &str = "0197f6e4-4cf9-7f44-a2d8-f8f7f49e8094";

    fn write_session(dir: &Path, name: &str, id: &str) -> String {
        let path = dir.join(name);
        std::fs::write(
            &path,
            format!(
                "{}\n",
                json!({"type":"session","version":3,"id":id,"timestamp":"2026-12-05T00:00:00.000Z","cwd":dir})
            ),
        )
        .expect("session file");
        path.to_string_lossy().into_owned()
    }

    fn park(path: &str, id: Option<&str>) -> HandoverParkedEntry {
        HandoverParkedEntry {
            session_path: path.into(),
            durable_session_id: id.map(str::to_owned),
            retain_on_disconnect: true,
            ..Default::default()
        }
    }

    struct Scene {
        _root: tempfile::TempDir,
        agent: PathBuf,
        daemon: PathBuf,
        session: String,
    }

    fn scene() -> Scene {
        let root = tempfile::tempdir().expect("tempdir");
        let agent = root.path().join("agent");
        let daemon = root.path().join("daemon");
        let sessions = agent.join("sessions").join("--repo--");
        std::fs::create_dir_all(&sessions).expect("sessions");
        std::fs::create_dir_all(&daemon).expect("daemon");
        let session = write_session(
            &sessions,
            &format!("2026-12-05T00-00-00-000Z_{ID}.jsonl"),
            ID,
        );
        Scene {
            _root: root,
            agent,
            daemon,
            session,
        }
    }

    async fn record(daemon: &Path, entry: &HandoverParkedEntry) {
        record_handover_parked_session(daemon, entry)
            .await
            .expect("park recorded");
    }

    /// Retires the scene's session the way `close_session { retire: true }` does: from its transcript's header.
    async fn retire(scene: &Scene) {
        maho_core::session_retirement::retire_session(
            &scene.agent,
            Some(&scene.session),
            maho_core::session_retirement::RetirementReason::Requested,
        )
        .await
        .expect("retired");
    }

    async fn parks(daemon: &Path) -> Vec<HandoverParkedEntry> {
        read_handover_parked_sessions(daemon).await
    }

    // senpi#8094: a park whose session an earlier close retired is not listed, and the stale park goes.
    #[tokio::test]
    async fn a_retired_park_is_cleared_and_never_listed() {
        let scene = scene();
        record(&scene.daemon, &park(&scene.session, Some(ID))).await;
        retire(&scene).await;

        let listed = listable_parks(
            Some(&scene.daemon),
            Some(&scene.agent),
            false,
            ParkFaults::Throw,
            None,
        )
        .await
        .expect("a readable marker");
        assert!(listed.is_empty(), "a retired session is no dormant row");
        assert!(
            parks(&scene.daemon).await.is_empty(),
            "its stale park is gone"
        );
    }

    // senpi#8094: a live park beside it still lists, with its durable id and retain flag.
    #[tokio::test]
    async fn a_kept_park_lists_as_a_dormant_row_with_its_durable_id() {
        let scene = scene();
        record(&scene.daemon, &park(&scene.session, Some(ID))).await;
        let listed = listable_parks(
            Some(&scene.daemon),
            Some(&scene.agent),
            false,
            ParkFaults::Throw,
            None,
        )
        .await
        .expect("a readable marker");
        assert_eq!(listed.len(), 1);
        let mut handles = DormantHandles::default();
        let rows = dormant_rows(&listed, &[], &mut handles, || Some("rpc-9".into()));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["dormant"], true);
        assert_eq!(rows[0]["durableSessionId"], ID);
        assert_eq!(rows[0]["retain_on_disconnect"], true);
        assert_eq!(rows[0]["attachments"], 0);
        assert_eq!(rows[0]["status"], "open");
        assert_eq!(rows[0]["sessionId"], "rpc-9");
        assert_eq!(rows[0]["sessionPath"], scene.session.as_str());
        // The listing names the same handle again, and the open of the path takes it.
        assert_eq!(
            handles.handle_for(&scene.session, || Some("rpc-10".into())),
            Some("rpc-9".to_owned())
        );
        handles.release_path(&scene.session);
        assert_eq!(
            handles.path_of("rpc-9"),
            None,
            "the binding served one open"
        );
    }

    // senpi#8102: one park whose session file cannot be read never fails the listing, and never hides another park.
    #[tokio::test]
    async fn one_unreadable_park_leaves_the_healthy_park_listed() {
        let scene = scene();
        record(&scene.daemon, &park(&scene.session, Some(ID))).await;
        // A path under a regular file: reading its header fails ENOTDIR, which `session_id_from_file` does not swallow.
        record(
            &scene.daemon,
            &park(&format!("{}/nested.jsonl", scene.session), None),
        )
        .await;

        for faults in [ParkFaults::Throw, ParkFaults::Skip] {
            let listed =
                listable_parks(Some(&scene.daemon), Some(&scene.agent), false, faults, None)
                    .await
                    .expect("an unreadable park is not a retirement fault");
            assert_eq!(listed.len(), 1, "{faults:?} keeps the readable park");
            assert_eq!(listed[0].park.session_path, scene.session);
        }
        assert_eq!(
            parks(&scene.daemon).await.len(),
            2,
            "an unreadable park is kept"
        );
    }

    // senpi#8094: a park whose retirement marker is damaged refuses the listing typed, and the waking paths skip it.
    #[tokio::test]
    async fn a_damaged_retirement_marker_refuses_the_listing_typed() {
        let scene = scene();
        record(&scene.daemon, &park(&scene.session, Some(ID))).await;
        let store = scene
            .agent
            .join(maho_core::session_retirement::RETIRED_SESSIONS_DIR);
        std::fs::create_dir_all(&store).expect("store");
        std::fs::write(store.join(format!("{ID}.json")), "{").expect("marker");

        let fault = listable_parks(
            Some(&scene.daemon),
            Some(&scene.agent),
            false,
            ParkFaults::Throw,
            None,
        )
        .await
        .expect_err("the listing answers the fault");
        assert_eq!(fault.code(), "retirement_marker_unavailable");
        assert_eq!(
            listable_parks(
                Some(&scene.daemon),
                Some(&scene.agent),
                false,
                ParkFaults::Skip,
                None,
            )
            .await
            .expect("a wake skips an unreadable retirement")
            .len(),
            0
        );
        assert_eq!(
            parks(&scene.daemon).await.len(),
            1,
            "the park is not touched"
        );
    }

    // senpi#8094: `retire_session` clears a park recorded under another spelling of the same session's path,
    // matched by the id its file names.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_park_recorded_under_another_spelling_is_cleared_by_its_sessions_id() {
        let scene = scene();
        let alias = scene.agent.with_file_name("alias");
        std::os::unix::fs::symlink(&scene.agent, &alias).expect("alias");
        let spelled = scene.session.replace(
            scene.agent.to_string_lossy().as_ref(),
            alias.to_string_lossy().as_ref(),
        );
        record(&scene.daemon, &park(&spelled, Some(ID))).await;
        // A park naming no id of its own still matches by the id its file's header names.
        record(&scene.daemon, &park(&spelled, None)).await;
        retire(&scene).await;

        clear_retired_parks(Some(&scene.daemon), Some(&scene.agent), ID).await;

        assert!(parks(&scene.daemon).await.is_empty());
        assert!(
            scene.agent.join("sessions").is_dir(),
            "nothing else was touched"
        );
    }

    // senpi#8094 review: a park re-recorded between the read and the clear keeps its new record.
    #[tokio::test]
    async fn a_park_rerecorded_since_the_read_is_kept() {
        let scene = scene();
        let read = park(&scene.session, Some(ID));
        record(&scene.daemon, &read).await;
        let mut reopened = read.clone();
        reopened.cwd = Some("/elsewhere".into());
        record(&scene.daemon, &reopened).await;

        clear_parked_session_if_unchanged(&scene.daemon, &read).await;

        assert_eq!(parks(&scene.daemon).await, vec![reopened]);
    }

    // senpi#7615: a session whose open registers while the listing reads the parks is listed once, by its loaded row.
    #[tokio::test]
    async fn a_listing_names_a_session_whose_open_registers_mid_listing_once() {
        let scene = scene();
        record(&scene.daemon, &park(&scene.session, Some(ID))).await;
        // The parks (and their files) are read first: this is the await the race used to fall through.
        let listed = listable_parks(
            Some(&scene.daemon),
            Some(&scene.agent),
            false,
            ParkFaults::Throw,
            None,
        )
        .await
        .expect("a readable marker");
        // The restore opens the park now; the loaded rows read after it are one snapshot with the dormant rows.
        let mut registry = crate::session_registry::RpcSessionRegistry::default();
        let mut profile = crate::session_registry::RpcSessionLaunchProfile::default();
        profile.runtime.cwd = scene.agent.to_string_lossy().into_owned();
        profile.session_path = Some(scene.session.clone());
        let admitted = registry.admit_open(profile, true, 0.0).expect("admitted");
        assert!(matches!(
            admitted,
            crate::session_registry::OpenAdmission::Create(_)
        ));
        let rows = registry.list_sessions(true);
        let mut handles = DormantHandles::default();
        let dormant = dormant_rows(&listed, &rows, &mut handles, || Some("rpc-9".into()));

        let named = rows
            .iter()
            .chain(dormant.iter())
            .filter(|row| {
                // The registry stores the canonical spelling (macOS `/var` -> `/private/var`), so compare by key.
                row["durableSessionId"] == ID
                    || row["sessionPath"]
                        .as_str()
                        .is_some_and(|path| path_key(path) == path_key(&scene.session))
            })
            .count();
        assert_eq!(named, 1, "listed exactly once, by its loaded row");
        assert!(dormant.is_empty());
    }

    #[tokio::test]
    async fn a_draining_host_lists_no_dormant_rows() {
        let scene = scene();
        record(&scene.daemon, &park(&scene.session, Some(ID))).await;
        assert!(
            listable_parks(
                Some(&scene.daemon),
                Some(&scene.agent),
                true,
                ParkFaults::Throw,
                None,
            )
            .await
            .expect("nothing read")
            .is_empty()
        );
    }

    fn listed_handles(session: &str) -> DormantHandles {
        let mut handles = DormantHandles::default();
        assert_eq!(
            handles.handle_for(session, || Some("rpc-1".into())),
            Some("rpc-1".to_owned())
        );
        handles
    }

    // senpi#8554: a close holds its listing against an open and a second close, and a close that ended without
    // clearing the park lists it again under the same handle.
    #[test]
    fn a_claimed_close_refuses_an_open_and_a_second_close_until_it_ends() {
        let scene = scene();
        let mut handles = listed_handles(&scene.session);
        assert_eq!(
            handles.claim_close(&scene.session, "rpc-1"),
            DormantCloseClaim::Claimed
        );
        assert!(handles.closing(&scene.session));
        assert!(!handles.begin_open(&scene.session));
        assert_eq!(
            handles.claim_close(&scene.session, "rpc-1"),
            DormantCloseClaim::Closing
        );

        handles.finish_close(&scene.session, "rpc-1", false);
        assert!(!handles.closing(&scene.session));
        assert_eq!(
            handles.listed_handle(&scene.session).as_deref(),
            Some("rpc-1")
        );
        assert!(handles.begin_open(&scene.session));
    }

    #[test]
    fn a_close_during_an_open_is_busy_and_a_cleared_close_forgets_the_handle() {
        let scene = scene();
        let mut handles = listed_handles(&scene.session);
        assert!(handles.begin_open(&scene.session));
        assert_eq!(
            handles.claim_close(&scene.session, "rpc-1"),
            DormantCloseClaim::Busy
        );

        let mut handles = listed_handles(&scene.session);
        assert_eq!(
            handles.claim_close(&scene.session, "rpc-1"),
            DormantCloseClaim::Claimed
        );
        handles.finish_close(&scene.session, "rpc-1", true);
        assert_eq!(handles.listed_handle(&scene.session), None);
        assert_eq!(handles.path_of("rpc-1"), None);
    }

    #[test]
    fn a_handle_that_no_longer_names_the_park_neither_claims_nor_ends_its_close() {
        let scene = scene();
        let mut handles = listed_handles(&scene.session);
        assert_eq!(
            handles.claim_close(&scene.session, "rpc-0"),
            DormantCloseClaim::Closing
        );
        assert!(!handles.closing(&scene.session), "nothing was claimed");
        assert_eq!(
            handles.claim_close(&scene.session, "rpc-1"),
            DormantCloseClaim::Claimed
        );
        handles.finish_close(&scene.session, "rpc-0", true);
        assert!(
            handles.closing(&scene.session),
            "a stale handle ends no other close"
        );
    }
}
