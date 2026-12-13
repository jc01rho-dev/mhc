//! senpi#4050: idle-Escape priority for parked goal waits.

use std::sync::{Arc, Mutex};

#[tokio::test]
async fn idle_escape_cancels_a_parked_monitor_wait_without_a_turn() {
    let dir = tempfile::tempdir().unwrap();
    let reference = crate::types::GoalStoreRef {
        base_dir: dir.path().into(),
        thread_id: "s".into(),
    };
    let stored = reference.clone();
    let clock = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let reading = clock.clone();
    let runtime = Arc::new(crate::runtime::GoalRuntime::new(
        Arc::new(move |_| stored.clone()),
        Arc::new(move || reading.load(std::sync::atomic::Ordering::SeqCst) as f64),
    ));
    runtime.set_owner();
    let goal = crate::store::create_goal(&reference, "Wait for the monitored work", None, 0)
        .await
        .unwrap();
    let ui = Arc::new(crate::test_context::Ui::default());
    let mut context = crate::test_context::context();
    context.ui = ui.clone();
    // The actions hold a weak session: keep it alive for the whole test, or every ctx read is stale.
    let _session = crate::test_context::bind_session(&mut context);
    // SessionStart registers the idle-Escape handler (senpi goal/index.ts session_start).
    runtime
        .event(
            &maho_ext_api::ExtensionEvent::SessionStart(maho_ext_api::SessionStartEvent {
                sizes_only: false,
                reason: maho_ext_api::SessionReason::Startup,
                initial_model_provenance: None,
                previous_session_file: None,
                attended: None,
            }),
            &context,
        )
        .await
        .unwrap();
    assert_eq!(ui.idle_handlers.lock().unwrap().len(), 1);
    // Park a monitor wait.
    {
        let mut monitor = runtime.monitor.lock().unwrap();
        crate::test_context::arm_monitor_wait(&mut monitor, &goal.id, 0.0);
        assert_eq!(
            monitor.scheduled_continuation(),
            Some(crate::wait_progress::GoalWaitKind::Monitor)
        );
    }
    // Untouched goal stays active until Escape.
    assert_eq!(
        crate::store::read_goal(&reference).unwrap().unwrap().status,
        crate::types::GoalStatus::Active
    );

    assert!(crate::test_context::press_idle_escape(&ui));

    // The wait is cancelled synchronously; the abort transition runs on a spawned task.
    {
        let monitor = runtime.monitor.lock().unwrap();
        assert_eq!(monitor.scheduled_continuation(), None);
    }
    tokio::time::timeout(std::time::Duration::from_secs(5), ui.noticed.notified())
        .await
        .expect("the abort transition reports its outcome");
    let stopped = crate::store::read_goal(&reference).unwrap().unwrap();
    assert_eq!(stopped.status, crate::types::GoalStatus::Blocked);
}

#[tokio::test]
async fn idle_escape_leaves_a_user_grace_wait_to_its_own_controls() {
    let ui = Arc::new(crate::test_context::Ui::default());
    let mut context = crate::test_context::context();
    context.ui = ui.clone();
    // The actions hold a weak session: keep it alive for the whole test, or every ctx read is stale.
    let _session = crate::test_context::bind_session(&mut context);
    let monitor = Arc::new(Mutex::new(
        crate::monitor_continuation::MonitorAwareGoalContinuation::default(),
    ));
    let unsubscribe = crate::wait_interrupt::register_goal_wait_interrupt(
        context,
        monitor.clone(),
        Arc::new(|_| Box::pin(async { Ok(()) })),
    )
    .expect("registered");
    {
        let mut guard = monitor.lock().unwrap();
        guard.arm_timer(
            crate::wait_progress::GoalWaitKind::UserGrace,
            10_000.0,
            10_000.0,
            false,
            0.0,
        );
    }
    assert!(!crate::test_context::press_idle_escape(&ui));
    assert_eq!(
        monitor.lock().unwrap().scheduled_continuation(),
        Some(crate::wait_progress::GoalWaitKind::UserGrace)
    );
    unsubscribe();
}

