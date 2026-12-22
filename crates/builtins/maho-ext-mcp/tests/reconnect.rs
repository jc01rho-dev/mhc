use maho_ext_mcp::{
    config_schema::*,
    connection::*,
    errors::{McpError, McpErrorKind},
    log::McpLogger,
    reconnect::*,
    transport::{ProjectMcpMaterialization, ProjectPolicyResolver},
};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Notify, mpsc::UnboundedReceiver};
#[tokio::test(start_paused = true)]
async fn repeated_failures_open_the_breaker_and_manual_reconnect_resets_it() {
    let root = tempfile::tempdir().unwrap();
    let connection = ServerConnection::new(
        "retry",
        McpServerConfig {
            enabled: Some(true),
            ..Default::default()
        },
        None,
        Arc::new(Mutex::new(
            McpLogger::new("retry", root.path(), None).unwrap(),
        )),
    );
    let attempts = Arc::new(AtomicUsize::new(0));
    let count = attempts.clone();
    let reconnect = McpReconnect::configure(
        connection.clone(),
        Arc::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(McpError::new(McpErrorKind::Connect, "failed")) })
        }),
        Arc::new(|| true),
        Arc::new(|| 1.0),
    );
    let mut changes = connection.on_state_change();
    connection.mark_failure(
        ServerConnectionState::Degraded,
        Some(McpError::new(McpErrorKind::Connect, "initial")),
    );
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if changes.recv().await.unwrap().state == ServerConnectionState::Suspended {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(attempts.load(Ordering::SeqCst), 5);
    assert_eq!(reconnect.attempts_in_window(), 5);
    assert!(reconnect.reconnect_now().await.is_err());
    assert_eq!(reconnect.attempts_in_window(), 1);
    reconnect.dispose();
    connection.dispose().await.unwrap();
}
/// Lets the spawned state listener consume the transitions already published on the connection's broadcast
/// channel and arm or clear its retry timer: the current-thread scheduler drains every runnable task before it
/// resumes this one, and paused time does not move while tasks are runnable.
async fn settle() {
    tokio::task::yield_now().await;
}
/// One connection whose retries report the generation they ran under.
struct Scheduled {
    connection: Arc<ServerConnection>,
    reconnect: Arc<McpReconnect>,
    attempts: UnboundedReceiver<u64>,
}
/// Upstream reconnect.test.ts `scheduledReconnect`: every attempt reports the generation it ran under, with
/// `random: () => 0.5` so a fresh retry timer (backoff index 0) is due 250 ms out.
async fn scheduled_reconnect(root: &std::path::Path) -> Scheduled {
    let connection = ServerConnection::new(
        "retry",
        McpServerConfig {
            enabled: Some(true),
            ..Default::default()
        },
        None,
        Arc::new(Mutex::new(McpLogger::new("retry", root, None).unwrap())),
    );
    let (attempts, received) = tokio::sync::mpsc::unbounded_channel();
    let attempt_connection = connection.clone();
    let reconnect = McpReconnect::configure(
        connection.clone(),
        Arc::new(move || {
            let attempts = attempts.clone();
            let connection = attempt_connection.clone();
            Box::pin(async move {
                let _ = attempts.send(connection.generation());
                Ok(())
            })
        }),
        Arc::new(|| true),
        Arc::new(|| 0.5),
    );
    connection.mark_failure(
        ServerConnectionState::Degraded,
        Some(McpError::new(McpErrorKind::Connect, "closed")),
    );
    settle().await;
    Scheduled {
        connection,
        reconnect,
        attempts: received,
    }
}
#[tokio::test(start_paused = true)]
async fn schedules_jittered_reconnect_timers_inside_the_expected_backoff_bound() {
    let root = tempfile::tempdir().unwrap();
    let Scheduled {
        connection,
        reconnect,
        mut attempts,
    } = scheduled_reconnect(root.path()).await;
    assert!(reconnect.timer_armed());
    assert_eq!(reconnect.attempts_in_window(), 0);
    tokio::time::advance(Duration::from_millis(249)).await;
    settle().await;
    assert!(attempts.try_recv().is_err());
    tokio::time::advance(Duration::from_millis(1)).await;
    let generation = tokio::time::timeout(Duration::from_secs(3), attempts.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(generation, connection.generation());
    assert_eq!(reconnect.attempts_in_window(), 1);
    settle().await;
    assert!(attempts.try_recv().is_err());
    assert!(!reconnect.timer_armed());
    reconnect.dispose();
    connection.dispose().await.unwrap();
}
#[tokio::test(start_paused = true)]
async fn gives_the_replacement_its_own_backoff_when_it_fails_before_the_old_timer_fires() {
    let root = tempfile::tempdir().unwrap();
    let Scheduled {
        connection,
        reconnect,
        mut attempts,
    } = scheduled_reconnect(root.path()).await;
    tokio::time::advance(Duration::from_millis(100)).await;
    connection.bump_generation().await.unwrap();
    connection.mark_failure(
        ServerConnectionState::Degraded,
        Some(McpError::new(McpErrorKind::Connect, "retry failed")),
    );
    settle().await;
    // The old timer was cleared by the non-degraded `idle` transition and the replacement armed its own at
    // backoff index 0, so it is due 250 ms after the second failure, not 150 ms after it.
    assert!(reconnect.timer_armed());
    tokio::time::advance(Duration::from_millis(249)).await;
    settle().await;
    assert!(attempts.try_recv().is_err());
    tokio::time::advance(Duration::from_millis(1)).await;
    let generation = tokio::time::timeout(Duration::from_secs(3), attempts.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(connection.generation(), 1);
    assert_eq!(generation, connection.generation());
    assert!(attempts.try_recv().is_err());
    reconnect.dispose();
    connection.dispose().await.unwrap();
}
#[tokio::test(start_paused = true)]
async fn leaves_a_suspended_connection_alone_when_its_previous_retry_comes_due() {
    let root = tempfile::tempdir().unwrap();
    let Scheduled {
        connection,
        reconnect,
        mut attempts,
    } = scheduled_reconnect(root.path()).await;
    connection.mark_failure(
        ServerConnectionState::Suspended,
        Some(McpError::new(
            McpErrorKind::Connect,
            "session expired twice",
        )),
    );
    settle().await;
    tokio::time::advance(Duration::from_millis(250)).await;
    settle().await;
    assert!(attempts.try_recv().is_err());
    assert_eq!(reconnect.attempts_in_window(), 0);
    assert!(!reconnect.timer_armed());
    reconnect.dispose();
    connection.dispose().await.unwrap();
}
/// Upstream 4013-dispose-inflight-connect.test.ts "leaves the replacement alone when a reconnect is superseded
/// during handshake / diagnostics / failure notification". The fork's transport has no per-phase mock, so one
/// gate holds the first connect inside project policy resolution (`materialize`) and the replacement's renew
/// supersedes it there; a per-phase split of where the failure lands is not expressible.
#[tokio::test(start_paused = true)]
async fn leaves_the_replacement_alone_when_a_reconnect_is_superseded() {
    let root = tempfile::tempdir().unwrap();
    let connection = ServerConnection::new(
        "never-ready",
        McpServerConfig {
            enabled: Some(true),
            transport: Some(Transport::Http),
            url: Some("http://127.0.0.1:1/mcp".into()),
            ..Default::default()
        },
        None,
        Arc::new(Mutex::new(
            McpLogger::new("never-ready", root.path(), None).unwrap(),
        )),
    );
    let (entered, mut entered_rx) = tokio::sync::mpsc::unbounded_channel::<usize>();
    let first_release = Arc::new(Notify::new());
    let second_release = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    type Materialization =
        futures::future::BoxFuture<'static, Result<ProjectMcpMaterialization, McpError>>;
    let policy: ProjectPolicyResolver = Arc::new({
        let first_release = first_release.clone();
        let second_release = second_release.clone();
        move || -> Materialization {
            let index = calls.fetch_add(1, Ordering::SeqCst);
            let entered = entered.clone();
            let first_release = first_release.clone();
            let second_release = second_release.clone();
            Box::pin(async move {
                let _ = entered.send(index);
                let message = match index {
                    0 => {
                        first_release.notified().await;
                        "peer stopped"
                    }
                    1 => {
                        second_release.notified().await;
                        "replacement failed"
                    }
                    _ => "unexpected connect",
                };
                Err(McpError::new(McpErrorKind::Connect, message))
            })
        }
    });
    connection.set_project_policy(policy);
    let reconnect = McpReconnect::configure(
        connection.clone(),
        Arc::new({
            let connection = connection.clone();
            move || -> futures::future::BoxFuture<'static, Result<(), McpError>> {
                let connection = connection.clone();
                Box::pin(async move { connection.renew().await.map(|_| ()) })
            }
        }),
        Arc::new(|| true),
        Arc::new(|| 0.5),
    );
    let first = tokio::spawn({
        let reconnect = reconnect.clone();
        async move { reconnect.reconnect_now().await }
    });
    assert_eq!(entered_rx.recv().await.unwrap(), 0);
    let replacement = tokio::spawn({
        let connection = connection.clone();
        async move { connection.renew().await }
    });
    assert_eq!(entered_rx.recv().await.unwrap(), 1);
    // The superseded attempt's failure is not the replacement's: the manual reconnect still reports it, the
    // connection stays connecting, and no retry timer is armed for the replacement.
    first_release.notify_one();
    let error = first.await.unwrap().unwrap_err();
    assert!(error.message.contains("connect was superseded"));
    assert_eq!(connection.state(), ServerConnectionState::Connecting);
    assert_eq!(reconnect.attempts_in_window(), 1);
    assert!(!reconnect.timer_armed());
    tokio::time::advance(Duration::from_millis(1000)).await;
    settle().await;
    assert!(entered_rx.try_recv().is_err());
    assert_eq!(reconnect.attempts_in_window(), 1);
    connection.dispose().await.unwrap();
    second_release.notify_one();
    assert!(replacement.await.unwrap().is_err());
    reconnect.dispose();
}
