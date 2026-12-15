//! `release_session`: a host hands one of its sessions to a runtime outside it (senpi
//! `modes/rpc/session-release.ts`) - `omo daemon adopt` resumes it in a local terminal with
//! `senpi --session <session_path>`.
//!
//! The hand-over is a teardown, not a transfer: nothing is replayed, the runtime is disposed and the path
//! reservation is released (the in-process one and the cross-generation claim), so the next process to write the
//! file is the one the caller starts. Before that the transcript gains one `session_released` entry - a `custom`
//! bookkeeping entry the model never sees - so the file itself records which host let go of it and when. Clients
//! still attached (only with `force`) receive `session_closed { reason: "released" }`, which tells them NOT to
//! reopen the path here.
//!
//! A session is released only when it is QUIET: no agent run, no prompt still in preflight, no queued user input,
//! no admitted delivery waiting to be written, no bash, compaction or barrier-held session work (the fields the
//! handoff park judges by), and no other request for the session in flight on any connection. Busy is refused
//! with nothing changed - `turn_active` when a turn is running or about to start, `session_busy` for other work,
//! both naming the signals in `errorData.busy` - unless `interrupt` is set: then the run and any bash are
//! aborted, the release waits (bounded) for the run to go idle and for the other requests and prompts to settle,
//! and checks again. The last check and the close claim run in one synchronous step, so a command routed after it
//! finds the session closing, and work started before it is seen by it. Also refused while clients are attached
//! (`attached`, unless `force`) and for a session this host cannot hand over (`release_unsupported`: a worker
//! isolate owns the runtime, or there is no file). The refusing count is the clients OTHER than the connection asking:
//! its own attachment is drained with the rest, so a release is never refused by the client that asked for it.
//!
//! A `move` takes the extensions' out-of-folder state with it, and they write it while their runtime is still live:
//! the release stages one folder for this attempt, runs the session's `session_move_export` handlers against it, and
//! records that attempt in the seal (`state_attempt`) so the export bundles exactly what this release staged. An
//! attempt that never seals the file is abandoned: its folder is removed, and a retry stages afresh.
use crate::handoff_activity::is_handoff_busy;
use crate::rpc_types::{
    RPC_ERROR_ATTACHED, RPC_ERROR_HOST_DRAINING, RPC_ERROR_INVALID_RELEASE_REASON,
    RPC_ERROR_INVALID_SESSION_ID, RPC_ERROR_RELEASE_FAILED, RPC_ERROR_RELEASE_UNSUPPORTED,
    RPC_ERROR_SESSION_BUSY, RPC_ERROR_SESSION_CLOSING, RPC_ERROR_SESSION_MISMATCH,
    RPC_ERROR_TURN_ACTIVE,
};
use crate::session_release_interrupt::{
    ReleasableSession, ReleaseDropped, ReleaseSettlePort, ReleaseWriteError, abort_and_settle,
    take_queued_input_aborting as take_queued_input,
};
use async_trait::async_trait;
use maho_core::session_manager::{is_valid_session_id, load_entries_from_file};
use maho_core::session_move::bundle::{is_move_id, is_plain_id_str};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// `customType` of the transcript entry a release appends.
pub const SESSION_RELEASED_ENTRY_TYPE: &str = "session_released";

/// The `session_released` field naming the release attempt whose staged state the move bundles (senpi
/// `STATE_ATTEMPT_FIELD`).
pub const STATE_ATTEMPT_FIELD: &str = "state_attempt";

/// Every release attempt of a move stages under this folder beside the session file; finishing the move removes it.
pub const MOVE_STATE_DIR: &str = ".move-state";

/// The extension event a `move` release publishes while the runtime is still live (senpi
/// `emitSessionMove({ type: "session_move_export" })`): each handler writes what must follow the session into `dir`.
pub const SESSION_MOVE_EXPORT_EVENT: &str = "session_move_export";

/// One release attempt's staging folder: the attempt id the seal records, and the folder the export handlers write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedState {
    pub attempt: String,
    pub dir: String,
}

/// `outgoingStateDir(sessionFile, moveId)`: where every attempt of this move stages, beside the session file.
pub fn outgoing_state_dir(session_file: &str, move_id: &str) -> PathBuf {
    let parent = Path::new(session_file)
        .parent()
        .map_or_else(PathBuf::new, Path::to_path_buf);
    parent.join(MOVE_STATE_DIR).join("out").join(move_id)
}

/// The `state_attempt` of the last `session_released` entry that sealed this file for `move_id`, if it staged one.
fn sealed_attempt(entries: &[Value], move_id: &str) -> Option<String> {
    let seal = entries.iter().rev().find(|entry| {
        entry["type"].as_str() == Some("custom")
            && entry["customType"].as_str() == Some(SESSION_RELEASED_ENTRY_TYPE)
            && entry["data"]["move_id"].as_str() == Some(move_id)
    })?;
    let attempt = seal["data"].get(STATE_ATTEMPT_FIELD).cloned()?;
    maho_core::session_move::bundle::is_plain_id(&attempt)
        .then(|| attempt.as_str().unwrap_or_default().to_owned())
}

/// Creates a fresh, empty folder for one release attempt. Earlier attempts of the move that never sealed the session
/// are dead and removed (a handler still running for one of them may recreate its own folder, which is never read).
pub fn prepare_outgoing_state(session_file: &str, move_id: &str) -> Result<StagedState, String> {
    let root = outgoing_state_dir(session_file, move_id);
    let sealed = sealed_attempt(&load_entries_from_file(session_file), move_id);
    let entries = match std::fs::read_dir(&root) {
        Ok(entries) => Some(entries),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.to_string()),
    };
    for entry in entries.into_iter().flatten() {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if Some(&name) == sealed.as_ref() {
            continue;
        }
        remove_dead_attempt(&entry.path())?;
    }
    let attempt = uuid::Uuid::new_v4().simple().to_string();
    let attempt = attempt.get(..16).unwrap_or(attempt.as_str()).to_owned();
    let dir = root.join(&attempt);
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    Ok(StagedState {
        attempt,
        dir: dir.to_string_lossy().into_owned(),
    })
}

/// senpi `rm(dir, { recursive, force })`: an attempt folder already gone (a detached discard of the same dead attempt
/// won the race) is removed, not a failure.
fn remove_dead_attempt(path: &Path) -> Result<(), String> {
    match std::fs::remove_dir_all(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.to_string()),
        _ => Ok(()),
    }
}

/// Abandons one attempt's staging folder: what it wrote is never bundled, and a retry stages afresh.
pub fn discard_outgoing_state(dir: &str) {
    let _ = std::fs::remove_dir_all(dir);
}

/// What `pi.session.admitExternalMessage` throws once a release has closed admission.
pub const RELEASED_ADMISSION_CLOSED: &str = "release_session handed this session to another runtime; deliver there instead (admission is closed here)";

/// `errorData.hint` of a refusal whose `busy` names `queued`: only an interrupt hands that input back.
pub const RELEASE_QUEUED_HINT: &str = "queued user input is still owed a turn; release with interrupt: true to take it out and receive it in dropped.user_messages";

// `rpc-types.ts` wire codes `release_session` answers with.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseBusySignal {
    Turn,
    Prompt,
    Queued,
    Delivery,
    Bash,
    Compaction,
    SessionWork,
    Activity,
    Request,
}

impl ReleaseBusySignal {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Turn => "turn",
            Self::Prompt => "prompt",
            Self::Queued => "queued",
            Self::Delivery => "delivery",
            Self::Bash => "bash",
            Self::Compaction => "compaction",
            Self::SessionWork => "session_work",
            Self::Activity => "activity",
            Self::Request => "request",
        }
    }
}

/// `release_session`'s arguments, as read off the wire command.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReleaseSessionCommand {
    pub id: Option<String>,
    pub session_id: String,
    /// `takeover` or `move`; anything else is refused. Kept as a JSON value so a non-string is refused too.
    pub reason: Value,
    pub move_id: Value,
    pub target: Option<String>,
    pub force: Option<bool>,
    pub interrupt: Option<bool>,
    /// The durable id of the session the caller means (senpi#6484), never the handle `session_id`. Kept as a JSON value
    /// so a malformed one is refused `invalid_session_id`; only an absent field means no expectation.
    pub expect_session_id: Option<Value>,
}

/// `RPC_INBOUND_LIMITS.identifierCharacters`: the longest id a command may carry.
const IDENTIFIER_CHARACTERS: usize = 512;

/// Whether `value` is the durable id of a session: a string within the identifier limit that is a valid session id.
fn is_durable_id(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|id| id.chars().count() <= IDENTIFIER_CHARACTERS && is_valid_session_id(id))
}

impl ReleaseSessionCommand {
    /// The wire command into its arguments; `None` when the command is not a `release_session`.
    pub fn from_wire(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        if object.get("type").and_then(Value::as_str) != Some("release_session") {
            return None;
        }
        Some(Self {
            id: object.get("id").and_then(Value::as_str).map(str::to_owned),
            session_id: object
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            reason: object.get("reason").cloned().unwrap_or(Value::Null),
            move_id: object.get("moveId").cloned().unwrap_or(Value::Null),
            target: object
                .get("target")
                .and_then(Value::as_str)
                .map(str::to_owned),
            force: object.get("force").and_then(Value::as_bool),
            interrupt: object.get("interrupt").and_then(Value::as_bool),
            expect_session_id: object.get("expectSessionId").cloned(),
        })
    }

    fn reason_str(&self) -> Option<&str> {
        self.reason.as_str()
    }
}