#[tokio::test]
async fn idle_escape_is_unavailable_without_the_host_capability() {
    // A UI without actions/on_idle_escape (the test Ui has it; a bare context without
    // registration must simply not consume): a fresh context with no handler consumes nothing.
    let ui = Arc::new(crate::test_context::Ui::default());
    assert!(!crate::test_context::press_idle_escape(&ui));
}

#[test]
fn a_clean_turn_discards_an_obsolete_provider_retry_wait() {
    let mut monitor = crate::monitor_continuation::MonitorAwareGoalContinuation::default();
    crate::test_context::arm_monitor_wait(&mut monitor, "g", 0.0);
    // A declined provider retry replaced the monitor wait.
    monitor.cancel_wait();
    monitor.arm_timer(
        crate::wait_progress::GoalWaitKind::ProviderRetry,
        15_000.0,
        15_000.0,
        false,
        0.0,
    );
    assert_eq!(
        monitor.scheduled_continuation(),
        Some(crate::wait_progress::GoalWaitKind::ProviderRetry)
    );
    monitor.discard_obsolete_non_monitor_wait();
    assert_eq!(monitor.scheduled_continuation(), None);
    // A monitor wait survives the discard.
    crate::test_context::arm_monitor_wait(&mut monitor, "g", 0.0);
    monitor.discard_obsolete_non_monitor_wait();
    assert_eq!(
        monitor.scheduled_continuation(),
        Some(crate::wait_progress::GoalWaitKind::Monitor)
    );
}

#[test]
fn discard_clears_only_the_obsolete_monitor_slot() {
    // Gate M6: armed monitor + held providerRetry -> only held cleared, cache kept.
    let mut monitor = crate::monitor_continuation::MonitorAwareGoalContinuation::default();
    crate::test_context::arm_monitor_wait(&mut monitor, "g", 0.0);
    monitor.hold_direct_input("input", 100.0);
    // Replace held kind with an obsolete provider-retry wait shape.
    monitor.held_timer = monitor.held_timer.map(|mut held| {
        held.kind = crate::wait_progress::GoalWaitKind::ProviderRetry;
        held
    });
    assert_eq!(
        monitor.scheduled_continuation(),
        None,
        "held wait is not the armed continuation"
    );
    monitor.resolve_direct_input("input", false, 200.0);
    // After resolve, armed monitor is back; held obsolete was consumed into arm.
    // Directly verify slot-local clear instead:
    let mut monitor = crate::monitor_continuation::MonitorAwareGoalContinuation::default();
    crate::test_context::arm_monitor_wait(&mut monitor, "g", 0.0);
    monitor.scheduled_cache = Some(crate::cache_warm::create_goal_cache_warm_schedule_data(
        "g".into(),
        1000.0,
        0.0,
        1.0,
        0.0,
        std::collections::BTreeMap::new(),
        None,
    ));
    monitor.held_timer = Some(crate::monitor_continuation::HeldTimer {
        kind: crate::wait_progress::GoalWaitKind::ProviderRetry,
        remaining_ms: 1000.0,
        held_at_ms: 0.0,
        total_ms: 1000.0,
        drain_fire: false,
    });
    monitor.discard_obsolete_non_monitor_wait();
    assert_eq!(
        monitor.scheduled_continuation(),
        Some(crate::wait_progress::GoalWaitKind::Monitor),
        "armed monitor survives"
    );
    assert!(monitor.held_timer.is_none(), "obsolete held cleared");
    assert!(
        monitor.scheduled_cache.is_some(),
        "cache kept with surviving timer"
    );
}

#[tokio::test]
async fn register_with_runtime_sets_owner() {
    // Gate LOW-a: register_with_runtime wires the owner (extension.rs set_owner path),
    // so SessionStart idle-Escape registration resolves the callback instead of panicking.
    let mut api = maho_ext_api::ExtensionApi::new(
        maho_ext_api::LoadedExtension::new("goal", "/tmp".into(), Default::default()),
        Default::default(),
        Default::default(),
        Default::default(),
    );
    let runtime = crate::extension::GoalExtension::default().register_with_runtime(&mut api);
    let ui = Arc::new(crate::test_context::Ui::default());
    let mut context = crate::test_context::context();
    context.ui = ui.clone();
    let _session = crate::test_context::bind_session(&mut context);
    runtime
        .event(
            &maho_ext_api::ExtensionEvent::SessionStart(maho_ext_api::SessionStartEvent {
                sizes_only: false,
                reason: maho_ext_api::SessionReason::Startup,
                initial_model_provenance: None,
                previous_session_file: None,
                attended: None,
            }),
            &context,
        )
        .await
        .expect("SessionStart with owner set must register without panic");
    assert_eq!(
        ui.idle_handlers.lock().unwrap().len(),
        1,
        "idle handler registered via the owner-backed callback path"
    );
}

