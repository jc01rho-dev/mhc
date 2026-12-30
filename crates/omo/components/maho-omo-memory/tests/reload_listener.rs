//! The config-reload listener belongs to the host generation that serves every session bound
//! through it (omo#17945). These tests drive the handlers `register` installs, not a helper.
mod support;
use maho_ext_api::*;
use maho_omo_memory::index::{MemoryComponent, MemoryComponentHooks, MemoryComponentOptions};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

fn component(root: &std::path::Path, enabled: Arc<AtomicBool>) -> Arc<MemoryComponent> {
    MemoryComponent::new(MemoryComponentOptions {
        env: std::collections::BTreeMap::from([(
            "HOME".to_owned(),
            root.to_string_lossy().into_owned(),
        )]),
        cwd: root.into(),
        now: Arc::new(|| 0.0),
        disabled: Arc::new(|| false),
        load_config: Arc::new(move || {
            Ok(serde_json::json!({"memory": {"enabled": enabled.load(Ordering::SeqCst)}}))
        }),
        sync_runner: None,
    })
}

fn hooks() -> MemoryComponentHooks {
    MemoryComponentHooks {
        after_bind: Arc::new(|_, _, _| Box::pin(async { Ok(()) })),
        shutdown: Arc::new(|_, _, _| Box::pin(async { Ok(()) })),
        clear_status: Arc::new(|_| {}),
        warn: Arc::new(|_| {}),
    }
}

fn start_event() -> ExtensionEvent {
    ExtensionEvent::SessionStart(SessionStartEvent {
        sizes_only: false,
        reason: SessionReason::New,
        initial_model_provenance: None,
        previous_session_file: None,
        attended: None,
    })
}

fn shutdown_event() -> ExtensionEvent {
    ExtensionEvent::SessionShutdown(SessionShutdownEvent {
        reason: SessionReason::Quit,
        target_session_file: None,
        signal: None,
        closed: true,
    })
}

fn notified(memory: &MemoryComponent) -> Vec<String> {
    memory
        .sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter(|(_, state)| state.restart_notified)
        .map(|(id, _)| id.clone())
        .collect()
}

fn clear_notified(memory: &MemoryComponent) {
    for state in memory
        .sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .values_mut()
    {
        state.restart_notified = false;
    }
}

/// Runs every handler the host would run for this event, in registration order.
async fn dispatch(api: &ExtensionApi, event: &mut ExtensionEvent, context: &ExtensionContext) {
    let handlers = api
        .registered
        .handlers
        .get(&event.kind())
        .cloned()
        .unwrap_or_default();
    for handler in handlers {
        handler(event, context).await.expect("handler");
    }
}

fn reload(api: &ExtensionApi) {
    api.events.emit(
        "config-watch:reloaded",
        &serde_json::json!({"registrationId": "omo"}),
    );
}

#[tokio::test]
async fn a_reload_still_warns_the_session_that_stays_and_serves_the_next_one() {
    let root = tempfile::tempdir().expect("root");
    let enabled = Arc::new(AtomicBool::new(true));
    let memory = component(root.path(), enabled.clone());
    let mut api = ExtensionApi::new(
        LoadedExtension::new("memory", root.path().into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    assert!(
        memory
            .register(&mut api, hooks(), |_| {})
            .expect("register memory")
    );
    assert_eq!(
        api.events.handler_count("config-watch:reloaded"),
        0,
        "register alone attaches nothing"
    );

    // Sessions start with memory off, so they only take their place in the session map.
    enabled.store(false, Ordering::SeqCst);
    let first = support::context("session-first");
    let second = support::context("session-second");
    dispatch(&api, &mut start_event(), &first).await;
    assert_eq!(
        api.events.handler_count("config-watch:reloaded"),
        1,
        "the first session attaches the listener"
    );
    dispatch(&api, &mut start_event(), &second).await;

    enabled.store(true, Ordering::SeqCst);
    reload(&api);
    assert_eq!(notified(&memory), ["session-first", "session-second"]);

    clear_notified(&memory);
    dispatch(&api, &mut shutdown_event(), &first).await;
    assert_eq!(
        api.events.handler_count("config-watch:reloaded"),
        1,
        "the listener outlives the first session"
    );
    reload(&api);
    assert_eq!(notified(&memory), ["session-second"]);

    clear_notified(&memory);
    dispatch(&api, &mut shutdown_event(), &second).await;
    assert_eq!(
        api.events.handler_count("config-watch:reloaded"),
        0,
        "the listener goes with the last session"
    );

    enabled.store(false, Ordering::SeqCst);
    let third = support::context("session-third");
    dispatch(&api, &mut start_event(), &third).await;
    assert_eq!(
        api.events.handler_count("config-watch:reloaded"),
        1,
        "the next session gets a listener again"
    );
    enabled.store(true, Ordering::SeqCst);
    reload(&api);
    assert_eq!(notified(&memory), ["session-third"]);
    dispatch(&api, &mut shutdown_event(), &third).await;
}
