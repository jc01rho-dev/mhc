//! Tests matching upstream `test/command.test.ts`.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use maho_tools::definition::{AbortSignal, ToolCall, ToolError, ToolResult};
use senpi_desktop_service::rpc_client::CallOptions;
use senpi_desktop_tool::command::{COMPUTER_COMMAND_USAGE, run_computer_command};
use senpi_desktop_tool::settings::ComputerSettingsInput;
use senpi_desktop_tool::tool::{CLOSE_WHILE_STOPPED, ComputerToolDeps, create_computer_tool};
use serde_json::json;

use crate::fixtures;
use fixtures::{DesktopFixture, TestToolContext, desktop_fixture, host_context, methods_of};

const WAIT: Duration = Duration::from_secs(10);

/// The user presses the stop chord, which mhc never asked for; returns once the engine's
/// `stopPath.changed` notification has reached the service.
async fn press_stop_chord(fixture: &DesktopFixture) {
    let (sender, mut changes) = tokio::sync::mpsc::unbounded_channel();
    let subscription = fixture.service.on_stop_path_change(move |status| {
        let _ = sender.send(status.suspended);
    });
    fixture
        .service
        .call("fake.chord", json!({}), CallOptions::default())
        .await
        .expect("chord");
    let suspended = tokio::time::timeout(WAIT, changes.recv())
        .await
        .expect("stopPath.changed arrives")
        .expect("listener stays subscribed");
    assert!(suspended);
    subscription.unsubscribe();
}

async fn close_through_tool(fixture: &DesktopFixture) -> Result<ToolResult, ToolError> {
    let tool = create_computer_tool(ComputerToolDeps {
        handle: fixture.handle.clone(),
        execute_tool: None,
    });
    let ctx = TestToolContext::new(
        env!("CARGO_MANIFEST_DIR"),
        None,
        "session-1",
        "/sessions/project",
    );
    (tool.execute)(ToolCall {
        id: "close",
        params: json!({"action": "close"}),
        signal: AbortSignal::default(),
        on_update: None,
        context: Some(&ctx),
    })
    .await
}

#[tokio::test]
async fn a_chord_stop_keeps_the_engine_session_open() {
    let fixture = desktop_fixture(None, HashMap::new());
    let ctx = host_context(None);
    run_computer_command("on", &fixture.handle, &ctx).await;
    press_stop_chord(&fixture).await;
    assert!(fixture.handle.stop_latched());

    let refused = close_through_tool(&fixture).await;
    assert!(
        matches!(&refused, Err(ToolError::Message(message)) if message == CLOSE_WHILE_STOPPED),
        "{refused:?}"
    );

    // The same engine stays up with the stop still latched.
    assert!(fixture.handle.is_running().await);
    let status = fixture
        .handle
        .stop_path_status()
        .await
        .expect("status")
        .expect("running");
    assert!(status.suspended);
    assert_eq!(fixture.log.children_count.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.log.kill_count.load(Ordering::SeqCst), 0);
    let methods = methods_of(&fixture.log).await;
    assert!(!methods.iter().any(|m| m == "session.close"), "{methods:?}");
}

#[tokio::test]
async fn a_chord_stop_relatches_after_an_engine_restart() {
    let fixture = desktop_fixture(None, HashMap::new());
    let ctx = host_context(None);
    run_computer_command("on", &fixture.handle, &ctx).await;
    press_stop_chord(&fixture).await;
    assert!(fixture.handle.stop_latched());

    // The first engine exits while the stop chord is latched; host memory keeps the latch.
    let exited = fixture
        .service
        .call("fake.exit", json!({}), CallOptions::default())
        .await;
    assert!(exited.is_err(), "expected engine exit error");
    assert!(fixture.handle.stop_latched());

    // The next live call spawns a fresh engine, arms the stop chord via `stopPath.start`
    // (whose unsuspended reply would otherwise clobber the latch), and re-latches `stopPath.stop`.
    let status = fixture
        .handle
        .stop_path_status()
        .await
        .expect("restarted status")
        .expect("running");
    assert!(status.suspended);
    assert!(fixture.handle.stop_latched());
    assert_eq!(fixture.log.children_count.load(Ordering::SeqCst), 2);
    fixture.log.wait_for_method("stopPath.start", 2, WAIT).await;
    fixture.log.wait_for_method("stopPath.stop", 1, WAIT).await;
    let methods = methods_of(&fixture.log).await;
    let second_start = methods
        .iter()
        .rposition(|m| m == "stopPath.start")
        .expect("second stopPath.start");
    let relatch_stop = methods
        .iter()
        .rposition(|m| m == "stopPath.stop")
        .expect("relatch stopPath.stop");
    assert!(
        relatch_stop > second_start,
        "expected stopPath.stop after the restarted engine's stopPath.start: {methods:?}"
    );
}

