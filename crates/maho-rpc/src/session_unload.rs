//! `unload_session` (senpi `modes/rpc/session-unload.ts`): free a session this host keeps loaded, keeping its
//! transcript for a later `open_session { sessionPath }` (senpi#3225).
//!
//! An unload is the idle sweep's park on request: the same teardown, sealed as `session_parked { reason: "unloaded"
//! }`. Queued input stays in the admission ledger, which restores it on the reopen (id-less input too, senpi#1971),
//! unless `clearQueue`. Unlike `release_session` the caller is expected to be attached, and nothing hands the file
//! to another runtime.
//!
//! Refusals change nothing and answer `outcome: "refused"` with `reason`, `detail` and `action`:
//! - `turn_active` / `work_pending`: an agent run, a prompt in preflight, compaction, barrier-held work, bash, an
//!   admitted delivery (named in `pending.deliveries`) or another request for the session. With
//!   `deliveries: "refuse"` a busy session (any `turn_active` blocker) that holds an admitted delivery not yet
//!   written is refused `work_pending` before anything is interrupted: its work would still read those deliveries,
//!   and the caller decides whether to drop them (senpi#7004). An idle session's unwritten deliveries are stranded,
//!   so unticketed ones are handed back in either mode, while a delivery whose custody was retained before
//!   its positive receipt (senpi#7513) stays queued and replays on the reopen even if no turn wrote it. The
//!   unload hand-back is the one unload path (`take_queued_deliveries_for_unload` on the session), so a
//!   delivery is never both handed back and replayed. `interrupt` aborts the run and bash and waits (bounded)
//!   before the final check; a delivery the aborted run left queued is handed back unwritten
//!   (`dropped.deliveries`), so an unticketed delivery never pins its session (oh-my-openagent#14169).
//! - `extension_work`: a published wake source other than child tasks (background terminal jobs, non-persistent
//!   monitors, detached eval cells, a pending question). The teardown stops that work and a reopen does not bring it
//!   back, so only `force` unloads past it; the refusal names the sources. Work its source reports restorable
//!   (persistent monitors, persisted by the teardown and re-armed by the reopen; senpi#3872) never refuses.
//! - `children_live`: the session started child tasks that are still working (a `*-task` wake source) or worker
//!   sessions here name it as their parent or root. `children: "detach"` leaves them running.
//! - `attached`: other clients hold the session. `force` unloads anyway; they receive the park.
//!
//! The last check runs right before the close claim; the host's teardown re-checks the entry is still open under the
//! registry lock, so a close that won in between answers `session_closing`. ADAPTATION: the router's registry sits
//! behind an async lock, so the lookup awaits.
use crate::client_admissions::ClientAdmissions;
use crate::effect_commands::{EffectCommandContext, begin_effect, effect_answer, recorded_effect};
use crate::effect_ledger::{EffectBegin, EffectLedger, EffectPatch};
use crate::effect_record::{
    EffectActor, EffectCommandKind, EffectDeliveries, EffectOutcome, EffectOutcomeKind,
    EffectState, EffectStatus,
};
use crate::effect_session::EffectSession;
use crate::session_graceful_close::{
    GracefulDrain, fence_for_close, record_graceful_close, reopen_after_drain,
};
use crate::session_release_interrupt::{ReleasableSession, ReleaseSettlePort, abort_and_settle};
use async_trait::async_trait;
use serde_json::{Map, Value, json};
use std::sync::Arc;

/// The live session an unload reads and drives: the release slice plus the wake sources it publishes, its durable
/// id, and the effect ledger's view of it.
pub trait UnloadableSession: ReleasableSession {
    /// `session.activeWakeSources`.
    fn active_wake_sources(&self) -> Vec<String>;
    /// `session.unrestorableWakeSources`: the active sources holding work a reopen would not re-arm.
    fn unrestorable_wake_sources(&self) -> Vec<String>;
    /// `sessionManager.getSessionId()`.
    fn durable_session_id(&self) -> String;
    /// `sessionFile`.
    fn session_file(&self) -> Option<String>;
    /// The effect ledger's view of this session; `None` refuses an `effectId` unload as unsupported.
    fn effect_session(&self) -> Option<Arc<dyn EffectSession>>;
    fn pending_dialogs(&self) -> usize {
        0
    }
    fn executing_tools(&self) -> usize {
        0
    }
}

/// What the router lends a live entry.
pub struct UnloadEntry {
    /// `entry.state === "open"`.
    pub open: bool,
    /// `entry.runtime?.session`; `None` when a worker isolate owns the runtime.
    pub session: Option<Arc<dyn UnloadableSession>>,
}

/// senpi `SessionUnloadPort`.
#[async_trait]
pub trait SessionUnloadPort: ReleaseSettlePort {
    fn draining(&self) -> bool;
    fn by(&self) -> EffectActor;
    /// The live entry, or the wire code of the lookup failure.
    async fn lookup(&self, session_id: &str) -> Result<UnloadEntry, String>;
    /// Requests for the session in flight on any connection, the unload itself not counted.
    fn other_requests(&self, session_id: &str) -> usize;
    /// Attachments held by connections other than the caller's.
    fn other_attachments(&self, session_id: &str) -> u64;
    /// The ids of the session rows registered on this host, in any lifecycle state, whose context names
    /// `durable_session_id` as parent or root (senpi#7480): every such row, whether or not it names a session id.
    async fn open_child_sessions(&self, durable_session_id: &str) -> Vec<String>;
    /// How many such rows there are, counting rows with no session id too (the `children_live` refusal's count,
    /// senpi#7480 review LOW 7).
    async fn open_child_session_count(&self, durable_session_id: &str) -> usize;
    /// The park teardown, sealed `session_parked { reason: "unloaded" }`. `false` when another close owns it.
    async fn tear_down(&self, session_id: &str, session_path: &str) -> bool;
}

