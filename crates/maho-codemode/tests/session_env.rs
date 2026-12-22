//! senpi session-env.test.ts (pin 903b8336): the session environment contract shared with the bash tool.
use maho_codemode::kernels::session_env::*;
use maho_ext_api::{Model, ThinkingLevel, ToolContext, ToolSessionManager};
use serde_json::json;
use std::path::Path;

fn full_source() -> SessionEnvironmentSource<'static> {
    SessionEnvironmentSource {
        cwd: "/w",
        goal_store_file: Some("/g/x.json"),
        session_id: "session-77",
        session_file: Some("/tmp/sessions/session-77.jsonl"),
        model: Some(("fake-provider", "fake-model")),
        thinking_level: Some("high"),
        browser_engine: None,
    }
}

fn env(pairs: &[(&str, &str)]) -> SessionEnvironment {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

struct Context {
    model: Option<Model>,
    thinking_level: Option<ThinkingLevel>,
}
impl ToolSessionManager for Context {
    fn session_id(&self) -> &str {
        "session-77"
    }
    fn session_file(&self) -> Option<&Path> {
        None
    }
}
impl ToolContext for Context {
    fn cwd(&self) -> &Path {
        Path::new("/w")
    }
    fn model(&self) -> Option<&Model> {
        self.model.as_ref()
    }
    fn thinking_level(&self) -> Option<ThinkingLevel> {
        self.thinking_level
    }
    fn session_manager(&self) -> &dyn ToolSessionManager {
        self
    }
    fn goal_store_file(&self) -> Option<&Path> {
        None
    }
}

fn model(provider: &str, id: &str) -> Model {
    serde_json::from_value(json!({"id":id,"name":id,"provider":provider,"api":"openai-responses","baseUrl":"http://localhost","reasoning":false,"input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":4096,"maxTokens":100})).expect("valid model")
}

#[test]
fn model_environment_carries_the_model_and_level_keys_of_the_session_environment() {
    let model_env = model_environment_from(Some(("fake-provider", "fake-model")), Some("high"));
    assert_eq!(
        model_env,
        env(&[
            ("PI_PROVIDER", "fake-provider"),
            ("PI_MODEL", "fake-model"),
            ("PI_REASONING_LEVEL", "high"),
        ])
    );
    let session = session_environment_from(&full_source());
    for key in MODEL_ENVIRONMENT_KEYS {
        assert_eq!(model_env.get(key), session.get(key), "{key}");
    }
}

#[test]
fn provider_only_switch_without_a_level_drops_the_reasoning_level() {
    let expected = env(&[("PI_PROVIDER", "delta"), ("PI_MODEL", "last")]);
    assert_eq!(
        model_environment_from(Some(("delta", "last")), None),
        expected
    );
    assert_eq!(
        model_environment_from(Some(("delta", "last")), Some("")),
        expected
    );
    assert_eq!(
        model_environment_from(None, None),
        SessionEnvironment::new()
    );
}

#[test]
fn model_environment_from_context_reads_the_live_model_and_level() {
    let switched = Context {
        model: Some(model("gamma", "last")),
        thinking_level: Some(ThinkingLevel::Low),
    };
    assert_eq!(
        model_environment_from_context(&switched),
        env(&[
            ("PI_PROVIDER", "gamma"),
            ("PI_MODEL", "last"),
            ("PI_REASONING_LEVEL", "low"),
        ])
    );
    let session = session_environment_from_context(&switched);
    for key in MODEL_ENVIRONMENT_KEYS {
        assert_eq!(
            model_environment_from_context(&switched).get(key),
            session.get(key),
            "{key}"
        );
    }
    let provider_only = Context {
        model: Some(model("delta", "last")),
        thinking_level: None,
    };
    assert_eq!(
        model_environment_from_context(&provider_only),
        env(&[("PI_PROVIDER", "delta"), ("PI_MODEL", "last")])
    );
    let no_model = Context {
        model: None,
        thinking_level: None,
    };
    assert_eq!(
        model_environment_from_context(&no_model),
        SessionEnvironment::new()
    );
}

#[test]
fn resolves_every_pi_session_variable_the_bash_tool_exposes() {
    assert_eq!(
        session_environment_from(&full_source()),
        env(&[
            ("PI_SESSION_ID", "session-77"),
            ("PI_SESSION_CWD", "/w"),
            ("PI_GOAL_STORE_FILE", "/g/x.json"),
            ("PI_SESSION_FILE", "/tmp/sessions/session-77.jsonl"),
            ("PI_PROVIDER", "fake-provider"),
            ("PI_MODEL", "fake-model"),
            ("PI_REASONING_LEVEL", "high"),
        ])
    );
}

#[test]
fn omits_optional_variables_the_session_does_not_provide() {
    let resolved = session_environment_from(&SessionEnvironmentSource {
        cwd: "/w",
        goal_store_file: None,
        session_id: "ephemeral-1",
        session_file: None,
        model: None,
        thinking_level: None,
        browser_engine: None,
    });
    assert_eq!(
        resolved,
        env(&[("PI_SESSION_ID", "ephemeral-1"), ("PI_SESSION_CWD", "/w")])
    );
    for key in SESSION_ENVIRONMENT_KEYS {
        if key == "PI_SESSION_ID" || key == "PI_SESSION_CWD" {
            continue;
        }
        assert!(!resolved.contains_key(key), "{key}");
    }
}

#[test]
fn clears_inherited_cwd_and_goal_store_values_when_the_session_environment_is_empty() {
    let base = env(&[("PI_SESSION_CWD", "stale"), ("PI_GOAL_STORE_FILE", "stale")]);
    assert_eq!(
        apply_session_environment(&base, Some(&SessionEnvironment::new())),
        SessionEnvironment::new()
    );
}

#[test]
fn replaces_inherited_pi_values_instead_of_leaking_them() {
    let base = env(&[
        ("PATH", "/usr/bin"),
        ("PI_SESSION_ID", "stale-session"),
        ("PI_SESSION_FILE", "stale-file.jsonl"),
        ("PI_SESSION_CWD", "stale"),
        ("PI_GOAL_STORE_FILE", "stale"),
        ("PI_PROVIDER", "stale-provider"),
        ("PI_MODEL", "stale-model"),
        ("PI_REASONING_LEVEL", "stale-level"),
    ]);
    let applied = apply_session_environment(&base, Some(&env(&[("PI_SESSION_ID", "session-77")])));
    assert_eq!(
        applied,
        env(&[("PATH", "/usr/bin"), ("PI_SESSION_ID", "session-77")])
    );
    assert_eq!(base["PI_SESSION_ID"], "stale-session");
}

#[test]
fn carries_the_browser_engine_only_for_a_session_that_chose_one() {
    let chosen = SessionEnvironmentSource {
        browser_engine: Some("connected"),
        ..full_source()
    };
    assert_eq!(
        session_environment_from(&chosen)["OMO_BROWSER_ENGINE"],
        "connected"
    );
    assert!(!session_environment_from(&full_source()).contains_key("OMO_BROWSER_ENGINE"));
}

#[test]
fn replaces_an_inherited_browser_engine_with_the_sessions_own_and_clears_it_for_a_session_with_none()
 {
    let base = env(&[
        ("PATH", "/usr/bin"),
        ("OMO_BROWSER_ENGINE", "connected"),
        ("BSK_HOME", "/opt/bsk"),
    ]);
    assert_eq!(
        apply_session_environment(&base, Some(&env(&[("OMO_BROWSER_ENGINE", "builtin")]))),
        env(&[
            ("PATH", "/usr/bin"),
            ("OMO_BROWSER_ENGINE", "builtin"),
            ("BSK_HOME", "/opt/bsk")
        ])
    );
    assert_eq!(
        apply_session_environment(&base, Some(&SessionEnvironment::new())),
        env(&[("PATH", "/usr/bin"), ("BSK_HOME", "/opt/bsk")])
    );
}