#[tokio::test]
async fn close_without_a_stop_ends_the_engine_session() {
    let fixture = desktop_fixture(None, HashMap::new());
    let ctx = host_context(None);
    run_computer_command("on", &fixture.handle, &ctx).await;
    assert!(!fixture.handle.stop_latched());

    close_through_tool(&fixture).await.expect("close");

    assert!(!fixture.handle.is_running().await);
    assert!(
        fixture
            .handle
            .stop_path_status()
            .await
            .expect("status")
            .is_none()
    );
}

#[tokio::test]
async fn prints_live_stop_path_focus_guard_and_permissions_in_status_once_active() {
    let fixture = desktop_fixture(None, HashMap::new());
    let ctx = host_context(None);
    run_computer_command("on", &fixture.handle, &ctx).await;

    let text = run_computer_command("status", &fixture.handle, &ctx).await;
    assert!(text.contains("stopPath=global"));
    assert!(text.contains("focusGuard=true"));
    assert!(text.contains("capturePermission=granted"));
}

#[tokio::test]
async fn reports_status_without_starting_an_engine() {
    let fixture = desktop_fixture(None, HashMap::new());
    let ctx = host_context(None);

    let text = run_computer_command("status", &fixture.handle, &ctx).await;
    assert!(text.contains("stopPath=n/a focusGuard=n/a"));
    assert_eq!(fixture.log.children_count.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn sends_stop_path_resume_exactly_once_for_computer_resume() {
    let fixture = desktop_fixture(None, HashMap::new());
    let ctx = host_context(None);
    run_computer_command("on", &fixture.handle, &ctx).await;
    run_computer_command("stop", &fixture.handle, &ctx).await;

    let text = run_computer_command("resume", &fixture.handle, &ctx).await;
    assert!(text.contains("suspended=false"));

    let methods = methods_of(&fixture.log).await;
    let resumes = methods
        .iter()
        .filter(|m| m.as_str() == "stopPath.resume")
        .count();
    assert_eq!(resumes, 1);
}

#[tokio::test]
async fn reports_latched_stop_path_as_suspended_in_status() {
    let fixture = desktop_fixture(None, HashMap::new());
    let ctx = host_context(None);
    run_computer_command("on", &fixture.handle, &ctx).await;
    run_computer_command("stop", &fixture.handle, &ctx).await;

    let text = run_computer_command("status", &fixture.handle, &ctx).await;
    assert!(text.contains("stop: stopPath=global suspended=true"));
}

#[tokio::test]
async fn latches_stop_path_through_handle_without_any_tui() {
    let fixture = desktop_fixture(None, HashMap::new());
    let ctx = host_context(None);
    fixture.handle.activate(&ctx).await.expect("activate");

    let status = fixture.handle.stop().await.expect("stop").expect("status");
    assert!(status.suspended);
}

#[tokio::test]
async fn arms_stop_chord_when_computer_on_activates_tool() {
    let settings = ComputerSettingsInput {
        stop_hotkey: Some("ctrl+alt+shift+f12".into()),
        ..Default::default()
    };
    let fixture = desktop_fixture(Some(settings), HashMap::new());
    let ctx = host_context(None);

    let changes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let ch_clone = changes.clone();
    fixture
        .handle
        .on_activation_change(Arc::new(move |active| {
            ch_clone.lock().unwrap().push(active);
        }))
        .await;

    run_computer_command("on", &fixture.handle, &ctx).await;

    let ch = changes.lock().unwrap().clone();
    assert_eq!(ch, vec![true]);

    let reqs = fixture.log.requests.lock().await.clone();
    let starts: Vec<_> = reqs
        .iter()
        .filter(|r| r.method == "stopPath.start")
        .collect();
    assert_eq!(starts.len(), 1);
    let params = starts[0].params.as_ref().unwrap();
    assert_eq!(
        params.get("chord").and_then(|v| v.as_str()),
        Some("ctrl+alt+shift+f12")
    );
}

#[tokio::test]
async fn turns_computer_use_off_for_session_so_next_activation_fails_closed() {
    let fixture = desktop_fixture(None, HashMap::new());
    let ctx = host_context(None);
    run_computer_command("on", &fixture.handle, &ctx).await;
    run_computer_command("off", &fixture.handle, &ctx).await;

    let activation_res = fixture.handle.activate(&ctx).await;
    assert!(activation_res.is_err());
}

#[tokio::test]
async fn answers_unknown_subcommand_with_usage_line() {
    let fixture = desktop_fixture(None, HashMap::new());
    let ctx = host_context(None);

    let text = run_computer_command("reset", &fixture.handle, &ctx).await;
    assert_eq!(text, COMPUTER_COMMAND_USAGE);
}
