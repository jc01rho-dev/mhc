//! The `SessionControl` and `SessionHost` ports.
//!
//! Upstream counterpart: `thread/control/port.ts` and `thread/control/session-host.ts` (omo #12879, #12884).
//!
//! `SessionControl` is one live thread's controls, wherever it is held: the session on this device's endpoint
//! (`local_control.rs`), or the session on another device of the account (the remote leg implements this same trait
//! over that device's relay). Every control tool has one body over this port (`operations.rs`); `locate.rs` picks the
//! implementation, and nothing past it reads the device again. A method answers `ControlError::Refused` with the tool
//! failure the body answers as data; `ControlError::Transport` is the leg's own transport failure, which the tool maps
//! where it always did (`device_unavailable:`, `unsupported:`).

use serde_json::Value;

use crate::thread::adapter::BoxFuture;
use crate::thread::addressing::ThreadAddressEntry;
use crate::thread::contracts_results::ThreadResultSummary;
use crate::thread::contracts_state::ThreadModel;
use crate::thread::errors::ThreadToolFailure;
use crate::thread::model_match::ModelChoice;
use crate::thread::operation_errors::thread_operation_failure;
use crate::thread::thread_state::thread_model;
use crate::thread::worktree::thread_worktree::{ThreadWorktree, WorktreeRequest};

use super::in_use::ThreadInUse;
use super::interrupt::InterruptOutcome;

/// Active model and thinking level snapshot before a compound `model:level` switch (`#14482`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionModelState {
    pub model: ThreadModel,
    pub thinking_level: String,
    /// The model the holder keeps until its next compaction (#14939); `None` when nothing is held.
    pub pending_model: Option<ThreadModel>,
}

pub fn session_model_state(state: &Value) -> Option<SessionModelState> {
    let thinking_level = state.get("thinkingLevel")?.as_str()?.to_owned();
    let model = thread_model(state.get("model"))?;
    Some(SessionModelState {
        model,
        thinking_level,
        pending_model: state
            .get("pendingModelSwitch")
            .and_then(|value| thread_model(Some(value))),
    })
}

/// The approval mode a session runs in, from its `get_state` (senpi `permissionModeOf`); `None` when it reports none.
pub fn session_permission_preset(state: &Value) -> Option<String> {
    state.get("permissionPreset")?.as_str().map(str::to_owned)
}

/// The engine's `set_thinking_level` scope that changes only the addressed session. Any other scope also rewrites the
/// device's remembered level for the model, which a thread tool never asks for.
pub const SESSION_ONLY_THINKING_SCOPE: &str = "turn";

/// How a control method fails: its typed refusal, answered by the tool as data, or the leg's transport failure.
#[derive(Debug, Clone, PartialEq)]
pub enum ControlError {
    Refused(Box<ThreadToolFailure>),
    Transport(String),
}

impl ControlError {
    /// The typed refusal, when this is one.
    pub fn refusal(&self) -> Option<&ThreadToolFailure> {
        match self {
            Self::Refused(failure) => Some(failure.as_ref()),
            Self::Transport(_) => None,
        }
    }
}

pub type ControlResult<T> = Result<T, ControlError>;

/// A typed refusal for the thread a control addressed. A control chooses a code a thread operation may emit, never one
/// only a peer or a stored receipt can carry ([`crate::thread::operation_errors`]).
pub fn refuse(
    code: &str,
    message: impl Into<String>,
    next_action: impl Into<String>,
    details: Option<Value>,
) -> ControlError {
    ControlError::Refused(Box::new(thread_operation_failure(
        code,
        message,
        next_action,
        details,
    )))
}

/// How a close ended: the session ended, no live session held it any more, or another client still holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseOutcome {
    Closed,
    NotLive,
    HeldElsewhere,
}

/// Options for `thread_close` (`force`, `graceful`, `wait_ms`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CloseOptions {
    pub force: bool,
    pub graceful: bool,
    pub wait_ms: Option<i64>,
}

/// Drain summary returned when a graceful close ends a session (omo #14313).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CloseGraceful {
    pub turn: u64,
    pub waited_ms: u64,
    pub stopped_wake_sources: Vec<String>,
    pub returned_user_messages: Vec<String>,
}

/// A close's outcome and the deliveries the engine handed back unwritten (empty when none, omo #14234).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloseAnswer {
    pub outcome: CloseOutcome,
    pub dropped_deliveries: Vec<String>,
    pub graceful: Option<CloseGraceful>,
}

/// The session's model catalog. `held`: answered from a copy the leg keeps (bounded in age), on which only an exact
/// provider/id is decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCatalog {
    pub models: Vec<ModelChoice>,
    pub held: bool,
}

