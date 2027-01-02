//! Port of extension-state.ts: the terminal extension's per-generation state, the bundle event
//! sinks it binds, and the tool context over it.
use crate::monitor_registry::{
    MonitorEndedEvent, MonitorEndedReason, MonitorEvent, MonitorSnapshotEntry,
};
use crate::session_bundle::{BackgroundSession, TerminalEventSinks, TerminalSessionBundle};
use crate::tools::context::{TerminalConfiguration, TerminalExitView, TerminalToolContext};
use maho_ext_api::types::{ExtensionApi, ExtensionContext};
use maho_tools::definition::ToolContent;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// The live background sessions, in start order (upstream `bundle.backgrounds`).
pub type Backgrounds = Arc<Mutex<indexmap::IndexMap<String, BackgroundSession>>>;
/// The session's manifest recorder (upstream `state.manifestWriter`), bound while a lifecycle owns it.
pub type Lifecycle = Arc<tokio::sync::Mutex<Option<crate::terminal_state::TerminalStateLifecycle>>>;

/// Upstream `state.recordedBackgroundIds`: the background ids already recorded into the current
/// manifest writer; cleared whenever the writer is swapped or detached.
pub type RecordedBackgroundIds = Arc<Mutex<BTreeSet<String>>>;

/// One lazy persistence binding (upstream `state.ensurePersistence`): a session with no manifest on
/// disk takes no lease and binds no recorder at start; the first durable need (a monitor create, a
/// background session) runs `bind` (acquire or wait, then the restore in flight) exactly once.
#[derive(Clone)]
pub struct LazyPersistence {
    once: Arc<tokio::sync::OnceCell<()>>,
    bind: Arc<dyn Fn() -> PersistenceFuture + Send + Sync>,
}
pub type PersistenceFuture = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;
/// The current generation's lazy binding; `None` once persistence is bound eagerly or detached.
pub type EnsurePersistence = Arc<Mutex<Option<LazyPersistence>>>;

impl LazyPersistence {
    pub fn new(bind: impl Fn() -> PersistenceFuture + Send + Sync + 'static) -> Self {
        Self {
            once: Arc::default(),
            bind: Arc::new(bind),
        }
    }
}

/// Upstream `ctx.ensurePersistence()`: bind persistence once and await it (the binding is shared,
/// so concurrent callers await the same acquire). A no-op without a lazy binding. No std lock is
/// held across the await.
pub async fn ensure_persistence(slot: &EnsurePersistence) {
    let lazy = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(lazy) = lazy {
        lazy.once.get_or_init(|| (lazy.bind)()).await;
    }
}

/// Install `next` as the manifest recorder (or detach it with `None`) and hand back the previous
/// one. Upstream clears `recordedBackgroundIds` at every writer swap (the reload rebind, `own`,
/// `detachPersistence`), so the next background state re-records every live session into the new
/// writer.
pub fn replace_lifecycle(
    slot: &mut Option<crate::terminal_state::TerminalStateLifecycle>,
    recorded: &RecordedBackgroundIds,
    next: Option<crate::terminal_state::TerminalStateLifecycle>,
) -> Option<crate::terminal_state::TerminalStateLifecycle> {
    recorded
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
    std::mem::replace(slot, next)
}

/// Upstream `TerminalExtensionState`, the part the sinks and the tool context read at call time:
/// every field is shared, so a notifier or context swap needs no re-bind.
#[derive(Clone)]
pub struct TerminalExtensionState {
    pub sender: Arc<ExtensionApi>,
    /// `state.ctx`, set by the first session-start handler.
    pub ctx: Arc<Mutex<Option<ExtensionContext>>>,
    /// `state.settings` and `state.shellPath`.
    pub configuration: TerminalConfiguration,
    /// `state.ctx?.cwd`, set by the first session-start handler.
    pub session_cwd: Arc<Mutex<Option<PathBuf>>>,
    pub backgrounds: Backgrounds,
    pub lifecycle: Lifecycle,
    pub monitor_notifier: Arc<Mutex<Option<crate::monitor_notify::MonitorNotifier>>>,
    pub notifier: Arc<Mutex<crate::notify::TerminalNotifier>>,
    /// The completion delivery the notifier reads (`getMode` resolved for the session's mode).
    pub delivery: Arc<Mutex<Option<crate::notify::NotificationDelivery>>>,
    pub recorded_background_ids: RecordedBackgroundIds,
    /// Upstream `state.ensurePersistence`.
    pub ensure_persistence: EnsurePersistence,
    /// The live monitor registry, bound once it exists. A republish after a contended lifecycle lock reads the
    /// current watches from it, never the snapshot it was told about before the wait.
    pub monitors: MonitorSlot,
    /// Bumped by every monitor state event before it is published, so a wake-state publication prepared earlier can
    /// tell that a newer event exists and must not overwrite it.
    pub wake_generation: WakeGeneration,
    /// The last durability any live wake-source publication judged (`writer_is_durable`), mirrored so
    /// the senpi#7212 replay reads it without taking the lifecycle lock: a contended `try_lock()` there
    /// used to report `durable=false` and replay a `wake_source_state` that disagreed with live.
    pub last_durable: Arc<std::sync::atomic::AtomicBool>,
}

/// See [`TerminalExtensionState::wake_generation`].
pub type WakeGeneration = Arc<std::sync::atomic::AtomicU64>;

/// How often a publication re-reads the watches when newer events keep arriving; the last read stands.
const WAKE_PUBLISH_ROUNDS: usize = 8;

/// Publishes the monitor wake source from `read`, the watches as they are when it is called, with the writer's
/// durability as it is then too: both are read inside each round, after the generation, so a bind or a failed
/// manifest write that bumped it is seen on the retry and the stale durability never goes out with a fresh snapshot.
/// A round that a newer state event overtook is dropped unpublished (that event publishes its own state), and one
/// that is overtaken after it went out is read and published again, so the last state out is the latest one. No
/// monitor lock is held while the event is emitted.
async fn publish_latest_wake_state(
    sender: &ExtensionApi,
    generation: &WakeGeneration,
    lifecycle: &Lifecycle,
    last_durable: &Arc<std::sync::atomic::AtomicBool>,
    delivery: Arc<Mutex<Option<crate::notify::NotificationDelivery>>>,
    mut read: impl FnMut() -> Vec<MonitorSnapshotEntry>,
) {
    use std::sync::atomic::Ordering::SeqCst;
    for _ in 0..WAKE_PUBLISH_ROUNDS {
        let seen = generation.load(SeqCst);
        let durable = {
            let slot = lifecycle.lock().await;
            let durable = writer_is_durable(&slot);
            last_durable.store(durable, SeqCst);
            durable
        };
        let snapshot = read();
        if generation.load(SeqCst) != seen {
            continue;
        }
        // A manifest write or a bind can fail after the runtime that bound this sender went away:
        // a stale bus drops the publication instead of panicking this spawned task.
        let _ = sender.events.try_emit(
            crate::shared::WAKE_SOURCE_STATE_EVENT,
            &monitor_wake_state(&snapshot, durable, &delivery),
        );
        if generation.load(SeqCst) == seen {
            return;
        }
    }
}

/// The shared monitor registry as the sinks see it: empty until the extension builds the registry.
pub type MonitorSlot = Arc<Mutex<Option<Arc<Mutex<crate::monitor_registry::MonitorRegistry>>>>>;

pub fn manifest_now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64() * 1000.0)
}

/// Upstream `sessionKeyOf`: the session id, or `None` for a context that carries none.
pub fn session_key_of(ctx: Option<&ExtensionContext>) -> Option<String> {
    let id = ctx?.session_manager.session_id();
    (!id.is_empty()).then(|| id.to_owned())
}

/// Upstream `createBundle`: a fresh bundle sized and configured by the session settings.
pub fn create_bundle(
    settings: &crate::settings::ResolvedTerminalSettings,
) -> TerminalSessionBundle {
    let bundle = TerminalSessionBundle::new(settings.max_sessions as usize);
    bundle
        .manager
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .configure(settings);
    bundle
}

/// Whether this session's terminal notices wake it: a delivery mode is resolved (`notify` is on and a
/// model is bound).
fn notices_wake(delivery: &Mutex<Option<crate::notify::NotificationDelivery>>) -> bool {
    delivery
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_some()
}

