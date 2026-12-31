use crate::support;
use maho_ext_api::*;
use maho_omo_task::{
    component::TaskComponent,
    engine::{ComposeTaskEngineDeps, compose_task_engine},
    status_ui::StatusUiTimers,
};
use senpi_task::{
    completion::ParentState,
    manager::types::{ManagedRunner, ManagedRunnerResult, ManagedRunners, ManagedStartSpec},
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

struct NeverStarts;
impl ManagedRunner for NeverStarts {
    fn start(&self, _: &ManagedStartSpec) -> ManagedRunnerResult {
        panic!("no child starts in this test")
    }
}

#[derive(Default)]
struct Actions;
impl ExtensionActions for Actions {
    fn send_message(
        &self,
        _: CustomMessage,
        _: SendMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn send_user_message(
        &self,
        _: UserMessageContent,
        _: SendUserMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn append_entry(&self, _: &str, _: Option<Value>) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn get_all_tools(&self) -> Result<Vec<ToolInfo>, ExtensionFailure> {
        Ok(vec![])
    }
}

#[derive(Default)]
struct Timers {
    next: AtomicUsize,
    sets: AtomicUsize,
}
impl Timers {
    fn scheduled(&self) -> usize {
        self.sets.load(Ordering::SeqCst)
    }
}
impl StatusUiTimers for Timers {
    fn set(&self, _: Box<dyn FnOnce() + Send>, _: u64) -> u64 {
        self.sets.fetch_add(1, Ordering::SeqCst);
        self.next.fetch_add(1, Ordering::SeqCst) as u64 + 1
    }
    fn clear(&self, _: u64) {}
}

struct Fixture {
    _root: tempfile::TempDir,
    api: ExtensionApi,
    _subscription: BusSubscription,
    component: Arc<TaskComponent>,
    context: ExtensionContext,
    timers: Arc<Timers>,
    updated: Arc<AtomicUsize>,
}

fn fixture() -> Fixture {
    let root = tempfile::tempdir().expect("state");
    let runner = Arc::new(NeverStarts);
    let actions = Arc::new(Actions);
    let engine = compose_task_engine(ComposeTaskEngineDeps {
        cwd: root.path().into(),
        config: json!({}),
        runners: ManagedRunners {
            in_process: runner.clone(),
            process: runner,
        },
        actions: actions.clone(),
        coordinator: None,
        resolve_registry: support::fake_resolve_registry(),
        host_transport: None,
    });
    let mut api = support::api();
    api.runtime.bind(actions.clone());
    let timers = Arc::new(Timers::default());
    let component = TaskComponent::register_with_status_timers(
        &mut api,
        engine,
        Default::default(),
        senpi_task::team::liveness_ownership::TeamMemberOwnershipDeps {
            state_dir: senpi_task::store::StateDirConfig {
                project_dir: root.path().into(),
                task_state_dir: None,
            },
            team_bounds: senpi_task::team::runtime_config::TeamTaskBounds {
                max_members: 4,
                max_parallel_members: 2,
                max_wall_clock_minutes: 10,
            },
            load_runtime_state: None,
        },
        false,
        timers.clone(),
    )
    .expect("register")
    .expect("enabled");
    let updated = Arc::new(AtomicUsize::new(0));
    let counter = updated.clone();
    let subscription = api.events.on(
        "senpi:extension-rpc-event",
        Arc::new(move |event| {
            if event["name"] == "omo.task.updated" {
                counter.fetch_add(1, Ordering::SeqCst);
            }
        }),
    );
    let mut context = support::context();
    context.cwd = root.path().into();
    Fixture {
        _root: root,
        api,
        _subscription: subscription,
        component,
        context,
        timers,
        updated,
    }
}

async fn dispatch(
    api: &ExtensionApi,
    kind: EventKind,
    event: &mut ExtensionEvent,
    ctx: &ExtensionContext,
) {
    for handler in &api.registered.handlers[&kind] {
        handler(event, ctx).await.expect("handler");
    }
}

async fn start(f: &Fixture) {
    let mut event = ExtensionEvent::SessionStart(SessionStartEvent {
        sizes_only: false,
        reason: SessionReason::New,
        initial_model_provenance: None,
        previous_session_file: None,
        attended: None,
    });
    dispatch(&f.api, EventKind::SessionStart, &mut event, &f.context).await;
    tokio::time::timeout(
        Duration::from_secs(5),
        f.component.bridge.session_start_recovered(),
    )
    .await
    .expect("recovery deadline");
}

fn parent_state(f: &Fixture) -> ParentState {
    f.component
        .engine
        .runtime
        .lock()
        .expect("runtime")
        .parent_state()
}

fn before_switch() -> ExtensionEvent {
    ExtensionEvent::SessionBeforeSwitch {
        reason: SessionReason::New,
        target_session_file: None,
    }
}

fn switch_failed() -> ExtensionEvent {
    ExtensionEvent::SessionSwitchFailed {
        reason: SessionReason::New,
        target_session_file: None,
        cancelled: true,
        error_message: Some("switch refused".into()),
    }
}

#[tokio::test]
async fn a_refused_switch_returns_status_and_rpc_only_when_the_last_switch_closes() {
    let f = fixture();
    start(&f).await;

    let timers = f.timers.scheduled();
    let updated = f.updated.load(Ordering::SeqCst);
    let mut stray = switch_failed();
    dispatch(
        &f.api,
        EventKind::SessionSwitchFailed,
        &mut stray,
        &f.context,
    )
    .await;
    assert_eq!(parent_state(&f), ParentState::Idle);
    assert_eq!(f.timers.scheduled(), timers);
    assert_eq!(f.updated.load(Ordering::SeqCst), updated);

    let mut first = before_switch();
    dispatch(
        &f.api,
        EventKind::SessionBeforeSwitch,
        &mut first,
        &f.context,
    )
    .await;
    let mut second = before_switch();
    dispatch(
        &f.api,
        EventKind::SessionBeforeSwitch,
        &mut second,
        &f.context,
    )
    .await;
    assert_eq!(parent_state(&f), ParentState::SessionSwitching);

    let timers = f.timers.scheduled();
    let updated = f.updated.load(Ordering::SeqCst);
    let mut refused = switch_failed();
    dispatch(
        &f.api,
        EventKind::SessionSwitchFailed,
        &mut refused,
        &f.context,
    )
    .await;
    assert_eq!(parent_state(&f), ParentState::SessionSwitching);
    assert_eq!(f.timers.scheduled(), timers);
    assert_eq!(f.updated.load(Ordering::SeqCst), updated);

    let mut closed = switch_failed();
    dispatch(
        &f.api,
        EventKind::SessionSwitchFailed,
        &mut closed,
        &f.context,
    )
    .await;
    assert_eq!(parent_state(&f), ParentState::Idle);
    assert!(f.timers.scheduled() > timers);
    assert!(f.updated.load(Ordering::SeqCst) > updated);
    f.component.dispose();
}
