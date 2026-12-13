//! senpi#8110 L11 (`test/session-manager-lazy-bridge.test.ts`): the codemode bridge HTTP server
//! starts lazily, so a JS-only session opens no listening bridge socket.

use maho_codemode::{
    bridges::output_bridge::OutputExecuteTool,
    extension::session_manager::{CodemodeSessionManager, CreateCodemodeSessionManagerOptions},
    tool::types::EvalKernelRunInput,
};
use serde_json::json;
use std::{future::Future, sync::Arc, time::Duration};

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(15), future)
        .await
        .expect("bounded operation")
}

struct Executor;
impl OutputExecuteTool for Executor {
    fn execute_tool<'a>(
        &'a self,
        _: &'a str,
        _: serde_json::Value,
        _: maho_ext_api::ExecuteToolOptions,
    ) -> maho_ext_api::ExecuteToolFuture<'a> {
        Box::pin(async { Ok(maho_ext_api::AgentToolResult::text("ok")) })
    }
}

async fn session(root: &std::path::Path, id: &str) -> CodemodeSessionManager {
    bounded(CodemodeSessionManager::start(
        CreateCodemodeSessionManagerOptions {
            session_id: id.into(),
            cwd: root.into(),
            settings: Default::default(),
            local_roots: None,
            artifacts_dir: Some(root.into()),
            session_env: None,
            executor: Arc::new(Executor),
            list_tools: None,
            complete: Arc::new(|_| Box::pin(async { Ok(json!({})) })),
        },
    ))
    .await
    .expect("session")
}

#[tokio::test]
async fn opens_zero_listening_bridge_sockets_during_a_js_only_session() {
    let root = tempfile::tempdir().expect("root");
    let manager = session(root.path(), "l11-js-only").await;
    assert_eq!(manager.bridge_endpoint(), None);
    let kernel = bounded(manager.get_javascript_kernel())
        .await
        .expect("js kernel");
    let result = bounded(kernel.run_eval(EvalKernelRunInput {
        cell_id: "c1".into(),
        code: "1 + 1".into(),
        ..Default::default()
    }))
    .await
    .expect("cell");
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(manager.bridge_endpoint(), None);
    bounded(manager.dispose()).await.expect("dispose");
}

/// The JS kernel's connection carries a placeholder port and token; what it really reads from it is
/// the local roots and the artifacts dir, and host helpers travel over the kernel's own pipe. This runs
/// the helpers that need those, with the bridge never started.
#[tokio::test]
async fn js_helpers_work_over_the_kernel_pipe_with_the_bridge_never_started() {
    let root = tempfile::tempdir().expect("root");
    let manager = session(root.path(), "l11-helpers").await;
    let kernel = bounded(manager.get_javascript_kernel())
        .await
        .expect("js kernel");
    let result = bounded(kernel.run_eval(EvalKernelRunInput {
        cell_id: "helpers".into(),
        code: "await write('bridge-free.txt', 'written-by-cell'); const text = await read('bridge-free.txt'); const shell = await Bun.$`echo shell-ok`.text(); if (!text.includes('written-by-cell') || !shell.includes('shell-ok')) throw new Error('helper result mismatch'); 'done'"
            .into(),
        ..Default::default()
    }))
    .await
    .expect("cell");
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(
        std::fs::read_to_string(root.path().join("bridge-free.txt")).expect("written file"),
        "written-by-cell"
    );
    assert_eq!(manager.bridge_endpoint(), None);
    bounded(manager.dispose()).await.expect("dispose");
}

#[tokio::test]
async fn starts_the_bridge_server_lazily_once_when_its_endpoint_is_requested() {
    let root = tempfile::tempdir().expect("root");
    let manager = session(root.path(), "l11-lazy").await;
    assert_eq!(manager.bridge_endpoint(), None);
    let (first, second) = bounded(async {
        tokio::join!(
            manager.ensure_bridge_endpoint(),
            manager.ensure_bridge_endpoint()
        )
    })
    .await;
    let first = first.expect("bridge endpoint");
    assert!(first.0 > 0);
    assert_eq!(second.expect("bridge endpoint"), first);
    assert_eq!(manager.bridge_endpoint(), Some(first.clone()));
    bounded(manager.dispose()).await.expect("dispose");
    assert_eq!(manager.bridge_endpoint(), None);
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", first.0))
            .await
            .is_err()
    );
    assert!(manager.ensure_bridge_endpoint().await.is_err());
}