/// One live thread's controls, wherever it is held.
pub trait SessionControl: Send + Sync {
    /// The thread's durable id: the `thread` every result names.
    fn thread_id(&self) -> &str;
    /// The account device holding the thread, when it is not this one.
    fn device(&self) -> Option<&str>;
    /// The thread's title as its listing names it.
    fn title(&self) -> &str;
    /// Names on the target device that a rename must not take.
    fn visible(&self) -> BoxFuture<ControlResult<Vec<ThreadAddressEntry>>>;
    /// The engine's `interrupt` with the background stop (`interrupt.rs`); an idle session answers `interrupted: false`.
    fn interrupt(&self, turn_id: Option<String>) -> BoxFuture<ControlResult<InterruptOutcome>>;
    /// The one close ladder (`close_ladder.rs`) on the thread's engine; `force` drops what the session has not read,
    /// `graceful` drains the active turn and hands unread deliveries back to their senders.
    fn close(&self, options: CloseOptions) -> BoxFuture<ControlResult<CloseAnswer>>;
    fn set_name(&self, name: String) -> BoxFuture<ControlResult<()>>;
    /// `fresh` bypasses a catalog the leg holds.
    fn get_available_models(&self, fresh: bool) -> BoxFuture<ControlResult<ModelCatalog>>;
    /// Fresh `get_state` snapshot for restoring a refused compound `model:level` switch.
    fn get_model_state(&self) -> BoxFuture<ControlResult<Option<SessionModelState>>>;
    /// The approval mode the session runs in now (FAP: the thread's preset in use), from a fresh `get_state`
    /// (default: `None`, a leg that cannot say — only this device's own leg reads it in-process).
    fn get_permission_preset(&self) -> BoxFuture<ControlResult<Option<String>>> {
        let none = Ok(None);
        Box::pin(async move { none })
    }
    fn set_model(&self, provider: String, id: String) -> BoxFuture<ControlResult<ThreadModel>>;
    fn get_available_thinking_levels(&self) -> BoxFuture<ControlResult<Vec<String>>>;
    /// Changes only this session's level ([`SESSION_ONLY_THINKING_SCOPE`]); refuses `thinking_level_unsupported` for a
    /// level the active model cannot run.
    fn set_thinking_level(&self, level: String) -> BoxFuture<ControlResult<()>>;
    fn get_messages(&self) -> BoxFuture<ControlResult<Vec<Value>>>;
    /// One page of the session's newest entries, sent by its holder (`paged_reader.rs`, #14047).
    /// `Unsupported`: the holder pages nothing, and the read takes the whole transcript (`get_messages`).
    fn read_entry_page(
        &self,
        _read: crate::thread::paged_reader::EntryRead,
    ) -> BoxFuture<ControlResult<crate::thread::local_entry_page::LocalEntryPageOutcome>> {
        Box::pin(async { Ok(crate::thread::local_entry_page::LocalEntryPageOutcome::Unsupported) })
    }
    /// Whether a turn is in flight: the listing's activity, else the engine's own `get_state`.
    fn running(&self) -> BoxFuture<ControlResult<bool>>;
    /// The work that keeps the thread in use (`in_use.rs`, #15901): the engine's own `get_state`, and the listing's
    /// activity unless `engine_only` (a read after an interrupt, which the listing taken before it predates). A leg
    /// that cannot say answers `None`.
    fn in_use(&self, _engine_only: bool) -> BoxFuture<ControlResult<Option<ThreadInUse>>> {
        let none = Ok(None);
        Box::pin(async move { none })
    }
    /// The engine version the holder of the thread reports now (#15901): this device's listing, or another device's
    /// account row. A leg that cannot say answers `None`.
    fn engine_version(&self) -> Option<String> {
        None
    }
    /// `thread_restart`'s unload (#15901): the close ladder without a close recorded on request (`record: false`,
    /// omo#14648). senpi then writes no `rpc_effect` unload entry, so the wake sweep keeps the messages queued for the
    /// thread and the reopened session drains them once, as any start-up does (#16079). A leg that cannot say falls
    /// back to the plain close.
    fn close_for_restart(&self) -> BoxFuture<ControlResult<CloseAnswer>> {
        self.close(CloseOptions::default())
    }
    /// senpi `set_session_archived`: the archived flag in the session file, nothing else; refuses `unsupported` when
    /// the engine does not know the command.
    fn set_archived(&self, archived: bool) -> BoxFuture<ControlResult<()>>;
    /// The thread as `thread_list` lists it, with the archived flag set to `archived`.
    fn listed(&self, archived: bool) -> BoxFuture<ControlResult<ThreadResultSummary>>;
}

/// The thread a result names: `thread`, and its device when it is on another one.
pub fn control_identity(control: &dyn SessionControl) -> (String, Option<String>) {
    (
        control.thread_id().to_owned(),
        control.device().map(str::to_owned),
    )
}