/// Stores the session's completion delivery (`getMode`, resolved on a start or a model select).
/// Whether notices wake the session sets the `awaitedCount` of both wake sources, so a change that
/// flips it republishes both; one delivery swapped for another publishes nothing.
pub fn set_delivery(
    state: &TerminalExtensionState,
    next: Option<crate::notify::NotificationDelivery>,
) {
    let previous = std::mem::replace(
        &mut *state
            .delivery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        next,
    );
    if previous.is_some() == next.is_some() {
        return;
    }
    publish_backgrounds(&state.backgrounds, &state.sender, &state.delivery);
    let registry = state
        .monitors
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(registry) = registry {
        publish_monitor_wake_state(
            &state.sender,
            &registry,
            &state.lifecycle,
            &state.wake_generation,
            &state.last_durable,
            &state.delivery,
        );
    }
}

pub fn publish_backgrounds(
    backgrounds: &Backgrounds,
    sender: &ExtensionApi,
    delivery: &Mutex<Option<crate::notify::NotificationDelivery>>,
) {
    let snapshot = backgrounds
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .values()
        .cloned()
        .collect::<Vec<_>>();
    emit_background_state(&snapshot, sender, delivery);
}

/// The one payload builder for the `terminal-background-sessions` wake source, shared by the live
/// emitter (`emit_background_state`) and the senpi#7212 replay (`replay_terminal_state`), so replay and
/// live can never drift into two schemas.
///
/// DIVERGENCE(terminal/extension-state.ts): the payload also carries `awaitedCount`, the sessions a
/// one-shot run must stay up for: auto-detached foreground commands whose completion notice wakes it.
/// mhc's print runner waits on exactly that count (maho-rpc print_mode.rs), so an explicit
/// `run_in_background` session, or any session while notices do not wake, never holds it.
fn background_wake_state(
    items: &[BackgroundSession],
    delivery: &Mutex<Option<crate::notify::NotificationDelivery>>,
) -> Value {
    let awaited = if notices_wake(delivery) {
        items.iter().filter(|entry| entry.auto_detached).count()
    } else {
        0
    };
    let items = items
        .iter()
        .map(|entry| json!({"id":entry.id,"description":entry.description,"startedAtMs":entry.started_at_ms}))
        .collect::<Vec<_>>();
    json!({"source":"terminal-background-sessions","activeCount":items.len(),"awaitedCount":awaited,"items":items})
}

fn emit_background_state(
    snapshot: &[BackgroundSession],
    sender: &ExtensionApi,
    delivery: &Mutex<Option<crate::notify::NotificationDelivery>>,
) {
    let payload = background_wake_state(snapshot, delivery);
    // A background exit or reap can outlive the runtime that bound this sender; a stale bus drops the state.
    let _ = sender
        .events
        .try_emit(crate::shared::WAKE_SOURCE_STATE_EVENT, &payload);
}

/// `state.notifier?.notifyCompletion(id, runtime)`: the once-only completion notice of a background session, read
/// through `TerminalExitView` (a live session's, or the summary a tool child sent).
pub fn send_completion_notice(
    id: &str,
    view: &TerminalExitView,
    sender: &Arc<ExtensionApi>,
    delivery: &Arc<Mutex<Option<crate::notify::NotificationDelivery>>>,
    notifier: &Arc<Mutex<crate::notify::TerminalNotifier>>,
) {
    notifier
        .lock()
        .expect("terminal notifier")
        .notify_completion(
            id,
            *delivery.lock().expect("terminal delivery"),
            view,
            |content, delivery| {
                use maho_ext_api::types::{CustomMessage, DeliverAs, SendMessageOptions};
                sender
                    .send_message_with_receipt(
                        CustomMessage {
                            custom_type: crate::notify::TERMINAL_NOTIFICATION_CUSTOM_TYPE
                                .to_owned(),
                            content: vec![ToolContent::text(content)],
                            display: false,
                            details: None,
                        },
                        SendMessageOptions {
                            trigger_turn: delivery != crate::notify::NotificationDelivery::NextTurn,
                            deliver_as: Some(match delivery {
                                crate::notify::NotificationDelivery::Steer => DeliverAs::Steer,
                                crate::notify::NotificationDelivery::FollowUp => {
                                    DeliverAs::FollowUp
                                }
                                crate::notify::NotificationDelivery::NextTurn => {
                                    DeliverAs::NextTurn
                                }
                            }),
                        },
                    )
                    .map_err(|error| {
                        maho_ext_api::diagnostic(&format!("terminal notification failed: {error}"));
                        error.to_string()
                    })
            },
        );
}

/// senpi#9454: an aborted foreground command whose programs may still be running tells the next
/// turn, because the turn that was stopped has already answered.
pub fn notice_aborted_programs(
    details: Option<&serde_json::Map<String, Value>>,
    delivery_active: bool,
    sender: &Arc<ExtensionApi>,
) {
    if !delivery_active {
        return;
    }
    let Some(details) = details else {
        return;
    };
    let Some(id) = details.get("bash_id").and_then(Value::as_str) else {
        return;
    };
    let Some(warning) = details
        .get("aborted_programs_may_remain")
        .and_then(Value::as_str)
    else {
        return;
    };
    send_next_turn_notice(
        format!(
            "<system-reminder>The bash command in terminal session {id} was aborted. {warning}</system-reminder>"
        ),
        sender,
    );
}

/// senpi#9454: an aborted foreground command whose programs may still be running tells the next turn.
pub fn send_next_turn_notice(content: String, sender: &Arc<ExtensionApi>) {
    use maho_ext_api::types::{CustomMessage, DeliverAs, SendMessageOptions};
    let sent = sender.send_message_with_receipt(
        CustomMessage {
            custom_type: crate::notify::TERMINAL_NOTIFICATION_CUSTOM_TYPE.to_owned(),
            content: vec![ToolContent::text(content)],
            display: false,
            details: None,
        },
        SendMessageOptions {
            trigger_turn: false,
            deliver_as: Some(DeliverAs::NextTurn),
        },
    );
    if let Err(error) = sent {
        maho_ext_api::diagnostic(&format!("terminal notification failed: {error}"));
    }
}

pub fn monitor_state_payload(snapshot: &[MonitorSnapshotEntry]) -> Value {
    let monitors=snapshot.iter().map(|entry| {
        let mut value=json!({"id":entry.id,"description":entry.description,"paused":entry.paused,"startedAtMs":entry.started_at_ms,"command":entry.command,"filter":entry.filter,"deadlineMs":entry.deadline_ms,"lastFiredAtMs":entry.last_fired_at_ms});
        for (key,field) in [("command",entry.command.as_ref().map(|value|json!(value))),("filter",entry.filter.as_ref().map(|value|json!(value))),("persistent",entry.persistent.map(|value|json!(value))),("deadlineMs",entry.deadline_ms.map(|value|json!(value))),("fireCount",entry.fire_count.map(|value|json!(value))),("lastFiredAtMs",entry.last_fired_at_ms.map(|value|json!(value)))] {if let Some(field)=field {value[key]=field;}}
        value
    }).collect::<Vec<_>>();
    json!({"activeCount":snapshot.len(),"monitors":monitors})
}

/// The live backgrounds in start order (upstream `bundle.backgroundSnapshot()` without a bound bundle).
pub fn background_snapshot_values(backgrounds: &Backgrounds) -> Vec<BackgroundSession> {
    let mut items: Vec<BackgroundSession> = backgrounds
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .values()
        .cloned()
        .collect();
    items.sort_by(|left, right| left.started_at_ms.total_cmp(&right.started_at_ms));
    items
}

/// senpi#7212 `replayTerminalState`: the current terminal monitor and wake-source state, for a subscriber that
/// arrived after they were published.
pub fn replay_terminal_state(
    monitors: &[MonitorSnapshotEntry],
    backgrounds: &[BackgroundSession],
    durable: bool,
    delivery: &Mutex<Option<crate::notify::NotificationDelivery>>,
) -> Vec<(String, Value)> {
    vec![
        (
            crate::shared::TERMINAL_MONITOR_STATE_EVENT.to_owned(),
            monitor_state_payload(monitors),
        ),
        (
            crate::shared::WAKE_SOURCE_STATE_EVENT.to_owned(),
            monitor_wake_state(monitors, durable, delivery),
        ),
        (
            crate::shared::WAKE_SOURCE_STATE_EVENT.to_owned(),
            background_wake_state(backgrounds, delivery),
        ),
    ]
}