#[tokio::test]
async fn idle_escape_after_the_monitor_wait_was_replaced_or_cleared_is_not_consumed() {
    // Gate275 confirm LOW: the handler re-validates the wait under the cancel lock, so an
    // Escape that arrives after the monitor wait was replaced or cleared neither consumes
    // the key nor cancels anything nor starts the abort transition.
    let ui = Arc::new(crate::test_context::Ui::default());
    let mut context = crate::test_context::context();
    context.ui = ui.clone();
    let _session = crate::test_context::bind_session(&mut context);
    let monitor = Arc::new(Mutex::new(
        crate::monitor_continuation::MonitorAwareGoalContinuation::default(),
    ));
    let aborts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = aborts.clone();
    let unsubscribe = crate::wait_interrupt::register_goal_wait_interrupt(
        context,
        monitor.clone(),
        Arc::new(move |_| {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }),
    )
    .expect("registered");
    // Replaced: the monitor wait gave way to a user-grace wait before Escape.
    {
        let mut guard = monitor.lock().unwrap();
        crate::test_context::arm_monitor_wait(&mut guard, "g1", 0.0);
        assert_eq!(
            guard.scheduled_continuation(),
            Some(crate::wait_progress::GoalWaitKind::Monitor)
        );
        guard.cancel_wait();
        guard.arm_timer(
            crate::wait_progress::GoalWaitKind::UserGrace,
            10_000.0,
            10_000.0,
            false,
            0.0,
        );
    }
    assert!(!crate::test_context::press_idle_escape(&ui));
    assert_eq!(
        monitor.lock().unwrap().scheduled_continuation(),
        Some(crate::wait_progress::GoalWaitKind::UserGrace),
        "replacement wait left intact"
    );
    // Cleared: no wait at all when Escape arrives.
    {
        let mut guard = monitor.lock().unwrap();
        guard.cancel_wait();
        assert_eq!(guard.scheduled_continuation(), None);
    }
    assert!(!crate::test_context::press_idle_escape(&ui));
    assert_eq!(
        aborts.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no abort transition for a stale wait"
    );
    unsubscribe();
}

#[tokio::test]
async fn a_successful_stop_is_not_reported_on_a_stale_context() {
    // Gate275 confirm LOW (success branch): senpi's success notify on a stale ctx throws into
    // the stale-filtering catch, so nothing is reported; a live ctx reports once.
    let live_ui = Arc::new(crate::test_context::Ui::default());
    let mut live = crate::test_context::context();
    live.ui = live_ui.clone();
    let _live_session = crate::test_context::bind_session(&mut live);
    crate::wait_interrupt::report_stop_outcome(&live, Ok(()));
    assert_eq!(live_ui.notices.lock().unwrap().len(), 1, "live ctx reports");

    let stale_ui = Arc::new(crate::test_context::Ui::default());
    let mut stale = crate::test_context::context();
    stale.ui = stale_ui.clone();
    drop(crate::test_context::bind_session(&mut stale));
    assert!(
        stale
            .session_manager
            .extension_context_actions()
            .is_some_and(|actions| actions.assert_active().is_err()),
        "precondition: the ctx is no longer live"
    );
    crate::wait_interrupt::report_stop_outcome(&stale, Ok(()));
    assert!(
        stale_ui.notices.lock().unwrap().is_empty(),
        "stale ctx reports nothing"
    );
}

