//! Port of omo-senpi `components/js-kernel-guard/no-eval-guidance.ts`.
//!
//! Skills and tool descriptions name eval-only tools as `tool.<name>()` in an eval cell. Senpi offers
//! those tools directly in a session without `eval`, and only there. The kernel guard is one of them,
//! so it marks such a session.

use maho_ext_api::BeforeAgentStartEvent;

pub const JS_KERNEL_GUARD_TOOL_NAME: &str = "js_kernel_guard";

pub const NO_EVAL: &str = "This session has no eval tool. Where instructions say tool.<name>(...), call that tool directly by its name. Do not run a skill's cell code another way, such as through bash; if a step needs a cell, say so.";

/// Appends the guidance once when this session lists `js_kernel_guard` directly and has no `eval`
/// tool. `None` leaves the system prompt unchanged.
pub fn append_no_eval_guidance(event: &BeforeAgentStartEvent) -> Option<String> {
    let tools = &event.system_prompt_options.tools;
    if !tools.iter().any(|tool| tool == JS_KERNEL_GUARD_TOOL_NAME)
        || tools.iter().any(|tool| tool == "eval")
        || event.system_prompt.contains(NO_EVAL)
    {
        return None;
    }
    Some(format!("{}\n\n{NO_EVAL}", event.system_prompt))
}