/// `onMonitorState` minus the manifest sync: the state event on the bus and over RPC, and on a
/// transition the wake-source state, naming each watch by its stable `mon_` id because runtime ids
/// churn on restore and item ids feed the custody signature.
/// The `terminal-monitors` wake source: the live watches, and how many of them a reopen of the session re-arms.
/// `durable`: this generation's manifest writer is bound (it holds the lease) and none of its writes failed, so
/// the teardown records the persistent watches suspended and the reopen brings them back (senpi#3872).
///
/// DIVERGENCE(terminal/extension-state.ts): `awaitedCount` (see [`background_wake_state`]) counts every watch
/// while its events wake the session, so a one-shot run waits for its monitors exactly like its backgrounds.
pub fn monitor_wake_state(
    snapshot: &[MonitorSnapshotEntry],
    durable: bool,
    delivery: &Mutex<Option<crate::notify::NotificationDelivery>>,
) -> Value {
    let restorable = if durable {
        snapshot
            .iter()
            .filter(|entry| entry.persistent == Some(true))
            .count()
    } else {
        0
    };
    let awaited = if notices_wake(delivery) {
        snapshot.len()
    } else {
        0
    };
    let stalled = snapshot
        .iter()
        .filter(|entry| entry.paused)
        .map(|entry| {
            json!({"id":entry.monitor_id.as_ref().unwrap_or(&entry.id),"description":entry.description,"reason":"the monitor is paused and drops its output"})
        })
        .collect::<Vec<_>>();
    let mut state = json!({"source":"terminal-monitors","activeCount":snapshot.len(),"awaitedCount":awaited,"restorableCount":restorable,"monitors":snapshot.iter().map(|entry|json!({"id":entry.monitor_id.as_ref().unwrap_or(&entry.id),"description":entry.description,"startedAtMs":entry.started_at_ms})).collect::<Vec<_>>()});
    if !stalled.is_empty() {
        state["stalled"] = Value::Array(stalled);
    }
    state
}

/// Persistent watches survive an unload only while a manifest writer is bound, holds the lease, and its writes
/// succeed. Without an owning writer they sit in memory only (a foreign lease holder, a failed acquire, the lazy
/// window before the first bind).
pub fn writer_is_durable(slot: &Option<crate::terminal_state::TerminalStateLifecycle>) -> bool {
    slot.as_ref()
        .is_some_and(|lifecycle| lifecycle.is_owner() && lifecycle.writer.persist_failure.is_none())
}

/// Re-publish the monitor wake source when only the durability of the live watches changed: a writer bound (first
/// registration, lease takeover, reload rebind) or a manifest write failed. Runs on the async runtime, after the
/// caller released the lifecycle lock; without one nothing is published.
pub fn publish_monitor_wake_state(
    sender: &Arc<ExtensionApi>,
    monitors: &Arc<Mutex<crate::monitor_registry::MonitorRegistry>>,
    lifecycle: &Lifecycle,
    generation: &WakeGeneration,
    last_durable: &Arc<std::sync::atomic::AtomicBool>,
    delivery: &Arc<Mutex<Option<crate::notify::NotificationDelivery>>>,
) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let (sender, monitors, lifecycle, generation, last_durable, delivery) = (
        sender.clone(),
        monitors.clone(),
        lifecycle.clone(),
        generation.clone(),
        last_durable.clone(),
        delivery.clone(),
    );
    handle.spawn(async move {
        publish_latest_wake_state(
            &sender,
            &generation,
            &lifecycle,
            &last_durable,
            delivery.clone(),
            || {
                monitors
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .snapshot()
            },
        )
        .await;
    });
}

/// `publish_monitor_wake_state` for a caller whose lifecycle lock was contended: re-published once the lock frees
/// up, because the state read while it was contended could not tell whether the writer is durable. The watches are
/// read again after the wait: a monitor may have been added or ended meanwhile, and the snapshot the caller held
/// would then overwrite the newer counts. `held` is only the fallback while no registry is bound.
fn republish_wake_state_of(
    sender: &Arc<ExtensionApi>,
    held: &[MonitorSnapshotEntry],
    lifecycle: &Lifecycle,
    monitors: &MonitorSlot,
    generation: &WakeGeneration,
    last_durable: &Arc<std::sync::atomic::AtomicBool>,
    delivery: &Arc<Mutex<Option<crate::notify::NotificationDelivery>>>,
) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let (sender, held, lifecycle, monitors, generation, last_durable, delivery) = (
        sender.clone(),
        held.to_vec(),
        lifecycle.clone(),
        monitors.clone(),
        generation.clone(),
        last_durable.clone(),
        delivery.clone(),
    );
    handle.spawn(async move {
        publish_latest_wake_state(
            &sender,
            &generation,
            &lifecycle,
            &last_durable,
            delivery.clone(),
            || {
                let registry = monitors
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                match registry {
                    Some(registry) => registry
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .snapshot(),
                    None => held.clone(),
                }
            },
        )
        .await;
    });
}

pub fn emit_monitor_state(
    sender: &ExtensionApi,
    snapshot: &[MonitorSnapshotEntry],
    transition: bool,
    durable: bool,
    delivery: &Mutex<Option<crate::notify::NotificationDelivery>>,
) {
    let payload = monitor_state_payload(snapshot);
    // A watch can end after the runtime that bound this sender went away: the state event, like
    // the wake source below it, must not panic on a stale bus.
    let _ = sender
        .events
        .try_emit(crate::shared::TERMINAL_MONITOR_STATE_EVENT, &payload);
    if let Err(error) = sender.rpc_emit(crate::shared::TERMINAL_MONITOR_STATE_EVENT, &payload) {
        maho_ext_api::diagnostic(&format!("monitor state RPC delivery failed: {error}"));
    }
    if !transition {
        return;
    }
    // A watch can end or a manifest write fail after the runtime that bound this sender went away.
    let _ = sender.events.try_emit(
        crate::shared::WAKE_SOURCE_STATE_EVENT,
        &monitor_wake_state(snapshot, durable, delivery),
    );
}

/// Whether a fire-window change is fire bookkeeping: a fire only grows the window count, or rolls
/// the window over (a new `start_ms`) while the fire count grows. A count that drops within the
/// same window (resume's reset, possibly coalesced with a pause), a window moved without a fire,
/// or a window that appeared or vanished is a transition the manifest must persist.
fn is_fire_window_bookkeeping(
    previous: &MonitorSnapshotEntry,
    next: &MonitorSnapshotEntry,
) -> bool {
    let fired = next.fire_count.unwrap_or(0) > previous.fire_count.unwrap_or(0);
    match (&previous.fire_window, &next.fire_window) {
        (None, None) => true,
        (Some(before), Some(after)) if before.start_ms == after.start_ms => {
            after.count >= before.count
        }
        (Some(_), Some(_)) => fired,
        _ => false,
    }
}

/// Whether `next` differs from `previous` only by fire bookkeeping (fire count, last fire, fire
/// window growth or rollover): the registry's `onFire`, as opposed to its `onChange` transition. A
/// coalesced change still reads as a transition.
fn is_fire_only(previous: &[MonitorSnapshotEntry], next: &[MonitorSnapshotEntry]) -> bool {
    let unfired = |entry: &MonitorSnapshotEntry| MonitorSnapshotEntry {
        fire_count: None,
        last_fired_at_ms: None,
        fire_window: None,
        ..entry.clone()
    };
    previous.len() == next.len()
        && previous.iter().zip(next).all(|(previous, next)| {
            unfired(previous) == unfired(next) && is_fire_window_bookkeeping(previous, next)
        })
}

/// The completion signal of the first pass of the newest [`bind_monitor_events`] task. The task
/// starts on whatever scheduler turn comes next, so a caller that needs that pass to land before
/// the next `SessionStart` handler runs awaits [`Self::settled`] instead of guessing how many turns
/// it takes. Nothing in production waits on it.
#[derive(Clone, Default)]
pub struct FirstMonitorSync(Arc<Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>);

impl FirstMonitorSync {
    /// The `first_pass` sender for a task about to start. A pass nobody awaited is forgotten: its
    /// task is the one the new start aborts.
    pub(crate) fn arm(&self) -> tokio::sync::oneshot::Sender<()> {
        let (first_pass, landed) = tokio::sync::oneshot::channel();
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(landed);
        first_pass
    }

