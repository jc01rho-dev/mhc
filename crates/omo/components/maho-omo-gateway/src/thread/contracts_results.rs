//! Discriminated thread result unions.
//!
//! Upstream counterpart: `thread/contracts/results.ts` (omo v5.1.79). The error branch is shared data, never an
//! exception. One field names a session (#14044 step 4a): every result that names one carries `thread`, the exact
//! string the verbs take back; routing ids, sockets, session paths and endpoint internals stay in the address book.

use maho_thread_address_core::DeviceListing;
use serde::{Deserialize, Serialize};

use super::contracts_state::{ThreadActivity, ThreadModel, ThreadRetryWait, ThreadState};
use super::control::port::CloseGraceful;
use super::errors::ThreadToolFailure;
use super::types::{DeliveryWait, ReceiptOutcome};
use super::worktree::thread_worktree::ThreadWorktree;

/// The field a call made under the caller's own `idempotency_key` carries its receipt's expiry in (ISO time, #14951):
/// until then a repeat under that key answers this result again and acts no second time (`tool_receipts::RECEIPT_HORIZON_MS`).
/// Absent when the caller named no key.
pub const RECEIPT_EXPIRES_AT_FIELD: &str = "receipt_expires_at";

/// `result` with when its receipt expires (`expires_at`, epoch milliseconds) as the ISO time
/// [`RECEIPT_EXPIRES_AT_FIELD`] carries: the answer to a call that named its key.
pub fn with_receipt_expiry(mut result: serde_json::Value, expires_at: i64) -> serde_json::Value {
    if let Some(object) = result.as_object_mut() {
        object.insert(
            RECEIPT_EXPIRES_AT_FIELD.to_owned(),
            serde_json::Value::String(super::remote::ports::iso_from_ms(expires_at)),
        );
    }
    result
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ThreadDataError {
    Error { error: ThreadToolFailure },
}

impl ThreadDataError {
    pub fn of(error: ThreadToolFailure) -> Self {
        Self::Error { error }
    }
}

/// Deprecated beside `state`, kept for one release: `resumable` when no engine holds the thread, else `live`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadStatus {
    Live,
    Resumable,
}

impl ThreadStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Resumable => "resumable",
        }
    }
}

/// The endpoint serving a thread: a host (with the session's routing id) or a terminal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadEndpointSummary {
    pub kind: String,
    pub socket: String,
    pub routing_id: Option<String>,
    pub durable_session_id: String,
}

/// A thread as the address book and the controls hold it, never as a tool answers it: `thread_id` is its durable id
/// and `endpoint` names the socket and routing id that reach it. Tool results carry [`ThreadResultSummary`] instead.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadSummary {
    pub thread_id: String,
    pub name: String,
    pub status: ThreadStatus,
    pub cwd: String,
    pub created_at: String,
    pub updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<ThreadEndpointSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alive: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controls: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<Vec<String>>,
}

/// A thread as a tool result names it (#14044 step 4a): `thread` is the address every thread tool takes back, and
/// only what a model acts on is kept. `link` is `[title](omo-thread://v1/<thread>)`, pasted when telling the user
/// about the thread.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadResultSummary {
    pub thread: String,
    pub name: String,
    /// Set when the name is only a fallback (first message or folder), never a real name (thread-address-core `rowName`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unnamed: Option<bool>,
    pub status: ThreadStatus,
    pub state: ThreadState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ThreadModel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<ThreadActivity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    /// A running thread asleep between provider retries (senpi#7025, #14278).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_on: Option<ThreadRetryWait>,
    /// The version of the engine that endpoint runs, as its `get_protocol_info` names it (#14278).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_version: Option<String>,
    /// Set when this device's thread runs an older engine than the one installed here (#15901).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_outdated: Option<crate::thread::engine_outdated::EngineOutdated>,
    /// This device's undelivered messages for the thread (#14428): how many, where, since when.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backlog: Option<ThreadBacklog>,
    /// Set when the row comes from another device's cached listing: when that listing was taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of: Option<String>,
    /// The display name of the device that holds the thread, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    pub cwd: String,
    pub created_at: String,
    pub updated_at: Option<String>,
    pub link: String,
    /// The account device that holds the thread, when it is not this device's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controls: Option<Vec<String>>,
    /// Present only on a thread listed from disk because its endpoint stopped answering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<ThreadWorktree>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warnings: Option<Vec<ThreadToolFailure>>,
    /// The session that opened this thread (#15221 row 25), when this device's store knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<ThreadCreatedBy>,
}