/// What the router lends a live entry: its state and its release-relevant fields.
pub struct ReleaseEntry {
    /// `entry.state === "open"`.
    pub open: bool,
    /// `entry.runtime?.session`; `None` when a worker isolate owns the runtime.
    pub session: Option<Arc<dyn ReleasableSession>>,
    /// `entry.sessionPath ?? session.sessionFile`.
    pub session_path: Option<String>,
    pub attachments: u64,
}

/// A failed lookup: the wire code (`unknown_session`, `session_closing`) the throw carried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookupFailure(pub String);

/// What the router lends a release: its lookup, its request accounting, and the park teardown.
#[async_trait]
pub trait SessionReleasePort: ReleaseSettlePort {
    fn draining(&self) -> bool;
    fn host_instance(&self) -> Option<String>;
    /// The live entry, or the wire code of the lookup failure.
    async fn lookup(&self, session_id: &str) -> Result<ReleaseEntry, LookupFailure>;
    /// Requests for the session in flight on any connection, the release itself not counted.
    fn other_requests(&self, session_id: &str) -> usize;
    /// Clients attached to the session other than the connection asking for the release.
    fn other_attachments(&self, session_id: &str) -> u64;
    /// Stages this release attempt's folder for a move (senpi `prepareOutgoingState`, awaited: no sync fs on the move
    /// path).
    async fn prepare_outgoing_state(
        &self,
        session_path: &str,
        move_id: &str,
    ) -> Result<StagedState, ReleaseWriteError>;
    /// Removes a staging folder an attempt that never sealed the file left behind, off the async workers.
    fn discard_outgoing_state(&self, dir: &str);
    /// Claims every attachment and tears the session down, sealing it as released. Its claim is taken before its
    /// first await. `false` when another close already owns the entry.
    async fn tear_down(&self, session_id: &str, session_path: &str) -> bool;
}

struct Releasable {
    session: Arc<dyn ReleasableSession>,
    session_path: String,
    attachments: u64,
}

/// The session a release began on, read once at the first lookup and never again after a wait (senpi `first` and
/// `beganOn`): what an interrupt takes came out of it.
struct BeganOn {
    session_id: String,
    replacements: u64,
}

/// Which lookup a `releasable` call is (senpi `began: AgentSession | "first lookup"`): required, so no caller can leave
/// the replaced-session check out by omission.
#[derive(Clone, Copy)]
enum Began<'a> {
    FirstLookup,
    On(&'a BeganOn),
}

fn refusal(id: Option<&str>, code: &str, data: Option<Map<String, Value>>) -> Value {
    let mut response = Map::new();
    if let Some(id) = id {
        response.insert("id".into(), json!(id));
    }
    response.insert("type".into(), json!("response"));
    response.insert("command".into(), json!("release_session"));
    response.insert("success".into(), json!(false));
    response.insert("error".into(), json!(code));
    if let Some(data) = data {
        response.insert("errorCode".into(), json!(code));
        response.insert("errorData".into(), Value::Object(data));
    }
    Value::Object(response)
}

fn object(pairs: Vec<(&str, Value)>) -> Map<String, Value> {
    pairs
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
}

/// What an interrupt already took, merged into every refusal after it: `taken_from` is the durable id of the session it
/// came out of, the one the release began on (senpi#6484).
fn taken_data(
    interrupted: bool,
    dropped: &ReleaseDropped,
    began: &BeganOn,
) -> Option<Map<String, Value>> {
    interrupted.then(|| {
        object(vec![
            ("interrupted", json!(true)),
            ("dropped", dropped.to_value()),
            ("taken_from", json!(began.session_id)),
        ])
    })
}

fn merged(
    first: Option<Map<String, Value>>,
    second: Option<&Map<String, Value>>,
) -> Option<Map<String, Value>> {
    match (first, second) {
        (None, None) => None,
        (first, second) => {
            let mut map = first.unwrap_or_default();
            if let Some(second) = second {
                map.extend(second.clone());
            }
            Some(map)
        }
    }
}

fn busy_signals(
    port: &dyn SessionReleasePort,
    session_id: &str,
    session: &dyn ReleasableSession,
) -> Vec<ReleaseBusySignal> {
    let activity = session.activity_snapshot();
    let mut signals = Vec::new();
    if activity.is_streaming {
        signals.push(ReleaseBusySignal::Turn);
    }
    if !port.pending_prompts(session_id).is_empty() {
        signals.push(ReleaseBusySignal::Prompt);
    }
    // Queued user input outlives its run (a steer can end the stream it was aimed at): it is still owed a turn.
    if session.pending_message_count() > 0 {
        signals.push(ReleaseBusySignal::Queued);
    }
    if !session.admission_pending().is_empty() {
        signals.push(ReleaseBusySignal::Delivery);
    }
    if activity.is_bash_running {
        signals.push(ReleaseBusySignal::Bash);
    }
    if activity.is_compacting {
        signals.push(ReleaseBusySignal::Compaction);
    }
    if activity.has_session_work {
        signals.push(ReleaseBusySignal::SessionWork);
    }
    // The handoff park's predicate decides; a source added to it later is not missed here.
    if signals.is_empty() && is_handoff_busy(activity) {
        signals.push(ReleaseBusySignal::Activity);
    }
    if port.other_requests(session_id) > 0 {
        signals.push(ReleaseBusySignal::Request);
    }
    signals
}

fn busy_data(signals: &[ReleaseBusySignal]) -> Map<String, Value> {
    let names: Vec<&str> = signals.iter().map(|signal| signal.as_str()).collect();
    if signals.contains(&ReleaseBusySignal::Queued) {
        object(vec![
            ("busy", json!(names)),
            ("retry_with", json!({"interrupt": true})),
            ("hint", json!(RELEASE_QUEUED_HINT)),
        ])
    } else {
        object(vec![("busy", json!(names))])
    }
}

fn busy_code(signals: &[ReleaseBusySignal]) -> &'static str {
    let turn_owed = signals.iter().any(|signal| {
        matches!(
            signal,
            ReleaseBusySignal::Turn
                | ReleaseBusySignal::Prompt
                | ReleaseBusySignal::Queued
                | ReleaseBusySignal::Delivery
        )
    });
    if turn_owed {
        RPC_ERROR_TURN_ACTIVE
    } else {
        RPC_ERROR_SESSION_BUSY
    }
}

/// `taken`: what an interrupt already took out of the session, merged into any refusal's `errorData`.
async fn releasable(
    port: &dyn SessionReleasePort,
    command: &ReleaseSessionCommand,
    taken: Option<&Map<String, Value>>,
    began: Began<'_>,
) -> Result<Releasable, Value> {
    let refuse = |code: &str, data: Option<Map<String, Value>>| {
        let data = if data.is_some() || taken.is_some() {
            merged(data, taken)
        } else {
            None
        };
        refusal(command.id.as_deref(), code, data)
    };
    let entry = match port.lookup(&command.session_id).await {
        Ok(entry) => entry,
        Err(LookupFailure(code)) => return Err(refuse(&code, None)),
    };
    if !entry.open {
        return Err(refuse(RPC_ERROR_SESSION_CLOSING, None));
    }
    let Some(session) = entry.session else {
        return Err(refuse(
            RPC_ERROR_RELEASE_UNSUPPORTED,
            Some(object(vec![("detail", json!("worker_runtime"))])),
        ));
    };
    // Compared at both lookups: before anything is taken out of the session, and again in the step that seals. After an
    // interrupt, what was taken came out of the expected session, which the handle no longer names (senpi#6484).
    if let Some(expected) = &command.expect_session_id
        && expected.as_str() != Some(session.session_id().as_str())
    {
        return Err(refuse(
            RPC_ERROR_SESSION_MISMATCH,
            Some(object(vec![("expected", expected.clone())])),
        ));
    }
    // The session behind the route was replaced while this release awaited (a move's export, an interrupt's settle, a
    // first header write). What was staged and taken belongs to the session the release began on: nothing is sealed on
    // its successor, whether or not the caller sent `expectSessionId` (senpi#6484). Checked before the `attached` and
    // busy checks: either refusal invites a retry (with `force`, or later), and that retry would release the successor.
    if let Began::On(began) = began
        && session.session_replacements() != began.replacements
    {
        let mut data = object(vec![(
            "detail",
            json!(
                "the session behind this route was replaced while the release was in progress; nothing was released"
            ),
        )]);
        if let Some(expected) = &command.expect_session_id {
            data.insert("expected".into(), expected.clone());
        }
        return Err(refuse(RPC_ERROR_SESSION_MISMATCH, Some(data)));
    }
    let Some(session_path) = entry.session_path else {
        return Err(refuse(
            RPC_ERROR_RELEASE_UNSUPPORTED,
            Some(object(vec![("detail", json!("no_session_file"))])),
        ));
    };
    // The requesting connection's own attachment is not another client: it is drained with the rest.
    let others = port.other_attachments(&command.session_id);
    if others > 0 && command.force != Some(true) {
        return Err(refuse(
            RPC_ERROR_ATTACHED,
            Some(object(vec![("attachments", json!(others))])),
        ));
    }
    Ok(Releasable {
        session,
        session_path,
        attachments: entry.attachments,
    })
}

/// Reopens admission, and abandons an unsealed move's staging, on every answer except a successful release.
struct ReopenUnlessReleased<'a> {
    session: &'a dyn ReleasableSession,
    port: &'a dyn SessionReleasePort,
    staged: Option<&'a StagedState>,
    /// The seal named this attempt: its folder is the move's state and stays for export.
    sealed: bool,
    released: bool,
}

