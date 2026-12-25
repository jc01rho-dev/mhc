//! senpi#6918: a tool's `autoApproveAsk` approves an `ask` that comes from the preset's own rules, never one the user
//! wrote (settings or CLI). Covers the tool_call path (`PermissionService.ask_with`) and the dispatch path, the
//! later-preset-layer precedence, and the preset-layer full-access gate.
use crate::context_support::{TestSession, context};
use maho_ext_api::SessionManager;
use maho_ext_permission_system::{
    config::rules_for_preset,
    dispatch_policy::decide_dispatch_policy,
    events::PermissionEventEmitter,
    parsers::PermissionRequest,
    service::{AskOptions, DecisionOptions, PermissionService, full_access_answers_asks},
    types::{
        Action, ActivePermissionPreset, PermissionPresetLayer, PermissionPresetName, Reply,
        ReplyInput, Request, Rule, Ruleset,
    },
};
use std::{
    future::Future,
    sync::{Arc, Mutex},
    task::{Context, Waker},
};

fn user_ask_rule() -> Rule {
    Rule {
        preset: false,
        narrow_only: false,
        permission: "thread_close".into(),
        pattern: "*".into(),
        action: Action::Ask,
    }
}
fn preset_with_layer(
    rules: Ruleset,
    name: PermissionPresetName,
    layer: PermissionPresetLayer,
) -> PermissionService {
    PermissionService::with_preset(
        rules,
        vec![],
        PermissionEventEmitter::default(),
        Some(ActivePermissionPreset { name, layer }),
    )
}
fn thread_request() -> Request {
    Request::new(
        "req-1".into(),
        "s".into(),
        "thread_close".into(),
        vec!["t-1".into()],
        vec![],
        Default::default(),
    )
}
async fn prompted(rules: Ruleset) -> bool {
    let emitter = PermissionEventEmitter::default();
    let asked = Arc::new(Mutex::new(false));
    let asked_flag = Arc::clone(&asked);
    let _subscription = emitter.on_asked(move |_pending| {
        *asked_flag
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
    });
    let mut service = PermissionService::with_preset(
        rules,
        vec![],
        emitter,
        Some(ActivePermissionPreset {
            name: PermissionPresetName::Workspace,
            layer: PermissionPresetLayer::Global,
        }),
    );
    {
        // An ask nobody answers never settles: one poll is enough to see whether the request was put to the user.
        let pending = service.ask_with(
            thread_request(),
            AskOptions {
                auto_approve_ask: true,
                ..Default::default()
            },
        );
        let mut pending = std::pin::pin!(pending);
        let _ = pending
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()));
    }
    let prompted = *asked
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if prompted {
        service.reply(ReplyInput {
            request_id: "req-1".into(),
            reply: Reply::Reject,
            message: None,
            refusal: None,
            always: None,
        });
    }
    prompted
}
fn dispatch_action(rules: Ruleset) -> Action {
    let session: Arc<dyn SessionManager> = Arc::new(TestSession("ask-user-rule".into()));
    let ctx = context(session, std::path::Path::new("/"));
    let service = preset_with_layer(
        rules,
        PermissionPresetName::Workspace,
        PermissionPresetLayer::Global,
    );
    let requests = vec![PermissionRequest {
        permission: "thread_close".into(),
        patterns: vec!["t-1".into()],
        always: vec![],
        original_paths: None,
        rule_aliases: None,
        auto_approve_ask: true,
        wider_always: None,
        executed: None,
    }];
    decide_dispatch_policy(&service, false, &requests, &ctx).action
}
fn decide_action(
    rules: Ruleset,
    preset: Option<ActivePermissionPreset>,
    permission: &str,
    pattern: &str,
    options: &DecisionOptions,
) -> Action {
    let service =
        PermissionService::with_preset(rules, vec![], PermissionEventEmitter::default(), preset);
    service.decide(permission, pattern, options).action
}