/// Who opened a thread (#15221 row 25): the opener's thread, and its device when known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadCreatedBy {
    pub thread: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
}

/// A send's delivery kind, in FAP's names (#16509): `steer` joined the running turn, `new_turn` started one,
/// `follow_up` waits behind it, `queued_offline` waits for a wake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum ThreadDelivery {
    #[serde(rename = "steer", alias = "steered")]
    Steer { turn_id: String },
    #[serde(rename = "new_turn", alias = "started")]
    NewTurn { turn_id: String },
    #[serde(rename = "follow_up", alias = "queued")]
    FollowUp {
        queue_position: i64,
        /// What the receiver waits on while the delivery is queued (#13014).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        waiting_on: Option<DeliveryWait>,
        /// A follow-up's own turn id, promised at enqueue (#15871).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
    },
    #[serde(rename = "queued_offline")]
    QueuedOffline { queue_position: i64 },
}

/// The receipt's delivery kind (FAP's names, #16509) for a turn the engine's admission answer proves: the engine
/// and the store say `started` or `steered`, a receipt says `new_turn` or `steer`.
pub fn turn_delivery_kind(admission: &str) -> Option<&'static str> {
    match admission {
        "started" => Some("new_turn"),
        "steered" => Some("steer"),
        _ => None,
    }
}

/// What a send through the session gateway adds to a delivery result: the durable `delivery_id` and the lane the
/// target used. The kind of endpoint that served the target is an endpoint internal (#14044) and stays out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadGatewayDeliveryFacts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_mode: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadAddressResolution {
    Id,
    ExactName,
    Fuzzy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadReadSource {
    LiveHost,
    SessionJsonl,
}

/// Why a read fell back to the file: the host's turn is busy, its host stopped answering, or the caller asked for a
/// file cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadFileReadReason {
    HostBusy,
    HostNotAnswering,
    FileCursor,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadTranscriptItem {
    pub seq: i64,
    pub role: String,
    pub content: String,
}

/// `thread_create` answers the thread it made or opened flat: its `thread` is the address to pass back.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadCreateOk {
    #[serde(flatten)]
    pub thread: ThreadResultSummary,
    pub deduplicated: bool,
}

/// One thread's undelivered backlog as a listing row shows it (#14428): the oldest wait is ISO 8601.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadBacklog {
    pub held: i64,
    pub held_by_session: i64,
    pub waiting_in_gateway: i64,
    pub oldest_at: String,
}

/// One device of this account as `thread_list` reports it across devices (omo #14305, #14304, #14308, #14295).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadDevice {
    pub device: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub online: bool,
    pub last_seen: Option<String>,
    pub this_device: bool,
    pub listing: DeviceListing,
    pub threads: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadListOk {
    pub threads: Vec<ThreadResultSummary>,
    pub scope: String,
    /// More session files were in scope than one list reads: older inactive threads are left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inactive_truncated: Option<bool>,
    /// How many unread session files' threads the filter dropped (#14304): only when it shows inactive or archived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inactive_dropped: Option<i64>,
    /// `incomplete` when an endpoint that did not answer may hold threads this listing reads from their files (#14304).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listing: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unanswered_endpoints: Option<i64>,
    /// Why the backlog is missing, when this device's store could not be read: never a failed listing (#14431).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backlog_error: Option<String>,
    /// The account's devices with their listing state and thread counts (#14305, #14304, #14308, #14295).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub devices: Option<Vec<ThreadDevice>>,
    /// Set when the account relay or device roster could not be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_unavailable: Option<String>,
    /// Set when the account alias registry could not be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aliases_unavailable: Option<String>,
    /// Why who-opened-which is missing, when this device's store could not be read: never a failed listing
    /// (#15221 row 25).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parentage_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadReadOk {
    pub thread: String,
    pub link: String,
    pub items: Vec<ThreadTranscriptItem>,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    pub source: ThreadReadSource,
    /// Why this read came from the file rather than the live host, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ThreadFileReadReason>,
    /// The approval mode the live session runs in (FAP's preset in use, #15931), for a thread on this device; absent
    /// on a file read, a read of another device's thread, or when the engine says none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_preset: Option<String>,
    /// Set on the JSONL fallback for a thread whose endpoint is dead: the file may lag the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_incomplete: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// The follow-ups waiting for their own turn on this device (FAP, #15871): each waiting row's promised id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_turns: Option<Vec<QueuedTurn>>,
    /// Why this device's waiting follow-ups could not be listed; the read itself stays whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_turns_error: Option<String>,
    /// The session that opened this thread (#15221 row 25), when this device's store knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<ThreadCreatedBy>,
    /// The thread's one metadata value (#15221 row 25), when this device's store holds one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
    /// Why the opener and metadata could not be read; the read itself stays whole (#15221 row 25).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parentage_error: Option<String>,
}