    /// Waits for the first pass armed since the last call, and returns at once when none is
    /// pending. A task that ended before its first pass (a newer start or the shutdown aborted it)
    /// has nothing in flight either, so that settles too.
    pub async fn settled(&self) {
        let landed = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(landed) = landed {
            let _ = landed.await;
        }
    }
}

/// Drives `onMonitorState` from the registry's state channel. The first snapshot (upstream
/// `bundle.bind`) and every transition (`onChange`) are emitted with `transition = true`, then the
/// manifest mirrors mute state and burned fire windows and prunes monitors that ended, in order.
/// A fire (`onFire`) emits the state event only: no wake-source state, no manifest observe.
/// `first_pass` is signalled once the first snapshot is emitted and the sync after it has run, or
/// been skipped because no lifecycle is installed yet; it is dropped unsent if the task ends first.
pub fn bind_monitor_events(
    mut state: tokio::sync::watch::Receiver<Vec<MonitorSnapshotEntry>>,
    sender: Arc<ExtensionApi>,
    lifecycle: Lifecycle,
    delivery: Arc<Mutex<Option<crate::notify::NotificationDelivery>>>,
    mut first_pass: Option<tokio::sync::oneshot::Sender<()>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut previous: Option<Vec<MonitorSnapshotEntry>> = None;
        loop {
            let snapshot = state.borrow_and_update().clone();
            let transition = previous
                .as_deref()
                .is_none_or(|previous| !is_fire_only(previous, &snapshot));
            if transition
                && let Some(lifecycle) = lifecycle.lock().await.as_mut()
                && let Err(error) = lifecycle
                    .writer
                    .observe_monitor_state(&snapshot, manifest_now_ms())
                    .await
            {
                maho_ext_api::diagnostic(&format!(
                    "terminal manifest monitor sync failed: {error}"
                ));
            }
            // Durable is judged after the persist attempt, so a failed write is never published as restorable.
            let durable = {
                let slot = lifecycle.lock().await;
                writer_is_durable(&slot)
            };
            emit_monitor_state(&sender, &snapshot, transition, durable, &delivery);
            previous = Some(snapshot);
            if let Some(first_pass) = first_pass.take() {
                let _ = first_pass.send(());
            }
            if state.changed().await.is_err() {
                return;
            }
        }
    })
}

/// Upstream `bundleSinks.onMonitorEnded`: a watch that ended in this process (its command exited,
/// it was killed or expired) never runs again, so its restore baseline goes. Disposal is a shutdown
/// or reload: the watch is suspended, not ended, and a later restore still needs the dir.
pub fn remove_ended_monitor_state_dir(event: &MonitorEndedEvent, ctx: Option<&ExtensionContext>) {
    if event.reason == MonitorEndedReason::Disposed {
        return;
    }
    let (Some(dir), Some(monitor_id)) = (
        crate::monitor_state_dir::terminal_state_dir(ctx),
        event.monitor_id.as_deref(),
    ) else {
        return;
    };
    if let Err(error) = crate::monitor_state_dir::remove_monitor_state_dir_sync(&dir, monitor_id)
        && let Some(ctx) = ctx
    {
        ctx.ui.notify(
            &format!("Could not remove the state dir of {monitor_id}: {error}"),
            maho_ext_api::types::NotificationType::Warning,
        );
    }
}

pub fn monitor_ended_payload(event: &MonitorEndedEvent) -> Value {
    json!({"id":event.id,"description":event.description,"startedAtMs":event.started_at_ms,"endedAtMs":event.ended_at_ms,"reason":event.reason.as_str(),"exitCode":event.exit_code,"fireCount":event.fire_count})
}

/// Upstream `bundleSinks`: the sinks read the live state at call time, so notifier swaps need no
/// re-bind. Manifest writes run on the async runtime when one is current; without one (or without a
/// bound writer) nothing is recorded.
pub fn bundle_sinks(state: &TerminalExtensionState) -> TerminalEventSinks {
    let event_notifier = state.monitor_notifier.clone();
    let ended = state.clone();
    let monitor_state = state.clone();
    let background_state = state.clone();
    let background_exit = state.clone();
    TerminalEventSinks {
        on_monitor_event: Arc::new(move |event: MonitorEvent| {
            if let Some(notifier) = event_notifier.lock().expect("monitor notifier").as_ref()
                && let Err(error) = notifier.notify_event(event)
            {
                maho_ext_api::diagnostic(&format!("monitor delivery failed: {error}"));
            }
        }),
        on_monitor_ended: Arc::new(move |event: MonitorEndedEvent| {
            let payload = monitor_ended_payload(&event);
            let events = &ended.sender.events;
            // Fires from the watcher after the monitor ends, possibly past a reload of the runtime it was bound to.
            let _ = events.try_emit(crate::shared::TERMINAL_MONITOR_ENDED_EVENT, &payload);
            let _ = events.try_emit(
                "senpi:extension-rpc-event",
                &json!({"name":crate::shared::TERMINAL_MONITOR_ENDED_EVENT,"data":payload}),
            );
            let ctx = ended
                .ctx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            remove_ended_monitor_state_dir(&event, ctx.as_ref());
        }),
        on_monitor_state: Arc::new(move |snapshot: &[MonitorSnapshotEntry], transition: bool| {
            if transition {
                monitor_state
                    .wake_generation
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            let durable = match monitor_state.lifecycle.try_lock() {
                Ok(slot) => {
                    let durable = writer_is_durable(&slot);
                    monitor_state
                        .last_durable
                        .store(durable, std::sync::atomic::Ordering::SeqCst);
                    durable
                }
                Err(_) => {
                    if transition {
                        republish_wake_state_of(
                            &monitor_state.sender,
                            snapshot,
                            &monitor_state.lifecycle,
                            &monitor_state.monitors,
                            &monitor_state.wake_generation,
                            &monitor_state.last_durable,
                            &monitor_state.delivery,
                        );
                    }
                    false
                }
            };
            emit_monitor_state(
                &monitor_state.sender,
                snapshot,
                transition,
                durable,
                &monitor_state.delivery,
            );
            if !transition {
                return;
            }
            let Ok(handle) = tokio::runtime::Handle::try_current() else {
                return;
            };
            let (lifecycle, snapshot) = (monitor_state.lifecycle.clone(), snapshot.to_vec());
            handle.spawn(async move {
                if let Some(lifecycle) = lifecycle.lock().await.as_mut()
                    && let Err(error) = lifecycle
                        .writer
                        .observe_monitor_state(&snapshot, manifest_now_ms())
                        .await
                {
                    maho_ext_api::diagnostic(&format!(
                        "terminal manifest monitor sync failed: {error}"
                    ));
                }
            });
        }),
        on_background_state: Arc::new(move |snapshot: &[BackgroundSession]| {
            emit_background_state(
                snapshot,
                &background_state.sender,
                &background_state.delivery,
            );
            let Ok(handle) = tokio::runtime::Handle::try_current() else {
                return;
            };
            let (lifecycle, recorded, ensure, snapshot) = (
                background_state.lifecycle.clone(),
                background_state.recorded_background_ids.clone(),
                background_state.ensure_persistence.clone(),
                snapshot.to_vec(),
            );
            handle.spawn(async move {
                // Upstream: a live background session with no recorder bound yet binds
                // persistence first, then records.
                if !snapshot.is_empty() {
                    ensure_persistence(&ensure).await;
                }
                record_background_starts(&lifecycle, &recorded, snapshot).await;
            });
        }),
        on_background_exit: Arc::new(move |id: &str, view: &TerminalExitView| {
            let state = &background_exit;
            state
                .recorded_background_ids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(id);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let (lifecycle, id) = (state.lifecycle.clone(), id.to_owned());
                handle.spawn(async move {
                    if let Some(lifecycle) = lifecycle.lock().await.as_mut() {
                        lifecycle
                            .writer
                            .record_background_exit(&id, manifest_now_ms())
                            .await;
                    }
                });
            }
            state
                .notifier
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .run_jobs
                .finish(id);
            send_completion_notice(id, view, &state.sender, &state.delivery, &state.notifier);
        }),
    }
}

