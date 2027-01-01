//! senpi#7901, ledger row 52: names a launch declares engine-only (`<BRAND>_ENGINE_ONLY_ENV`) never reach an
//! eval kernel, and while a list is set the JS kernel always runs in its own process.
//!
//! A separate integration binary on purpose: the engine-only registry is process-global, and registering a
//! list forces `process` isolation for every kernel in the process, which would change what the other
//! integration modules observe. This binary runs nothing else.
use maho_codemode::{
    bridges::output_bridge::OutputExecuteTool,
    config::{
        feature_settings::{
            IsolationSettings, JS_ISOLATION_ENVIRONMENT_FLAG, JsIsolation, resolve_js_isolation,
        },
        settings::{CodemodeSettings, Environment},
    },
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
/// keeps the rest, and leaves the engine's env alone": a cell sees none of the names the launch declared
/// engine-only, whether the engine's environment or the session overlay carries them, and keeps the unrelated
/// variables that travel by the same two paths (`ENGINE_ONLY_OVERLAY_KEEP` by the engine's environment,
/// `ENGINE_ONLY_KEEP` by the overlay), so an absent name is withheld, not undelivered. The engine's own
/// environment keeps the name (`process.env.X_SECRET_SOCKET` is `SECRET` in the upstream test). The registered
/// list also forces `process` isolation over a worker setting and a worker flag, which the session here asks for.
#[tokio::test]
async fn engine_only_names_never_reach_the_eval_child() {
    maho_process_env::env_scrub::set_engine_only_env(
        vec![
            "X_SECRET_SOCKET".to_owned(),
            "X_SESSION_ONLY_SECRET".to_owned(),
            "SENPI_ENGINE_ONLY_ENV".to_owned(),
        ],
        true,
    );
    maho_ext_api::process_env::set("X_SECRET_SOCKET", "/synthetic/engine-only.sock");
    maho_ext_api::process_env::set("SENPI_ENGINE_ONLY_ENV", " X_SECRET_SOCKET ");
    maho_ext_api::process_env::set("ENGINE_ONLY_OVERLAY_KEEP", "overlay-keep");

    let settings = CodemodeSettings {
        env_passthrough: None,
        isolation: IsolationSettings {
            js: JsIsolation::Worker,
        },
        ..Default::default()
    };
    let worker_flag: Environment = [(
        JS_ISOLATION_ENVIRONMENT_FLAG.to_owned(),
        "worker".to_owned(),
    )]
    .into_iter()
    .collect();
    assert_eq!(
        resolve_js_isolation(&settings, &worker_flag),
        JsIsolation::Process,
        "a registered launch list forces process isolation over a worker setting and a worker flag"
    );

    let root = tempfile::tempdir().expect("root");
    let session = CodemodeSessionManager::start(CreateCodemodeSessionManagerOptions {
        session_id: "engine-only-env".into(),
        cwd: root.path().into(),
        settings,
        local_roots: None,
        artifacts_dir: Some(root.path().into()),
        session_env: Some(HashMap::from([
            ("ENGINE_ONLY_KEEP".into(), "keep".into()),
            ("X_SESSION_ONLY_SECRET".into(), "from-session-env".into()),
        ])),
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
            code: "[process.env.X_SECRET_SOCKET, process.env.SENPI_ENGINE_ONLY_ENV, process.env.X_SESSION_ONLY_SECRET, process.env.ENGINE_ONLY_KEEP, process.env.ENGINE_ONLY_OVERLAY_KEEP].map(String).join('|')".into(),
            ..Default::default()
        }),
    )
    .await
    .expect("bounded")
    .expect("cell");
    let repr = result["valueRepr"].as_str().unwrap_or_default().to_owned();
    session.dispose().await.expect("dispose");

    assert_eq!(
        repr, "\"undefined|undefined|undefined|keep|overlay-keep\"",
        "the launch's engine-only names and the list never reach the kernel, whichever path carries them"
    );
    assert_eq!(
        maho_ext_api::process_env::var("X_SECRET_SOCKET").as_deref(),
        Some("/synthetic/engine-only.sock"),
        "the engine's own environment keeps the name"
    );
}

/// senpi#7901 / senpi#5635: an engine-only name or a host hand-off name whose value is not UTF-8 is not
/// carried into the eval child by the same route the text map uses.
#[cfg(unix)]
#[tokio::test]
async fn engine_only_and_handoff_names_with_a_value_that_is_not_utf8_never_reach_the_eval_child() {
    use maho_support::test_env::has_not_utf8_variables_with;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    if !has_not_utf8_variables_with(
        concat!(
            module_path!(),
            "::engine_only_and_handoff_names_with_a_value_that_is_not_utf8_never_reach_the_eval_child"
        ),
        &[
            ("X_SECRET_SOCKET", OsStr::from_bytes(b"sock\xff")),
            ("SENPI_RPC_HOST_INSTANCE_ID", OsStr::from_bytes(b"host\xff")),
        ],
    ) {
        return;
    }
    maho_process_env::env_scrub::set_engine_only_env(
        vec![
            "X_SECRET_SOCKET".to_owned(),
            "X_SESSION_ONLY_SECRET".to_owned(),
            "SENPI_ENGINE_ONLY_ENV".to_owned(),
        ],
        true,
    );
    let root = tempfile::tempdir().expect("root");
    let session = CodemodeSessionManager::start(CreateCodemodeSessionManagerOptions {
        session_id: "engine-only-not-utf8".into(),
        cwd: root.path().into(),
        settings: CodemodeSettings::default(),
        local_roots: None,
        artifacts_dir: Some(root.path().into()),
        session_env: None,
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
            cell_id: "engine-only-not-utf8".into(),
            code: "[typeof process.env.X_SECRET_SOCKET, typeof process.env.SENPI_RPC_HOST_INSTANCE_ID, typeof process.env.DATA].join('|')".into(),
            ..Default::default()
        }),
    )
    .await
    .expect("bounded")
    .expect("cell");
    let repr = result["valueRepr"].as_str().unwrap_or_default().to_owned();
    session.dispose().await.expect("dispose");
    assert_eq!(repr, "\"undefined|undefined|string\"");
}