/// One follow-up waiting for its own turn (FAP, #15871): its promised id and the delivery that carries it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedTurn {
    pub turn_id: String,
    pub status: QueuedTurnStatus,
    pub delivery_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueuedTurnStatus {
    Queued,
}

/// A query-only read of the caller's original delivery; the transcript read result stays unchanged (omo#14623).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadReceiptOk {
    pub thread: String,
    pub delivery_id: String,
    pub outcome: ReceiptOutcome,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadSendOk {
    pub thread: String,
    pub link: String,
    pub delivery: ThreadDelivery,
    /// Set when the target (a thread on this device) runs an older engine than the one installed here; it still
    /// got the message (#15901).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_outdated: Option<crate::thread::engine_outdated::EngineOutdated>,
    /// The gateway row's sequence; absent for a session on another device, which has no row here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_seq: Option<i64>,
    pub deduplicated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(flatten)]
    pub gateway: ThreadGatewayDeliveryFacts,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadInterruptBackgroundJob {
    pub kind: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadInterruptFailedJob {
    #[serde(flatten)]
    pub job: ThreadInterruptBackgroundJob,
    pub reason: String,
}

/// The background jobs the interrupted turn started: `stopped` ended them, so none of them wakes the thread later;
/// `not_supported` is an engine that predates the stop, where they were left running.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ThreadInterruptBackground {
    Stopped {
        stopped: Vec<ThreadInterruptBackgroundJob>,
        failed: Vec<ThreadInterruptFailedJob>,
    },
    NotSupported,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadInterruptOk {
    pub thread: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub interrupted: bool,
    pub background: ThreadInterruptBackground,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
}

/// Why `thread_restart` left the thread as it was: this device's thread already runs the installed engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadRestartReason {
    AlreadyCurrent,
}

/// #15901 `thread_restart`. `restarted: false` with `reason: "already_current"`: this device's thread already runs the
/// installed engine, and nothing changed. `restarted: true`: the session was unloaded and reopened under the same id;
/// `engine_version` is what its holder lists after the reopen. `installed_version` is named only for this device's
/// threads (another device's install is not known here).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadRestartOk {
    pub thread: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    pub restarted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ThreadRestartReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_engine_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_version: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadCloseReason {
    Closed,
    // FAP name (#16509) serializes; the pre-rename `not_live` still reads for a mixed-version peer's answer.
    #[serde(alias = "not_live")]
    AlreadyClosed,
}

/// `closed` is whether this call shut the session down; `reason` is always set: `closed` when it did,
/// `already_closed` when nothing live held it (FAP name, #16509). `dropped_deliveries` is always set: the deliveries the close handed back unread (their
/// senders redeliver them), empty when none (omo #14234).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadCloseOk {
    pub thread: String,
    pub closed: bool,
    pub reason: ThreadCloseReason,
    pub dropped_deliveries: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graceful: Option<CloseGraceful>,
}

/// `thread_handoff` answers the thread it reached flat, like `thread_create`.
/// `thread_retract`'s answer (FAP, #15871): whether the queued follow-up was withdrawn, and the turn's status
/// when it was not (`too_late`: the drain took it first).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadRetractOk {
    pub thread: String,
    pub turn_id: String,
    pub retracted: bool,
    pub reason: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadHandoffOk {
    #[serde(flatten)]
    pub thread: ThreadResultSummary,
    pub resolved_by: ThreadAddressResolution,
    pub delivery: ThreadDelivery,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_seq: Option<i64>,
    pub deduplicated: bool,
    #[serde(flatten)]
    pub gateway: ThreadGatewayDeliveryFacts,
}

