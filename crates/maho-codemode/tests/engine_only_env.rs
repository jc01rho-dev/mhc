//! senpi#7901, ledger row 52: names a launch declares engine-only (`<BRAND>_ENGINE_ONLY_ENV`) never reach an
//! eval kernel, and while a list is set the JS kernel always runs in its own process.
//!
//! A separate integration binary on purpose: the engine-only registry is process-global, and registering a
//! list forces `process` isolation for every kernel in the process, which would change what the other
//! integration modules observe. This binary runs nothing else.
use maho_codemode::{
    bridges::output_bridge::OutputExecuteTool,
    config::settings::{CodemodeSettings, Environment},
    extension::session_manager::{CodemodeSessionManager, CreateCodemodeSessionManagerOptions},
    tool::types::EvalKernelRunInput,
};
use serde_json::json;
use std::{collections::HashMap, sync::Arc, time::Duration};

struct Executor;
impl OutputExecuteTool for Executor {
    fn execute_tool<'a>(
        &'a self,
        _: &'a str,
        _: serde_json::Value,
        _: maho_ext_api::ExecuteToolOptions,
    ) -> maho_ext_api::ExecuteToolFuture<'a> {
        Box::pin(async { Ok(maho_ext_api::AgentToolResult::text("fixture")) })
    }
}

/// senpi test `senpi-codemode/test/engine-only-env.test.ts` "withholds the listed name and the list variable,
/// keeps the rest, and leaves the engine's env alone": a cell sees neither the name the launch declared
/// engine-only nor the list variable, keeps an unrelated variable, and the engine's own environment keeps the
/// name (`process.env.X_SECRET_SOCKET` is `SECRET` in the upstream test).
/// The registry is process-global and its first write wins, so the probe registers before anything else in
/// this binary can.
static ENGINE_ONLY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[tokio::test]
async fn engine_only_names_never_reach_the_eval_child() {
    let _lock = ENGINE_ONLY_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    maho_process_env::env_scrub::set_engine_only_env(
        vec![
            "X_SECRET_SOCKET".to_owned(),
            "SENPI_ENGINE_ONLY_ENV".to_owned(),
        ],
        true,
    );
    maho_ext_api::process_env::set("X_SECRET_SOCKET", "/synthetic/engine-only.sock");
    maho_ext_api::process_env::set("SENPI_ENGINE_ONLY_ENV", " X_SECRET_SOCKET ");
    maho_ext_api::process_env::set("ENGINE_ONLY_KEEP", "keep");

    let root = tempfile::tempdir().expect("root");
    let session = CodemodeSessionManager::start(CreateCodemodeSessionManagerOptions {
        session_id: "engine-only-env".into(),
        cwd: root.path().into(),
        settings: CodemodeSettings {
            env_passthrough: None,
            ..Default::default()
        },
        local_roots: None,
        artifacts_dir: Some(root.path().into()),
        session_env: Some(HashMap::from([("ENGINE_ONLY_KEEP".into(), "keep".into())])),
        executor: Arc::new(Executor),
        list_tools: None,
        complete: Arc::new(|_| Box::pin(async { Ok(json!({})) })),
    })
    .await
    .expect("session");
    let kernel = session.get_javascript_kernel().await.expect("kernel");
    let result = tokio::time::timeout(
        Duration::from_secs(15),
        kernel.run_eval(EvalKernelRunInput {
            cell_id: "engine-only".into(),
            code: "[String(process.env.X_SECRET_SOCKET), String(process.env.SENPI_ENGINE_ONLY_ENV), String(process.env.ENGINE_ONLY_KEEP)].join('|')".into(),
            ..Default::default()
        }),
    )
    .await
    .expect("bounded")
    .expect("cell");
    let repr = result["valueRepr"].as_str().unwrap_or_default().to_owned();
    session.dispose().await.expect("dispose");

    assert_eq!(
        repr, "\"undefined|undefined|keep\"",
        "the launch's engine-only name and the list never reach the kernel"
    );
    assert_eq!(
        maho_ext_api::process_env::var("X_SECRET_SOCKET").as_deref(),
        Some("/synthetic/engine-only.sock"),
        "the engine's own environment keeps the name"
    );
}
/// The same test's isolation half: an engine-only launch forces `process` isolation over a worker setting and
/// a worker environment flag. The decision is taken from an explicit flag here, so the assertion does not
/// depend on when the probe above registered the list (tests in one binary run concurrently).
#[test]
fn a_launch_declared_list_forces_process_isolation_over_a_worker_setting() {
    use maho_codemode::config::feature_settings::{
        IsolationSettings, JS_ISOLATION_ENVIRONMENT_FLAG, JsIsolation, resolve_js_isolation_with,
    };
    let settings = CodemodeSettings {
        isolation: IsolationSettings {
            js: JsIsolation::Worker,
        },
        ..Default::default()
    };
    let env: Environment = [(
        JS_ISOLATION_ENVIRONMENT_FLAG.to_owned(),
        "worker".to_owned(),
    )]
    .into_iter()
    .collect();
    assert_eq!(
        resolve_js_isolation_with(&settings, &env, true),
        JsIsolation::Process
    );
    assert_eq!(
        resolve_js_isolation_with(&settings, &env, false),
        JsIsolation::Worker,
        "without a launch-declared list the worker setting stands"
    );
}
