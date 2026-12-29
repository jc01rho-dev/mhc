use crate::{
    manager::TerminalManager,
    monitor_registry::{MonitorEndedEvent, MonitorEvent, MonitorRegistry, MonitorSnapshotEntry},
};
use std::sync::{Arc, Mutex};
type MonitorSink = Arc<dyn Fn(MonitorEvent) + Send + Sync>;
type EndedSink = Arc<dyn Fn(MonitorEndedEvent) + Send + Sync>;
type StateSink = Arc<dyn Fn(&[MonitorSnapshotEntry], bool) + Send + Sync>;
pub type BackgroundStateSink = Arc<dyn Fn(&[BackgroundSession]) + Send + Sync>;
pub type BackgroundExitSink =
    Arc<dyn Fn(&str, &crate::tools::context::TerminalExitView) + Send + Sync>;
#[derive(Clone, Debug, PartialEq)]
pub struct BackgroundSession {
    pub id: String,
    pub description: String,
    pub started_at_ms: f64,
    /// The session is a foreground command that auto-detached (the model was told to end its turn
    /// and wait for the completion notice), not an explicit `run_in_background` launch.
    pub auto_detached: bool,
}
#[derive(Clone)]
pub struct TerminalEventSinks {
    pub on_monitor_event: MonitorSink,
    pub on_monitor_state: StateSink,
    pub on_monitor_ended: EndedSink,
    pub on_background_state: BackgroundStateSink,
    pub on_background_exit: BackgroundExitSink,
}
#[derive(Default)]
struct Routing {
    sink: Option<MonitorSink>,
    parked: std::collections::VecDeque<MonitorEvent>,
    torndown: bool,
    /// The live bundle that adopted this one on a reload (senpi rebinds one bundle; `adopt` moves
    /// the state): a retired clone forwards starts and exits here, not to its stale sinks.
    successor: Option<TerminalSessionBundle>,
    /// Background exits that arrived while no exit sink was bound, under the same lock as
    /// `successor`: an exit is forwarded or parked, never lost.
    parked_exits: indexmap::IndexSet<String>,
    /// The lifecycle sinks, under the same lock as the handoff state so a rebind cannot race a
    /// park or a teardown.
    sinks: SinkState,
}
/// The bundle's lifecycle sinks: monitor state and background state/exit.
#[derive(Default)]
struct SinkState {
    state: Option<StateSink>,
    background_state: Option<BackgroundStateSink>,
    background_exit: Option<BackgroundExitSink>,
}
#[derive(Default)]
struct EndedRouting {
    sink: Option<EndedSink>,
    parked: std::collections::VecDeque<MonitorEndedEvent>,
}
#[derive(Clone)]
pub struct TerminalSessionBundle {
    pub manager: Arc<Mutex<TerminalManager>>,
    pub monitors: Arc<Mutex<MonitorRegistry>>,
    pub backgrounds: Arc<Mutex<indexmap::IndexMap<String, BackgroundSession>>>,
    routing: Arc<Mutex<Routing>>,
    ended_routing: Arc<Mutex<EndedRouting>>,
}
fn parked_bundles() -> &'static Mutex<std::collections::BTreeMap<String, TerminalSessionBundle>> {
    static BUNDLES: std::sync::OnceLock<
        Mutex<std::collections::BTreeMap<String, TerminalSessionBundle>>,
    > = std::sync::OnceLock::new();
    BUNDLES.get_or_init(Mutex::default)
}
pub fn park_bundle(
    session_key: &str,
    mut bundle: TerminalSessionBundle,
) -> Result<(), crate::runtime_session::RuntimeError> {
    bundle.park();
    let previous = parked_bundles()
        .lock()
        .map_err(|_| crate::runtime_session::RuntimeError::Poisoned)?
        .insert(session_key.to_owned(), bundle);
    // Re-parking the same generation (its arcs are shared with the bundle just stored) must not
    // tear down the live terminals; only a genuinely different stale bundle is torn down.
    if let Some(mut previous) = previous {
        let same = parked_bundles()
            .lock()
            .map_err(|_| crate::runtime_session::RuntimeError::Poisoned)?
            .get(session_key)
            .is_some_and(|stored| Arc::ptr_eq(&stored.manager, &previous.manager));
        if !same {
            previous.teardown()?;
        }
    }
    Ok(())
}
pub fn claim_parked_bundle(session_key: &str) -> Option<TerminalSessionBundle> {
    parked_bundles()
        .lock()
        .expect("parked bundles")
        .remove(session_key)
}
pub fn teardown_parked_bundle(
    session_key: &str,
) -> Result<(), crate::runtime_session::RuntimeError> {
    if let Some(mut bundle) = claim_parked_bundle(session_key) {
        bundle.teardown()?;
    }
    Ok(())
}
pub async fn teardown_parked_bundle_async(
    session_key: &str,
) -> Result<(), crate::runtime_session::RuntimeError> {
    if let Some(mut bundle) = claim_parked_bundle(session_key)
        && bundle.begin_teardown()?
    {
        crate::manager::close_shared(&bundle.manager).await?;
    }
    Ok(())
}
impl TerminalSessionBundle {
    pub fn new(max_sessions: usize) -> Self {
        let manager = Arc::new(Mutex::new(TerminalManager::new(max_sessions)));
        let backgrounds = Arc::new(Mutex::new(indexmap::IndexMap::new()));
        let routing = Arc::new(Mutex::new(Routing::default()));
        let dispatch = routing.clone();
        let ended_routing = Arc::new(Mutex::new(EndedRouting::default()));
        let ended_dispatch = ended_routing.clone();
        let monitors = Arc::new(Mutex::new(MonitorRegistry::new_with_ended(
            move |event| {
                let sink = {
                    let mut routing = dispatch.lock().expect("terminal routing");
                    if routing.torndown {
                        return;
                    }
                    if let Some(sink) = &routing.sink {
                        Some(sink.clone())
                    } else {
                        routing.parked.push_back(event.clone());
                        if routing.parked.len() > 100 {
                            routing.parked.pop_front();
                        }
                        None
                    }
                };
                if let Some(sink) = sink {
                    sink(event);
                }
            },
            move |event| {
                let sink = {
                    let mut routing = ended_dispatch.lock().expect("terminal ended routing");
                    if let Some(sink) = &routing.sink {
                        Some(sink.clone())
                    } else {
                        routing.parked.push_back(event.clone());
                        if routing.parked.len() > 32 {
                            routing.parked.pop_front();
                        }
                        None
                    }
                };
                if let Some(sink) = sink {
                    sink(event);
                }
            },
        )));
        Self {
            manager,
            monitors,
            backgrounds,
            routing,
            ended_routing,
        }
    }
    pub fn from_parts(
        manager: Arc<Mutex<TerminalManager>>,
        monitors: Arc<Mutex<MonitorRegistry>>,
        backgrounds: Arc<Mutex<indexmap::IndexMap<String, BackgroundSession>>>,
    ) -> Self {
        Self {
            manager,
            monitors,
            backgrounds,
            routing: Arc::new(Mutex::new(Routing::default())),
            ended_routing: Arc::new(Mutex::new(EndedRouting::default())),
        }
    }
    pub fn adopt(&self, source: &TerminalSessionBundle) {
        // senpi claims the parked bundle as-is (`state.bundle = claimed`). When the parked bundle
        // shares this generation's arcs, taking from it would swap in empty state and drop the
        // live manager, killing every running terminal and monitor process group.
        if Arc::ptr_eq(&self.manager, &source.manager) {
            return;
        }
        // The registry moves outside the routing lock: its dispatch takes that lock.
        *self
            .monitors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = std::mem::replace(
            &mut *source
                .monitors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            MonitorRegistry::new(|_| {}),
        );
        // One critical section under the source's routing lock (then `manager`/`backgrounds`): a
        // retired start or exit lands wholly before the handoff or forwards after it. The retired
        // sinks are dropped; an unbound successor parks what it is forwarded until it binds.
        let parked = {
            let mut routing = source.routing.lock().expect("terminal routing");
            *self
                .manager
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = std::mem::take(
                &mut *source
                    .manager
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            *self.backgrounds.lock().expect("terminal backgrounds") =
                std::mem::take(&mut *source.backgrounds.lock().expect("terminal backgrounds"));
            routing.successor = Some(self.clone());
            routing.sinks = SinkState::default();
            std::mem::take(&mut routing.parked_exits)
        };
        for id in parked {
            self.clone().notify_background_exit(&id);
        }
    }
    pub fn bind(&mut self, sink: MonitorSink) {
        let events = {
            let mut routing = self.routing.lock().expect("terminal routing");
            if routing.torndown {
                return;
            }
            routing.sink = Some(sink.clone());
            std::mem::take(&mut routing.parked)
        };
        for event in events {
            sink(event);
        }
    }
    pub fn bind_sinks(&mut self, sinks: TerminalEventSinks) {
        {
            let mut routing = self.routing.lock().expect("terminal routing");
            if routing.torndown {
                return;
            }
            routing.sinks.state = Some(sinks.on_monitor_state.clone());
            routing.sinks.background_state = Some(sinks.on_background_state.clone());
            routing.sinks.background_exit = Some(sinks.on_background_exit.clone());
        }
        self.bind(sinks.on_monitor_event.clone());
        {
            let mut routing = self.ended_routing.lock().expect("terminal ended routing");
            routing.sink = Some(sinks.on_monitor_ended.clone());
        }
        self.bind_backgrounds(sinks.on_background_state, sinks.on_background_exit);
        let events = std::mem::take(
            &mut self
                .ended_routing
                .lock()
                .expect("terminal ended routing")
                .parked,
        );
        for event in events {
            (sinks.on_monitor_ended)(event);
        }
    }
    pub fn bind_backgrounds(&mut self, state: BackgroundStateSink, exit: BackgroundExitSink) {
        {
            let mut routing = self.routing.lock().expect("terminal routing");
            if routing.torndown {
                return;
            }
            routing.sinks.background_state = Some(state.clone());
            routing.sinks.background_exit = Some(exit.clone());
        }
        let parked = {
            let mut routing = self.routing.lock().expect("terminal routing");
            if routing.torndown {
                return;
            }
            std::mem::take(&mut routing.parked_exits)
        };
        // The notices first, as in `notify_background_exit`: a print run ends once nothing is awaited.
        for id in parked {
            let view = self
                .manager
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&id)
                .map(|runtime| crate::tools::context::TerminalExitView::of_runtime(runtime));
            if let Some(view) = view {
                exit(&id, &view);
            }
        }
        state(&self.background_snapshot());
    }
    pub fn publish_state(&self, snapshot: &[MonitorSnapshotEntry], transition: bool) {
        let sink = self
            .routing
            .lock()
            .expect("terminal routing")
            .sinks
            .state
            .clone();
        if let Some(sink) = sink {
            sink(snapshot, transition);
        }
    }
    pub fn background_snapshot(&self) -> Vec<BackgroundSession> {
        self.backgrounds
            .lock()
            .expect("terminal backgrounds")
            .values()
            .cloned()
            .collect()
    }
    pub fn notify_background_start(
        &mut self,
        id: &str,
        description: &str,
        started_at_ms: f64,
        auto_detached: bool,
    ) {
        // Under the routing lock `adopt` moves the set under.
        let state = {
            let routing = self.routing.lock().expect("terminal routing");
            if let Some(mut live) = routing.successor.clone() {
                drop(routing);
                live.notify_background_start(id, description, started_at_ms, auto_detached);
                return;
            }
            if routing.torndown {
                return;
            }
            let mut backgrounds = self.backgrounds.lock().expect("terminal backgrounds");
            backgrounds.insert(
                id.to_owned(),
                BackgroundSession {
                    id: id.to_owned(),
                    description: description.to_owned(),
                    started_at_ms,
                    auto_detached,
                },
            );
            routing.sinks.background_state.clone().map(|state| {
                let snapshot = backgrounds.values().cloned().collect::<Vec<_>>();
                (state, snapshot)
            })
        };
        if let Some((state, snapshot)) = state {
            state(&snapshot);
        }
    }
    pub fn notify_background_exit(&mut self, id: &str) {
        // Settled under the routing lock `adopt` moves the set and manager under.
        let (state, exit) = {
            let mut routing = self.routing.lock().expect("terminal routing");
            if let Some(mut live) = routing.successor.clone() {
                drop(routing);
                live.notify_background_exit(id);
                return;
            }
            if routing.torndown {
                return;
            }
            let state = {
                let mut backgrounds = self.backgrounds.lock().expect("terminal backgrounds");
                if backgrounds.shift_remove(id).is_some() {
                    routing.sinks.background_state.clone().map(|state| {
                        let snapshot = backgrounds.values().cloned().collect::<Vec<_>>();
                        (state, snapshot)
                    })
                } else {
                    None
                }
            };
            let exit = match routing.sinks.background_exit.clone() {
                Some(exit) => self
                    .manager
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(id)
                    .map(|runtime| {
                        (
                            exit,
                            crate::tools::context::TerminalExitView::of_runtime(runtime),
                        )
                    }),
                None => {
                    // No sink yet (parked, or unbound after adopt): keep it for the binding.
                    if routing.parked_exits.len() < 32 {
                        routing.parked_exits.insert(id.to_owned());
                    }
                    None
                }
            };
            (state, exit)
        };
        if let Some((exit, view)) = exit {
            exit(id, &view);
        }
        // DIVERGENCE(terminal/session-bundle.ts): the state goes out after the notice. A print run ends once nothing
        // is awaited and the session is idle, so dropping the count first let it exit before the notice had woken
        // the session.
        if let Some((state, snapshot)) = state {
            state(&snapshot);
        }
    }
    pub fn park(&mut self) {
        {
            let mut routing = self.routing.lock().expect("terminal routing");
            routing.sink = None;
            routing.sinks = SinkState::default();
        }
        self.ended_routing
            .lock()
            .expect("terminal ended routing")
            .sink = None;
    }
    pub fn teardown(&mut self) -> Result<(), crate::runtime_session::RuntimeError> {
        if !self.begin_teardown()? {
            return Ok(());
        }
        // Closed, not only torn down: a spawn in flight is joined and stopped, and none starts on
        // this bundle again (senpi#8297). The synchronous stop still finishes before this returns;
        // async teardown of a released bundle goes through `close_shared` (below), while plain
        // `teardown_shared` on the manager stays reusable for callers that keep owning it.
        self.manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .close()
    }
    /// Everything teardown does before stopping terminals; `false` when already torn down. The
    /// async bundle teardown then awaits `close_shared` on `manager` (senpi#8297) with no bundle
    /// lock held, so a released bundle never accepts spawns again and the runtime thread is not
    /// blocked; a caller still owning the manager awaits plain `teardown_shared` instead.
    pub fn begin_teardown(&mut self) -> Result<bool, crate::runtime_session::RuntimeError> {
        {
            let mut routing = self.routing.lock().expect("terminal routing");
            if routing.torndown {
                return Ok(false);
            }
            routing.torndown = true;
            routing.sink = None;
            routing.parked.clear();
            routing.parked_exits.clear();
        }
        self.ended_routing
            .lock()
            .expect("terminal ended routing")
            .parked
            .clear();
        let had_backgrounds = !self
            .backgrounds
            .lock()
            .expect("terminal backgrounds")
            .is_empty();
        let state = {
            let mut routing = self.routing.lock().expect("terminal routing");
            let state = routing.sinks.background_state.clone();
            routing.sinks = SinkState::default();
            state
        };
        if had_backgrounds {
            self.backgrounds
                .lock()
                .expect("terminal backgrounds")
                .clear();
            if let Some(state) = state {
                state(&[]);
            }
        }
        self.monitors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .dispose();
        Ok(true)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parked_background_exit_republishes_state_and_flushes_to_new_owner() {
        let mut bundle = TerminalSessionBundle::new(2);
        let id = bundle
            .manager
            .lock()
            .unwrap()
            .create(
                "ready",
                crate::shared::test_sh_options("stty -echo; printf 'ready\\n'"),
            )
            .unwrap();
        bundle
            .manager
            .lock()
            .unwrap()
            .get(&id)
            .unwrap()
            .wait(std::time::Duration::from_secs(5))
            .unwrap();
        bundle.notify_background_start(&id, "command", 1.0, false);
        assert_eq!(bundle.background_snapshot()[0].id, id);
        bundle.park();
        bundle.notify_background_exit(&id);
        assert!(bundle.background_snapshot().is_empty());
        let (sender, receiver) = std::sync::mpsc::channel();
        let state_sender = sender.clone();
        bundle.bind_backgrounds(
            Arc::new(move |state| {
                state_sender.send(format!("state {}", state.len())).unwrap();
            }),
            Arc::new(move |id, view| {
                sender
                    .send(format!("exit {id} {}", view.full_output().trim()))
                    .unwrap();
            }),
        );
        assert_eq!(receiver.try_recv().unwrap(), format!("exit {id} ready"));
        assert_eq!(receiver.try_recv().unwrap(), "state 0");
        assert!(receiver.try_recv().is_err());
        assert!(bundle.routing.lock().unwrap().parked_exits.is_empty());
        bundle.teardown().unwrap();
    }
    /// A print run ends once nothing is awaited and the session is idle: the notice must have woken the session
    /// before the exited job leaves the published state.
    #[test]
    fn the_exit_notice_is_sent_before_the_background_state_drops_the_job() {
        let mut bundle = TerminalSessionBundle::new(1);
        let id = bundle
            .manager
            .lock()
            .unwrap()
            .create(
                "ready",
                crate::shared::test_sh_options("stty -echo; printf 'ready\n'"),
            )
            .unwrap();
        bundle
            .manager
            .lock()
            .unwrap()
            .get(&id)
            .unwrap()
            .wait(std::time::Duration::from_secs(5))
            .unwrap();
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (state_order, exit_order) = (order.clone(), order.clone());
        bundle.bind_backgrounds(
            Arc::new(move |state| {
                state_order
                    .lock()
                    .unwrap()
                    .push(format!("state:{}", state.len()));
            }),
            Arc::new(move |_, _| {
                exit_order.lock().unwrap().push("notice".to_owned());
            }),
        );
        bundle.notify_background_start(&id, "command", 1.0, false);
        order.lock().unwrap().clear();
        bundle.notify_background_exit(&id);
        assert_eq!(*order.lock().unwrap(), ["notice", "state:0"]);
        bundle.teardown().unwrap();
    }
    /// An exit that arrives in the reload window (successor not yet set) is flushed to the new
    /// owner instead of being stranded on the retired generation.
    #[test]
    fn an_exit_parked_before_the_handoff_is_flushed_to_the_successor() {
        let mut source = TerminalSessionBundle::new(1);
        let id = source
            .manager
            .lock()
            .unwrap()
            .create("sleeper", crate::shared::test_sh_options("read line"))
            .unwrap();
        source.notify_background_start(&id, "command", 1.0, false);
        source.park();
        source.notify_background_exit(&id);
        assert_eq!(
            source
                .routing
                .lock()
                .unwrap()
                .parked_exits
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
            std::slice::from_ref(&id)
        );
        let exited: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = exited.clone();
        let mut target = TerminalSessionBundle::new(4);
        target.bind_backgrounds(
            Arc::new(|_| {}),
            Arc::new(move |id, _| {
                sink.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(id.to_owned())
            }),
        );
        target.adopt(&source);
        assert_eq!(
            *exited
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            [id]
        );
        target.teardown().unwrap();
    }
    /// A clone the retired generation still holds forwards both the start and the exit, so the
    /// successor's view never gains a session it is never told about the end of.
    #[test]
    fn a_retired_generation_forwards_starts_and_exits_to_its_successor() {
        let source = TerminalSessionBundle::new(1);
        // The generation's own clone, as its tool context holds it: `&mut` because the hooks take
        // `&mut self`.
        let mut retired = source.clone();
        let mut target = TerminalSessionBundle::new(4);
        let states: Arc<Mutex<Vec<usize>>> = Arc::default();
        let seen = states.clone();
        target.bind_backgrounds(
            Arc::new(move |snapshot| {
                seen.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(snapshot.len())
            }),
            Arc::new(|_, _| {}),
        );
        target.adopt(&source);
        let id = target
            .manager
            .lock()
            .unwrap()
            .create("sleeper", crate::shared::test_sh_options("read line"))
            .unwrap();
        retired.notify_background_start(&id, "late", 1.0, true);
        assert_eq!(target.background_snapshot()[0].id, id);
        assert!(target.background_snapshot()[0].auto_detached);
        assert!(source.background_snapshot().is_empty());
        retired.notify_background_exit(&id);
        assert!(target.background_snapshot().is_empty());
        assert_eq!(
            *states
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            [0, 1, 0]
        );
        target.teardown().unwrap();
    }
    /// Rebinding after a park restores the sinks: the parked generation is not left deaf.
    #[test]
    fn rebinding_after_a_park_restores_the_background_sinks() {
        let mut bundle = TerminalSessionBundle::new(1);
        let id = bundle
            .manager
            .lock()
            .unwrap()
            .create("sleeper", crate::shared::test_sh_options("read line"))
            .unwrap();
        bundle.bind_backgrounds(Arc::new(|_| {}), Arc::new(|_, _| {}));
        bundle.park();
        let states: Arc<Mutex<Vec<usize>>> = Arc::default();
        let seen = states.clone();
        bundle.bind_backgrounds(
            Arc::new(move |snapshot| {
                seen.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(snapshot.len())
            }),
            Arc::new(|_, _| {}),
        );
        bundle.notify_background_start(&id, "command", 1.0, false);
        assert_eq!(
            *states
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            [0, 1]
        );
        bundle.teardown().unwrap();
    }
    fn sleeper(bundle: &TerminalSessionBundle) -> String {
        let options = crate::shared::test_sh_options("read line");
        bundle.manager.lock().unwrap().create("s", options).unwrap()
    }
    /// An unbound successor does not inherit the retired sinks: an exit forwarded to it parks
    /// until its own generation binds, and the retired sinks never see it.
    #[test]
    fn adopt_drops_the_retired_sinks_and_parks_exits_until_the_successor_binds() {
        let mut source = TerminalSessionBundle::new(1);
        let id = sleeper(&source);
        let stale: Arc<Mutex<Vec<String>>> = Arc::default();
        let (stale_state, stale_exit) = (stale.clone(), stale.clone());
        source.bind_backgrounds(
            Arc::new(move |snapshot| {
                stale_state
                    .lock()
                    .unwrap()
                    .push(format!("state {}", snapshot.len()))
            }),
            Arc::new(move |id, _| stale_exit.lock().unwrap().push(format!("exit {id}"))),
        );
        source.notify_background_start(&id, "command", 1.0, true);
        let mut retired = source.clone();
        let mut target = TerminalSessionBundle::new(4);
        target.adopt(&source);
        retired.notify_background_exit(&id);
        assert!(target.background_snapshot().is_empty());
        assert_eq!(*stale.lock().unwrap(), ["state 0", "state 1"]);
        let (sender, receiver) = std::sync::mpsc::channel();
        target.bind_backgrounds(
            Arc::new(|_| {}),
            Arc::new(move |id, _| sender.send(id.to_owned()).unwrap()),
        );
        assert_eq!(receiver.try_recv().unwrap(), id);
        target.teardown().unwrap();
    }
    /// An adopt that lands mid-exit (from the state sink, after the exit settled here) cannot
    /// strand it: its view was read before the manager moved.
    #[test]
    fn an_adopt_that_lands_mid_exit_cannot_strand_the_exit() {
        let mut source = TerminalSessionBundle::new(1);
        let id = sleeper(&source);
        source.notify_background_start(&id, "command", 1.0, false);
        let mut target = TerminalSessionBundle::new(4);
        let (adopter, adopted) = (target.clone(), source.clone());
        let (sender, receiver) = std::sync::mpsc::channel();
        source.bind_backgrounds(
            Arc::new(move |snapshot| {
                if snapshot.is_empty() {
                    adopter.adopt(&adopted);
                }
            }),
            Arc::new(move |id, _| sender.send(id.to_owned()).unwrap()),
        );
        source.notify_background_exit(&id);
        assert_eq!(receiver.try_recv().unwrap(), id);
        assert!(target.background_snapshot().is_empty());
        assert_eq!(target.manager.lock().unwrap().size(), 1);
        target.teardown().unwrap();
    }
    /// Retired starts and exits racing the handoff all settle on the successor, none on a moved set.
    #[test]
    fn starts_and_exits_racing_an_adopt_all_settle_on_the_successor() {
        const SESSIONS: usize = 64;
        for _ in 0..32 {
            let mut source = TerminalSessionBundle::new(1);
            for index in 0..SESSIONS {
                source.notify_background_start(&format!("old-{index}"), "old", 1.0, false);
            }
            let mut retired = source.clone();
            let target = TerminalSessionBundle::new(1);
            let barrier = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    barrier.wait();
                    for index in 0..SESSIONS {
                        retired.notify_background_start(&format!("new-{index}"), "new", 2.0, true);
                        retired.notify_background_exit(&format!("old-{index}"));
                    }
                });
                barrier.wait();
                target.adopt(&source);
            });
            let ids = target
                .background_snapshot()
                .into_iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>();
            let expected = (0..SESSIONS)
                .map(|index| format!("new-{index}"))
                .collect::<Vec<_>>();
            assert_eq!(ids, expected);
            assert!(source.background_snapshot().is_empty());
        }
    }
    #[test]
    fn claim_transfers_the_same_bundle_only_once() {
        let bundle = TerminalSessionBundle::new(1);
        let manager = bundle.manager.clone();
        park_bundle("bundle-claim-test", bundle).unwrap();
        let mut claimed = claim_parked_bundle("bundle-claim-test").expect("parked bundle");
        assert!(Arc::ptr_eq(&claimed.manager, &manager));
        assert!(claim_parked_bundle("bundle-claim-test").is_none());
        claimed.teardown().unwrap();
    }
    #[test]
    fn adopt_moves_live_state_between_generation_arcs() {
        let mut source = TerminalSessionBundle::new(1);
        let id = source
            .manager
            .lock()
            .unwrap()
            .create(
                "ready",
                crate::shared::test_sh_options("stty -echo; printf 'ready\\n'"),
            )
            .unwrap();
        source.notify_background_start(&id, "command", 1.0, false);
        let mut target = TerminalSessionBundle::new(4);
        target.adopt(&source);
        assert_eq!(target.manager.lock().unwrap().size(), 1);
        assert_eq!(target.background_snapshot()[0].id, id);
        assert_eq!(source.manager.lock().unwrap().size(), 0);
        assert!(source.background_snapshot().is_empty());
        target.teardown().unwrap();
    }
    #[test]
    fn adopt_same_bundle_keeps_live_sessions() {
        let mut live = TerminalSessionBundle::new(2);
        let id = live
            .manager
            .lock()
            .unwrap()
            .create("sleeper", crate::shared::test_sh_options("read line"))
            .unwrap();
        let parked = live.clone();
        live.adopt(&parked);
        let mut manager = live.manager.lock().unwrap();
        assert_eq!(manager.size(), 1);
        assert!(!manager.get(&id).unwrap().exited().unwrap());
        drop(manager);
        live.teardown().unwrap();
    }
    #[test]
    fn park_same_bundle_twice_keeps_live_sessions() {
        let live = TerminalSessionBundle::new(2);
        let id = live
            .manager
            .lock()
            .unwrap()
            .create("sleeper", crate::shared::test_sh_options("read line"))
            .unwrap();
        park_bundle("park-twice-test", live.clone()).unwrap();
        park_bundle("park-twice-test", live.clone()).unwrap();
        assert!(
            !live
                .manager
                .lock()
                .unwrap()
                .get(&id)
                .unwrap()
                .exited()
                .unwrap()
        );
        let mut claimed = claim_parked_bundle("park-twice-test").expect("parked bundle");
        claimed.teardown().unwrap();
    }
    #[tokio::test]
    async fn parked_monitor_completion_flushes_into_new_owner() {
        let mut bundle = TerminalSessionBundle::new(1);
        let runtime = crate::runtime_session::TerminalRuntimeSession::start(
            "ready",
            crate::shared::test_sh_options("stty -echo; printf 'ready\\n'"),
        )
        .unwrap();
        runtime.wait(std::time::Duration::from_secs(5)).unwrap();
        bundle
            .monitors
            .lock()
            .unwrap()
            .register(
                &runtime,
                crate::monitor_registry::CommandMonitor::new(
                    crate::monitor_registry::MonitorSnapshotEntry {
                        id: "bash_1".to_owned(),
                        ..Default::default()
                    },
                    None,
                ),
            )
            .unwrap();
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        bundle.bind(Arc::new(move |event| {
            sender.send(event).unwrap();
        }));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            assert!(matches!(
                events.recv().await,
                Some(MonitorEvent::Line { .. })
            ));
            assert!(matches!(
                events.recv().await,
                Some(MonitorEvent::Summary { .. })
            ));
        })
        .await
        .unwrap();
        bundle.teardown().unwrap();
        runtime.dispose().unwrap();
    }
    #[tokio::test]
    async fn parked_monitor_ending_flushes_to_new_owner_and_publishes_state() {
        let mut bundle = TerminalSessionBundle::new(1);
        let runtime = crate::runtime_session::TerminalRuntimeSession::start(
            "ready",
            crate::shared::test_sh_options("stty -echo; printf 'ready\\n'"),
        )
        .unwrap();
        runtime.wait(std::time::Duration::from_secs(5)).unwrap();
        let (ended_sender, mut ended) = tokio::sync::mpsc::unbounded_channel();
        let (state_sender, mut states) = tokio::sync::mpsc::unbounded_channel();
        bundle.park();
        bundle
            .monitors
            .lock()
            .unwrap()
            .register(
                &runtime,
                crate::monitor_registry::CommandMonitor::new(
                    crate::monitor_registry::MonitorSnapshotEntry {
                        id: "bash_1".to_owned(),
                        description: "ready".to_owned(),
                        started_at_ms: 5.0,
                        ..Default::default()
                    },
                    None,
                ),
            )
            .unwrap();
        let mut registry_state = bundle.monitors.lock().unwrap().subscribe_state();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if registry_state.borrow_and_update().is_empty() {
                    break;
                }
                if registry_state.changed().await.is_err() {
                    break;
                }
            }
        })
        .await
        .unwrap();
        let sinks = TerminalEventSinks {
            on_monitor_event: Arc::new(|_| {}),
            on_monitor_state: Arc::new(move |_, transition| {
                state_sender.send(transition).unwrap();
            }),
            on_monitor_ended: Arc::new(move |event| {
                ended_sender.send(event).unwrap();
            }),
            on_background_state: Arc::new(|_| {}),
            on_background_exit: Arc::new(|_, _| {}),
        };
        bundle.bind_sinks(sinks);
        let event = ended.try_recv().expect("flushed ending");
        assert_eq!(event.id, "bash_1");
        assert_eq!(
            (event.reason, event.exit_code),
            (crate::monitor_registry::MonitorEndedReason::Exit, Some(0))
        );
        assert!(event.fire_count >= 1);
        assert!(states.try_recv().is_err());
        bundle.publish_state(&bundle.monitors.lock().unwrap().snapshot(), false);
        assert!(!states.try_recv().unwrap());
        bundle.teardown().unwrap();
        runtime.dispose().unwrap();
    }
}