impl Drop for ReopenUnlessReleased<'_> {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        self.session.admission_reopen();
        if let Some(staged) = self.staged
            && !self.sealed
        {
            self.port.discard_outgoing_state(&staged.dir);
        }
    }
}

pub async fn release_session(
    port: &dyn SessionReleasePort,
    command: &ReleaseSessionCommand,
) -> Value {
    let id = command.id.as_deref();
    // Export and the receiver's ledger accept only a plain move id; a release under any other id could never finish.
    let valid_move = command.reason_str() == Some("move") && is_move_id(&command.move_id);
    if command.reason_str() != Some("takeover") && !valid_move {
        return refusal(id, RPC_ERROR_INVALID_RELEASE_REASON, None);
    }
    if let Some(expected) = &command.expect_session_id
        && !is_durable_id(expected)
    {
        return refusal(
            id,
            RPC_ERROR_INVALID_SESSION_ID,
            Some(object(vec![(
                "detail",
                json!(
                    "expectSessionId is the durable id of the session (get_state's sessionId); an absent field means no expectation"
                ),
            )])),
        );
    }
    if port.draining() {
        return refusal(id, RPC_ERROR_HOST_DRAINING, None);
    }
    let first = match releasable(port, command, None, Began::FirstLookup).await {
        Ok(first) => first,
        Err(answer) => return answer,
    };
    // Read once, before any wait: what an interrupt takes came out of this session, and its id is not read again.
    let began = BeganOn {
        session_id: first.session.session_id(),
        replacements: first.session.session_replacements(),
    };
    // The seal records the session's own id, which the bundle and the receiver use as a folder name: a move of a
    // session whose id is not a plain id is refused here, before anything is interrupted or sealed (never
    // sanitized).
    if command.reason_str() == Some("move") && !is_plain_id_str(&began.session_id) {
        return refusal(
            id,
            RPC_ERROR_RELEASE_UNSUPPORTED,
            Some(object(vec![("detail", json!("session_id_not_plain"))])),
        );
    }
    let busy = busy_signals(port, &command.session_id, first.session.as_ref());
    let interrupted = !busy.is_empty();
    if interrupted && command.interrupt != Some(true) {
        let mut data = object(vec![("attachments", json!(first.attachments))]);
        data.extend(busy_data(&busy));
        return refusal(id, busy_code(&busy), Some(data));
    }
    // Admission closes below (for the interrupt, or at the claim). Every answer except a release reopens it on
    // the session the host keeps, and a failure is answered `release_failed` rather than left unanswered. The guard
    // is declared after what it borrows, so it drops first.
    let mut dropped = ReleaseDropped::nothing();
    let mut staged: Option<StagedState> = None;
    let mut sealed = false;
    let mut guard = ReopenUnlessReleased {
        session: first.session.as_ref(),
        port,
        staged: None,
        sealed: false,
        released: false,
    };
    let attempt: Result<Value, ReleaseWriteError> = async {
        if interrupted {
            first.session.admission_close(RELEASED_ADMISSION_CLOSED);
            let mut taken = take_queued_input(first.session.as_ref());
            // Deliveries the aborted run left queued are handed back too, and named with the ones taken above (senpi#6971).
            let handed_back = abort_and_settle(port, &command.session_id, &first.session).await;
            taken.deliveries.extend(handed_back);
            dropped = taken;
            // What the clear retired is on disk before `session_released` seals the file (senpi#3549).
            first.session.when_queue_clear_recorded().await;
        }
        // A never-written session gets its file here, before the final check: its `session_released` entry must
        // reach disk, and a header write that fails is this release's failure, never a stray rejection. A
        // written session awaits nothing, so its claim stays in the same turn as the request that asked.
        if !first.session.is_transcript_flushed() {
            first
                .session
                .persist_header_now()
                .await
                .map_err(ReleaseWriteError::Other)?;
        }
        // A move takes the extensions' out-of-folder state with it; they write it while their runtime is still live.
        let state_attempt = if command.reason_str() == Some("move") {
            let move_id = command.move_id.as_str().unwrap_or_default();
            // An already-sealed move is asked-again: reuse its prior attempt and do not re-stage its state or
            // re-emit the export event (senpi#3962, senpi#7262).
            let entries = maho_core::session_entry_file::load_entries_from_file_async(
                &first.session_path,
                None,
            )
            .await;
            let sealed_prior =
                maho_core::session_move::extension_state::sealed_attempt(&entries, move_id);
            if let Some(prior) = sealed_prior {
                Some(prior)
            } else {
                let staged_state = port
                    .prepare_outgoing_state(&first.session_path, move_id)
                    .await?;
                let state_attempt = staged_state.attempt.clone();
                let dir = staged_state.dir.clone();
                staged = Some(staged_state);
                first
                    .session
                    .emit_session_move(move_id, &dir)
                    .await
                    .map_err(ReleaseWriteError::Other)?;
                // senpi#7262: the dropped-input record is written inside `claim_and_release`, after its
                // mismatch/attached/busy checks pass, so a refused move never touches the dropped-input record.
                Some(state_attempt)
            }
        } else {
            None
        };
        claim_and_release(
            port,
            command,
            &began,
            interrupted,
            &dropped,
            state_attempt.as_deref(),
            &mut sealed,
        )
        .await
    }
    .await;
    let taken = taken_data(interrupted, &dropped, &began);
    let answer = match attempt {
        Ok(answer) => answer,
        Err(ReleaseWriteError::MovedAway(error)) => {
            let mut data = object(vec![("detail", json!(error.to_string()))]);
            data.extend(taken.unwrap_or_default());
            refusal(id, error.code(), Some(data))
        }
        Err(ReleaseWriteError::Other(detail)) => {
            let mut data = object(vec![("detail", json!(detail))]);
            data.extend(taken.unwrap_or_default());
            refusal(id, RPC_ERROR_RELEASE_FAILED, Some(data))
        }
    };
    guard.staged = staged.as_ref();
    guard.sealed = sealed;
    guard.released = answer.get("success").and_then(Value::as_bool) == Some(true);
    answer
}