/// Wake sources whose live work is child tasks this session started (`/^senpi-task/`; maho-omo-task publishes
/// under the same name).
fn is_child_task_source(source: &str) -> bool {
    source.starts_with("senpi-task")
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Refusal {
    reason: &'static str,
    detail: String,
    action: Option<&'static str>,
    /// `work_pending` caused by admitted deliveries not yet written: their ids.
    deliveries: Vec<String>,
    parked: bool,
}

const ACTION_EXTENSION_WORK: &str =
    "let the named work finish, or unload with force: true (it is stopped, not resumed on reopen)";
const ACTION_TURN_ACTIVE: &str =
    "wait for the turn to end, or unload with interrupt: true to stop it first";
const ACTION_WORK_PENDING: &str = "wait for the work to finish, or unload with interrupt: true";
const ACTION_WORK_PENDING_REFUSED_DELIVERIES: &str = "the session's work would still read these deliveries: wait for it, or unload with interrupt: true and without deliveries to hand them back to their senders";
const ACTION_CHILDREN_LIVE: &str =
    "wait for the child tasks, or unload with children: \"detach\" to leave them running";
const ACTION_ATTACHED: &str =
    "ask the other clients to detach, or unload with force: true (they receive session_parked)";

struct Loaded {
    session: Arc<dyn UnloadableSession>,
    session_path: String,
    durable_session_id: String,
}

/// senpi `unloadSession`.
pub async fn unload_session(port: &dyn SessionUnloadPort, command: &Value) -> Value {
    let session_id = command["sessionId"].as_str().unwrap_or_default();
    if port.draining() {
        return answer(
            command,
            refused(&Refusal {
                reason: "host_draining",
                detail: "this host is draining and parks every session itself".into(),
                action: None,
                ..Default::default()
            }),
        );
    }
    let first = match loaded(port, session_id).await {
        Ok(first) => first,
        Err(refusal) => return answer(command, refused(&refusal)),
    };
    // Before the effect ledger: a dry run records nothing, so its effect id stays free for the real call. An id the
    // ledger already holds is answered as the real call would be: the replay, or the conflict for another payload.
    if command["dryRun"] == true {
        let recorded = match command["effectId"].as_str() {
            None => None,
            Some(effect_id) => {
                let Some(effects) = first.session.effect_session() else {
                    return answer(command, refused(&no_effect_ledger()));
                };
                match recorded_effect(&effects, EffectCommandKind::Unload, command, effect_id).await
                {
                    Err(error) => return failure(command, &error.to_string()),
                    Ok(Err(response)) => return response,
                    Ok(Ok(recorded)) => recorded,
                }
            }
        };
        return match recorded {
            Some(replay) => answer(command, replayed(&replay, session_id)),
            None => dry_run_answer(command, &blockers(port, command, &first).await),
        };
    }
    if let Some(effect_id) = command["effectId"].as_str() {
        let Some(effects) = first.session.effect_session() else {
            return answer(command, refused(&no_effect_ledger()));
        };
        let ctx = EffectCommandContext {
            session: effects,
            by: port.by(),
            session_id: Some(session_id.to_owned()),
        };
        match begin_effect(&ctx, EffectCommandKind::Unload, command, effect_id, None).await {
            Err(error) => return failure(command, &error.to_string()),
            Ok(Err(response)) => return response,
            Ok(Ok(EffectBegin::Replay(replay))) => {
                return answer(command, replayed(&replay, session_id));
            }
            Ok(Ok(EffectBegin::Record(_))) => {}
        }
    }
    let blocked = blockers(port, command, &first).await;
    if command["graceful"] == true {
        return close_gracefully(port, command, &first, &blocked).await;
    }
    // senpi#7004: a busy session's unread deliveries are what its work would still read. With `deliveries: "refuse"`
    // they decide the answer before anything else, with or without `interrupt`: the caller learns their ids and
    // nothing is stopped.
    if command["deliveries"] == "refuse"
        && blocked
            .iter()
            .any(|refusal| refusal.reason == "turn_active")
        && let Some(unread) = blocked
            .iter()
            .find(|refusal| !refusal.deliveries.is_empty())
    {
        let refusal = Refusal {
            action: Some(ACTION_WORK_PENDING_REFUSED_DELIVERIES),
            ..unread.clone()
        };
        return fail(command, &first, &refusal, &[]).await;
    }
    // Never stop work for an unload that would still be refused: only interruptible blockers are interrupted.
    if let Some(standing) = blocked.iter().find(|refusal| {
        !interruptible(refusal) || (command["interrupt"] != true && !refusal.parked)
    }) {
        return fail(command, &first, standing, &[]).await;
    }
    let handed_back = if blocked.is_empty() {
        Vec::new()
    } else {
        let session: Arc<dyn ReleasableSession> = first.session.clone();
        abort_and_settle(port, session_id, &session).await
    };
    claim_and_unload(port, command, handed_back, None).await
}

/// senpi `dormantUnloadAnswer` (senpi#8554): a dormant session has no runtime work or attachments, but its children
/// can still be open on this host. `children` are the open rows naming it as parent or root; the answer is the whole
/// `unload_session` response, and only an `outcome: "unloaded"` one may remove the park.
pub fn dormant_unload_answer(command: &Value, children: &[String], session_path: &str) -> Value {
    let standing = if command["graceful"] == true && command["interrupt"] == true {
        Some(Refusal {
            reason: "unsupported",
            detail: "graceful and interrupt exclude each other".into(),
            action: Some("send one of them"),
            ..Default::default()
        })
    } else if command["children"] == "detach" || children.is_empty() {
        None
    } else {
        Some(Refusal {
            reason: "children_live",
            detail: format!("{} child session(s) open on this host", children.len()),
            action: Some(ACTION_CHILDREN_LIVE),
            ..Default::default()
        })
    };
    if command["dryRun"] == true {
        let mut data = match &standing {
            Some(refusal) => refused(refusal),
            None => {
                let mut ready = Map::new();
                ready.insert("outcome".into(), "ready".into());
                ready
            }
        };
        data.insert(
            "blockers".into(),
            json!(standing.iter().map(blocker).collect::<Vec<_>>()),
        );
        data.insert("interruptible".into(), json!([]));
        return answer(command, data);
    }
    if let Some(refusal) = &standing {
        return answer(command, refused(refusal));
    }
    let mut data = Map::new();
    data.insert("outcome".into(), "unloaded".into());
    data.insert("sessionPath".into(), json!(session_path));
    if command["children"] == "detach" {
        data.insert("detached".into(), json!(children));
    }
    answer(command, data)
}

fn no_effect_ledger() -> Refusal {
    Refusal {
        reason: "unsupported",
        detail: "this session keeps no effect ledger".into(),
        action: None,
        ..Default::default()
    }
}

/// A recorded unload answered again: a replayed refusal carries the same reason, detail and action as the first one,
/// and either answer names the deliveries the first one found unwritten or handed back.
fn replayed(replay: &EffectStatus, session_id: &str) -> Map<String, Value> {
    let mut data = Map::new();
    let outcome = if replay.state == EffectState::Failed {
        "refused"
    } else {
        "unloaded"
    };
    data.insert("outcome".into(), outcome.into());
    if let Some(outcome) = &replay.outcome
        && let Some(reason) = &outcome.reason
    {
        data.insert("reason".into(), json!(reason));
        if let Some(detail) = &outcome.detail {
            data.insert("detail".into(), json!(detail));
        }
        if let Some(action) = &outcome.action {
            data.insert("action".into(), json!(action));
        }
    }
    if let Some(pending) = &replay.pending {
        data.insert("pending".into(), json!(pending));
    }
    if let Some(dropped) = &replay.dropped {
        data.insert("dropped".into(), json!(dropped));
    }
    if let Some(detached) = &replay.detached {
        data.insert("detached".into(), json!(detached));
    }
    extend(&mut data, effect_answer(replay, Some(session_id), true));
    data
}

/// A standing reason an unload cannot proceed now, as a dry run lists it.
fn blocker(refusal: &Refusal) -> Value {
    let mut wire = json!({ "reason": refusal.reason, "detail": refusal.detail });
    if let Some(action) = refusal.action {
        wire["action"] = action.into();
    }
    wire
}

/// What the real call would do now, from the same blockers and the same decisions, in the same order: `deliveries:
/// "refuse"` with a running turn refuses on the unread deliveries first; a graceful close waits for the interruptible
/// blockers and interrupts nothing; otherwise an interruptible blocker is interrupted with `interrupt` (a run parked
/// on an unanswered dialog needs none) and the first standing one refuses. A standing blocker refuses before the
/// interrupt step, so a refused answer names nothing in `interruptible`: the real call leaves that work running.
/// Nothing is interrupted or recorded.
fn dry_run_answer(command: &Value, blocked: &[Refusal]) -> Value {
    let graceful = command["graceful"] == true;
    if !graceful
        && command["deliveries"] == "refuse"
        && blocked
            .iter()
            .any(|refusal| refusal.reason == "turn_active")
        && let Some(unread) = blocked
            .iter()
            .find(|refusal| !refusal.deliveries.is_empty())
    {
        let mut data = refused(&Refusal {
            action: Some(ACTION_WORK_PENDING_REFUSED_DELIVERIES),
            ..unread.clone()
        });
        data.insert(
            "blockers".into(),
            json!(blocked.iter().map(blocker).collect::<Vec<_>>()),
        );
        data.insert("interruptible".into(), json!([]));
        return answer(command, data);
    }
    let stops = |refusal: &Refusal| {
        interruptible(refusal) && !graceful && (command["interrupt"] == true || refusal.parked)
    };
    let waits_for = |refusal: &Refusal| interruptible(refusal) && graceful;
    let standing: Vec<&Refusal> = blocked
        .iter()
        .filter(|refusal| !stops(refusal) && !waits_for(refusal))
        .collect();
    let mut data = match standing.first() {
        None => {
            let mut ready = Map::new();
            ready.insert("outcome".into(), "ready".into());
            ready
        }
        Some(first) => refused(first),
    };
    data.insert(
        "blockers".into(),
        json!(
            standing
                .iter()
                .map(|refusal| blocker(refusal))
                .collect::<Vec<_>>()
        ),
    );
    let interrupted: Vec<Value> = if standing.is_empty() {
        blocked
            .iter()
            .filter(|refusal| stops(refusal))
            .map(blocker)
            .collect()
    } else {
        Vec::new()
    };
    data.insert("interruptible".into(), json!(interrupted));
    answer(command, data)
}

/// `graceful` (oh-my-openagent#14313): the turn and the work an interrupt would stop end on their own, bounded by
/// `waitMs`, behind the fence `fenceForClose` raises; published extension work is stopped cleanly by the teardown.
/// A drain that outlives the bound is refused `turn_active` with `timed_out`, and the session stays open and admitting.
async fn close_gracefully(
    port: &dyn SessionUnloadPort,
    command: &Value,
    first: &Loaded,
    blocked: &[Refusal],
) -> Value {
    if let Some(standing) = blocked.iter().find(|r| !interruptible(r)) {
        return fail(command, first, standing, &[]).await;
    }
    let drain = fence_for_close(&*first.session);
    let port_graceful = crate::session_graceful_close::GracefulDrainPort {
        busy: Box::new(|| {
            let activity = first.session.activity_snapshot();
            let mut reasons: Vec<String> = Vec::new();
            if activity.is_streaming {
                reasons.push("an agent run".into());
            }
            if activity.is_compacting {
                reasons.push("compaction".into());
            }
            if activity.has_session_work {
                reasons.push("session work".into());
            }
            reasons
        }),
        settling: Box::new(Vec::new),
    };
    let wait_ms = crate::session_graceful_close::graceful_wait_ms(command["waitMs"].as_u64());
    let quiet = {
        let quiet = crate::session_graceful_close::drain_until_quiet(
            &*first.session,
            &port_graceful,
            wait_ms,
        )
        .await;
        drop(port_graceful);
        quiet
    };
    if !quiet {
        reopen_after_drain(&*first.session);
        let (turn, waited_ms) = crate::session_graceful_close::drain_facts(&*first.session, &drain);
        let expired = Refusal {
            reason: "turn_active",
            detail: format!("still working after {} ms", waited_ms),
            action: Some(
                "the session is still open and admitting again: retry with a longer waitMs, or unload with interrupt: true to stop the turn",
            ),
            ..Default::default()
        };
        let mut data = refused(&expired);
        data.insert("timed_out".into(), true.into());
        data.insert("open".into(), true.into());
        data.insert("admission".into(), "reopened".into());
        data.insert("turn".into(), turn.into());
        insert_dropped(&mut data, &drain.dropped.deliveries);
        return answer(command, data);
    }
    let handed_back = drain.dropped.deliveries.clone();
    claim_and_unload(port, command, handed_back, Some(drain)).await
}

/// The final check and the unload, without an await between them and the close claim.
async fn claim_and_unload(
    port: &dyn SessionUnloadPort,
    command: &Value,
    handed_back: Vec<String>,
    drain: Option<GracefulDrain>,
) -> Value {
    let session_id = command["sessionId"].as_str().unwrap_or_default();
    // Deliveries the interrupt handed back are gone from this runtime whatever the answer: every answer names them.
    let ready = match loaded(port, session_id).await {
        Ok(ready) => ready,
        Err(refusal) => {
            let mut data = refused(&refusal);
            insert_dropped(&mut data, &handed_back);
            return answer(command, data);
        }
    };
    let still_blocked = blockers(port, command, &ready).await;
    if let Some(first) = still_blocked.first() {
        return fail(command, &ready, first, &handed_back).await;
    }
    let wants_detached = command["children"] == "detach";
    if command["clearQueue"] == true {
        if let Some(effects) = ready.session.effect_session() {
            ClientAdmissions::clear_queued_for(&effects.effect_route());
        }
        ready.session.clear_queue(false);
    }
    let effect = match (command["effectId"].as_str(), ready.session.effect_session()) {
        (Some(effect_id), Some(effects)) => EffectLedger::for_session(&effects)
            .await
            .transition(
                effect_id,
                EffectState::Done,
                EffectPatch {
                    disposition: Some("unloaded".into()),
                    dropped: dropped_deliveries(&handed_back),
                    ..Default::default()
                },
            )
            .ok(),
        _ => None,
    };
    // senpi `recordGracefulClose`: write the `session-closed` record and mark the session closed-on-request,
    // only when a graceful drain is present.
    let closed = if let Some(drain) = &drain {
        Some(record_graceful_close(&*ready.session, drain))
    } else {
        None
    };
    if !port.tear_down(session_id, &ready.session_path).await {
        let mut data = refused(&Refusal {
            reason: "session_closing",
            detail: "another close of this session finished first".into(),
            action: None,
            ..Default::default()
        });
        insert_dropped(&mut data, &handed_back);
        return answer(command, data);
    }
    // Read only once this unload owns the close, so the answer names exactly the children it left running and
    // none that opened and closed during the teardown (senpi#7480 review LOW 6). Only an unload that asked to
    // detach names them: every other caller's answer keeps today's keys.
    let detached = if wants_detached {
        Some(port.open_child_sessions(&ready.durable_session_id).await)
    } else {
        None
    };
    // The children left running are recorded on the effect only by an unload that asked to detach: every other
    // unload keeps its one `Done` transition.
    let effect = match (
        &effect,
        command["effectId"].as_str(),
        ready.session.effect_session(),
        &detached,
    ) {
        (Some(_), Some(effect_id), Some(effects), Some(_)) => EffectLedger::for_session(&effects)
            .await
            .transition(
                effect_id,
                EffectState::Done,
                EffectPatch {
                    detached: detached.clone(),
                    ..Default::default()
                },
            )
            .ok()
            .or(effect.clone()),
        _ => effect,
    };
    let mut data = Map::new();
    data.insert("outcome".into(), "unloaded".into());
    data.insert("sessionPath".into(), json!(ready.session_path));
    insert_dropped(&mut data, &handed_back);
    if let Some(detached) = &detached {
        data.insert("detached".into(), json!(detached));
    }
    if let Some(closed) = &closed {
        data.insert(
            "graceful".into(),
            json!({
                "turn": closed.turn,
                "waited_ms": closed.waited_ms,
                "stopped": { "wake_sources": closed.stopped.wake_sources }
            }),
        );
    }
    if let Some(effect) = &effect {
        extend(&mut data, effect_answer(effect, Some(session_id), false));
    }
    answer(command, data)
}

fn interruptible(refusal: &Refusal) -> bool {
    matches!(refusal.reason, "turn_active" | "work_pending")
}

async fn blockers(port: &dyn SessionUnloadPort, command: &Value, loaded: &Loaded) -> Vec<Refusal> {
    let session_id = command["sessionId"].as_str().unwrap_or_default();
    let session = &loaded.session;
    let mut found = Vec::new();
    let activity = session.activity_snapshot();
    let running: Vec<&str> = [
        (activity.is_streaming, "an agent run"),
        (
            !port.pending_prompts(session_id).is_empty(),
            "a prompt about to start",
        ),
        (activity.is_compacting, "compaction"),
        (activity.has_session_work, "session work"),
    ]
    .into_iter()
    .filter_map(|(on, label)| on.then_some(label))
    .collect();
    let parked = activity.is_streaming
        && !activity.is_compacting
        && !activity.has_session_work
        && session.executing_tools() == 0
        && session.pending_dialogs() > 0;
    if parked {
        found.push(Refusal {
            reason: "turn_active",
            detail: "an agent run waiting on an unanswered prompt".into(),
            action: Some(ACTION_TURN_ACTIVE),
            parked: true,
            ..Default::default()
        });
    } else if !running.is_empty() {
        found.push(Refusal {
            reason: "turn_active",
            detail: running.join(", "),
            action: Some(ACTION_TURN_ACTIVE),
            ..Default::default()
        });
    }
    let unwritten = session.admission_pending();
    let pending: Vec<&str> = [
        (activity.is_bash_running, "a bash command"),
        (
            !unwritten.is_empty(),
            "an admitted delivery not yet written",
        ),
        (
            port.other_requests(session_id) > 0,
            "another request for this session",
        ),
    ]
    .into_iter()
    .filter_map(|(on, label)| on.then_some(label))
    .collect();
    if !pending.is_empty() {
        found.push(Refusal {
            reason: "work_pending",
            detail: pending.join(", "),
            action: Some(ACTION_WORK_PENDING),
            deliveries: unwritten,
            ..Default::default()
        });
    }
    let force = command["force"] == true;
    let child_sources: Vec<String> = session
        .active_wake_sources()
        .into_iter()
        .filter(|source| is_child_task_source(source))
        .collect();
    let other_sources: Vec<String> = session
        .unrestorable_wake_sources()
        .into_iter()
        .filter(|source| !is_child_task_source(source))
        .collect();
    if !other_sources.is_empty() && !force {
        found.push(Refusal {
            reason: "extension_work",
            detail: format!("work published by {}", other_sources.join(", ")),
            action: Some(ACTION_EXTENSION_WORK),
            ..Default::default()
        });
    }
    let child_sessions = port
        .open_child_session_count(&loaded.durable_session_id)
        .await;
    if command["children"] != "detach" && (!child_sources.is_empty() || child_sessions > 0) {
        let what = if child_sessions > 0 {
            format!("{child_sessions} child session(s) open on this host")
        } else {
            "child tasks still working".to_owned()
        };
        found.push(Refusal {
            reason: "children_live",
            detail: what,
            action: Some(ACTION_CHILDREN_LIVE),
            ..Default::default()
        });
    }
    let others = port.other_attachments(session_id);
    if others > 0 && !force {
        found.push(Refusal {
            reason: "attached",
            detail: format!("{others} other client(s) attached"),
            action: Some(ACTION_ATTACHED),
            ..Default::default()
        });
    }
    found
}

async fn loaded(port: &dyn SessionUnloadPort, session_id: &str) -> Result<Loaded, Refusal> {
    let entry = port.lookup(session_id).await.map_err(|code| Refusal {
        reason: "unsupported",
        detail: code,
        action: None,
        ..Default::default()
    })?;
    if !entry.open {
        return Err(Refusal {
            reason: "session_closing",
            detail: "the session is already closing".into(),
            action: None,
            ..Default::default()
        });
    }
    let Some(session) = entry.session else {
        return Err(Refusal {
            reason: "unsupported",
            detail: "a worker isolate owns this session's runtime".into(),
            action: None,
            ..Default::default()
        });
    };
    // Read from the session this unload acts on, never from the host's record of the handle (senpi#6484).
    let Some(session_path) = session.session_file() else {
        return Err(Refusal {
            reason: "unsupported",
            detail: "the session has no file to reopen it by".into(),
            action: Some("send a prompt first so the session is written, or close it instead"),
            ..Default::default()
        });
    };
    let durable_session_id = session.durable_session_id();
    Ok(Loaded {
        session,
        session_path,
        durable_session_id,
    })
}

/// A refusal after the effect began records it `failed`; the answer carries the receipt.
async fn fail(
    command: &Value,
    loaded: &Loaded,
    refusal: &Refusal,
    handed_back: &[String],
) -> Value {
    let session_id = command["sessionId"].as_str().unwrap_or_default();
    let (Some(effect_id), Some(effects)) = (
        command["effectId"].as_str(),
        loaded.session.effect_session(),
    ) else {
        let mut data = refused(refusal);
        insert_dropped(&mut data, handed_back);
        return answer(command, data);
    };
    let status = EffectLedger::for_session(&effects).await.transition(
        effect_id,
        EffectState::Failed,
        EffectPatch {
            outcome: Some(EffectOutcome {
                kind: EffectOutcomeKind::Refused,
                reason: Some(refusal.reason.to_owned()),
                detail: Some(refusal.detail.clone()),
                action: refusal.action.map(str::to_owned),
                abort_source: None,
                aborted_by: None,
            }),
            dropped: dropped_deliveries(handed_back),
            pending: pending_deliveries(refusal),
            ..Default::default()
        },
    );
    let mut data = refused(refusal);
    insert_dropped(&mut data, handed_back);
    if let Ok(status) = &status {
        extend(&mut data, effect_answer(status, Some(session_id), false));
    }
    answer(command, data)
}

fn refused(refusal: &Refusal) -> Map<String, Value> {
    let mut data = Map::new();
    data.insert("outcome".into(), "refused".into());
    data.insert("reason".into(), refusal.reason.into());
    data.insert("detail".into(), json!(refusal.detail));
    if let Some(action) = refusal.action {
        data.insert("action".into(), action.into());
    }
    if let Some(pending) = pending_deliveries(refusal) {
        data.insert("pending".into(), json!(pending));
    }
    data
}

/// A refusal's unwritten deliveries as the effect record and the answer carry them; `None` when it names none.
fn pending_deliveries(refusal: &Refusal) -> Option<EffectDeliveries> {
    (!refusal.deliveries.is_empty()).then(|| EffectDeliveries {
        deliveries: refusal.deliveries.clone(),
    })
}

/// The deliveries an interrupt handed back, as the effect record keeps them; `None` when there were none.
fn dropped_deliveries(handed_back: &[String]) -> Option<EffectDeliveries> {
    (!handed_back.is_empty()).then(|| EffectDeliveries {
        deliveries: handed_back.to_vec(),
    })
}

/// `dropped: { deliveries }` on an answer, only when an interrupt handed deliveries back.
fn insert_dropped(data: &mut Map<String, Value>, handed_back: &[String]) {
    if let Some(dropped) = dropped_deliveries(handed_back) {
        data.insert("dropped".into(), json!(dropped));
    }
}

fn extend(data: &mut Map<String, Value>, value: Value) {
    if let Value::Object(fields) = value {
        data.extend(fields);
    }
}

fn answer(command: &Value, mut data: Map<String, Value>) -> Value {
    if command["dryRun"] == true {
        data.insert("dry_run".into(), true.into());
    }
    let mut response = Map::new();
    if let Some(id) = command.get("id").filter(|id| !id.is_null()) {
        response.insert("id".into(), id.clone());
    }
    response.insert("type".into(), "response".into());
    response.insert("command".into(), "unload_session".into());
    response.insert("success".into(), true.into());
    response.insert("data".into(), Value::Object(data));
    Value::Object(response)
}

fn failure(command: &Value, error: &str) -> Value {
    let mut response = Map::new();
    if let Some(id) = command.get("id").filter(|id| !id.is_null()) {
        response.insert("id".into(), id.clone());
    }
    response.insert("type".into(), "response".into());
    response.insert("command".into(), "unload_session".into());
    response.insert("success".into(), false.into());
    response.insert("error".into(), error.into());
    Value::Object(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client_admissions::test_session::FakeSession;
    use crate::session_release_interrupt::{BoxFuture, ReleaseWriteError, SubscriptionGuard};
    use maho_core::agent_session::ClearedQueue;
    use maho_core::session_activity::SessionActivitySnapshot;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[derive(Default)]
    struct Live {
        activity: Mutex<SessionActivitySnapshot>,
        sources: Mutex<Vec<String>>,
        /// The published sources whose work a reopen re-arms.
        restorable: Mutex<Vec<String>>,
        aborts: AtomicUsize,
        cleared: AtomicUsize,
        taken: AtomicUsize,
        pending: Mutex<Vec<String>>,
        effects: Mutex<Option<Arc<FakeSession>>>,
        dialogs: AtomicUsize,
        executing: AtomicUsize,
        closed_on_request: AtomicBool,
        entries: Mutex<Vec<(String, Value)>>,
        file: Mutex<Option<String>>,
    }

    struct Handle(Arc<Live>);

    #[async_trait]
    impl ReleasableSession for Handle {
        fn activity_snapshot(&self) -> SessionActivitySnapshot {
            *self.0.activity.lock().unwrap()
        }
        fn pending_message_count(&self) -> usize {
            0
        }
        fn admission_pending(&self) -> Vec<String> {
            self.0.pending.lock().unwrap().clone()
        }
        fn admission_close(&self, _: &str) {}
        fn admission_reopen(&self) {}
        fn clear_queue(&self, _: bool) -> ClearedQueue {
            self.0.cleared.fetch_add(1, Ordering::SeqCst);
            ClearedQueue {
                steering: Vec::new(),
                follow_up: Vec::new(),
                ordered: Vec::new(),
            }
        }
        fn abort_bash(&self) {}
        fn is_idle(&self) -> bool {
            let activity = *self.0.activity.lock().unwrap();
            !activity.is_streaming && !activity.is_compacting && !activity.has_session_work
        }
        fn take_queued_deliveries(&self) {
            self.0.taken.fetch_add(1, Ordering::SeqCst);
            self.0.pending.lock().unwrap().clear();
        }
        fn on_agent_start(&self, _: Arc<dyn Fn() + Send + Sync>) -> SubscriptionGuard {
            Box::new(())
        }
        async fn abort(&self) {
            self.0.aborts.fetch_add(1, Ordering::SeqCst);
            self.0.dialogs.store(0, Ordering::SeqCst);
            *self.0.activity.lock().unwrap() = SessionActivitySnapshot::default();
        }
        async fn wait_for_idle(&self) {}
        async fn when_queue_clear_recorded(&self) {}
        fn session_id(&self) -> String {
            "durable".into()
        }
        fn is_transcript_flushed(&self) -> bool {
            true
        }
        async fn persist_header_now(&self) -> Result<(), String> {
            Ok(())
        }
        fn append_custom_entry(&self, kind: &str, data: Value) -> Result<(), ReleaseWriteError> {
            self.0.entries.lock().unwrap().push((kind.into(), data));
            Ok(())
        }
        fn record_closed_on_request(&self) {
            self.0.closed_on_request.store(true, Ordering::SeqCst);
        }
    }

    impl UnloadableSession for Handle {
        fn active_wake_sources(&self) -> Vec<String> {
            self.0.sources.lock().unwrap().clone()
        }
        fn unrestorable_wake_sources(&self) -> Vec<String> {
            let restorable = self.0.restorable.lock().unwrap();
            self.0
                .sources
                .lock()
                .unwrap()
                .iter()
                .filter(|source| !restorable.contains(source))
                .cloned()
                .collect()
        }
        fn durable_session_id(&self) -> String {
            "durable".into()
        }
        fn session_file(&self) -> Option<String> {
            self.0.file.lock().unwrap().clone()
        }
        fn effect_session(&self) -> Option<Arc<dyn EffectSession>> {
            self.0
                .effects
                .lock()
                .unwrap()
                .clone()
                .map(|fake| fake as Arc<dyn EffectSession>)
        }
        fn pending_dialogs(&self) -> usize {
            self.0.dialogs.load(Ordering::SeqCst)
        }
        fn executing_tools(&self) -> usize {
            self.0.executing.load(Ordering::SeqCst)
        }
    }

    struct Port {
        live: Arc<Live>,
        draining: bool,
        open: bool,
        other_attachments: u64,
        children: usize,
        children_after_teardown: Option<usize>,
        torn_down: AtomicUsize,
        tear_down_wins: bool,
    }

    fn port() -> Port {
        Port {
            live: Arc::new(Live {
                file: Mutex::new(Some("/s.jsonl".into())),
                ..Live::default()
            }),
            draining: false,
            open: true,
            other_attachments: 0,
            children: 0,
            children_after_teardown: None,
            torn_down: AtomicUsize::new(0),
            tear_down_wins: true,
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
    impl SessionUnloadPort for Port {
        fn draining(&self) -> bool {
            self.draining
        }
        fn by(&self) -> EffectActor {
            EffectActor {
                connection_id: "c1".into(),
            }
        }
        async fn lookup(&self, session_id: &str) -> Result<UnloadEntry, String> {
            if session_id != "rpc-1" {
                return Err("unknown_session".into());
            }
            Ok(UnloadEntry {
                open: self.open,
                session: Some(
                    Arc::new(Handle(Arc::clone(&self.live))) as Arc<dyn UnloadableSession>
                ),
            })
        }
        fn other_requests(&self, _: &str) -> usize {
            0
        }
        fn other_attachments(&self, _: &str) -> u64 {
            self.other_attachments
        }
        async fn open_child_sessions(&self, durable: &str) -> Vec<String> {
            assert_eq!(durable, "durable");
            let count = if self.torn_down.load(Ordering::SeqCst) > 0 {
                self.children_after_teardown.unwrap_or(self.children)
            } else {
                self.children
            };
            (0..count).map(|n| format!("rpc-child-{n}")).collect()
        }
        async fn open_child_session_count(&self, durable: &str) -> usize {
            assert_eq!(durable, "durable");
            if self.torn_down.load(Ordering::SeqCst) > 0 {
                self.children_after_teardown.unwrap_or(self.children)
            } else {
                self.children
            }
        }
        async fn tear_down(&self, _: &str, path: &str) -> bool {
            assert_eq!(path, "/s.jsonl");
            self.torn_down.fetch_add(1, Ordering::SeqCst);
            self.tear_down_wins
        }
    }

    fn unload(fields: Value) -> Value {
        let mut command = json!({"id":"u","type":"unload_session","sessionId":"rpc-1"});
        for (key, value) in fields.as_object().into_iter().flatten() {
            command[key] = value.clone();
        }
        command
    }

    #[tokio::test]
    async fn an_idle_session_unloads_and_answers_its_path() {
        let port = port();
        let answer = unload_session(&port, &unload(json!({}))).await;
        assert_eq!(
            answer,
            json!({"id":"u","type":"response","command":"unload_session","success":true,
                "data":{"outcome":"unloaded","sessionPath":"/s.jsonl"}})
        );
        assert_eq!(port.torn_down.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_running_turn_is_refused_with_an_action_then_unloaded_with_interrupt() {
        let port = port();
        port.live.activity.lock().unwrap().is_streaming = true;
        let refused = unload_session(&port, &unload(json!({}))).await;
        assert_eq!(refused["data"]["outcome"], "refused");
        assert_eq!(refused["data"]["reason"], "turn_active");
        assert!(
            refused["data"]["action"]
                .as_str()
                .unwrap()
                .contains("interrupt")
        );
        assert_eq!(port.torn_down.load(Ordering::SeqCst), 0);
        let interrupted = unload_session(&port, &unload(json!({"interrupt":true}))).await;
        assert_eq!(interrupted["data"]["outcome"], "unloaded");
        assert_eq!(port.live.aborts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn extension_work_is_refused_even_with_interrupt_and_unloaded_only_with_force() {
        let port = port();
        *port.live.sources.lock().unwrap() = vec!["terminal".into()];
        let refused = unload_session(&port, &unload(json!({"interrupt":true}))).await;
        assert_eq!(refused["data"]["reason"], "extension_work");
        assert_eq!(refused["data"]["detail"], "work published by terminal");
        assert_eq!(port.live.aborts.load(Ordering::SeqCst), 0);
        let forced = unload_session(&port, &unload(json!({"force":true}))).await;
        assert_eq!(forced["data"]["outcome"], "unloaded");
    }

    #[tokio::test]
    async fn persistent_monitors_a_reopen_re_arms_never_refuse_an_unload() {
        let port = port();
        *port.live.sources.lock().unwrap() = vec!["terminal-monitors".into()];
        *port.live.restorable.lock().unwrap() = vec!["terminal-monitors".into()];
        let answer = unload_session(&port, &unload(json!({}))).await;
        assert_eq!(answer["data"]["outcome"], "unloaded");
        assert_eq!(port.torn_down.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn live_children_are_refused_unless_detached() {
        let mut port = port();
        port.children = 2;
        let refused = unload_session(&port, &unload(json!({}))).await;
        assert_eq!(refused["data"]["reason"], "children_live");
        assert_eq!(
            refused["data"]["detail"],
            "2 child session(s) open on this host"
        );
        let detached = unload_session(&port, &unload(json!({"children":"detach"}))).await;
        assert_eq!(detached["data"]["outcome"], "unloaded");
        // A child-task wake source counts as live children, not extension work.
        port.children = 0;
        *port.live.sources.lock().unwrap() = vec!["senpi-task".into()];
        let refused = unload_session(&port, &unload(json!({}))).await;
        assert_eq!(refused["data"]["reason"], "children_live");
        assert_eq!(refused["data"]["detail"], "child tasks still working");
    }

    // senpi#7480: a detaching unload names the children it left running (`[]` when none); any other unload adds no key.
    #[tokio::test]
    async fn a_detaching_unload_names_its_children_and_only_a_detaching_one() {
        let mut port = port();
        port.children = 2;
        let detached = unload_session(&port, &unload(json!({"children":"detach"}))).await;
        assert_eq!(detached["data"]["outcome"], "unloaded");
        assert_eq!(
            detached["data"]["detached"],
            json!(["rpc-child-0", "rpc-child-1"])
        );
        port.children = 0;
        let none = unload_session(&port, &unload(json!({"children":"detach"}))).await;
        assert_eq!(none["data"]["outcome"], "unloaded");
        assert_eq!(none["data"]["detached"], json!([]));
        let plain = unload_session(&port, &unload(json!({}))).await;
        assert_eq!(plain["data"]["outcome"], "unloaded");
        assert!(plain["data"].get("detached").is_none());
    }

    // senpi#7480: the receipt names the same children, and a same-id retry replays them; a plain unload's has none.
    #[tokio::test]
    async fn a_detaching_unload_receipt_names_its_children_and_replays_them() {
        let mut port = port();
        port.children = 1;
        *port.live.effects.lock().unwrap() = Some(Arc::new(FakeSession::new("unload-detach")));
        let command = unload(json!({"effectId":"u-detach","children":"detach"}));
        let first = unload_session(&port, &command).await;
        assert_eq!(first["data"]["outcome"], "unloaded");
        assert_eq!(first["data"]["detached"], json!(["rpc-child-0"]));
        assert_eq!(first["data"]["effect"]["detached"], json!(["rpc-child-0"]));
        let replay = unload_session(&port, &command).await;
        assert_eq!(replay["data"]["outcome"], "unloaded");
        assert_eq!(replay["data"]["replayed"], true);
        assert_eq!(replay["data"]["detached"], json!(["rpc-child-0"]));
        port.children = 0;
        let plain = unload_session(&port, &unload(json!({"effectId":"u-plain"}))).await;
        assert!(plain["data"].get("detached").is_none());
        assert!(plain["data"]["effect"].get("detached").is_none());
        let replay = unload_session(&port, &unload(json!({"effectId":"u-plain"}))).await;
        assert_eq!(replay["data"]["replayed"], true);
        assert!(replay["data"].get("detached").is_none());
        EffectLedger::forget("unload-detach");
        ClientAdmissions::forget("unload-detach");
    }

    // Review LOW 6: a child that opened and closed during the teardown is not named; the answer names the
    // children still running once this unload owns the close.
    #[tokio::test]
    async fn a_detaching_unload_names_the_children_still_running_after_its_teardown() {
        let mut port = port();
        port.children = 2;
        port.children_after_teardown = Some(1);
        let answer = unload_session(&port, &unload(json!({"children":"detach"}))).await;
        assert_eq!(answer["data"]["outcome"], "unloaded");
        assert_eq!(answer["data"]["detached"], json!(["rpc-child-0"]));
    }

    #[tokio::test]
    async fn other_clients_are_refused_unless_forced() {
        let mut port = port();
        port.other_attachments = 1;
        let refused = unload_session(&port, &unload(json!({}))).await;
        assert_eq!(refused["data"]["reason"], "attached");
        let forced = unload_session(&port, &unload(json!({"force":true}))).await;
        assert_eq!(forced["data"]["outcome"], "unloaded");
    }

    #[tokio::test]
    async fn draining_closing_and_fileless_sessions_are_refused() {
        let mut port = port();
        port.draining = true;
        assert_eq!(
            unload_session(&port, &unload(json!({}))).await["data"]["reason"],
            "host_draining"
        );
        port.draining = false;
        port.open = false;
        assert_eq!(
            unload_session(&port, &unload(json!({}))).await["data"]["reason"],
            "session_closing"
        );
        port.open = true;
        *port.live.file.lock().unwrap() = None;
        let fileless = unload_session(&port, &unload(json!({}))).await;
        assert_eq!(fileless["data"]["reason"], "unsupported");
        assert!(fileless["data"]["action"].is_string());
        let unknown =
            unload_session(&port, &json!({"type":"unload_session","sessionId":"x"})).await;
        assert_eq!(unknown["data"]["detail"], "unknown_session");
        assert!(unknown.get("id").is_none());
    }

    #[tokio::test]
    async fn losing_the_close_claim_answers_session_closing() {
        let mut port = port();
        port.tear_down_wins = false;
        let answer = unload_session(&port, &unload(json!({}))).await;
        assert_eq!(answer["data"]["reason"], "session_closing");
    }

    #[tokio::test]
    async fn clear_queue_empties_the_queue_before_the_teardown() {
        let port = port();
        unload_session(&port, &unload(json!({"clearQueue":true}))).await;
        assert_eq!(port.live.cleared.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_effect_unload_records_done_and_a_same_id_retry_replays_it() {
        let port = port();
        *port.live.effects.lock().unwrap() = Some(Arc::new(FakeSession::new("unload-done")));
        let first = unload_session(&port, &unload(json!({"effectId":"u1"}))).await;
        assert_eq!(first["data"]["outcome"], "unloaded");
        assert_eq!(first["data"]["effectId"], "u1");
        assert_eq!(first["data"]["state"], "done");
        let replay = unload_session(&port, &unload(json!({"effectId":"u1"}))).await;
        assert_eq!(replay["data"]["outcome"], "unloaded");
        assert_eq!(replay["data"]["replayed"], true);
        assert_eq!(port.torn_down.load(Ordering::SeqCst), 1);
        EffectLedger::forget("unload-done");
        ClientAdmissions::forget("unload-done");
    }

    #[tokio::test]
    async fn an_effect_refusal_is_recorded_failed_and_replays_its_reason() {
        let mut port = port();
        port.other_attachments = 1;
        *port.live.effects.lock().unwrap() = Some(Arc::new(FakeSession::new("unload-refused")));
        let first = unload_session(&port, &unload(json!({"effectId":"u2"}))).await;
        assert_eq!(first["data"]["outcome"], "refused");
        assert_eq!(first["data"]["state"], "failed");
        let replay = unload_session(&port, &unload(json!({"effectId":"u2"}))).await;
        assert_eq!(replay["data"]["outcome"], "refused");
        assert_eq!(replay["data"]["reason"], "attached");
        assert_eq!(replay["data"]["action"], ACTION_ATTACHED);
        assert_eq!(replay["data"]["replayed"], true);
        EffectLedger::forget("unload-refused");
        ClientAdmissions::forget("unload-refused");
    }

    // senpi#6443: a dry run answers what the real call would do now, and does nothing.
    #[tokio::test]
    async fn a_dry_run_of_a_quiet_session_is_ready_and_unloads_nothing() {
        let port = port();
        let answer = unload_session(&port, &unload(json!({"dryRun":true}))).await;
        assert_eq!(
            answer["data"],
            json!({"outcome":"ready","dry_run":true,"blockers":[],"interruptible":[]})
        );
        assert_eq!(port.torn_down.load(Ordering::SeqCst), 0);
        assert!(port.live.entries.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_dry_run_names_a_running_turn_as_a_blocker_or_as_interruptible_and_stops_nothing() {
        let port = port();
        port.live.activity.lock().unwrap().is_streaming = true;
        let refused = unload_session(&port, &unload(json!({"dryRun":true}))).await;
        assert_eq!(refused["data"]["outcome"], "refused");
        assert_eq!(refused["data"]["reason"], "turn_active");
        assert_eq!(refused["data"]["dry_run"], true);
        assert_eq!(refused["data"]["blockers"][0]["reason"], "turn_active");
        assert_eq!(refused["data"]["blockers"][0]["action"], ACTION_TURN_ACTIVE);
        assert_eq!(refused["data"]["interruptible"], json!([]));
        let interrupting =
            unload_session(&port, &unload(json!({"dryRun":true,"interrupt":true}))).await;
        assert_eq!(interrupting["data"]["outcome"], "ready");
        assert_eq!(interrupting["data"]["blockers"], json!([]));
        assert_eq!(
            interrupting["data"]["interruptible"][0]["reason"],
            "turn_active"
        );
        assert_eq!(port.live.aborts.load(Ordering::SeqCst), 0);
        assert!(port.live.activity.lock().unwrap().is_streaming);
        assert_eq!(port.torn_down.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_dry_run_lists_every_standing_blocker_and_force_clears_the_ones_it_overrides() {
        let mut port = port();
        port.other_attachments = 1;
        port.children = 2;
        let refused = unload_session(&port, &unload(json!({"dryRun":true}))).await;
        assert_eq!(refused["data"]["outcome"], "refused");
        let reasons: Vec<&str> = refused["data"]["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|blocker| blocker["reason"].as_str().unwrap())
            .collect();
        assert_eq!(reasons, ["children_live", "attached"]);
        assert_eq!(refused["data"]["reason"], "children_live");
        let forced = unload_session(
            &port,
            &unload(json!({"dryRun":true,"force":true,"children":"detach"})),
        )
        .await;
        assert_eq!(forced["data"]["outcome"], "ready");
        assert_eq!(forced["data"]["blockers"], json!([]));
    }

    #[tokio::test]
    async fn a_refused_dry_run_names_nothing_interruptible_because_the_real_call_leaves_the_turn_running()
     {
        let mut port = port();
        port.other_attachments = 1;
        port.live.activity.lock().unwrap().is_streaming = true;
        let answer = unload_session(&port, &unload(json!({"dryRun":true,"interrupt":true}))).await;
        assert_eq!(answer["data"]["outcome"], "refused");
        assert_eq!(answer["data"]["reason"], "attached");
        assert_eq!(answer["data"]["interruptible"], json!([]));
        let real = unload_session(&port, &unload(json!({"interrupt":true}))).await;
        assert_eq!(real["data"]["reason"], "attached");
        assert_eq!(port.live.aborts.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_graceful_dry_run_waits_for_the_turn_and_interrupts_nothing() {
        let port = port();
        port.live.activity.lock().unwrap().is_streaming = true;
        let answer = unload_session(&port, &unload(json!({"dryRun":true,"graceful":true}))).await;
        assert_eq!(answer["data"]["outcome"], "ready");
        assert_eq!(answer["data"]["blockers"], json!([]));
        assert_eq!(answer["data"]["interruptible"], json!([]));
        assert_eq!(port.live.aborts.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_dry_run_refusing_deliveries_names_them_and_hands_nothing_back() {
        let port = port();
        busy_with_unwritten_deliveries(&port, &["device:d/second"]);
        let answer = unload_session(
            &port,
            &unload(json!({"dryRun":true,"interrupt":true,"deliveries":"refuse"})),
        )
        .await;
        assert_eq!(answer["data"]["outcome"], "refused");
        assert_eq!(answer["data"]["reason"], "work_pending");
        assert_eq!(
            answer["data"]["action"],
            ACTION_WORK_PENDING_REFUSED_DELIVERIES
        );
        assert_eq!(
            answer["data"]["pending"],
            json!({"deliveries":["device:d/second"]})
        );
        assert_eq!(answer["data"]["interruptible"], json!([]));
        assert_eq!(port.live.aborts.load(Ordering::SeqCst), 0);
        assert_eq!(
            *port.live.pending.lock().unwrap(),
            vec!["device:d/second".to_owned()]
        );
    }

    #[tokio::test]
    async fn a_dry_run_leaves_its_effect_id_free_for_the_real_call_then_replays_it() {
        let port = port();
        *port.live.effects.lock().unwrap() = Some(Arc::new(FakeSession::new("unload-dry")));
        let dry = unload_session(&port, &unload(json!({"dryRun":true,"effectId":"u9"}))).await;
        assert_eq!(dry["data"]["outcome"], "ready");
        assert!(dry["data"].get("effectId").is_none());
        let real = unload_session(&port, &unload(json!({"effectId":"u9"}))).await;
        assert_eq!(real["data"]["outcome"], "unloaded");
        assert_eq!(real["data"]["state"], "done");
        assert!(real["data"].get("replayed").is_none());
        let again = unload_session(&port, &unload(json!({"dryRun":true,"effectId":"u9"}))).await;
        assert_eq!(again["data"]["outcome"], "unloaded");
        assert_eq!(again["data"]["replayed"], true);
        assert_eq!(again["data"]["dry_run"], true);
        assert_eq!(port.torn_down.load(Ordering::SeqCst), 1);
        EffectLedger::forget("unload-dry");
        ClientAdmissions::forget("unload-dry");
    }

    #[tokio::test]
    async fn a_dry_run_of_another_payload_under_a_recorded_effect_id_is_the_conflict() {
        let port = port();
        *port.live.effects.lock().unwrap() =
            Some(Arc::new(FakeSession::new("unload-dry-conflict")));
        unload_session(&port, &unload(json!({"effectId":"u10"}))).await;
        let conflict = unload_session(
            &port,
            &unload(json!({"dryRun":true,"effectId":"u10","force":true})),
        )
        .await;
        assert_eq!(conflict["success"], false);
        assert_eq!(conflict["errorCode"], "effect_id_conflict");
        EffectLedger::forget("unload-dry-conflict");
        ClientAdmissions::forget("unload-dry-conflict");
    }

    fn busy_with_unwritten_deliveries(port: &Port, deliveries: &[&str]) {
        port.live.activity.lock().unwrap().is_streaming = true;
        *port.live.pending.lock().unwrap() = deliveries.iter().map(|id| (*id).to_owned()).collect();
    }

    // senpi#7004 "refuses a session that stopped responding mid-run without interrupting it, names its unread
    // deliveries": guards the early `deliveries: "refuse"` answer in `unload_session`; without it the interrupt
    // aborts the run and hands the deliveries back unread.
    #[tokio::test]
    async fn refusing_deliveries_names_a_busy_sessions_unwritten_ones_and_interrupts_nothing() {
        let port = port();
        busy_with_unwritten_deliveries(&port, &["device:d/second", "device:d/third"]);
        let pending = json!({"deliveries":["device:d/second","device:d/third"]});
        // Without the option and without interrupt the run is the answer, as before.
        let plain = unload_session(&port, &unload(json!({}))).await;
        assert_eq!(plain["data"]["reason"], "turn_active");
        assert!(plain["data"].get("pending").is_none());
        // With it, the unread deliveries are the answer whether or not the caller asked to interrupt.
        for fields in [
            json!({"deliveries":"refuse"}),
            json!({"deliveries":"refuse","interrupt":true}),
        ] {
            let refused = unload_session(&port, &unload(fields)).await;
            assert_eq!(refused["data"]["outcome"], "refused");
            assert_eq!(refused["data"]["reason"], "work_pending");
            assert_eq!(refused["data"]["pending"], pending);
            assert_eq!(
                refused["data"]["action"],
                ACTION_WORK_PENDING_REFUSED_DELIVERIES
            );
            assert!(refused["data"].get("dropped").is_none());
        }
        assert_eq!(port.live.aborts.load(Ordering::SeqCst), 0);
        assert_eq!(port.live.taken.load(Ordering::SeqCst), 0);
        assert_eq!(port.torn_down.load(Ordering::SeqCst), 0);
        assert_eq!(
            *port.live.pending.lock().unwrap(),
            vec!["device:d/second", "device:d/third"]
        );
    }

    // senpi#7004 "the caller chose to drop them": the default mode interrupts and names what it handed back.
    #[tokio::test]
    async fn an_interrupting_unload_hands_back_unwritten_deliveries_and_names_them() {
        let port = port();
        busy_with_unwritten_deliveries(&port, &["device:d/second"]);
        let unloaded = unload_session(&port, &unload(json!({"interrupt":true}))).await;
        assert_eq!(unloaded["data"]["outcome"], "unloaded");
        assert_eq!(
            unloaded["data"]["dropped"],
            json!({"deliveries":["device:d/second"]})
        );
        assert_eq!(port.live.aborts.load(Ordering::SeqCst), 1);
        assert_eq!(port.live.taken.load(Ordering::SeqCst), 1);
        assert!(port.live.pending.lock().unwrap().is_empty());
        assert_eq!(port.torn_down.load(Ordering::SeqCst), 1);
    }

    // senpi#7004 "still hands back an idle session's stranded deliveries" (senpi#6971): no `turn_active` blocker, so
    // even `deliveries: "refuse"` hands them back; without an interrupt they are a `work_pending` refusal naming them.
    #[tokio::test]
    async fn an_idle_sessions_stranded_deliveries_are_named_then_handed_back() {
        let port = port();
        *port.live.pending.lock().unwrap() = vec!["device:d/second".to_owned()];
        let refused = unload_session(&port, &unload(json!({}))).await;
        assert_eq!(refused["data"]["reason"], "work_pending");
        assert_eq!(
            refused["data"]["pending"],
            json!({"deliveries":["device:d/second"]})
        );
        assert_eq!(refused["data"]["action"], ACTION_WORK_PENDING);
        let unloaded = unload_session(
            &port,
            &unload(json!({"interrupt":true,"deliveries":"refuse"})),
        )
        .await;
        assert_eq!(unloaded["data"]["outcome"], "unloaded");
        assert_eq!(
            unloaded["data"]["dropped"],
            json!({"deliveries":["device:d/second"]})
        );
    }

    #[tokio::test]
    async fn a_refusal_naming_deliveries_is_recorded_and_replayed_and_the_option_is_part_of_the_effect()
     {
        let port = port();
        *port.live.effects.lock().unwrap() = Some(Arc::new(FakeSession::new("unload-pending")));
        busy_with_unwritten_deliveries(&port, &["device:d/second"]);
        let pending = json!({"deliveries":["device:d/second"]});
        let command = unload(json!({"effectId":"u3","deliveries":"refuse","interrupt":true}));
        let first = unload_session(&port, &command).await;
        assert_eq!(first["data"]["outcome"], "refused");
        assert_eq!(first["data"]["state"], "failed");
        assert_eq!(first["data"]["pending"], pending);
        assert_eq!(first["data"]["effect"]["pending"], pending);
        let replay = unload_session(&port, &command).await;
        assert_eq!(replay["data"]["reason"], "work_pending");
        assert_eq!(replay["data"]["pending"], pending);
        assert_eq!(replay["data"]["replayed"], true);
        // The option is part of the effect: the same id without it is another request, never a replay of the refusal.
        let conflict =
            unload_session(&port, &unload(json!({"effectId":"u3","interrupt":true}))).await;
        assert_eq!(conflict["success"], false);
        assert_eq!(conflict["errorCode"], "effect_id_conflict");
        EffectLedger::forget("unload-pending");
        ClientAdmissions::forget("unload-pending");
    }

    #[tokio::test]
    async fn an_effect_unload_records_the_deliveries_an_interrupt_handed_back_and_replays_them() {
        let port = port();
        *port.live.effects.lock().unwrap() = Some(Arc::new(FakeSession::new("unload-dropped")));
        busy_with_unwritten_deliveries(&port, &["device:d/second"]);
        let dropped = json!({"deliveries":["device:d/second"]});
        let command = unload(json!({"effectId":"u4","interrupt":true}));
        let first = unload_session(&port, &command).await;
        assert_eq!(first["data"]["outcome"], "unloaded");
        assert_eq!(first["data"]["dropped"], dropped);
        assert_eq!(first["data"]["effect"]["dropped"], dropped);
        assert_eq!(first["data"]["effect"]["disposition"], "unloaded");
        let replay = unload_session(&port, &command).await;
        assert_eq!(replay["data"]["outcome"], "unloaded");
        assert_eq!(replay["data"]["dropped"], dropped);
        assert_eq!(replay["data"]["replayed"], true);
        assert_eq!(port.torn_down.load(Ordering::SeqCst), 1);
        EffectLedger::forget("unload-dropped");
        ClientAdmissions::forget("unload-dropped");
    }

    #[tokio::test]
    async fn unload_session_without_interrupt_unloads_a_run_parked_on_an_unanswered_prompt() {
        let port = port();
        port.live.activity.lock().unwrap().is_streaming = true;
        port.live.dialogs.store(1, Ordering::SeqCst);
        let unloaded = unload_session(&port, &unload(json!({}))).await;
        assert_eq!(unloaded["data"]["outcome"], "unloaded");
        assert_eq!(port.live.aborts.load(Ordering::SeqCst), 1);
        assert_eq!(port.live.dialogs.load(Ordering::SeqCst), 0);
        assert_eq!(port.torn_down.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn unload_session_without_interrupt_refuses_turn_active_while_a_tool_body_executes() {
        let port = port();
        port.live.activity.lock().unwrap().is_streaming = true;
        port.live.dialogs.store(1, Ordering::SeqCst);
        port.live.executing.store(1, Ordering::SeqCst);
        let refused = unload_session(&port, &unload(json!({}))).await;
        assert_eq!(refused["data"]["outcome"], "refused");
        assert_eq!(refused["data"]["reason"], "turn_active");
        assert_eq!(port.live.aborts.load(Ordering::SeqCst), 0);
        assert_eq!(port.torn_down.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn graceful_unload_of_a_quiet_session_records_session_closed_and_shuts_closed() {
        let port = port();
        let unloaded =
            unload_session(&port, &unload(json!({"graceful": true, "waitMs": 60_000}))).await;
        assert_eq!(unloaded["data"]["outcome"], "unloaded");
        assert_eq!(unloaded["data"]["sessionPath"], "/s.jsonl");
        assert_eq!(unloaded["data"]["graceful"]["turn"], 0);
        // session-closed record present with the right shape.
        let entries = port.live.entries.lock().unwrap();
        assert!(entries.iter().any(|(kind, data)| {
            kind == "session-closed" && data["returned"]["deliveries"].is_array()
        }));
        drop(entries);
        assert!(port.live.closed_on_request.load(Ordering::SeqCst));
        assert_eq!(port.torn_down.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn plain_and_forced_unloads_do_not_record_closed() {
        for fields in [json!({}), json!({"force": true})] {
            let port = port();
            let unloaded = unload_session(&port, &unload(fields)).await;
            assert_eq!(unloaded["data"]["outcome"], "unloaded");
            assert_eq!(port.live.entries.lock().unwrap().len(), 0);
            assert!(!port.live.closed_on_request.load(Ordering::SeqCst));
            assert_eq!(port.torn_down.load(Ordering::SeqCst), 1);
            assert!(unloaded["data"].get("graceful").is_none());
        }
    }

    #[tokio::test]
    async fn graceful_unload_of_a_busy_session_reopens_and_does_not_record() {
        let port = port();
        port.live.activity.lock().unwrap().is_streaming = true;
        let unloaded = unload_session(&port, &unload(json!({"graceful": true, "waitMs": 1}))).await;
        // waitMs of 1 expires before the busy run settles -> reopened, refused turn_active
        assert_eq!(unloaded["data"]["outcome"], "refused");
        assert_eq!(unloaded["data"]["reason"], "turn_active");
        assert_eq!(unloaded["data"]["timed_out"], true);
        assert_eq!(unloaded["data"]["admission"], "reopened");
        assert_eq!(unloaded["data"]["open"], true);
        // admission fence was lifted by reopen; session still admitting
        assert!(!port.live.closed_on_request.load(Ordering::SeqCst));
        assert!(port.live.entries.lock().unwrap().is_empty());
        assert_eq!(port.torn_down.load(Ordering::SeqCst), 0);
    }

    // senpi#8554: a dormant session has no runtime work, so only children open on this host refuse its unload.
    #[test]
    fn a_dormant_unload_is_refused_only_while_children_are_open() {
        let children = vec!["rpc-7".to_owned()];
        let command = json!({"id":"u","type":"unload_session"});
        let refused = dormant_unload_answer(&command, &children, "/s.jsonl");
        assert_eq!(refused["id"], "u");
        assert_eq!(refused["data"]["outcome"], "refused");
        assert_eq!(refused["data"]["reason"], "children_live");
        assert_eq!(refused["data"]["action"], ACTION_CHILDREN_LIVE);

        let unloaded = dormant_unload_answer(&command, &[], "/s.jsonl");
        assert_eq!(
            unloaded["data"],
            json!({"outcome":"unloaded","sessionPath":"/s.jsonl"})
        );
        let detached = dormant_unload_answer(
            &json!({"id":"u","type":"unload_session","children":"detach"}),
            &children,
            "/s.jsonl",
        );
        assert_eq!(
            detached["data"],
            json!({"outcome":"unloaded","sessionPath":"/s.jsonl","detached":["rpc-7"]})
        );
    }

    // Only `unloaded` may remove the park, so a dry run answers `ready` or the refusal and never that outcome.
    #[test]
    fn a_dormant_dry_run_and_contradicting_options_never_answer_unloaded() {
        let dry = json!({"id":"u","type":"unload_session","dryRun":true});
        let ready = dormant_unload_answer(&dry, &[], "/s.jsonl");
        assert_eq!(ready["data"]["outcome"], "ready");
        assert_eq!(ready["data"]["dry_run"], true);
        assert_eq!(ready["data"]["blockers"], json!([]));
        let blocked = dormant_unload_answer(&dry, &["rpc-7".to_owned()], "/s.jsonl");
        assert_eq!(blocked["data"]["outcome"], "refused");
        assert_eq!(blocked["data"]["blockers"][0]["reason"], "children_live");

        let contradicting = dormant_unload_answer(
            &json!({"id":"u","type":"unload_session","graceful":true,"interrupt":true}),
            &[],
            "/s.jsonl",
        );
        assert_eq!(contradicting["data"]["outcome"], "refused");
        assert_eq!(contradicting["data"]["reason"], "unsupported");
    }
}
