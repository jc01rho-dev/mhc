//! Registration shape and the no-history-transformation guarantee.

use maho_ext_api::{
    BeforeAgentStartEvent, BuildSystemPromptOptions, EventBus, EventKind, EventResult, Extension,
    ExtensionApi, ExtensionContext, ExtensionEvent, ExtensionRuntime, ExtensionSessionProfile,
    InputEvent, InputSource, LoadedExtension, SourceInfo,
};
use maho_ultrawork::{DISABLE_FLAG, UltraworkExtension};
use std::future::Future;
use std::task::{Context, Poll, Waker};

mod stub;

/// An explicit "not a delegated child": without a keyword policy the extension reads this
/// process's environment, and a test run inside a task child carries the delegation variables,
/// which suppress the directive.
fn registered() -> ExtensionApi {
    let mut api = ExtensionApi::new(
        LoadedExtension::new("ultrawork", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    UltraworkExtension::default()
        .with_keyword_policy(|_| true, false)
        .register(&mut api);
    api
}

#[test]
fn no_context_transform_handler_is_registered() {
    let api = registered();
    assert!(!api.registered.handlers.contains_key(&EventKind::Context));
    let mut kinds: Vec<_> = api.registered.handlers.keys().copied().collect();
    kinds.sort();
    let mut expected = vec![
        EventKind::Input,
        EventKind::BeforeAgentStart,
        EventKind::SessionCompact,
        EventKind::ToolResult,
    ];
    expected.sort();
    assert_eq!(kinds, expected);
}

#[test]
fn disable_flag_is_registered_as_boolean_defaulting_off() {
    let api = registered();
    assert!(
        api.registered
            .flags
            .iter()
            .any(|flag| flag.name == DISABLE_FLAG)
    );
    assert_eq!(
        api.get_flag(DISABLE_FLAG),
        Some(maho_ext_api::FlagValue::Boolean(false))
    );
}

/// Drives a future that never waits on anything external.
fn run<T>(future: impl Future<Output = T>) -> T {
    let mut future = std::pin::pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    match future.as_mut().poll(&mut cx) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("handler future was not immediately ready"),
    }
}

#[test]
fn three_hundred_turns_deliver_one_directive_through_the_registered_handlers() {
    let api = registered();
    assert!(!api.registered.handlers.contains_key(&EventKind::Context));
    let ctx: ExtensionContext = stub::context("registration-300");
    let handlers = &api.registered.handlers;
    let mut directives = 0_usize;
    for turn in 0..300 {
        let text = if turn == 0 { "ulw go" } else { "continue" };
        let mut input = ExtensionEvent::Input(InputEvent {
            input_id: format!("i{turn}"),
            text: text.into(),
            images: None,
            source: InputSource::Interactive,
            streaming_behavior: None,
        });
        for handler in &handlers[&EventKind::Input] {
            run(handler(&mut input, &ctx)).expect("input handler");
        }
        let mut start = ExtensionEvent::BeforeAgentStart(BeforeAgentStartEvent {
            prompt: text.into(),
            trigger: "prompt".into(),
            preview: false,
            images: None,
            system_prompt: String::new(),
            system_prompt_options: BuildSystemPromptOptions::default(),
        });
        for handler in &handlers[&EventKind::BeforeAgentStart] {
            if let EventResult::BeforeAgentStart(result) =
                run(handler(&mut start, &ctx)).expect("start handler")
                && result.message.is_some()
            {
                directives += 1;
            }
        }
    }
    assert_eq!(directives, 1);
    assert!(maho_ultrawork::snapshot("registration-300").armed);
}

/// Guards the hardening: a child process that carries the delegation variables must still arm,
/// because the registration states "not a delegated child" instead of reading them.
#[test]
fn registration_hardens_against_a_delegated_process_environment() {
    const CHILD: &str = "MAHO_ULTRAWORK_REGISTRATION_DELEGATED_CHILD";
    const SESSION: &str = "registration-delegated";
    let armed = || {
        let api = registered();
        let ctx: ExtensionContext = stub::context(SESSION);
        let mut input = ExtensionEvent::Input(InputEvent {
            input_id: "i-delegated".into(),
            text: "ulw go".into(),
            images: None,
            source: InputSource::Interactive,
            streaming_behavior: None,
        });
        for handler in &api.registered.handlers[&EventKind::Input] {
            run(handler(&mut input, &ctx)).expect("input handler");
        }
        maho_ultrawork::snapshot(SESSION).armed
    };
    if std::env::var_os(CHILD).is_some() {
        assert!(armed(), "the delegation variables suppressed the directive");
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "--exact",
            "registration_hardens_against_a_delegated_process_environment",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env("SENPI_TASK_MEMBER", "run-1::worker")
        .env("OMO_SENPI_TASK_RPC_CHILD", "1")
        .output()
        .expect("child test run");
    assert!(
        output.status.success(),
        "child failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn keyword_disabled_predicate_turns_off_arming_for_matching_cwd() {
    let mut api = ExtensionApi::new(
        LoadedExtension::new("ultrawork", "/project/denied".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    UltraworkExtension::default()
        .with_keyword_policy(|_| true, false)
        .with_keyword_disabled(|cwd| cwd.ends_with("denied"))
        .register(&mut api);

    let denied_ctx: ExtensionContext = stub::context("registration-denied");
    let handlers = &api.registered.handlers;
    let mut input = ExtensionEvent::Input(InputEvent {
        input_id: "i-denied".into(),
        text: "ulw fix the flaky test".into(),
        images: None,
        source: InputSource::Interactive,
        streaming_behavior: None,
    });
    for handler in &handlers[&EventKind::Input] {
        run(handler(&mut input, &denied_ctx)).expect("input handler");
    }
    assert!(!maho_ultrawork::snapshot("registration-denied").armed);

    let mut allowed_ctx: ExtensionContext = stub::context("registration-allowed");
    allowed_ctx.cwd = "/project/allowed".into();
    for handler in &handlers[&EventKind::Input] {
        run(handler(&mut input, &allowed_ctx)).expect("input handler");
    }
    assert!(maho_ultrawork::snapshot("registration-allowed").armed);
}

#[test]
fn model_contract_selects_the_delivered_contract_per_model() {
    let mut api = ExtensionApi::new(
        LoadedExtension::new("ultrawork", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    UltraworkExtension::default()
        .with_keyword_policy(|_| true, false)
        .with_model_contract(|model| model.starts_with("gpt-").then_some("GPT CONTRACT"))
        .register(&mut api);
    let handlers = &api.registered.handlers;
    for (session, model, expected) in [
        ("registration-gpt", "gpt-6.2", "GPT CONTRACT"),
        (
            "registration-claude",
            "claude-opus-5",
            maho_ultrawork::CORE_CONTRACT,
        ),
    ] {
        let mut ctx: ExtensionContext = stub::context(session);
        ctx.model = Some(
            serde_json::from_value(serde_json::json!({"id":model,"name":model,"provider":"p","api":"faux","baseUrl":"","reasoning":false,"input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":4096,"maxTokens":1024}))
                .expect("model"),
        );
        let mut input = ExtensionEvent::Input(InputEvent {
            input_id: format!("{session}-input"),
            text: "ulw go".into(),
            images: None,
            source: InputSource::Interactive,
            streaming_behavior: None,
        });
        for handler in &handlers[&EventKind::Input] {
            run(handler(&mut input, &ctx)).expect("input handler");
        }
        let mut start = ExtensionEvent::BeforeAgentStart(BeforeAgentStartEvent {
            prompt: "ulw go".into(),
            trigger: "prompt".into(),
            preview: false,
            images: None,
            system_prompt: String::new(),
            system_prompt_options: BuildSystemPromptOptions::default(),
        });
        let mut delivered = None;
        for handler in &handlers[&EventKind::BeforeAgentStart] {
            if let EventResult::BeforeAgentStart(result) =
                run(handler(&mut start, &ctx)).expect("start handler")
            {
                delivered = result.message;
            }
        }
        let message = delivered.expect("directive");
        let maho_ext_api::ToolContent::Text { text, .. } = &message.content[0] else {
            panic!("directive is text");
        };
        assert_eq!(
            text,
            &format!("<omo-ultrawork-directive>\n{expected}\n</omo-ultrawork-directive>"),
            "{model}"
        );
    }
}