/// A UI with no actions/on_idle_escape capability — the host surface senpi#4050 guards against
/// (`ctx.ui.onTerminalInput` missing). It implements only the required `ExtensionUi` methods;
/// `on_idle_escape` falls back to the trait default (`Ok(None)`).
struct NoIdleEscapeUi;
impl maho_ext_api::ExtensionUi for NoIdleEscapeUi {
    fn select<'a>(
        &'a self,
        _: &'a str,
        _: &'a [String],
        _: maho_ext_api::ExtensionUiDialogOptions,
    ) -> maho_ext_api::UiFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
    fn confirm<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: maho_ext_api::ExtensionUiDialogOptions,
    ) -> maho_ext_api::UiFuture<'a, bool> {
        Box::pin(async { false })
    }
    fn input<'a>(
        &'a self,
        _: &'a str,
        _: Option<&'a str>,
        _: maho_ext_api::ExtensionUiDialogOptions,
    ) -> maho_ext_api::UiFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
    fn notify(&self, _: &str, _: maho_ext_api::NotificationType) {}
    fn set_status(&self, _: &str, _: Option<&str>) {}
    fn set_widget(
        &self,
        _: &str,
        _: Option<maho_ext_api::WidgetContent>,
        _: maho_ext_api::ExtensionWidgetOptions,
    ) {
    }
    fn set_header(&self, _: Option<maho_ext_api::ComponentFactory>) {}
    fn set_footer(&self, _: Option<maho_ext_api::ComponentFactory>) {}
    fn set_title(&self, _: &str) {}
    fn paste_to_editor(&self, _: &str) {}
    fn set_editor_text(&self, _: &str) {}
    fn get_editor_text(&self) -> String {
        String::new()
    }
    fn custom(
        &self,
        _: maho_ext_api::ComponentFactory,
        _: maho_ext_api::CustomUiOptions,
    ) -> maho_ext_api::ExtensionFuture<'_, maho_ext_api::JsonValue> {
        Box::pin(async { Err("UI unavailable".into()) })
    }
    fn theme(&self) -> maho_ext_api::Theme {
        maho_ext_api::Theme::default()
    }
}

// senpi#4050, issue-4050-goal-wait-input.test.ts: "starts a %s host without terminal-input
// capability" for tui/rpc/print. The fork's idle-Escape registration is the guarded subscription:
// a host without the capability yields no unsubscribe and no failure in every mode. Only the TUI
// consults the capability; rpc and print register nothing before reaching it, which the contrast
// with a capable host below pins down.
#[test]
fn starts_each_host_mode_without_idle_escape_capability() {
    for mode in [
        maho_ext_api::ExtensionMode::Tui,
        maho_ext_api::ExtensionMode::Rpc,
        maho_ext_api::ExtensionMode::Print,
    ] {
        let mut context = crate::test_context::context();
        context.mode = mode;
        context.ui = Arc::new(NoIdleEscapeUi);
        // Precondition: this host really has no idle-Escape capability to subscribe to.
        assert!(
            context
                .ui
                .on_idle_escape(Arc::new(|| true))
                .expect("host without the capability must not fail")
                .is_none(),
            "{mode:?} host offers no idle-Escape surface"
        );
        let monitor = Arc::new(Mutex::new(
            crate::monitor_continuation::MonitorAwareGoalContinuation::default(),
        ));
        let unsubscribe = crate::wait_interrupt::register_goal_wait_interrupt(
            context,
            monitor,
            Arc::new(|_| -> maho_ext_api::ExtensionFuture<'static, ()> {
                Box::pin(async { Ok(()) })
            }),
        );
        assert!(
            unsubscribe.is_none(),
            "{mode:?} host without the capability registers nothing and does not fail"
        );
        // Contrast: the same mode with a host that has the capability.
        let mut capable = crate::test_context::context();
        capable.mode = mode;
        let registered = crate::wait_interrupt::register_goal_wait_interrupt(
            capable,
            Arc::new(Mutex::new(
                crate::monitor_continuation::MonitorAwareGoalContinuation::default(),
            )),
            Arc::new(|_| -> maho_ext_api::ExtensionFuture<'static, ()> {
                Box::pin(async { Ok(()) })
            }),
        );
        assert_eq!(
            registered.is_some(),
            mode == maho_ext_api::ExtensionMode::Tui,
            "{mode:?}: only the TUI subscribes when the capability is there"
        );
    }
}