/// One `open_session` as thread_create asks for it, on whichever device the host stands for: a new session (`cwd`),
/// an existing session's file (`session_path`), or a fork (`fork_from`). `permission_preset` is the approval mode the
/// new session starts in; `provider` + `model_id` and `thinking_level` are the engine's launch profile.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionOpenRequest {
    pub cwd: Option<String>,
    pub session_path: Option<String>,
    pub fork_from: Option<String>,
    pub name: Option<String>,
    pub initial_skills: Vec<String>,
    /// The session that opened a new thread and its device (#15221 row 25), carried on the context like
    /// `initial_skills`.
    pub opened_by: Option<crate::thread::opened_by::OpenedBy>,
    /// The new thread's metadata value (#15221 row 25), carried on the context so its hosting device stores
    /// it too.
    pub metadata: Option<serde_json::Value>,
    pub permission_preset: Option<String>,
    pub provider: Option<String>,
    pub model_id: Option<String>,
    pub thinking_level: Option<String>,
    pub worktree: Option<WorktreeRequest>,
    pub durable_session_id: Option<String>,
    /// The session a device reopens by, for a reopen carried to another device's engine (`mhc.session.open { session }`):
    /// this device's own opens never name one, they name the file to resume.
    pub remote_session: Option<String>,
}

/// Request to adopt a session another device opened under the id a create derived from its idempotency key (#14560, #14569).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionAdoptRequest {
    pub durable_session_id: String,
    pub name: Option<String>,
    pub worktree: Option<ThreadWorktree>,
}

/// Host-only hints for `SessionHost::open`, never forwarded on the engine's `open_session` frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionOpenOptions {
    pub confirm_reach: bool,
}

/// The port thread_create opens sessions through (#12884). Past placement the tool body sees only this: the device's
/// visible threads, which a new name must not collide with, and one `open`. This device's operator endpoint and another
/// device's engine endpoint (through its relay) each implement it.
pub trait SessionHost: Send + Sync {
    /// The device that opens; `None` when it is this one.
    fn device(&self) -> Option<&str>;
    fn visible(&self) -> BoxFuture<ControlResult<Vec<ThreadAddressEntry>>>;
    /// Whether that device's engine forks on `open_session { forkFrom }` (capability `open_session_fork`, #13031). An
    /// engine without it opens a blank session instead, so thread_create refuses `fork_from` there before any open.
    fn forks(&self) -> BoxFuture<ControlResult<bool>>;
    fn open(
        &self,
        request: SessionOpenRequest,
        options: SessionOpenOptions,
    ) -> BoxFuture<ControlResult<ThreadResultSummary>>;

    /// Whether this host can adopt a session an earlier run under the same key made on another device (#14560).
    fn supports_adopt(&self) -> bool {
        false
    }

    /// Adopts a session on another device listed under the id a create derived from its idempotency key (#14560, #14569).
    fn adopt(
        &self,
        _request: SessionAdoptRequest,
        _options: SessionOpenOptions,
    ) -> BoxFuture<ControlResult<Option<ThreadResultSummary>>> {
        Box::pin(async { Ok(None) })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn session_model_state_requires_a_valid_model_and_thinking_level() {
        let valid = json!({
            "model": { "provider": "openai", "id": "gpt-6" },
            "thinkingLevel": "high",
        });
        assert_eq!(
            session_model_state(&valid),
            Some(SessionModelState {
                model: ThreadModel {
                    provider: "openai".into(),
                    id: "gpt-6".into(),
                },
                thinking_level: "high".into(),
                pending_model: None,
            })
        );
        assert_eq!(
            session_model_state(&json!({ "model": { "provider": "openai", "id": "gpt-6" } })),
            None
        );
        assert_eq!(
            session_model_state(
                &json!({ "model": { "provider": "", "id": "gpt-6" }, "thinkingLevel": "high" })
            ),
            None
        );
        assert_eq!(
            session_model_state(
                &json!({ "model": { "provider": "openai", "id": "gpt-6" }, "thinkingLevel": 3 })
            ),
            None
        );
        // The engine names the held switch `pendingModelSwitch`; the internal-only `pendingModel` carries nothing.
        let held = json!({
            "model": { "provider": "openai", "id": "gpt-6" },
            "thinkingLevel": "high",
            "pendingModelSwitch": { "provider": "openai", "id": "gpt-7" },
        });
        assert_eq!(
            session_model_state(&held).map(|state| state.pending_model),
            Some(Some(ThreadModel {
                provider: "openai".into(),
                id: "gpt-7".into(),
            }))
        );
        let internal_only = json!({
            "model": { "provider": "openai", "id": "gpt-6" },
            "thinkingLevel": "high",
            "pendingModel": { "provider": "openai", "id": "gpt-7" },
        });
        assert_eq!(
            session_model_state(&internal_only).map(|state| state.pending_model),
            Some(None)
        );
    }
}
