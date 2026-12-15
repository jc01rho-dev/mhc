//! senpi#7901, ledger row 52: a name a launch declares engine-only (`<BRAND>_ENGINE_ONLY_ENV`) never reaches a
//! command the model runs.
//!
//! A separate integration binary on purpose: the engine-only registry is process-global, and the rest of the
//! maho-tools integration tests assert what a spawn environment carries; a registration in that binary would
//! race their assertions.
use maho_tools::{bash::*, definition::*};
use serde_json::json;
use std::{
    path::Path,
    sync::{Arc, Mutex},
};

struct EnvCapture(Arc<Mutex<Option<std::collections::BTreeMap<String, String>>>>);
impl BashOperations for EnvCapture {
    fn exec<'a>(
        &'a self,
        _: &'a str,
        _: &'a Path,
        options: BashExecOptions,
    ) -> ToolFuture<'a, BashExit> {
        Box::pin(async move {
            *self.0.lock().expect("test") = Some(options.env);
            Ok(BashExit { exit_code: Some(0) })
        })
    }
}

/// The environment the tool hands the spawn, starting from `shell_env`.
async fn spawned_env(
    shell_env: ShellEnvProvider,
    options: BashToolOptions,
) -> std::collections::BTreeMap<String, String> {
    let captured = Arc::new(Mutex::new(None));
    let tool = create_bash_tool_definition(
        ".".into(),
        BashToolOptions {
            operations: Some(Arc::new(EnvCapture(Arc::clone(&captured)))),
            shell_env: Some(shell_env),
            ..options
        },
    );
    (tool.execute)(ToolCall {
        id: "env",
        params: json!({"command":"true"}),
        signal: AbortSignal::default(),
        on_update: None,
        context: None,
    })
    .await
    .expect("test");
    captured.lock().expect("test").take().expect("test")
}

fn declare_engine_only() {
    maho_process_env::env_scrub::set_engine_only_env(
        vec![
            "X_SECRET_SOCKET".to_owned(),
            "SENPI_ENGINE_ONLY_ENV".to_owned(),
        ],
        true,
    );
}

fn launch_env() -> ShellEnvProvider {
    Arc::new(|| {
        [
            ("PATH", "/usr/bin"),
            ("X_SECRET_SOCKET", "/synthetic/engine-only.sock"),
            ("SENPI_ENGINE_ONLY_ENV", " X_SECRET_SOCKET ,not-a-name"),
            ("ENGINE_ONLY_KEEP", "keep"),
            ("GITHUB_TOKEN", "x"),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
    })
}

/// senpi test `engine-only-env.test.ts` "the bash tool's command cannot read them": the probe prints
/// `X_SECRET_SOCKET=unset;SENPI_ENGINE_ONLY_ENV=unset;ENGINE_ONLY_KEEP=keep;`, i.e. the declared name and the
/// list variable are gone and every other name survives - even though the caller left `env_passthrough` at its
/// default, so no secret scrubbing runs.
#[tokio::test]
async fn the_bash_tool_withholds_a_launch_declared_engine_only_name() {
    declare_engine_only();
    let env = spawned_env(launch_env(), BashToolOptions::default()).await;

    assert!(!env.contains_key("X_SECRET_SOCKET"), "{env:?}");
    assert!(!env.contains_key("SENPI_ENGINE_ONLY_ENV"), "{env:?}");
    assert_eq!(
        env.get("ENGINE_ONLY_KEEP").map(String::as_str),
        Some("keep")
    );
    // The default options do not scrub secrets, so a credential-shaped name still survives: this asserts the
    // withholding is independent of the passthrough setting, not a second secret scrub.
    assert_eq!(env.get("GITHUB_TOKEN").map(String::as_str), Some("x"));
}

/// `env_passthrough` names the secret-looking variables a scrub keeps; listing an engine-only name there does not
/// let it through.
#[tokio::test]
async fn a_passthrough_listing_does_not_let_an_engine_only_name_through() {
    declare_engine_only();
    let env = spawned_env(
        launch_env(),
        BashToolOptions {
            env_passthrough: Some(vec!["X_SECRET_SOCKET".into()]),
            ..Default::default()
        },
    )
    .await;

    assert!(!env.contains_key("X_SECRET_SOCKET"), "{env:?}");
    assert!(!env.contains_key("SENPI_ENGINE_ONLY_ENV"), "{env:?}");
    assert_eq!(
        env.get("ENGINE_ONLY_KEEP").map(String::as_str),
        Some("keep")
    );
}

/// The withholding runs after the spawn hook, so a hook cannot put an engine-only name back.
#[tokio::test]
async fn a_spawn_hook_cannot_reintroduce_an_engine_only_name() {
    declare_engine_only();
    let hook: BashSpawnHook = Arc::new(|mut context| {
        context
            .env
            .insert("X_SECRET_SOCKET".into(), "from-hook".into());
        Ok(context)
    });
    let env = spawned_env(
        launch_env(),
        BashToolOptions {
            spawn_hook: Some(hook),
            ..Default::default()
        },
    )
    .await;

    assert!(!env.contains_key("X_SECRET_SOCKET"), "{env:?}");
    assert_eq!(
        env.get("ENGINE_ONLY_KEEP").map(String::as_str),
        Some("keep")
    );
}