#[tokio::test]
async fn tool_call_user_ask_still_prompts() {
    let mut rules = rules_for_preset(PermissionPresetName::Workspace);
    rules.push(user_ask_rule());
    assert!(prompted(rules).await);
}
#[tokio::test]
async fn tool_call_preset_blanket_ask_is_approved() {
    assert!(!prompted(rules_for_preset(PermissionPresetName::Workspace)).await);
}
#[test]
fn dispatch_user_ask_still_asks() {
    let mut rules = rules_for_preset(PermissionPresetName::Workspace);
    rules.push(user_ask_rule());
    assert_eq!(dispatch_action(rules), Action::Ask);
}
#[test]
fn dispatch_preset_blanket_ask_is_approved() {
    assert_eq!(
        dispatch_action(rules_for_preset(PermissionPresetName::Workspace)),
        Action::Allow
    );
}
#[test]
fn a_user_rule_with_a_preset_rules_value_still_prompts() {
    // A settings rule identical in value to the workspace blanket ask is still a user's rule (senpi#6918):
    // provenance decides, so autoApproveAsk must not approve it.
    let mut rules = rules_for_preset(PermissionPresetName::Workspace);
    rules.push(Rule {
        preset: false,
        narrow_only: false,
        permission: "*".into(),
        pattern: "*".into(),
        action: Action::Ask,
    });
    let action = decide_action(
        rules,
        Some(ActivePermissionPreset {
            name: PermissionPresetName::Workspace,
            layer: PermissionPresetLayer::Global,
        }),
        "thread_close",
        "t-1",
        &DecisionOptions {
            auto_approve_ask: true,
            ..Default::default()
        },
    );
    assert_eq!(action, Action::Ask);
}
#[test]
fn later_preset_layer_does_not_silence_user_ask() {
    let mut rules = vec![user_ask_rule()];
    rules.extend(rules_for_preset(PermissionPresetName::FullAccess));
    let action = decide_action(
        rules,
        Some(ActivePermissionPreset {
            name: PermissionPresetName::FullAccess,
            layer: PermissionPresetLayer::Project,
        }),
        "thread_close",
        "t-1",
        &DecisionOptions {
            auto_approve_ask: true,
            ..Default::default()
        },
    );
    assert_eq!(action, Action::Ask);
}
#[test]
fn ask_and_dispatch_decide_a_user_allow_the_same_way_under_auto() {
    let mut rules = rules_for_preset(PermissionPresetName::Auto);
    rules.push(Rule {
        preset: false,
        narrow_only: false,
        permission: "thread_close".into(),
        pattern: "*".into(),
        action: Action::Allow,
    });
    let mut service = PermissionService::with_preset(
        rules,
        vec![],
        PermissionEventEmitter::default(),
        Some(ActivePermissionPreset {
            name: PermissionPresetName::Auto,
            layer: PermissionPresetLayer::Global,
        }),
    );
    let dispatched = service
        .decide(
            "thread_close",
            "t-1",
            &DecisionOptions {
                preset_bound: true,
                ..Default::default()
            },
        )
        .action;
    let asked = service.ask_with(
        thread_request(),
        AskOptions {
            preset_bound: true,
            ..Default::default()
        },
    );
    let mut asked = std::pin::pin!(asked);
    let settled = asked
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
        .is_ready();
    assert_eq!(dispatched, Action::Ask);
    assert!(!settled, "the ask path puts the same question to the user");
    let allowed = service.ask_with(
        thread_request(),
        AskOptions {
            preset_bound: true,
            approve_blanket_ask: true,
            ..Default::default()
        },
    );
    let mut allowed = std::pin::pin!(allowed);
    assert!(
        allowed
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_ready(),
        "the auto allowlist approves the preset's own ask on the ask path too"
    );
}
#[test]
fn later_deny_beats_user_ask() {
    let mut rules = vec![user_ask_rule()];
    rules.push(Rule {
        preset: false,
        narrow_only: false,
        permission: "thread_close".into(),
        pattern: "*".into(),
        action: Action::Deny,
    });
    let action = decide_action(
        rules,
        Some(ActivePermissionPreset {
            name: PermissionPresetName::Workspace,
            layer: PermissionPresetLayer::Global,
        }),
        "thread_close",
        "t-1",
        &DecisionOptions::default(),
    );
    assert_eq!(action, Action::Deny);
}
/// senpi#6825: full access answers a settings/CLI ask only when the person chose it and no preset is bound.
#[test]
fn full_access_answers_asks_requires_a_person_chosen_layer_and_no_preset_bound() {
    let free = DecisionOptions::default();
    for layer in [
        PermissionPresetLayer::Cli,
        PermissionPresetLayer::Global,
        PermissionPresetLayer::Default,
    ] {
        assert!(
            full_access_answers_asks(Some(PermissionPresetName::FullAccess), layer, &free),
            "{layer:?}"
        );
    }
    assert!(!full_access_answers_asks(
        Some(PermissionPresetName::FullAccess),
        PermissionPresetLayer::Project,
        &free
    ));
    assert!(!full_access_answers_asks(
        Some(PermissionPresetName::Workspace),
        PermissionPresetLayer::Cli,
        &free
    ));
    assert!(!full_access_answers_asks(
        None,
        PermissionPresetLayer::Default,
        &free
    ));
    let bound = DecisionOptions {
        preset_bound: true,
        ..Default::default()
    };
    assert!(!full_access_answers_asks(
        Some(PermissionPresetName::FullAccess),
        PermissionPresetLayer::Cli,
        &bound
    ));
}
#[test]
fn full_access_collapses_user_ask_only_when_user_chose_it() {
    let mut rules = vec![user_ask_rule()];
    rules.extend(rules_for_preset(PermissionPresetName::FullAccess));
    for (layer, expected) in [
        (PermissionPresetLayer::Cli, Action::Allow),
        (PermissionPresetLayer::Global, Action::Allow),
        (PermissionPresetLayer::Default, Action::Allow),
        (PermissionPresetLayer::Project, Action::Ask),
    ] {
        let action = decide_action(
            rules.clone(),
            Some(ActivePermissionPreset {
                name: PermissionPresetName::FullAccess,
                layer,
            }),
            "thread_close",
            "t-1",
            &DecisionOptions::default(),
        );
        assert_eq!(action, expected, "layer {layer:?}");
    }
}
#[test]
fn missing_preset_layer_never_collapses_user_ask() {
    let mut rules = vec![user_ask_rule()];
    rules.extend(rules_for_preset(PermissionPresetName::FullAccess));
    let action = decide_action(
        rules,
        None,
        "thread_close",
        "t-1",
        &DecisionOptions::default(),
    );
    assert_eq!(action, Action::Ask);
}
