pub mod timeout;
pub use timeout::*;

use maho_ext_api::{
    BeforeAgentStartEventResult, EventKind, EventResult, Extension, ExtensionApi, ExtensionEvent,
    ExtensionHandlerOptions,
};
use std::sync::{Arc, Mutex};

pub struct BashTimeout;
impl Extension for BashTimeout {
    fn register(&self, api: &mut ExtensionApi) {
        let defaults = resolve_bash_timeout_defaults(
            std::env::var("PI_BASH_DEFAULT_TIMEOUT_SECONDS")
                .ok()
                .as_deref(),
            std::env::var("PI_BASH_MAX_TIMEOUT_SECONDS").ok().as_deref(),
        );
        api.on_with_options(
            EventKind::ToolCall,
            Arc::new(move |event, _ctx| {
                Box::pin(async move {
                    if let ExtensionEvent::ToolCall(call) = event
                        && call.tool_name == "bash"
                    {
                        call.input = apply_bash_timeout(&call.input, defaults);
                    }
                    Ok(EventResult::None)
                })
            }),
            ExtensionHandlerOptions {
                tools: Some(&["bash"]),
                ..Default::default()
            },
        );
        // The handler asks the session's own tool list which `bash` it carries (senpi#5345).
        let live = Arc::new(Mutex::new(ExtensionApi::new(
            api.registered.clone(),
            api.profile.clone(),
            api.events.clone(),
            api.runtime.clone(),
        )));
        api.on(
            EventKind::BeforeAgentStart,
            Arc::new(move |event, ctx| {
                let live = live.clone();
                Box::pin(async move {
                    let ExtensionEvent::BeforeAgentStart(event) = event else {
                        return Ok(EventResult::None);
                    };
                    // The terminal extension flips its own section to `tool.bash` when eval is
                    // registered; this policy must use the same callable form, or it advertises a
                    // top-level tool the session withholds.
                    let eval_only = event
                        .system_prompt_options
                        .tools
                        .iter()
                        .any(|tool| tool == "eval");
                    // A session with no `bash` tool has nothing this policy can describe. A host that exposes
                    // only the handler surface (no tool list) keeps the policy, as the terminal section does.
                    let tools = live
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get_all_tools()
                        .ok();
                    let bash = tools
                        .as_ref()
                        .and_then(|tools| tools.iter().find(|tool| tool.name == "bash"));
                    // Core bash has no foreground window: its commands run to the applied deadline.
                    let core_bash = bash.is_some_and(|tool| {
                        tool.parameters == maho_tools::bash::core_bash_parameters()
                    });
                    // A trimmed sections view carries no terminal section: core bash still gets its
                    // one-line deadline note, and no other bash gets any policy there (senpi#5345).
                    // The prompt options' tool list is the view; `bash` absent there means not full.
                    let full_sections = event
                        .system_prompt_options
                        .tools
                        .iter()
                        .any(|tool| tool == "bash");
                    if !full_sections {
                        // No tool list exposed (handler-only host): the terminal section keeps its
                        // policy there (Unknown below), so the trimmed view does too.
                        if tools.is_none() {
                            return Ok(EventResult::BeforeAgentStart(
                                BeforeAgentStartEventResult {
                                    system_prompt: Some(format!(
                                        "{}{}",
                                        event.system_prompt,
                                        build_bash_timeout_prompt(defaults, Some(60.), eval_only)
                                    )),
                                    ..Default::default()
                                },
                            ));
                        }
                        if !core_bash {
                            return Ok(EventResult::None);
                        }
                        return Ok(EventResult::BeforeAgentStart(BeforeAgentStartEventResult {
                            system_prompt: Some(format!(
                                "{}{}",
                                event.system_prompt,
                                core_bash_deadline_note(defaults)
                            )),
                            ..Default::default()
                        }));
                    }
                    if maho_ext_anthropic_bash::is_anthropic_bash_enabled()
                        && ctx
                            .model
                            .as_ref()
                            .is_some_and(|model| model.api == "anthropic-messages")
                    {
                        return Ok(EventResult::BeforeAgentStart(BeforeAgentStartEventResult {
                            system_prompt: Some(format!(
                                "{}{}",
                                event.system_prompt,
                                build_bash_timeout_prompt(defaults, None, eval_only)
                            )),
                            ..Default::default()
                        }));
                    }
                    let window = std::env::var("PI_BASH_FOREGROUND_SECONDS")
                        .ok()
                        .and_then(|value| value.parse::<f64>().ok())
                        .filter(|value| value.is_finite() && *value > 0.0)
                        .unwrap_or(60.0);
                    let kind = match (&tools, bash, core_bash) {
                        (Some(_), None, _) => BashToolKind::Missing,
                        (None, _, _) => BashToolKind::Unknown,
                        (_, _, true) => BashToolKind::Core,
                        _ => BashToolKind::Other {
                            foreground_window_seconds: window,
                        },
                    };
                    let Some(section) = bash_timeout_policy(kind, defaults, eval_only) else {
                        return Ok(EventResult::None);
                    };
                    Ok(EventResult::BeforeAgentStart(BeforeAgentStartEventResult {
                        system_prompt: Some(format!("{}{}", event.system_prompt, section)),
                        ..Default::default()
                    }))
                })
            }),
        );
    }
}