/// Upstream `onBackgroundState` `record()`: each live background session is recorded once per
/// manifest writer; nothing is recorded while no writer is bound.
pub async fn record_background_starts(
    lifecycle: &Lifecycle,
    recorded: &RecordedBackgroundIds,
    snapshot: Vec<BackgroundSession>,
) {
    let mut lifecycle = lifecycle.lock().await;
    let Some(lifecycle) = lifecycle.as_mut() else {
        return;
    };
    for entry in snapshot {
        if !recorded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(entry.id.clone())
        {
            continue;
        }
        lifecycle
            .writer
            .record_background_start(
                &entry.id,
                &entry.description,
                entry.started_at_ms,
                manifest_now_ms(),
            )
            .await;
    }
}

/// Upstream `buildToolContext`: the live configuration, the session cwd, the shell environment, and
/// the background hooks, which dispatch through the bundle sinks (`notifyBackgroundStart` /
/// `notifyBackgroundExit`).
pub fn build_tool_context(state: &TerminalExtensionState) -> TerminalToolContext {
    let mut context = TerminalToolContext::new(
        state.configuration.clone(),
        Arc::new(maho_core::utils::shell::get_shell_env),
    );
    context.session_cwd = state.session_cwd.clone();
    let sinks = bundle_sinks(state);
    let (backgrounds, on_state) = (state.backgrounds.clone(), sinks.on_background_state.clone());
    let (run_ctx, run_notifier) = (state.ctx.clone(), state.notifier.clone());
    context.on_background_start = Some(Arc::new(
        move |id: &str, description: &str, started_at_ms: f64, auto_detached: bool| {
            let snapshot = {
                let mut backgrounds = backgrounds
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                backgrounds.insert(
                    id.to_owned(),
                    BackgroundSession {
                        id: id.to_owned(),
                        description: description.to_owned(),
                        started_at_ms,
                        auto_detached,
                    },
                );
                backgrounds.values().cloned().collect::<Vec<_>>()
            };
            on_state(snapshot.as_slice());
            crate::run_jobs::record_run_job(
                &run_ctx,
                &run_notifier,
                id,
                description,
                crate::run_jobs::child_stop(id),
            );
        },
    ));
    let backgrounds = state.backgrounds.clone();
    context.on_background_exit = Some(Arc::new(move |id: &str, view: TerminalExitView| {
        let snapshot = {
            let mut backgrounds = backgrounds
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            backgrounds.shift_remove(id);
            backgrounds.values().cloned().collect::<Vec<_>>()
        };
        (sinks.on_background_exit)(id, &view);
        (sinks.on_background_state)(snapshot.as_slice());
    }));
    context
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_ext_api::types::{
        CustomMessage, DeliverAs, EventBus, ExtensionActions, ExtensionFailure, ExtensionRuntime,
        ExtensionSessionProfile, LoadedExtension, SendMessageOptions, SendUserMessageOptions,
        SourceInfo, ToolInfo, UserMessageContent,
    };

    fn state(dir: &std::path::Path) -> TerminalExtensionState {
        TerminalExtensionState {
            sender: Arc::new(ExtensionApi::new(
                LoadedExtension::new("terminal", dir.to_owned(), SourceInfo::default()),
                ExtensionSessionProfile::default(),
                EventBus::default(),
                ExtensionRuntime::default(),
            )),
            ctx: Arc::default(),
            configuration: Arc::new(Mutex::new((
                crate::settings::TERMINAL_SETTINGS_DEFAULTS,
                crate::settings::ShellPolicy::default(),
            ))),
            session_cwd: Arc::default(),
            backgrounds: Arc::default(),
            lifecycle: Arc::default(),
            monitor_notifier: Arc::default(),
            notifier: Arc::default(),
            delivery: Arc::default(),
            recorded_background_ids: Arc::default(),
            ensure_persistence: Arc::default(),
            monitors: Arc::default(),
            wake_generation: Arc::default(),
            last_durable: Arc::default(),
        }
    }

    /// `ensurePersistence`: concurrent callers share one binding, a later call does not re-run it,
    /// and without a lazy binding it is a no-op.
    #[tokio::test]
    async fn lazy_persistence_binds_once_for_concurrent_callers() {
        let slot: EnsurePersistence = Arc::default();
        ensure_persistence(&slot).await;
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (release, gate) = tokio::sync::watch::channel(false);
        let counted = runs.clone();
        *slot.lock().unwrap() = Some(LazyPersistence::new(move || {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut gate = gate.clone();
            Box::pin(async move {
                let _ = gate.wait_for(|open| *open).await;
            })
        }));
        let (first, second) = (slot.clone(), slot.clone());
        let first = tokio::spawn(async move { ensure_persistence(&first).await });
        let second = tokio::spawn(async move { ensure_persistence(&second).await });
        release.send_replace(true);
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            first.await.unwrap();
            second.await.unwrap();
        })
        .await
        .unwrap();
        ensure_persistence(&slot).await;
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    type Seen = Arc<Mutex<Vec<(String, Value)>>>;
    fn record(
        state: &TerminalExtensionState,
        channels: &[&'static str],
    ) -> (Seen, Vec<maho_ext_api::types::BusSubscription>) {
        let seen: Seen = Arc::default();
        let subscriptions = channels
            .iter()
            .copied()
            .map(|channel: &'static str| {
                let seen = seen.clone();
                state.sender.events.on(
                    channel,
                    Arc::new(move |data: &Value| {
                        seen.lock()
                            .unwrap()
                            .push((channel.to_owned(), data.clone()))
                    }),
                )
            })
            .collect();
        (seen, subscriptions)
    }

    /// 3864-named-wait-readers.test.ts: terminal monitors are named by their stable monitorId, so
    /// runtime id churn does not republish a different wait signature.
    #[test]
    fn wake_source_names_monitors_by_their_stable_monitor_id() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let (seen, _subscriptions) = record(&state, &[crate::shared::WAKE_SOURCE_STATE_EVENT]);
        let sinks = bundle_sinks(&state);
        let monitor = |id: &str| MonitorSnapshotEntry {
            id: id.to_owned(),
            monitor_id: Some("mon_build".to_owned()),
            description: "Build finished".to_owned(),
            started_at_ms: 1_761_264_000_000.0,
            ..Default::default()
        };
        (sinks.on_monitor_state)(&[monitor("runtime-1")], true);
        (sinks.on_monitor_state)(&[monitor("runtime-2")], true);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].1["source"], "terminal-monitors");
        assert_eq!(seen[0].1["monitors"][0]["id"], "mon_build");
        assert_eq!(seen[0].1, seen[1].1);
    }

    /// A state event whose lifecycle lock was contended is re-published once the lock frees up, with the watches as
    /// they are then: a monitor registered during the wait is counted, not overwritten by the snapshot taken before.
    #[tokio::test]
    async fn a_contended_republish_reports_the_watches_that_exist_after_the_wait() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
        let _subscription = state.sender.events.on(
            crate::shared::WAKE_SOURCE_STATE_EVENT,
            Arc::new(move |data: &Value| {
                let _ = tx.send(data.clone());
            }),
        );
        let registry = Arc::new(Mutex::new(crate::monitor_registry::MonitorRegistry::new(
            |_| {},
        )));
        *state.monitors.lock().unwrap() = Some(registry.clone());
        let sinks = bundle_sinks(&state);
        let guard = state.lifecycle.lock().await;
        // The sink is told about no watches while the lifecycle lock is held elsewhere...
        (sinks.on_monitor_state)(&[], true);
        // ...and one is registered before the lock frees up.
        registry
            .lock()
            .unwrap()
            .register_persistent_file(
                "late",
                &dir.path().join("late"),
                crate::terminal_manifest_model::FileEvent::Create,
            )
            .unwrap();
        drop(guard);
        let first = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let second = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            first["activeCount"], 0,
            "the direct event carries the snapshot it was given"
        );
        assert_eq!(
            second["activeCount"], 1,
            "the republish reads the watches after the wait"
        );
        registry.lock().unwrap().dispose();
    }
    /// A lifecycle that owns its lease and has no failed write: `writer_is_durable` says yes for it.
    fn durable_lifecycle(dir: &std::path::Path) -> crate::terminal_state::TerminalStateLifecycle {
        // The acquisition instant is real: the lease's start probe compares it with this process's start.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |elapsed| elapsed.as_secs_f64() * 1000.0);
        let mut lifecycle = crate::terminal_state::TerminalStateLifecycle::new(dir, "durable");
        lifecycle
            .acquire(dir, "durable", f64::from(std::process::id()), now)
            .expect("the lease is free");
        lifecycle
    }
    /// A snapshot read while a newer state event arrives is not published: the newer event publishes its own state,
    /// and the publication reads again, so the one state that goes out is the latest.
    #[tokio::test]
    async fn a_snapshot_overtaken_by_a_newer_state_event_is_read_again_not_published() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let (seen, _subscriptions) = record(&state, &[crate::shared::WAKE_SOURCE_STATE_EVENT]);
        let watch = |id: &str| MonitorSnapshotEntry {
            id: id.to_owned(),
            ..Default::default()
        };
        let mut reads = 0;
        publish_latest_wake_state(
            &state.sender,
            &state.wake_generation,
            &state.lifecycle,
            &state.last_durable,
            state.delivery.clone(),
            || {
                reads += 1;
                if reads == 1 {
                    // A newer state event lands while this read is in flight.
                    state
                        .wake_generation
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    vec![watch("stale")]
                } else {
                    vec![watch("a"), watch("b")]
                }
            },
        )
        .await;
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "the overtaken read is not published");
        assert_eq!(seen[0].1["activeCount"], 2);
        assert_eq!(reads, 2);
    }

    /// The writer's durability is read again in every round, not once before the loop: a watch that is persistent
    /// counts as restorable only while the writer is durable, and a retry after the writer failed must say so.
    #[tokio::test]
    async fn durability_is_read_again_on_a_retry_not_reused() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let (seen, _subscriptions) = record(&state, &[crate::shared::WAKE_SOURCE_STATE_EVENT]);
        let persistent = MonitorSnapshotEntry {
            id: "p".to_owned(),
            persistent: Some(true),
            ..Default::default()
        };
        let mut reads = 0;
        publish_latest_wake_state(
            &state.sender,
            &state.wake_generation,
            &state.lifecycle,
            &state.last_durable,
            state.delivery.clone(),
            || {
                reads += 1;
                if reads == 1 {
                    // The first round is overtaken, and a durable writer lands before the retry.
                    state
                        .wake_generation
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    *state.lifecycle.try_lock().unwrap() = Some(durable_lifecycle(dir.path()));
                }
                vec![persistent.clone()]
            },
        )
        .await;
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            seen[0].1["restorableCount"], 1,
            "the retry sees the durable writer, not the durability the first round read"
        );
    }
    /// senpi#3872: persistent watches are restorable only while a healthy manifest writer is bound.
    #[test]
    fn restorable_count_claims_persistent_watches_only_while_a_healthy_writer_is_bound() {
        let snapshot = [
            MonitorSnapshotEntry {
                id: "persistent".to_owned(),
                persistent: Some(true),
                ..Default::default()
            },
            MonitorSnapshotEntry {
                id: "ephemeral".to_owned(),
                ..Default::default()
            },
        ];
        let durable = monitor_wake_state(&snapshot, true, &Mutex::new(None));
        assert_eq!(durable["activeCount"], 2);
        assert_eq!(durable["restorableCount"], 1);
        assert_eq!(
            monitor_wake_state(&snapshot, false, &Mutex::new(None))["restorableCount"],
            0
        );

        assert!(!writer_is_durable(&None));
        let dir = tempfile::tempdir().unwrap();
        let mut slot = Some(crate::terminal_state::TerminalStateLifecycle::new(
            dir.path(),
            "durable",
        ));
        // The slot exists and writes are clean, but no lease is held yet: not durable, so monitors are
        // never reported exhaustible while the writer is still unbound.
        assert!(!writer_is_durable(&slot));
        slot.as_mut().unwrap().writer.persist_failure = Some(
            maho_core::session_sidecar_store::SidecarError::Invalid("disk full".to_owned()),
        );
        assert!(!writer_is_durable(&slot));
    }

    /// A paused watch drops its lines, so the wake state names it as stalled and keeps it out of
    /// the monitors that can still deliver.
    #[test]
    fn paused_monitors_are_reported_as_stalled_channels() {
        let snapshot = [
            MonitorSnapshotEntry {
                id: "m1".to_owned(),
                monitor_id: Some("mon_1".to_owned()),
                description: "build".to_owned(),
                paused: true,
                ..Default::default()
            },
            MonitorSnapshotEntry {
                id: "m2".to_owned(),
                description: "tests".to_owned(),
                paused: false,
                ..Default::default()
            },
        ];
        let state = monitor_wake_state(&snapshot, false, &Mutex::new(None));
        assert_eq!(state["activeCount"], 2);
        assert_eq!(
            state["stalled"],
            serde_json::json!([{
                "id": "mon_1",
                "description": "build",
                "reason": "the monitor is paused and drops its output"
            }])
        );
        let normal = [MonitorSnapshotEntry {
            id: "m2".to_owned(),
            ..Default::default()
        }];
        assert!(
            monitor_wake_state(&normal, false, &Mutex::new(None))
                .get("stalled")
                .is_none()
        );
    }

    /// `onMonitorState(snapshot, false)` publishes the state event (bus and RPC) but no wake-source
    /// transition.
    #[test]
    fn a_non_transition_state_skips_the_wake_source_event() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let (seen, _subscriptions) = record(
            &state,
            &[
                crate::shared::TERMINAL_MONITOR_STATE_EVENT,
                crate::shared::WAKE_SOURCE_STATE_EVENT,
                "senpi:extension-rpc-event",
            ],
        );
        (bundle_sinks(&state).on_monitor_state)(&[], false);
        let channels = seen
            .lock()
            .unwrap()
            .iter()
            .map(|(channel, _)| channel.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            channels,
            [
                crate::shared::TERMINAL_MONITOR_STATE_EVENT,
                "senpi:extension-rpc-event"
            ]
        );
    }

    /// A publication that outlives its runtime must not panic: after the runtime is invalidated
    /// every emitter drops the event instead of unwrapping the bus.
    #[test]
    fn wake_state_publications_survive_a_retired_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        state
            .sender
            .runtime
            .invalidate("This extension ctx is stale after session replacement or reload.");
        let monitor = MonitorSnapshotEntry {
            id: "bash_1".to_owned(),
            ..Default::default()
        };
        emit_monitor_state(
            &state.sender,
            std::slice::from_ref(&monitor),
            true,
            true,
            &state.delivery,
        );
        emit_background_state(&[], &state.sender, &state.delivery);
        (bundle_sinks(&state).on_monitor_ended)(MonitorEndedEvent {
            id: "bash_1".into(),
            monitor_id: Some("mon_ENDED".into()),
            description: "watch".into(),
            started_at_ms: 1.0,
            ended_at_ms: 2.0,
            reason: MonitorEndedReason::Exit,
            exit_code: Some(0),
            fire_count: 1,
        });
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(publish_latest_wake_state(
            &state.sender,
            &state.wake_generation,
            &state.lifecycle,
            &state.last_durable,
            state.delivery.clone(),
            || vec![monitor.clone()],
        ));
    }

    /// `onMonitorEnded` reaches the bus and the RPC envelope; with no session context no state dir
    /// is touched.
    #[test]
    fn a_monitor_ending_is_emitted_on_the_bus_and_over_rpc() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let (seen, _subscriptions) = record(
            &state,
            &[
                crate::shared::TERMINAL_MONITOR_ENDED_EVENT,
                "senpi:extension-rpc-event",
            ],
        );
        (bundle_sinks(&state).on_monitor_ended)(MonitorEndedEvent {
            id: "bash_1".into(),
            monitor_id: Some("mon_ENDED".into()),
            description: "watch".into(),
            started_at_ms: 1.0,
            ended_at_ms: 2.0,
            reason: MonitorEndedReason::Exit,
            exit_code: Some(0),
            fire_count: 3,
        });
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].1["reason"], "exit");
        assert_eq!(seen[0].1["fireCount"], 3);
        assert_eq!(
            seen[1].1,
            json!({"name":crate::shared::TERMINAL_MONITOR_ENDED_EVENT,"data":seen[0].1})
        );
    }

    /// `buildToolContext.onBackgroundStart/onBackgroundExit` dispatch through the bundle sinks: the
    /// background set is published in start order and an exit drops the session from it.
    #[test]
    fn tool_context_background_hooks_publish_through_the_sinks() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let (seen, _subscriptions) = record(&state, &[crate::shared::WAKE_SOURCE_STATE_EVENT]);
        let context = build_tool_context(&state);
        let start = context.on_background_start.clone().unwrap();
        start("bash_1", "build", 1.0, false);
        start("bash_2", "serve", 2.0, false);
        (context.on_background_exit.clone().unwrap())(
            "bash_1",
            TerminalExitView::new(None, String::new()),
        );
        let ids = seen
            .lock()
            .unwrap()
            .iter()
            .map(|(_, data)| {
                assert_eq!(data["source"], "terminal-background-sessions");
                data["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|item| item["id"].as_str().unwrap().to_owned())
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            [vec!["bash_1"], vec!["bash_1", "bash_2"], vec!["bash_2"]]
        );
        assert_eq!(
            state.backgrounds.lock().unwrap().keys().collect::<Vec<_>>(),
            ["bash_2"]
        );
    }

    /// A one-shot run waits only for what wakes it: auto-detached commands and monitors, and only while
    /// notices wake the session. An explicit `run_in_background` session never counts.
    #[test]
    fn awaited_count_holds_only_auto_detached_sessions_and_monitors_whose_notices_wake() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let (seen, _subscriptions) = record(&state, &[crate::shared::WAKE_SOURCE_STATE_EVENT]);
        let context = build_tool_context(&state);
        let start = context.on_background_start.clone().unwrap();
        // Notify off (no delivery): nothing is awaited, not even an auto-detached command.
        start("bash_1", "server", 1.0, false);
        start("bash_2", "wait", 2.0, true);
        *state.delivery.lock().unwrap() = Some(crate::notify::NotificationDelivery::Steer);
        start("bash_3", "server", 3.0, false);
        let sinks = bundle_sinks(&state);
        let monitor = MonitorSnapshotEntry {
            id: "bash_4".to_owned(),
            monitor_id: Some("mon_build".to_owned()),
            ..Default::default()
        };
        (sinks.on_monitor_state)(std::slice::from_ref(&monitor), true);
        *state.delivery.lock().unwrap() = None;
        (sinks.on_monitor_state)(std::slice::from_ref(&monitor), true);
        let awaited = seen
            .lock()
            .unwrap()
            .iter()
            .map(|(_, data)| {
                (
                    data["source"].as_str().unwrap().to_owned(),
                    data["activeCount"].as_u64().unwrap(),
                    data["awaitedCount"].as_u64().unwrap(),
                )
            })
            .collect::<Vec<_>>();
        let background = "terminal-background-sessions".to_owned();
        let monitors = "terminal-monitors".to_owned();
        assert_eq!(
            awaited,
            [
                (background.clone(), 1, 0),
                (background.clone(), 2, 0),
                (background, 3, 1),
                (monitors.clone(), 1, 1),
                (monitors, 1, 0),
            ]
        );
    }

    /// Only a delivery change flipping whether notices wake republishes both `awaitedCount`s.
    #[tokio::test]
    async fn a_delivery_flip_republishes_both_awaited_counts() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        *state.monitors.lock().unwrap() = Some(Arc::new(Mutex::new(
            crate::monitor_registry::MonitorRegistry::new(|_| {}),
        )));
        state.backgrounds.lock().unwrap().insert(
            "bash_1".to_owned(),
            BackgroundSession {
                id: "bash_1".to_owned(),
                description: "wait".to_owned(),
                started_at_ms: 1.0,
                auto_detached: true,
            },
        );
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let _subscription = state.sender.events.on(
            crate::shared::WAKE_SOURCE_STATE_EVENT,
            Arc::new(move |data: &Value| {
                sender
                    .send((
                        data["source"].as_str().unwrap().to_owned(),
                        data["awaitedCount"].as_u64().unwrap(),
                    ))
                    .unwrap()
            }),
        );
        let (background, monitors) = ("terminal-background-sessions", "terminal-monitors");
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            set_delivery(&state, Some(crate::notify::NotificationDelivery::Steer));
            assert_eq!(events.recv().await, Some((background.to_owned(), 1)));
            assert_eq!(events.recv().await, Some((monitors.to_owned(), 0)));
            set_delivery(&state, Some(crate::notify::NotificationDelivery::FollowUp));
            set_delivery(&state, None);
            assert_eq!(events.recv().await, Some((background.to_owned(), 0)));
            assert_eq!(events.recv().await, Some((monitors.to_owned(), 0)));
        })
        .await
        .unwrap();
    }

    /// The tool context reads the live configuration and session cwd at call time.
    #[test]
    fn tool_context_reads_live_configuration_and_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let context = build_tool_context(&state);
        assert_eq!(context.policy().shell_path, None);
        state.configuration.lock().unwrap().1.shell_path = Some("/bin/zsh".to_owned());
        state.configuration.lock().unwrap().0.default_cols = 91.0;
        *state.session_cwd.lock().unwrap() = Some(dir.path().to_owned());
        assert_eq!(context.policy().shell_path.as_deref(), Some("/bin/zsh"));
        assert_eq!(context.settings().default_cols, 91.0);
        assert_eq!(context.cwd(), dir.path());
    }

    #[test]
    fn create_bundle_applies_the_session_capacity() {
        let mut settings = crate::settings::TERMINAL_SETTINGS_DEFAULTS;
        settings.max_sessions = 1.0;
        let bundle = create_bundle(&settings);
        let mut manager = bundle.manager.lock().unwrap();
        let reservation = manager.reserve().unwrap();
        assert!(reservation.is_some());
        assert!(manager.reserve().unwrap().is_none());
    }

    /// restore-session.ts `own` / extension.ts reload rebind: a background id recorded into
    /// writer A is recorded again into writer B once the writer is swapped.
    #[tokio::test]
    async fn a_swapped_writer_re_records_live_background_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let writer = |name: &str| {
            crate::terminal_state::TerminalStateLifecycle::new(&dir.path().join(name), "bg-swap")
        };
        let live = vec![BackgroundSession {
            id: "bash_1".to_owned(),
            description: "serve".to_owned(),
            started_at_ms: 1.0,
            auto_detached: false,
        }];
        async fn recorded_ids(
            lifecycle: &crate::terminal_state::TerminalStateLifecycle,
        ) -> Vec<String> {
            lifecycle
                .writer
                .read_restore_state()
                .await
                .unwrap()
                .map(|manifest| {
                    manifest
                        .background_sessions
                        .into_iter()
                        .map(|entry| entry.id)
                        .collect()
                })
                .unwrap_or_default()
        }
        assert!(
            replace_lifecycle(
                &mut *state.lifecycle.lock().await,
                &state.recorded_background_ids,
                Some(writer("a")),
            )
            .is_none()
        );
        record_background_starts(
            &state.lifecycle,
            &state.recorded_background_ids,
            live.clone(),
        )
        .await;
        let a = replace_lifecycle(
            &mut *state.lifecycle.lock().await,
            &state.recorded_background_ids,
            Some(writer("b")),
        )
        .unwrap();
        assert_eq!(recorded_ids(&a).await, ["bash_1"]);
        assert!(state.recorded_background_ids.lock().unwrap().is_empty());
        record_background_starts(&state.lifecycle, &state.recorded_background_ids, live).await;
        let b = replace_lifecycle(
            &mut *state.lifecycle.lock().await,
            &state.recorded_background_ids,
            None,
        )
        .unwrap();
        assert_eq!(recorded_ids(&b).await, ["bash_1"]);
        assert!(state.recorded_background_ids.lock().unwrap().is_empty());
    }

    /// session-bundle.ts: `onChange` is a transition and `onFire` is not, so a fire re-emits only
    /// the state event, never the wake-source state.
    #[tokio::test]
    async fn a_monitor_fire_is_not_a_transition() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let (seen, mut received) = tokio::sync::mpsc::unbounded_channel::<&'static str>();
        let _subscriptions = [
            crate::shared::TERMINAL_MONITOR_STATE_EVENT,
            crate::shared::WAKE_SOURCE_STATE_EVENT,
        ]
        .map(|channel: &'static str| {
            let seen = seen.clone();
            state.sender.events.on(
                channel,
                Arc::new(move |_: &Value| {
                    let _ = seen.send(channel);
                }),
            )
        });
        let watch = MonitorSnapshotEntry {
            id: "bash_1".to_owned(),
            monitor_id: Some("mon_FIRE".to_owned()),
            description: "watch".to_owned(),
            ..Default::default()
        };
        let fired = MonitorSnapshotEntry {
            fire_count: Some(1),
            last_fired_at_ms: Some(5.0),
            ..watch.clone()
        };
        let paused = MonitorSnapshotEntry {
            paused: true,
            ..fired.clone()
        };
        let (publish, subscribe) = tokio::sync::watch::channel(vec![watch]);
        let task = bind_monitor_events(
            subscribe,
            state.sender.clone(),
            state.lifecycle.clone(),
            state.delivery.clone(),
            None,
        );
        async fn next(
            received: &mut tokio::sync::mpsc::UnboundedReceiver<&'static str>,
        ) -> &'static str {
            tokio::time::timeout(std::time::Duration::from_secs(5), received.recv())
                .await
                .unwrap()
                .unwrap()
        }
        let state_event = crate::shared::TERMINAL_MONITOR_STATE_EVENT;
        let wake_event = crate::shared::WAKE_SOURCE_STATE_EVENT;
        assert_eq!(next(&mut received).await, state_event);
        assert_eq!(next(&mut received).await, wake_event);
        publish.send_replace(vec![fired]);
        assert_eq!(next(&mut received).await, state_event);
        publish.send_replace(vec![paused]);
        assert_eq!(next(&mut received).await, state_event);
        assert_eq!(next(&mut received).await, wake_event);
        drop(publish);
        task.await.unwrap();
        assert!(received.try_recv().is_err());
    }

    /// A pause and a resume coalesced into one snapshot leave `paused` unchanged but reset the
    /// fire window: that is a transition (the manifest must persist the reset), while a fire that
    /// rolls the window over is not.
    #[test]
    fn a_coalesced_pause_and_resume_is_a_transition() {
        use crate::monitor_registry::MonitorFireWindow;
        let entry = |fire_count: usize, start_ms: f64, count: usize| MonitorSnapshotEntry {
            id: "bash_1".to_owned(),
            monitor_id: Some("mon_PACED".to_owned()),
            fire_count: Some(fire_count),
            fire_window: Some(MonitorFireWindow { start_ms, count }),
            ..Default::default()
        };
        let burned = [entry(5, 100.0, 5)];
        assert!(is_fire_only(&burned, &[entry(6, 100.0, 6)]));
        assert!(is_fire_only(&burned, &[entry(6, 60_200.0, 1)]));
        assert!(!is_fire_only(&burned, &[entry(5, 100.0, 0)]));
        assert!(!is_fire_only(&burned, &[entry(7, 100.0, 2)]));
        assert!(!is_fire_only(&burned, &[entry(5, 60_200.0, 0)]));
        let unwindowed = MonitorSnapshotEntry {
            fire_window: None,
            ..entry(5, 0.0, 0)
        };
        assert!(!is_fire_only(&burned, &[unwindowed]));
    }

    /// The same coalesced pause+resume through `bind_monitor_events` emits the wake-source state.
    #[tokio::test]
    async fn a_coalesced_pause_and_resume_reaches_the_wake_source() {
        use crate::monitor_registry::MonitorFireWindow;
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let (seen, mut received) = tokio::sync::mpsc::unbounded_channel::<&'static str>();
        let _subscriptions = [
            crate::shared::TERMINAL_MONITOR_STATE_EVENT,
            crate::shared::WAKE_SOURCE_STATE_EVENT,
        ]
        .map(|channel: &'static str| {
            let seen = seen.clone();
            state.sender.events.on(
                channel,
                Arc::new(move |_: &Value| {
                    let _ = seen.send(channel);
                }),
            )
        });
        let burned = MonitorSnapshotEntry {
            id: "bash_1".to_owned(),
            monitor_id: Some("mon_PACED".to_owned()),
            fire_count: Some(5),
            fire_window: Some(MonitorFireWindow {
                start_ms: 100.0,
                count: 5,
            }),
            ..Default::default()
        };
        let reset = MonitorSnapshotEntry {
            fire_window: Some(MonitorFireWindow {
                start_ms: 100.0,
                count: 0,
            }),
            ..burned.clone()
        };
        let (publish, subscribe) = tokio::sync::watch::channel(vec![burned]);
        let task = bind_monitor_events(
            subscribe,
            state.sender.clone(),
            state.lifecycle.clone(),
            state.delivery.clone(),
            None,
        );
        async fn next(
            received: &mut tokio::sync::mpsc::UnboundedReceiver<&'static str>,
        ) -> &'static str {
            tokio::time::timeout(std::time::Duration::from_secs(5), received.recv())
                .await
                .unwrap()
                .unwrap()
        }
        let state_event = crate::shared::TERMINAL_MONITOR_STATE_EVENT;
        let wake_event = crate::shared::WAKE_SOURCE_STATE_EVENT;
        assert_eq!(next(&mut received).await, state_event);
        assert_eq!(next(&mut received).await, wake_event);
        publish.send_replace(vec![reset]);
        assert_eq!(next(&mut received).await, state_event);
        assert_eq!(next(&mut received).await, wake_event);
        drop(publish);
        task.await.unwrap();
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn a_missing_context_has_no_session_key() {
        assert_eq!(session_key_of(None), None);
    }

    type CapturedSends = Arc<Mutex<Vec<(CustomMessage, SendMessageOptions)>>>;
    struct CaptureActions {
        sent: CapturedSends,
    }
    impl ExtensionActions for CaptureActions {
        fn send_message(
            &self,
            message: CustomMessage,
            options: SendMessageOptions,
        ) -> Result<(), ExtensionFailure> {
            self.sent.lock().unwrap().push((message, options));
            Ok(())
        }
        fn send_user_message(
            &self,
            _content: UserMessageContent,
            _options: SendUserMessageOptions,
        ) -> Result<(), ExtensionFailure> {
            Ok(())
        }
        fn append_entry(
            &self,
            _custom_type: &str,
            _data: Option<Value>,
        ) -> Result<(), ExtensionFailure> {
            Ok(())
        }
        fn get_all_tools(&self) -> Result<Vec<ToolInfo>, ExtensionFailure> {
            Ok(Vec::new())
        }
    }

    fn capturing_api(dir: &std::path::Path) -> (Arc<ExtensionApi>, CapturedSends) {
        let sent: CapturedSends = Arc::default();
        let runtime = ExtensionRuntime::default();
        runtime.bind(Arc::new(CaptureActions { sent: sent.clone() }));
        let api = Arc::new(ExtensionApi::new(
            LoadedExtension::new("terminal", dir.to_owned(), SourceInfo::default()),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            runtime,
        ));
        (api, sent)
    }

    /// senpi#9454: an aborted foreground command whose programs may still be running tells the next
    /// turn without waking one, and only when a delivery exists.
    #[test]
    fn an_aborted_foreground_command_tells_the_next_turn() {
        let dir = tempfile::tempdir().unwrap();
        let (api, sent) = capturing_api(dir.path());
        let details = json!({
            "bash_id": "term-7",
            "aborted_programs_may_remain": "programs the command started may still be running",
        });
        notice_aborted_programs(details.as_object(), true, &api);
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        let (message, options) = &sent[0];
        assert_eq!(
            message.custom_type,
            crate::notify::TERMINAL_NOTIFICATION_CUSTOM_TYPE
        );
        assert!(!message.display);
        assert_eq!(options.deliver_as, Some(DeliverAs::NextTurn));
        assert!(!options.trigger_turn);
        let text = match &message.content[0] {
            ToolContent::Text { text, .. } => text.as_str(),
            _ => panic!("expected text content"),
        };
        assert_eq!(
            text,
            "<system-reminder>The bash command in terminal session term-7 was aborted. programs the command started may still be running</system-reminder>"
        );
    }

    #[test]
    fn an_aborted_command_without_a_delivery_or_the_warning_stays_quiet() {
        let dir = tempfile::tempdir().unwrap();
        let (api, sent) = capturing_api(dir.path());
        let details = json!({
            "bash_id": "term-7",
            "aborted_programs_may_remain": "programs the command started may still be running",
        });
        notice_aborted_programs(details.as_object(), false, &api);
        notice_aborted_programs(None, true, &api);
        notice_aborted_programs(json!({"bash_id": "term-7"}).as_object(), true, &api);
        assert!(sent.lock().unwrap().is_empty());
    }
}