/// The final check and the release. After an interrupt every refusal carries `interrupted`, `dropped` and `taken_from`:
/// the queues were already emptied, so what they held must reach the caller whatever the answer.
async fn claim_and_release(
    port: &dyn SessionReleasePort,
    command: &ReleaseSessionCommand,
    began: &BeganOn,
    interrupted: bool,
    dropped: &ReleaseDropped,
    state_attempt: Option<&str>,
    sealed: &mut bool,
) -> Result<Value, ReleaseWriteError> {
    let id = command.id.as_deref();
    let taken = taken_data(interrupted, dropped, began);
    let ready = match releasable(port, command, taken.as_ref(), Began::On(began)).await {
        Ok(ready) => ready,
        Err(answer) => return Ok(answer),
    };
    let state_attempt = state_attempt.map(str::to_owned);
    let still_busy = busy_signals(port, &command.session_id, ready.session.as_ref());
    if !still_busy.is_empty() {
        let mut data = object(vec![("attachments", json!(ready.attachments))]);
        data.extend(busy_data(&still_busy));
        data.insert("interrupted".into(), json!(interrupted));
        data.extend(taken.clone().unwrap_or_default());
        return Ok(refusal(id, busy_code(&still_busy), Some(data)));
    }
    // The seal records the id of the session it seals, read here after the interrupt's and the staging's awaits, which
    // may have rewritten it since the first check: a move seals only a plain id (senpi#3680).
    if command.reason_str() == Some("move") && !is_plain_id_str(&ready.session.session_id()) {
        let mut data = object(vec![("detail", json!("session_id_not_plain"))]);
        data.extend(taken.clone().unwrap_or_default());
        return Ok(refusal(id, RPC_ERROR_RELEASE_UNSUPPORTED, Some(data)));
    }
    // senpi#7262: the dropped-input reclaim runs only now that every refusal check above has passed, so a
    // refused move never touches the session file. A move an earlier release already sealed re-owns its
    // record to that attempt and merges this attempt's input into it; a fresh move writes this attempt's.
    // Read the session file once here: its entries give the sealed attempt (one judgement, reused for the
    // append decision) and the header id the record compares against (senpi#7262).
    if command.reason_str() == Some("move") {
        let move_id = command.move_id.as_str().unwrap_or_default();
        let session_file = std::path::Path::new(&ready.session_path);
        let entries =
            maho_core::session_entry_file::load_entries_from_file_async(&ready.session_path, None)
                .await;
        let sealed_prior =
            maho_core::session_move::extension_state::sealed_attempt(&entries, move_id);
        let header_session_id = maho_core::session_move::ownership::header_session_id(&entries)
            .map(str::to_owned)
            .unwrap_or_else(|| began.session_id.clone());

        // Asked-again release: re-own the record to the prior attempt and merge this attempt's input.
        let owed = if let Some(prior_attempt) = sealed_prior.as_deref() {
            let prior =
                match maho_core::session_move::dropped_input_record::read_dropped_input_record_for(
                    session_file,
                    move_id,
                    &entries,
                )
                .await
                {
                    Ok(v) => v,
                    Err(error) => {
                        let mut data = object(vec![("detail", json!(error.to_string()))]);
                        data.extend(taken.clone().unwrap_or_default());
                        data.insert(
                        "dropped".into(),
                        json!({"deliveries": dropped.deliveries, "user_messages": dropped.user_messages}),
                    );
                        ready.session.admission_reopen();
                        return Ok(refusal(id, error.code, Some(data)));
                    }
                };
            let mut combined = prior.clone();
            combined.extend(dropped.user_messages.iter().cloned());
            if !dropped.user_messages.is_empty() {
                let owner = maho_core::session_move::dropped_input_record::DroppedInputOwner {
                    session_id: header_session_id,
                    attempt: prior_attempt.to_owned(),
                };
                if let Err(error) =
                    maho_core::session_move::dropped_input_record::write_dropped_input_record(
                        session_file,
                        move_id,
                        &owner,
                        &combined,
                    )
                    .await
                {
                    ready.session.admission_reopen();
                    return Err(ReleaseWriteError::Other(error));
                }
            }
            ReleaseDropped {
                deliveries: dropped.deliveries.clone(),
                user_messages: combined,
            }
        } else {
            if !dropped.user_messages.is_empty() {
                let owner = maho_core::session_move::dropped_input_record::DroppedInputOwner {
                    session_id: header_session_id,
                    attempt: state_attempt.as_deref().unwrap_or_default().to_owned(),
                };
                if let Err(error) =
                    maho_core::session_move::dropped_input_record::write_dropped_input_record(
                        session_file,
                        move_id,
                        &owner,
                        &dropped.user_messages,
                    )
                    .await
                {
                    ready.session.admission_reopen();
                    return Err(ReleaseWriteError::Other(error));
                }
            }
            dropped.clone()
        };

        // From here to the close claim nothing awaits: a drain pass still running admits nothing more, so a delivery
        // it had not admitted stays with its sender and reaches the next owner.
        ready.session.admission_close(RELEASED_ADMISSION_CLOSED);
        let mut entry = object(vec![("reason", command.reason.clone())]);
        if let Some(attempt) = &state_attempt {
            entry.insert("state_attempt".into(), json!(attempt));
        }
        entry.insert("move_id".into(), command.move_id.clone());
        // The export bundles only this attempt's staged state: a late write from an earlier one never travels.
        if let Some(state_attempt) = state_attempt {
            entry.insert(STATE_ATTEMPT_FIELD.into(), json!(state_attempt));
        }
        entry.insert(
            "target".into(),
            json!(command.target.clone().unwrap_or_default()),
        );
        entry.insert("session_id".into(), json!(ready.session.session_id()));
        // Record how many queued messages this seal owes, so a later NotFound on its record is a loss, not "nothing owed".
        entry.insert(
            "dropped_user_message_count".into(),
            json!(owed.user_messages.len()),
        );
        entry.insert("interrupted".into(), json!(interrupted));
        entry.insert("attachments".into(), json!(ready.attachments));
        entry.insert("host_instance".into(), json!(port.host_instance()));
        entry.insert(
            "released_at".into(),
            json!(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
        );
        // On disk or not at all: a failed write leaves no entry a later append could chain onto. A move an
        // earlier release of the same move already sealed is re-answered (senpi#3962's asked-again release):
        // the seal already on the file stands, and writing a second one would be refused.
        if !sealed_prior.is_some()
            && let Err(cause) = ready
                .session
                .append_custom_entry(SESSION_RELEASED_ENTRY_TYPE, Value::Object(entry))
        {
            ready.session.admission_reopen();
            return Err(cause);
        }
        *sealed = true;
        if !port
            .tear_down(&command.session_id, &ready.session_path)
            .await
        {
            return Ok(refusal(id, RPC_ERROR_SESSION_CLOSING, taken));
        }
        let mut response = Map::new();
        if let Some(id) = id {
            response.insert("id".into(), json!(id));
        }
        response.insert("type".into(), json!("response"));
        response.insert("command".into(), json!("release_session"));
        response.insert("success".into(), json!(true));
        response.insert(
            "data".into(),
            json!({
                "released": true,
                "session_path": ready.session_path,
                "session_id": ready.session.session_id(),
                "attachments": ready.attachments,
                "dropped": owed.to_value(),
            }),
        );
        return Ok(Value::Object(response));
    }

    // Non-move path.
    let owed = dropped.clone();
    ready.session.admission_close(RELEASED_ADMISSION_CLOSED);
    let mut entry = object(vec![("reason", command.reason.clone())]);
    if let Some(attempt) = &state_attempt {
        entry.insert("state_attempt".into(), json!(attempt));
    }
    entry.insert("interrupted".into(), json!(interrupted));
    entry.insert("attachments".into(), json!(ready.attachments));
    entry.insert("host_instance".into(), json!(port.host_instance()));
    entry.insert(
        "released_at".into(),
        json!(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
    );
    if let Err(cause) = ready
        .session
        .append_custom_entry(SESSION_RELEASED_ENTRY_TYPE, Value::Object(entry))
    {
        ready.session.admission_reopen();
        return Err(cause);
    }
    *sealed = true;
    if !port
        .tear_down(&command.session_id, &ready.session_path)
        .await
    {
        return Ok(refusal(id, RPC_ERROR_SESSION_CLOSING, taken));
    }
    let mut response = Map::new();
    if let Some(id) = id {
        response.insert("id".into(), json!(id));
    }
    response.insert("type".into(), json!("response"));
    response.insert("command".into(), json!("release_session"));
    response.insert("success".into(), json!(true));
    response.insert(
        "data".into(),
        json!({
            "released": true,
            "session_path": ready.session_path,
            "session_id": ready.session.session_id(),
            "attachments": ready.attachments,
            "dropped": owed.to_value(),
        }),
    );
    Ok(Value::Object(response))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_release_interrupt::{BoxFuture, SubscriptionGuard};
    use maho_core::agent_session::ClearedQueue;
    use maho_core::session_activity::SessionActivitySnapshot;
    #[test]
    fn a_dead_attempt_already_removed_by_a_detached_discard_does_not_fail_the_retry() {
        let temp = tempfile::tempdir().unwrap();
        let session = temp.path().join("s.jsonl").to_string_lossy().into_owned();
        let first = prepare_outgoing_state(&session, "m").unwrap();
        // The detached discard of the first attempt finishes between the retry's walk and its removal.
        discard_outgoing_state(&first.dir);
        assert_eq!(remove_dead_attempt(Path::new(&first.dir)), Ok(()));
        let retry = prepare_outgoing_state(&session, "m").unwrap();
        assert!(Path::new(&retry.dir).is_dir());
    }
    use maho_core::session_move::ownership::{
        RefusedOwnership, RefusedState, SessionMovedAwayError,
    };
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    #[derive(Default)]
    struct Fake {
        activity: Mutex<SessionActivitySnapshot>,
        queued: Mutex<Vec<String>>,
        pending: Mutex<Vec<String>>,
        flushed: AtomicBool,
        id: Mutex<String>,
        closed: AtomicUsize,
        reopened: AtomicUsize,
        aborts: AtomicUsize,
        appended: Mutex<Vec<(String, Value)>>,
        append_error: Mutex<Option<ReleaseWriteError>>,
        header_error: Mutex<Option<String>>,
        exports: Mutex<Vec<(String, String)>>,
        export_error: Mutex<Option<String>>,
        replacements: AtomicU64,
    }

    #[derive(Clone)]
    struct Handle(Arc<Fake>);

    #[async_trait]
    impl ReleasableSession for Handle {
        fn activity_snapshot(&self) -> SessionActivitySnapshot {
            *self.0.activity.lock().unwrap()
        }
        fn pending_message_count(&self) -> usize {
            self.0.queued.lock().unwrap().len()
        }
        fn admission_pending(&self) -> Vec<String> {
            self.0.pending.lock().unwrap().clone()
        }
        fn admission_close(&self, _: &str) {
            self.0.closed.fetch_add(1, Ordering::SeqCst);
        }
        fn admission_reopen(&self) {
            self.0.reopened.fetch_add(1, Ordering::SeqCst);
        }
        fn clear_queue(&self, _: bool) -> ClearedQueue {
            let queued = std::mem::take(&mut *self.0.queued.lock().unwrap());
            self.0.pending.lock().unwrap().clear();
            ClearedQueue {
                steering: queued.clone(),
                follow_up: Vec::new(),
                ordered: queued
                    .into_iter()
                    .enumerate()
                    .map(|(order, text)| maho_core::agent_session::QueuedInput {
                        text,
                        mode: maho_ext_api::StreamingBehavior::Steer,
                        enqueue_order: order as u64,
                        queued_id: format!("q_{}", order + 1),
                        revision: 1,
                        client_message_id: None,
                    })
                    .collect(),
            }
        }
        fn abort_bash(&self) {}
        fn on_agent_start(&self, _: Arc<dyn Fn() + Send + Sync>) -> SubscriptionGuard {
            Box::new(())
        }
        async fn abort(&self) {
            self.0.aborts.fetch_add(1, Ordering::SeqCst);
            *self.0.activity.lock().unwrap() = SessionActivitySnapshot::default();
        }
        async fn wait_for_idle(&self) {}
        async fn when_queue_clear_recorded(&self) {}
        fn session_id(&self) -> String {
            self.0.id.lock().unwrap().clone()
        }
        fn session_replacements(&self) -> u64 {
            self.0.replacements.load(Ordering::SeqCst)
        }
        fn is_transcript_flushed(&self) -> bool {
            self.0.flushed.load(Ordering::SeqCst)
        }
        async fn persist_header_now(&self) -> Result<(), String> {
            match self.0.header_error.lock().unwrap().clone() {
                Some(error) => Err(error),
                None => Ok(()),
            }
        }
        fn append_custom_entry(
            &self,
            custom_type: &str,
            data: Value,
        ) -> Result<(), ReleaseWriteError> {
            if let Some(error) = self.0.append_error.lock().unwrap().clone() {
                return Err(error);
            }
            self.0
                .appended
                .lock()
                .unwrap()
                .push((custom_type.to_owned(), data));
            Ok(())
        }
        async fn emit_session_move(&self, move_id: &str, dir: &str) -> Result<(), String> {
            if let Some(error) = self.0.export_error.lock().unwrap().clone() {
                return Err(error);
            }
            self.0
                .exports
                .lock()
                .unwrap()
                .push((move_id.to_owned(), dir.to_owned()));
            Ok(())
        }
    }

    struct Port {
        fake: Arc<Fake>,
        draining: bool,
        attachments: u64,
        other_attachments: u64,
        open: bool,
        worker: bool,
        path: Option<String>,
        others: AtomicUsize,
        torn_down: AtomicUsize,
        tear_down_wins: bool,
        staged: Mutex<Vec<String>>,
        discarded: Mutex<Vec<String>>,
        /// A replacement that lands while the move's state is staged: the session behind the route takes this id, in
        /// place, as the host replaces it.
        replace_on_prepare: Option<String>,
        /// The session's id rewritten in place while the state is staged, with no replacement.
        rewrite_on_prepare: Option<String>,
        /// Clients that attach while the state is staged.
        attach_on_prepare: Option<u64>,
        late_attachments: AtomicU64,
        /// The session behind the route turns busy while the state is staged.
        busy_on_prepare: bool,
    }

    fn port(fake: &Arc<Fake>) -> Port {
        Port {
            fake: Arc::clone(fake),
            draining: false,
            attachments: 0,
            other_attachments: 0,
            open: true,
            worker: false,
            path: Some("/s.jsonl".into()),
            others: AtomicUsize::new(0),
            torn_down: AtomicUsize::new(0),
            tear_down_wins: true,
            staged: Mutex::new(Vec::new()),
            discarded: Mutex::new(Vec::new()),
            replace_on_prepare: None,
            rewrite_on_prepare: None,
            attach_on_prepare: None,
            late_attachments: AtomicU64::new(0),
            busy_on_prepare: false,
        }
    }

    #[async_trait]
    impl ReleaseSettlePort for Port {
        async fn other_requests_settled(&self, _: &str) {}
        fn pending_prompts(&self, _: &str) -> Vec<BoxFuture<'static, ()>> {
            Vec::new()
        }
    }

    #[async_trait]
    impl SessionReleasePort for Port {
        fn draining(&self) -> bool {
            self.draining
        }
        fn host_instance(&self) -> Option<String> {
            Some("host-1".into())
        }
        async fn lookup(&self, session_id: &str) -> Result<ReleaseEntry, LookupFailure> {
            if session_id != "h1" {
                return Err(LookupFailure("unknown_session".into()));
            }
            Ok(ReleaseEntry {
                open: self.open,
                session: (!self.worker).then(|| {
                    Arc::new(Handle(Arc::clone(&self.fake))) as Arc<dyn ReleasableSession>
                }),
                session_path: self.path.clone(),
                attachments: self.attachments,
            })
        }
        fn other_requests(&self, _: &str) -> usize {
            self.others.load(Ordering::SeqCst)
        }
        fn other_attachments(&self, _: &str) -> u64 {
            self.other_attachments + self.late_attachments.load(Ordering::SeqCst)
        }
        async fn prepare_outgoing_state(
            &self,
            _session_path: &str,
            move_id: &str,
        ) -> Result<StagedState, ReleaseWriteError> {
            self.staged.lock().unwrap().push(move_id.to_owned());
            if let Some(replacement) = &self.replace_on_prepare {
                *self.fake.id.lock().unwrap() = replacement.clone();
                self.fake.replacements.fetch_add(1, Ordering::SeqCst);
            }
            if let Some(rewritten) = &self.rewrite_on_prepare {
                *self.fake.id.lock().unwrap() = rewritten.clone();
            }
            if let Some(attachments) = self.attach_on_prepare {
                self.late_attachments.store(attachments, Ordering::SeqCst);
            }
            if self.busy_on_prepare {
                self.fake.activity.lock().unwrap().has_session_work = true;
            }
            Ok(StagedState {
                attempt: format!("attempt-{move_id}"),
                dir: format!("/staged/{move_id}"),
            })
        }
        fn discard_outgoing_state(&self, dir: &str) {
            self.discarded.lock().unwrap().push(dir.to_owned());
        }
        async fn tear_down(&self, _: &str, _: &str) -> bool {
            self.torn_down.fetch_add(1, Ordering::SeqCst);
            self.tear_down_wins
        }
    }

    fn fake() -> Arc<Fake> {
        let fake = Arc::new(Fake::default());
        fake.flushed.store(true, Ordering::SeqCst);
        *fake.id.lock().unwrap() = "sess-1".into();
        fake
    }

    fn takeover() -> ReleaseSessionCommand {
        ReleaseSessionCommand {
            id: Some("r1".into()),
            session_id: "h1".into(),
            reason: json!("takeover"),
            ..Default::default()
        }
    }

    fn mover(move_id: Value) -> ReleaseSessionCommand {
        ReleaseSessionCommand {
            reason: json!("move"),
            move_id,
            target: Some("laptop".into()),
            ..takeover()
        }
    }

    fn code(answer: &Value) -> &str {
        answer["error"].as_str().unwrap_or_default()
    }

    #[tokio::test]
    async fn releases_a_quiet_session_and_records_the_takeover_entry() {
        let fake = fake();
        let port = port(&fake);
        let answer = release_session(&port, &takeover()).await;
        assert_eq!(answer["success"], json!(true));
        assert_eq!(
            answer["data"],
            json!({"released":true,"session_path":"/s.jsonl","session_id":"sess-1","attachments":0,"dropped":{"deliveries":[],"user_messages":[]}})
        );
        assert_eq!(port.torn_down.load(Ordering::SeqCst), 1);
        let appended = fake.appended.lock().unwrap();
        assert_eq!(appended.len(), 1);
        assert_eq!(appended[0].0, SESSION_RELEASED_ENTRY_TYPE);
        assert_eq!(appended[0].1["reason"], json!("takeover"));
        assert_eq!(appended[0].1["host_instance"], json!("host-1"));
        assert!(appended[0].1.get("move_id").is_none());
        assert_eq!(fake.closed.load(Ordering::SeqCst), 1);
        // A release leaves admission closed.
        assert_eq!(fake.reopened.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_move_seals_with_its_move_id_target_and_session_id() {
        let fake = fake();
        let answer = release_session(&port(&fake), &mover(json!("m-1"))).await;
        assert_eq!(answer["success"], json!(true));
        let appended = fake.appended.lock().unwrap();
        assert_eq!(appended[0].1["move_id"], json!("m-1"));
        assert_eq!(appended[0].1["target"], json!("laptop"));
        assert_eq!(appended[0].1["session_id"], json!("sess-1"));
        assert_eq!(appended[0].1[STATE_ATTEMPT_FIELD], json!("attempt-m-1"));
    }

    #[tokio::test]
    async fn a_move_exports_extension_state_into_its_staged_attempt() {
        let fake = fake();
        let port = port(&fake);
        let answer = release_session(&port, &mover(json!("m-1"))).await;
        assert_eq!(answer["success"], json!(true));
        // Staged before the seal, and the export ran against exactly that folder while the runtime was live.
        assert_eq!(*port.staged.lock().unwrap(), vec!["m-1".to_owned()]);
        assert_eq!(
            *fake.exports.lock().unwrap(),
            vec![("m-1".to_owned(), "/staged/m-1".to_owned())]
        );
        // A sealed attempt keeps its folder: it is the move's state.
        assert!(port.discarded.lock().unwrap().is_empty());
        // A takeover stages nothing: it is not a move.
        let fake = self::fake();
        let port = self::port(&fake);
        assert_eq!(
            release_session(&port, &takeover()).await["success"],
            json!(true)
        );
        assert!(port.staged.lock().unwrap().is_empty());
        assert!(fake.exports.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_failed_export_abandons_its_staging_and_answers_release_failed() {
        let fake = fake();
        *fake.export_error.lock().unwrap() =
            Some("ext could not write its state for the move".into());
        let port = port(&fake);
        let answer = release_session(&port, &mover(json!("m-1"))).await;
        assert_eq!(code(&answer), RPC_ERROR_RELEASE_FAILED);
        assert_eq!(
            answer["errorData"]["detail"],
            json!("ext could not write its state for the move")
        );
        // What the attempt staged is never bundled, and the retry stages afresh.
        assert_eq!(
            *port.discarded.lock().unwrap(),
            vec!["/staged/m-1".to_owned()]
        );
        assert!(fake.appended.lock().unwrap().is_empty());
        assert!(fake.reopened.load(Ordering::SeqCst) >= 1);
        assert_eq!(port.torn_down.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_refused_seal_abandons_the_staged_attempt_too() {
        let fake = fake();
        *fake.append_error.lock().unwrap() = Some(ReleaseWriteError::Other("disk full".into()));
        let port = port(&fake);
        let answer = release_session(&port, &mover(json!("m-1"))).await;
        assert_eq!(code(&answer), RPC_ERROR_RELEASE_FAILED);
        assert_eq!(
            *port.discarded.lock().unwrap(),
            vec!["/staged/m-1".to_owned()]
        );
    }

    #[tokio::test]
    async fn refuses_unknown_reasons_and_unplain_move_ids() {
        let fake = fake();
        let port = port(&fake);
        for command in [
            ReleaseSessionCommand {
                reason: json!("other"),
                ..takeover()
            },
            ReleaseSessionCommand {
                reason: json!(7),
                ..takeover()
            },
            mover(Value::Null),
            mover(json!("../escape")),
            mover(json!("a".repeat(129))),
        ] {
            assert_eq!(
                code(&release_session(&port, &command).await),
                RPC_ERROR_INVALID_RELEASE_REASON
            );
        }
        assert_eq!(fake.closed.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn refuses_a_move_of_a_session_whose_id_is_not_plain() {
        let fake = fake();
        *fake.id.lock().unwrap() = "../up".into();
        let answer = release_session(&port(&fake), &mover(json!("m-1"))).await;
        assert_eq!(code(&answer), RPC_ERROR_RELEASE_UNSUPPORTED);
        assert_eq!(answer["errorData"]["detail"], json!("session_id_not_plain"));
        assert!(fake.appended.lock().unwrap().is_empty());
        // A takeover does not record the id, so it is not subject to this.
        assert_eq!(
            release_session(&port(&fake), &takeover()).await["success"],
            json!(true)
        );
    }

    #[tokio::test]
    async fn refuses_while_draining_and_for_unsupported_or_closing_entries() {
        let fake = fake();
        let mut draining = port(&fake);
        draining.draining = true;
        assert_eq!(
            code(&release_session(&draining, &takeover()).await),
            RPC_ERROR_HOST_DRAINING
        );

        let mut closing = port(&fake);
        closing.open = false;
        assert_eq!(
            code(&release_session(&closing, &takeover()).await),
            RPC_ERROR_SESSION_CLOSING
        );

        let mut worker = port(&fake);
        worker.worker = true;
        let answer = release_session(&worker, &takeover()).await;
        assert_eq!(code(&answer), RPC_ERROR_RELEASE_UNSUPPORTED);
        assert_eq!(answer["errorData"]["detail"], json!("worker_runtime"));

        let mut pathless = port(&fake);
        pathless.path = None;
        let answer = release_session(&pathless, &takeover()).await;
        assert_eq!(answer["errorData"]["detail"], json!("no_session_file"));

        let unknown = ReleaseSessionCommand {
            session_id: "nope".into(),
            ..takeover()
        };
        assert_eq!(
            code(&release_session(&port(&fake), &unknown).await),
            "unknown_session"
        );
    }

    #[tokio::test]
    async fn refuses_other_clients_unless_forced() {
        let fake = fake();
        let mut attached = port(&fake);
        attached.attachments = 2;
        attached.other_attachments = 2;
        let answer = release_session(&attached, &takeover()).await;
        assert_eq!(code(&answer), RPC_ERROR_ATTACHED);
        assert_eq!(answer["errorData"]["attachments"], json!(2));
        let forced = ReleaseSessionCommand {
            force: Some(true),
            ..takeover()
        };
        let answer = release_session(&attached, &forced).await;
        assert_eq!(answer["success"], json!(true));
        assert_eq!(answer["data"]["attachments"], json!(2));
    }

    #[tokio::test]
    async fn the_connection_that_asked_is_not_another_client() {
        let fake = fake();
        let mut asking = port(&fake);
        // One attachment: the connection that asked. It is drained with the rest, never a refusal.
        asking.attachments = 1;
        asking.other_attachments = 0;
        let answer = release_session(&asking, &takeover()).await;
        assert_eq!(answer["success"], json!(true));
        assert_eq!(answer["data"]["attachments"], json!(1));
    }

    #[tokio::test]
    async fn a_busy_session_is_refused_with_its_signals_and_nothing_changed() {
        let fake = fake();
        fake.activity.lock().unwrap().is_streaming = true;
        let answer = release_session(&port(&fake), &takeover()).await;
        assert_eq!(code(&answer), RPC_ERROR_TURN_ACTIVE);
        assert_eq!(answer["errorData"]["busy"], json!(["turn"]));
        assert_eq!(fake.closed.load(Ordering::SeqCst), 0);
        assert_eq!(fake.aborts.load(Ordering::SeqCst), 0);

        let fake = self::fake();
        fake.activity.lock().unwrap().is_bash_running = true;
        let answer = release_session(&port(&fake), &takeover()).await;
        assert_eq!(code(&answer), RPC_ERROR_SESSION_BUSY);
        assert_eq!(answer["errorData"]["busy"], json!(["bash"]));

        let fake = self::fake();
        let port = port(&fake);
        port.others.store(1, Ordering::SeqCst);
        assert_eq!(
            release_session(&port, &takeover()).await["errorData"]["busy"],
            json!(["request"])
        );
    }

    #[tokio::test]
    async fn queued_input_names_the_interrupt_retry() {
        let fake = fake();
        *fake.queued.lock().unwrap() = vec!["owed".into()];
        let answer = release_session(&port(&fake), &takeover()).await;
        assert_eq!(code(&answer), RPC_ERROR_TURN_ACTIVE);
        assert_eq!(
            answer["errorData"]["retry_with"],
            json!({"interrupt": true})
        );
        assert_eq!(answer["errorData"]["hint"], json!(RELEASE_QUEUED_HINT));
    }

    #[tokio::test]
    async fn an_interrupt_takes_the_queue_aborts_and_releases() {
        let fake = fake();
        fake.activity.lock().unwrap().is_streaming = true;
        *fake.queued.lock().unwrap() = vec!["owed".into()];
        *fake.pending.lock().unwrap() = vec!["d1".into()];
        let command = ReleaseSessionCommand {
            interrupt: Some(true),
            ..takeover()
        };
        let answer = release_session(&port(&fake), &command).await;
        assert_eq!(answer["success"], json!(true));
        assert_eq!(
            answer["data"]["dropped"],
            json!({"deliveries":["d1"],"user_messages":["owed"]})
        );
        assert!(fake.aborts.load(Ordering::SeqCst) >= 1);
        assert_eq!(
            fake.appended.lock().unwrap()[0].1["interrupted"],
            json!(true)
        );
    }

    #[tokio::test]
    async fn a_failed_write_reopens_admission_and_answers_release_failed_with_what_was_taken() {
        let fake = fake();
        fake.activity.lock().unwrap().is_streaming = true;
        *fake.queued.lock().unwrap() = vec!["owed".into()];
        *fake.append_error.lock().unwrap() = Some(ReleaseWriteError::Other("disk full".into()));
        let command = ReleaseSessionCommand {
            interrupt: Some(true),
            ..takeover()
        };
        let answer = release_session(&port(&fake), &command).await;
        assert_eq!(code(&answer), RPC_ERROR_RELEASE_FAILED);
        assert_eq!(answer["errorData"]["detail"], json!("disk full"));
        assert_eq!(answer["errorData"]["interrupted"], json!(true));
        assert_eq!(
            answer["errorData"]["dropped"]["user_messages"],
            json!(["owed"])
        );
        assert_eq!(answer["errorData"]["taken_from"], json!("sess-1"));
        assert!(fake.reopened.load(Ordering::SeqCst) >= 1);
    }

    #[tokio::test]
    async fn a_header_write_failure_is_this_releases_failure() {
        let fake = fake();
        fake.flushed.store(false, Ordering::SeqCst);
        *fake.header_error.lock().unwrap() = Some("EACCES".into());
        let answer = release_session(&port(&fake), &takeover()).await;
        assert_eq!(code(&answer), RPC_ERROR_RELEASE_FAILED);
        assert_eq!(answer["errorData"]["detail"], json!("EACCES"));
        assert!(fake.appended.lock().unwrap().is_empty());
        assert_eq!(fake.reopened.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_moved_away_file_is_refused_with_its_own_code() {
        let fake = fake();
        let moved = SessionMovedAwayError::new(
            "/s.jsonl",
            RefusedOwnership {
                state: RefusedState::Moved,
                move_id: "m".into(),
                target: "t".into(),
            },
        );
        *fake.append_error.lock().unwrap() = Some(ReleaseWriteError::MovedAway(moved.clone()));
        let answer = release_session(&port(&fake), &takeover()).await;
        assert_eq!(code(&answer), "session_moved_away");
        assert_eq!(answer["errorData"]["detail"], json!(moved.to_string()));
    }

    #[tokio::test]
    async fn losing_the_close_claim_answers_session_closing_and_reopens_admission() {
        let fake = fake();
        let mut port = port(&fake);
        port.tear_down_wins = false;
        let answer = release_session(&port, &takeover()).await;
        assert_eq!(code(&answer), RPC_ERROR_SESSION_CLOSING);
        assert_eq!(fake.reopened.load(Ordering::SeqCst), 1);
    }

    fn expecting(expected: Value) -> ReleaseSessionCommand {
        ReleaseSessionCommand {
            expect_session_id: Some(expected),
            ..takeover()
        }
    }

    /// senpi#6484: nothing was sealed, closed, torn down or interrupted.
    fn assert_nothing_released(fake: &Fake, port: &Port) {
        assert!(fake.appended.lock().unwrap().is_empty());
        assert_eq!(fake.closed.load(Ordering::SeqCst), 0);
        assert_eq!(fake.aborts.load(Ordering::SeqCst), 0);
        assert_eq!(port.torn_down.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn another_session_behind_the_route_is_refused_session_mismatch_naming_only_the_expected_id()
     {
        let fake = fake();
        let port = port(&fake);
        let answer = release_session(&port, &expecting(json!("old-session"))).await;
        assert_eq!(code(&answer), RPC_ERROR_SESSION_MISMATCH);
        assert_eq!(answer["errorCode"], json!(RPC_ERROR_SESSION_MISMATCH));
        assert_eq!(answer["errorData"], json!({"expected": "old-session"}));
        assert!(!answer.to_string().contains("sess-1"));
        assert_nothing_released(&fake, &port);
    }

    #[tokio::test]
    async fn an_interrupting_release_refused_at_the_first_compare_takes_nothing_out_of_the_session()
    {
        let fake = fake();
        fake.activity.lock().unwrap().is_streaming = true;
        *fake.queued.lock().unwrap() = vec!["owed".into()];
        let port = port(&fake);
        let command = ReleaseSessionCommand {
            interrupt: Some(true),
            ..expecting(json!("old-session"))
        };
        let answer = release_session(&port, &command).await;
        assert_eq!(code(&answer), RPC_ERROR_SESSION_MISMATCH);
        assert!(answer["errorData"].get("interrupted").is_none());
        assert!(answer["errorData"].get("dropped").is_none());
        assert!(answer["errorData"].get("taken_from").is_none());
        assert_eq!(*fake.queued.lock().unwrap(), vec!["owed".to_owned()]);
        assert!(fake.activity.lock().unwrap().is_streaming);
        assert_nothing_released(&fake, &port);
    }

    #[tokio::test]
    async fn the_expected_session_releases_as_before() {
        let fake = fake();
        let answer = release_session(&port(&fake), &expecting(json!("sess-1"))).await;
        assert_eq!(answer["success"], json!(true));
        assert_eq!(answer["data"]["session_path"], json!("/s.jsonl"));
        assert_eq!(fake.appended.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_malformed_expected_id_is_refused_invalid_session_id_and_releases_nothing() {
        for malformed in [
            json!(""),
            json!("a".repeat(513)),
            json!("../s1"),
            json!(42),
            Value::Null,
        ] {
            let fake = fake();
            let port = port(&fake);
            let answer = release_session(&port, &expecting(malformed.clone())).await;
            assert_eq!(code(&answer), RPC_ERROR_INVALID_SESSION_ID, "{malformed}");
            assert_nothing_released(&fake, &port);
        }
    }

    #[tokio::test]
    async fn a_replacement_landing_during_the_export_is_refused_at_the_second_compare_with_the_staging_gone()
     {
        let fake = fake();
        let mut port = port(&fake);
        port.replace_on_prepare = Some("new-session".into());
        let command = ReleaseSessionCommand {
            expect_session_id: Some(json!("sess-1")),
            ..mover(json!("m-1"))
        };
        let answer = release_session(&port, &command).await;
        assert_eq!(code(&answer), RPC_ERROR_SESSION_MISMATCH);
        assert_eq!(answer["errorData"]["expected"], json!("sess-1"));
        assert!(!answer.to_string().contains("new-session"));
        assert!(fake.appended.lock().unwrap().is_empty());
        assert_eq!(port.torn_down.load(Ordering::SeqCst), 0);
        assert_eq!(
            *port.discarded.lock().unwrap(),
            vec!["/staged/m-1".to_owned()]
        );
        assert_eq!(fake.reopened.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_mismatch_after_an_interrupt_says_which_session_the_taken_input_came_from() {
        let fake = fake();
        fake.activity.lock().unwrap().is_streaming = true;
        *fake.queued.lock().unwrap() = vec!["owed".into()];
        let mut port = port(&fake);
        port.replace_on_prepare = Some("new-session".into());
        let command = ReleaseSessionCommand {
            interrupt: Some(true),
            expect_session_id: Some(json!("sess-1")),
            ..mover(json!("m-1"))
        };
        let answer = release_session(&port, &command).await;
        assert_eq!(code(&answer), RPC_ERROR_SESSION_MISMATCH);
        assert_eq!(answer["errorData"]["expected"], json!("sess-1"));
        assert_eq!(answer["errorData"]["taken_from"], json!("sess-1"));
        assert_eq!(answer["errorData"]["interrupted"], json!(true));
        assert_eq!(
            answer["errorData"]["dropped"]["user_messages"],
            json!(["owed"])
        );
        assert!(fake.appended.lock().unwrap().is_empty());
    }

    /// A move release of a session running a turn with input queued after it.
    fn interrupting_move() -> (Arc<Fake>, ReleaseSessionCommand) {
        let fake = fake();
        fake.activity.lock().unwrap().is_streaming = true;
        *fake.queued.lock().unwrap() = vec!["after the work".into()];
        let command = ReleaseSessionCommand {
            interrupt: Some(true),
            ..mover(json!("m-1"))
        };
        (fake, command)
    }

    // senpi rpc-release-during-replacement.test.ts (f57a65bb7d, 9f1b216bf1): a move release without expectSessionId that
    // a replacement crosses is refused session_mismatch and nothing is sealed on the successor, quiet or busy; after an
    // interrupt the refusal says which session the taken input came from.
    #[tokio::test]
    async fn a_release_a_replacement_crosses_is_refused_not_sealed_on_the_successor() {
        for (interrupt, successor_busy) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let (fake, command) = if interrupt {
                interrupting_move()
            } else {
                (fake(), mover(json!("m-1")))
            };
            let mut port = port(&fake);
            port.replace_on_prepare = Some("new-session".into());
            port.busy_on_prepare = successor_busy;
            let case = format!("interrupt {interrupt}, successor busy {successor_busy}");

            let answer = release_session(&port, &command).await;

            assert_eq!(
                code(&answer),
                RPC_ERROR_SESSION_MISMATCH,
                "{case}: {answer}"
            );
            assert!(answer["errorData"].get("expected").is_none(), "{case}");
            if interrupt {
                assert_eq!(answer["errorData"]["interrupted"], json!(true), "{case}");
                assert_eq!(
                    answer["errorData"]["dropped"]["user_messages"],
                    json!(["after the work"]),
                    "{case}"
                );
                assert_eq!(answer["errorData"]["taken_from"], json!("sess-1"), "{case}");
            } else {
                assert!(answer["errorData"].get("taken_from").is_none(), "{case}");
            }
            assert!(!answer.to_string().contains("new-session"), "{case}");
            assert!(fake.appended.lock().unwrap().is_empty(), "{case}");
            assert_eq!(port.torn_down.load(Ordering::SeqCst), 0, "{case}");
            assert_eq!(
                *port.discarded.lock().unwrap(),
                vec!["/staged/m-1".to_owned()],
                "{case}"
            );
        }
    }

    // senpi 9f1b216bf1: an interrupting release refused after another client attached says which session its taken
    // input came from; crossed by a replacement, it answers session_mismatch before the attached check would.
    #[tokio::test]
    async fn an_interrupting_release_refused_after_a_client_attached_names_where_its_input_came_from()
     {
        for crossed in [true, false] {
            let (fake, command) = interrupting_move();
            let mut port = port(&fake);
            port.attach_on_prepare = Some(1);
            if crossed {
                port.replace_on_prepare = Some("new-session".into());
            }

            let answer = release_session(&port, &command).await;

            let expected = if crossed {
                RPC_ERROR_SESSION_MISMATCH
            } else {
                RPC_ERROR_ATTACHED
            };
            assert_eq!(code(&answer), expected, "crossed {crossed}: {answer}");
            assert_eq!(answer["errorData"]["interrupted"], json!(true));
            assert_eq!(
                answer["errorData"]["dropped"]["user_messages"],
                json!(["after the work"])
            );
            assert_eq!(answer["errorData"]["taken_from"], json!("sess-1"));
            assert!(fake.appended.lock().unwrap().is_empty());
        }
    }

    // senpi 9f1b216bf1 (rpc-release-session-delivery.test.ts): still busy after its interrupt, a release's refusal carries
    // what was taken and the session it came from.
    #[tokio::test]
    async fn a_release_still_busy_after_its_interrupt_names_where_its_input_came_from() {
        let (fake, command) = interrupting_move();
        let mut port = port(&fake);
        port.busy_on_prepare = true;

        let answer = release_session(&port, &command).await;

        assert_eq!(code(&answer), RPC_ERROR_SESSION_BUSY, "{answer}");
        assert_eq!(answer["errorData"]["interrupted"], json!(true));
        assert_eq!(answer["errorData"]["taken_from"], json!("sess-1"));
        assert!(fake.appended.lock().unwrap().is_empty());
    }

    // senpi e90eb7a5e1: the id a refusal names is read once, at the first lookup. Rewritten in place on the same session
    // while the release waits, with no replacement, it is not a crossing, and the refusal still names the session the
    // release began on.
    #[tokio::test]
    async fn a_refusal_names_the_session_the_release_began_on_when_its_id_is_rewritten_in_place() {
        let (fake, command) = interrupting_move();
        let mut port = port(&fake);
        port.attach_on_prepare = Some(1);
        port.rewrite_on_prepare = Some("rewritten".into());

        let answer = release_session(&port, &command).await;

        assert_eq!(code(&answer), RPC_ERROR_ATTACHED, "{answer}");
        assert_eq!(answer["errorData"]["taken_from"], json!("sess-1"));
        assert_eq!(
            answer["errorData"]["dropped"]["user_messages"],
            json!(["after the work"])
        );
    }

    // senpi#3680: the seal names the session id read after the interrupt's awaits, so that is the one checked; an id
    // rewritten in place to one that is not plain seals nothing and the staged attempt is abandoned.
    #[tokio::test]
    async fn a_move_whose_session_id_stops_being_plain_during_the_interrupt_seals_nothing() {
        let (fake, command) = interrupting_move();
        let mut port = port(&fake);
        port.rewrite_on_prepare = Some("a".repeat(129));

        let answer = release_session(&port, &command).await;

        assert_eq!(code(&answer), RPC_ERROR_RELEASE_UNSUPPORTED, "{answer}");
        assert_eq!(answer["errorData"]["detail"], json!("session_id_not_plain"));
        assert_eq!(answer["errorData"]["interrupted"], json!(true));
        assert!(fake.appended.lock().unwrap().is_empty());
        assert_eq!(port.torn_down.load(Ordering::SeqCst), 0);
        assert_eq!(
            *port.discarded.lock().unwrap(),
            vec!["/staged/m-1".to_owned()]
        );
    }

    // senpi 9f1b216bf1: a 512-character id is within the identifier limit, so it is compared, not refused as invalid.
    #[tokio::test]
    async fn a_512_character_expected_id_is_compared_not_refused_as_invalid() {
        let fake = fake();
        let port = port(&fake);
        let longest = json!("a".repeat(512));

        let answer = release_session(&port, &expecting(longest.clone())).await;

        assert_eq!(code(&answer), RPC_ERROR_SESSION_MISMATCH);
        assert_eq!(answer["errorData"]["expected"], longest);
        assert_nothing_released(&fake, &port);
    }

    #[test]
    fn parses_the_wire_command() {
        let command = ReleaseSessionCommand::from_wire(&json!({
            "type":"release_session","id":"1","sessionId":"h1","reason":"move","moveId":"m","target":"t","force":true,"interrupt":false
        }))
        .unwrap();
        assert_eq!(command.session_id, "h1");
        assert_eq!(command.force, Some(true));
        assert_eq!(command.interrupt, Some(false));
        assert_eq!(command.expect_session_id, None);
        let expecting = ReleaseSessionCommand::from_wire(&json!({
            "type":"release_session","sessionId":"h1","reason":"takeover","expectSessionId":"s-1"
        }))
        .unwrap();
        assert_eq!(expecting.expect_session_id, Some(json!("s-1")));
        assert!(ReleaseSessionCommand::from_wire(&json!({"type":"prompt"})).is_none());
    }

    /// A session file whose last release for `move_id` sealed `attempt`, or no seal at all.
    fn session_file_with_seal(attempt: Option<&str>, move_id: &str) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut text = String::from("{\"type\":\"session\",\"id\":\"s\"}\n");
        if let Some(attempt) = attempt {
            text.push_str(&format!(
                "{{\"type\":\"custom\",\"customType\":\"{SESSION_RELEASED_ENTRY_TYPE}\",\"data\":{{\"reason\":\"move\",\"move_id\":\"{move_id}\",\"{STATE_ATTEMPT_FIELD}\":\"{attempt}\"}}}}\n"
            ));
        }
        std::fs::write(&path, text).unwrap();
        let path = path.to_string_lossy().into_owned();
        (dir, path)
    }

    #[test]
    fn a_new_attempt_clears_unsealed_attempts_but_keeps_the_sealed_one() {
        let (_dir, session) = session_file_with_seal(Some("keepme1"), "m-1");
        let root = outgoing_state_dir(&session, "m-1");
        std::fs::create_dir_all(root.join("keepme1")).unwrap();
        std::fs::create_dir_all(root.join("dead2")).unwrap();
        let staged = prepare_outgoing_state(&session, "m-1").unwrap();
        assert_eq!(staged.attempt.len(), 16);
        assert!(staged.attempt.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(root.join(&staged.attempt), PathBuf::from(&staged.dir));
        assert!(Path::new(&staged.dir).is_dir());
        // The sealed attempt is the move's state and stays; an attempt that never sealed is dead.
        assert!(root.join("keepme1").is_dir());
        assert!(!root.join("dead2").exists());
        // An abandoned attempt is removed whole.
        discard_outgoing_state(&staged.dir);
        assert!(!Path::new(&staged.dir).exists());
    }

    #[test]
    fn a_seal_that_names_no_plain_attempt_keeps_nothing() {
        let (_dir, session) = session_file_with_seal(Some("../escape"), "m-1");
        let root = outgoing_state_dir(&session, "m-1");
        std::fs::create_dir_all(root.join("old")).unwrap();
        let staged = prepare_outgoing_state(&session, "m-1").unwrap();
        assert!(!root.join("old").exists());
        assert!(Path::new(&staged.dir).is_dir());
    }

    #[test]
    fn a_move_stages_beside_the_session_file() {
        assert_eq!(
            outgoing_state_dir("/sessions/a/s.jsonl", "m-1"),
            PathBuf::from("/sessions/a/.move-state/out/m-1")
        );
    }

    /// senpi#7262: an asked-again release of an already-sealed move re-owns its record to the prior attempt and
    /// merges this attempt's input into it; it does not append a second seal or stage a new attempt.
    #[tokio::test]
    async fn an_asked_again_release_of_a_sealed_move_merges_the_prior_record_with_this_input() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = dir.path().join("s.jsonl");
        std::fs::write(
            &session_path,
            format!("{{\"type\":\"session\",\"id\":\"sess-1\"}}\n{{\"type\":\"custom\",\"customType\":\"{}\",\"data\":{{\"reason\":\"move\",\"move_id\":\"m-1\",\"session_id\":\"sess-1\",\"state_attempt\":\"attempt-prior\",\"target\":\"laptop\"}}}}\n", SESSION_RELEASED_ENTRY_TYPE),
        )
        .unwrap();
        // Prior record owned by the sealed attempt.
        let dropped_dir = session_path.parent().unwrap().join(".move-state/dropped");
        std::fs::create_dir_all(&dropped_dir).unwrap();
        std::fs::write(
            dropped_dir.join("s.m-1.attempt-prior.json"),
            "{\"format\":1,\"moveId\":\"m-1\",\"sessionId\":\"sess-1\",\"attempt\":\"attempt-prior\",\"userMessages\":[\"first\"]}\n",
        )
        .unwrap();

        let fake = fake();
        fake.id.lock().unwrap().clear();
        *fake.id.lock().unwrap() = "sess-1".into();
        fake.activity.lock().unwrap().is_streaming = true;
        *fake.queued.lock().unwrap() = vec!["second".into()];
        let mut port = port(&fake);
        port.path = Some(session_path.to_string_lossy().into_owned());
        let command = ReleaseSessionCommand {
            interrupt: Some(true),
            ..mover(json!("m-1"))
        };
        let answer = release_session(&port, &command).await;
        assert_eq!(answer["success"], json!(true));
        assert_eq!(
            answer["data"]["dropped"]["user_messages"],
            json!(["first", "second"])
        );
        // No second seal is appended; the staged attempt is reused (none newly staged).
        assert!(fake.appended.lock().unwrap().is_empty());
        assert!(port.staged.lock().unwrap().is_empty());
        // The record is re-owned to the prior attempt and holds the merged list.
        let record_text =
            std::fs::read_to_string(dropped_dir.join("s.m-1.attempt-prior.json")).unwrap();
        assert!(record_text.contains("\"first\""));
        assert!(record_text.contains("\"second\""));
    }

    /// senpi#7262: a release of a move that does not hold the prior seal writes its own record under its own
    /// attempt and appends its own seal; it does not inherit a stale record from another move.
    #[tokio::test]
    async fn a_release_of_a_move_that_does_not_hold_the_prior_seal_writes_its_own_record() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = dir.path().join("s.jsonl");
        // A seal for a *different* move, with its own record, must not be inherited.
        std::fs::write(
            &session_path,
            format!("{{\"type\":\"session\",\"id\":\"sess-1\"}}\n{{\"type\":\"custom\",\"customType\":\"{}\",\"data\":{{\"reason\":\"move\",\"move_id\":\"m-0\",\"session_id\":\"sess-1\",\"state_attempt\":\"attempt-old\",\"target\":\"laptop\"}}}}\n", SESSION_RELEASED_ENTRY_TYPE),
        )
        .unwrap();
        let dropped_dir = session_path.parent().unwrap().join(".move-state/dropped");
        std::fs::create_dir_all(&dropped_dir).unwrap();
        std::fs::write(
            dropped_dir.join("s.m-0.attempt-old.json"),
            "{\"format\":1,\"moveId\":\"m-0\",\"sessionId\":\"sess-1\",\"attempt\":\"attempt-old\",\"userMessages\":[\"old\"]}\n",
        )
        .unwrap();

        let fake = fake();
        fake.id.lock().unwrap().clear();
        *fake.id.lock().unwrap() = "sess-1".into();
        fake.activity.lock().unwrap().is_streaming = true;
        *fake.queued.lock().unwrap() = vec!["new".into()];
        let mut port = port(&fake);
        port.path = Some(session_path.to_string_lossy().into_owned());
        let command = ReleaseSessionCommand {
            interrupt: Some(true),
            ..mover(json!("m-1"))
        };
        let answer = release_session(&port, &command).await;
        assert_eq!(answer["success"], json!(true));
        // Its own record holds only this move's input.
        let own_record = dropped_dir.join("s.m-1.attempt-m-1.json");
        // The fake port stages "attempt-m-1"; the record is written under that attempt.
        assert!(own_record.exists(), "own record should be written");
        let text = std::fs::read_to_string(&own_record).unwrap();
        assert!(text.contains("\"new\""));
        assert!(!text.contains("\"old\""));
        // The other move's record is untouched.
        let old_text = std::fs::read_to_string(dropped_dir.join("s.m-0.attempt-old.json")).unwrap();
        assert!(old_text.contains("\"old\""));
        // A seal for m-1 is appended.
        let appended = fake.appended.lock().unwrap();
        assert_eq!(appended.len(), 1);
        assert_eq!(appended[0].1["move_id"], json!("m-1"));
    }
}