/// `alias_scope: "local"` (#13104): no account could hold the alias (`alias_unavailable` says why), so it is only the
/// thread's name on its device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadRenameOk {
    pub thread: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias_scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias_unavailable: Option<String>,
}

/// A thread's model and thinking level as its holder's state reports them (#14939).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadModelInEffect {
    pub model: ThreadModel,
    pub thinking_level: String,
}

/// A model switch the holder keeps until its next compaction (#14939). The holder keeps only the model: a requested
/// thinking level is not sent while the old model runs, so `thinking_level` is what the call asked for and the
/// caller sends once the switch lands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadPendingModelSwitch {
    pub model: ThreadModel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level_sent: Option<bool>,
}

/// `model` is the model the call asked for. `model_switch` says whether it is in effect (`applied`) or held until
/// the holder's next compaction (`after_compaction`); `in_effect` is the holder's state read after the switch settled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "model_switch")]
pub enum ThreadSetModelOk {
    #[serde(rename = "applied")]
    Applied {
        thread: String,
        model: ThreadModel,
        in_effect: ThreadModelInEffect,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<String>,
    },
    #[serde(rename = "after_compaction")]
    AfterCompaction {
        thread: String,
        model: ThreadModel,
        in_effect: ThreadModelInEffect,
        pending: ThreadPendingModelSwitch,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadSetReasoningOk {
    pub thread: String,
    pub level: String,
    pub scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
}

/// The thread as `thread_list` would list it now, with the state its archived flag gives it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadArchiveOk {
    #[serde(flatten)]
    pub thread: ThreadResultSummary,
    pub archived: bool,
}

/// `[title](omo-thread://v1/<thread_id>)`, pasted when telling the user about the thread. The label is a session name
/// users and peer agents set, so link syntax, autolink, entity and code-span characters are escaped (upstream
/// `thread-link.ts`); an empty label reads `thread`.
pub fn thread_link(thread_id: &str, title: &str) -> String {
    let collapsed = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let label = if collapsed.is_empty() {
        "thread"
    } else {
        collapsed.as_str()
    };
    let mut escaped = String::with_capacity(label.len());
    for character in label.chars() {
        if matches!(character, '\\' | '[' | ']' | '<' | '>' | '&' | '`') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    format!("[{escaped}](omo-thread://v1/{thread_id})")
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    #[test]
    fn a_thread_link_names_the_durable_thread() {
        assert_eq!(thread_link("t-1", "Build"), "[Build](omo-thread://v1/t-1)");
        assert_eq!(
            thread_link("t-1", " a]  [b "),
            "[a\\] \\[b](omo-thread://v1/t-1)"
        );
        assert_eq!(thread_link("t-1", "  "), "[thread](omo-thread://v1/t-1)");
    }

    #[test]
    fn an_error_result_serializes_its_failure() {
        let error = ThreadDataError::of(super::super::errors::thread_tool_failure(
            "not_found",
            "gone",
            "call thread_list",
            None,
        ));
        let json = serde_json::to_value(&error).unwrap_or_default();
        assert_eq!(json["kind"], "error");
        assert_eq!(json["error"]["code"], "not_found");
    }

    #[test]
    fn a_close_always_names_its_reason_and_its_dropped_deliveries() {
        let closed = ThreadCloseOk {
            thread: "t-1".into(),
            closed: false,
            reason: ThreadCloseReason::AlreadyClosed,
            dropped_deliveries: Vec::new(),
            device: None,
            graceful: None,
        };
        assert_eq!(
            serde_json::to_value(&closed).unwrap_or_default(),
            serde_json::json!({ "thread": "t-1", "closed": false, "reason": "already_closed", "dropped_deliveries": [] })
        );
        // A peer still answering the pre-rename reason reads as already_closed.
        let peer: ThreadCloseReason =
            serde_json::from_str("\"not_live\"").expect("pre-rename reason reads");
        assert_eq!(peer, ThreadCloseReason::AlreadyClosed);
        assert_eq!(
            serde_json::to_value(peer).unwrap_or_default(),
            serde_json::json!("already_closed")
        );
    }

    #[test]
    fn a_delivery_answered_before_the_fap_rename_still_reads_and_serializes_in_fap_names() {
        let cases: Vec<(Value, ThreadDelivery, &str)> = vec![
            (
                serde_json::json!({ "kind": "started", "turn_id": "7" }),
                ThreadDelivery::NewTurn {
                    turn_id: "7".into(),
                },
                "new_turn",
            ),
            (
                serde_json::json!({ "kind": "steered", "turn_id": "7" }),
                ThreadDelivery::Steer {
                    turn_id: "7".into(),
                },
                "steer",
            ),
            (
                serde_json::json!({ "kind": "queued", "queue_position": 2 }),
                ThreadDelivery::FollowUp {
                    queue_position: 2,
                    waiting_on: None,
                    turn_id: None,
                },
                "follow_up",
            ),
        ];
        for (stored, expected, fap_name) in cases {
            let read: ThreadDelivery =
                serde_json::from_value(stored).expect("pre-rename delivery reads");
            assert_eq!(read, expected);
            let written = serde_json::to_value(&read).expect("serialize");
            assert_eq!(written["kind"], serde_json::json!(fap_name));
        }
    }

    #[test]
    fn a_restart_names_whether_it_restarted_and_the_engines_before_and_after() {
        let restarted = ThreadRestartOk {
            thread: "t-1".into(),
            device: None,
            restarted: true,
            reason: None,
            engine_version: Some("2026.12.9".into()),
            previous_engine_version: Some("2026.11.19-3".into()),
            installed_version: Some("2026.12.9".into()),
        };
        assert_eq!(
            serde_json::to_value(&restarted).unwrap_or_default(),
            serde_json::json!({
                "thread": "t-1",
                "restarted": true,
                "engine_version": "2026.12.9",
                "previous_engine_version": "2026.11.19-3",
                "installed_version": "2026.12.9",
            })
        );
        let current = ThreadRestartOk {
            thread: "t-1".into(),
            device: Some("b".into()),
            restarted: false,
            reason: Some(ThreadRestartReason::AlreadyCurrent),
            engine_version: Some("2026.12.9".into()),
            previous_engine_version: None,
            installed_version: Some("2026.12.9".into()),
        };
        assert_eq!(
            serde_json::to_value(&current).unwrap_or_default(),
            serde_json::json!({
                "thread": "t-1",
                "device": "b",
                "restarted": false,
                "reason": "already_current",
                "engine_version": "2026.12.9",
                "installed_version": "2026.12.9",
            })
        );
    }

    #[test]
    fn an_interrupt_background_is_tagged_by_its_status() {
        let stopped = ThreadInterruptBackground::Stopped {
            stopped: vec![ThreadInterruptBackgroundJob {
                kind: "bash".into(),
                id: "b-1".into(),
                description: None,
            }],
            failed: Vec::new(),
        };
        assert_eq!(
            serde_json::to_value(&stopped).unwrap_or_default(),
            serde_json::json!({ "status": "stopped", "stopped": [{ "kind": "bash", "id": "b-1" }], "failed": [] })
        );
        assert_eq!(
            serde_json::to_value(ThreadInterruptBackground::NotSupported).unwrap_or_default(),
            serde_json::json!({ "status": "not_supported" })
        );
    }

    #[test]
    fn a_file_read_reason_names_why_and_is_omitted_when_none() {
        let cases = [
            (ThreadFileReadReason::HostBusy, "host_busy"),
            (ThreadFileReadReason::HostNotAnswering, "host_not_answering"),
            (ThreadFileReadReason::FileCursor, "file_cursor"),
        ];
        for (reason, expected) in cases {
            assert_eq!(
                serde_json::to_value(reason).unwrap_or_default(),
                serde_json::json!(expected)
            );
        }
        let read = ThreadReadOk {
            thread: "t-1".into(),
            link: thread_link("t-1", "Build"),
            items: Vec::new(),
            truncated: false,
            next_cursor: None,
            source: ThreadReadSource::SessionJsonl,
            reason: None,
            permission_preset: None,
            source_incomplete: None,
            error_note: None,
            device: None,
            queued_turns: None,
            queued_turns_error: None,
            created_by: None,
            metadata: None,
            parentage_error: None,
        };
        let json = serde_json::to_value(&read).unwrap_or_default();
        assert!(json.get("reason").is_none());
    }
}
