//! Port of senpi `packages/coding-agent/src/core/extensions/builtin/prompt-preset/gemini-4-neon.ts`
//! (senpi#8279).
//!
//! 2026-12-29. Evidence: 272 local sessions (34,140 Neon turns) on the default prompt, read against the
//! Opus 5.5 and 5.6 turns recorded in the same session files, plus Google's Gemini 4 Neon developer guide, the
//! "engineer agentic prompts" guide and "Prompt design strategies". Google publishes no Neon prompting guide.
//! The way Neon works needed no change: 47.5% of its tool messages in coding turns carried parallel calls
//! and it re-read 0.4% of files, so Working the Task, Verification and Hard Limits are the shared text and
//! Argon's eval paragraph is not used. What readers struggled with is how it reports, so the changes are:
//! - Shared sections render in full wording (contract.ts): the terse wording is the style its replies echoed.
//!   This link is a hypothesis, not a measured cause.
//! - Intent Gate (terminal): the English template is replaced by a two-clause line in the user's language. The
//!   template drew a 303-character median line, and 62 of 308 Korean asks got an English opening. The Neon
//!   guide also advises against loose text before a tool call, so the line is short and skipped for notices.
//! - Handoff: progress only. Of the replies that ended with Now, 52.9% filled it with "no task remains",
//!   which the todo tool's closing cue asked for; the `progress-block` cue kind changes that cue with it.
//! - Style: 26.0% of the replies to a person named internal handles (call, monitor and task ids) against 2.7%
//!   and 0.5% on Opus 5.5 and 5.6, and some answers to "fix this" stopped at the cause and offered a choice.
//! - Search grounding and the `gemini` workstation wording are Argon's.
//!
//! Thinking depth is a setting (the guide's default is high), so the prompt never asks for it.
//! The wording has not been A/B tested on the live model.

use crate::gemini_4_argon::GEMINI_4_SEARCH_GROUNDING;
use maho_core::dynamic_prompt::{
    PromptSurface,
    build::{
        BuildDynamicSystemPromptOptions, DynamicPromptCoreContext, build_dynamic_system_prompt,
    },
    handoff::{HandoffSectionOptions, build_handoff_section, reply_language_rule},
    identity::build_identity_section,
    intent_gate::build_intent_gate_with,
    policies::build_policies_section,
    style::{StyleSectionOptions, build_style_section_with},
    verification::build_verification_section,
    working_task::build_working_task_section,
    workstation::WorkstationDialect,
};

pub const GEMINI_4_NEON_TERMINAL_ROUTING: &str = "Open a turn that starts new work with one line of at most two short clauses, in the user's language: what you will do, and the observable result that ends the turn. The tool calls that start the work follow in the same response. Write no such line for a notice or for a message that needs no work.\n\nOnly the user's explicit request commits you to implementation. Once the result you named holds, deliver the final message and stop. Never surface other prompt scaffolding (\"Step 0\", \"Thinking level\", XML tool-call examples) in user-facing output.";

/// The slots stay one paragraph with these labels, which `core/handoff-block.ts` parses.
pub const GEMINI_4_NEON_PROGRESS_HANDOFF: &str = "## Handoff\n\nA handoff is for someone following work that is still open. Write one when you create a multi-task todo list (in that message or the next one), at each todo phase change, and at a blocker or plan change. Give each slot its own line, with no blank line between them:\n\nAsk: [the user's original request] - wanted: [the outcome they asked for].\nFor you: [what they need to know now - ledger N/M done, findings, blockers].\nNow: [the todo task in progress].\nNext: [the next open task].\n\nKeep Ask and wanted to twelve words each. After the first handoff, For you holds only what changed since the last one. Keep the labels exactly as written, with Now and Next repeating the todo labels verbatim. The Next you name is executed in this same response with tool calls; a Next with nothing after it is a defect. Between handoffs, work without narration.\n\nOnce every task is closed, write no handoff: the final message is the result itself.";

pub const GEMINI_4_NEON_ASK_RULE: &str = "Permission-begging (\"Shall I?\") is prohibited: when the user asked for a fix, finding the cause is not the end, so fix it in the same turn, and offer a choice only when the options lead to different outcomes.";

pub const GEMINI_4_NEON_FINAL_MESSAGE: &str = "Write the final message for someone who saw none of the work: what happened and what it means for them, in plain sentences, then how it was verified. Keep every fact they need and drop only detail that does not change what they do next. Name things by what they are (\"the staging deploy\"), never by internal handles such as call, monitor, or task ids; give a commit, PR, or link only when the reader will use it. State results flatly, without exclamation marks or praise for your own work, and leave out progress on other work the request did not ask about. If a background job is still running, say in one sentence what the user will get when it ends.";

fn build_gemini4_neon_core(context: &DynamicPromptCoreContext) -> String {
    let surface = context.surface;
    let final_message = if surface == PromptSurface::Chat {
        GEMINI_4_NEON_FINAL_MESSAGE.to_owned()
    } else {
        format!(
            "{GEMINI_4_NEON_FINAL_MESSAGE} {}",
            reply_language_rule(surface)
        )
    };
    let handoff = if surface == PromptSurface::Chat {
        build_handoff_section(HandoffSectionOptions {
            surface,
            shared_sections: Some(context.shared_sections),
            ..Default::default()
        })
    } else {
        GEMINI_4_NEON_PROGRESS_HANDOFF.to_owned()
    };
    let mut sections: Vec<String> = vec![
        build_identity_section(),
        build_intent_gate_with(
            &context.tools,
            surface,
            Some(GEMINI_4_NEON_TERMINAL_ROUTING),
        ),
        build_working_task_section(),
        build_verification_section(surface),
    ];
    if !context.tool_section.is_empty() {
        sections.push(context.tool_section.clone());
    }
    sections.extend([
        build_policies_section(),
        handoff,
        build_style_section_with(StyleSectionOptions {
            surface,
            ask_rule: Some(GEMINI_4_NEON_ASK_RULE),
            final_message: Some(final_message.as_str()),
        }),
    ]);
    sections.join("\n\n")
}

pub fn build_gemini4_neon_prompt(mut options: BuildDynamicSystemPromptOptions<'_>) -> String {
    if options
        .selected_tools
        .iter()
        .any(|tool| tool == "web_search")
    {
        options.tuning_section = Some(GEMINI_4_SEARCH_GROUNDING.to_string());
    }
    options.core_prompt = Some(&build_gemini4_neon_core);
    options.workstation_dialect = Some(WorkstationDialect::Gemini);
    build_dynamic_system_prompt(&options)
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_core::dynamic_prompt::handoff::{
        REPLY_LANGUAGE_RULE_APP, REPLY_LANGUAGE_RULE_TERMINAL, chat_replies_section,
    };

    fn options(
        surface: PromptSurface,
        selected_tools: &[&str],
    ) -> BuildDynamicSystemPromptOptions<'static> {
        BuildDynamicSystemPromptOptions {
            cwd: "/synthetic-project".into(),
            selected_tools: selected_tools
                .iter()
                .map(|tool| (*tool).to_owned())
                .collect(),
            surface,
            ..Default::default()
        }
    }

    #[test]
    fn the_terminal_surface_replaces_the_routing_template_and_keeps_the_progress_handoff() {
        let prompt = build_gemini4_neon_prompt(options(PromptSurface::Terminal, &["read", "todo"]));
        assert!(prompt.contains(GEMINI_4_NEON_TERMINAL_ROUTING));
        assert!(!prompt.contains("I read this as"));
        assert!(prompt.contains(GEMINI_4_NEON_PROGRESS_HANDOFF));
        assert!(prompt.contains("write no handoff"));
        assert!(!prompt.contains("## Replies"));
        assert!(prompt.contains(&format!("{GEMINI_4_NEON_ASK_RULE} Pause only when")));
        assert!(prompt.contains(&format!(
            "{} {REPLY_LANGUAGE_RULE_TERMINAL}\n\nDo not stop",
            GEMINI_4_NEON_FINAL_MESSAGE
        )));
        assert!(!prompt.contains("Permission-begging (\"Shall I?\") is prohibited. Pause"));
    }

    #[test]
    fn the_app_surface_drops_the_terminal_routing_and_the_chat_surface_keeps_only_replies() {
        let app = build_gemini4_neon_prompt(options(PromptSurface::App, &["read"]));
        assert!(!app.contains(GEMINI_4_NEON_TERMINAL_ROUTING));
        assert!(app.contains("Only the user's explicit request commits you to implementation."));
        assert!(app.contains(GEMINI_4_NEON_PROGRESS_HANDOFF));
        assert!(app.contains(REPLY_LANGUAGE_RULE_APP));
        let chat = build_gemini4_neon_prompt(options(PromptSurface::Chat, &["read"]));
        assert!(!chat.contains(GEMINI_4_NEON_TERMINAL_ROUTING));
        assert!(!chat.contains("## Handoff"));
        assert!(chat.contains(&chat_replies_section()));
        assert!(chat.contains(&format!("{GEMINI_4_NEON_FINAL_MESSAGE}\n\nDo not stop")));
        assert!(!chat.contains(REPLY_LANGUAGE_RULE_TERMINAL));
    }

    #[test]
    fn search_grounding_renders_only_with_the_web_search_tool() {
        let with =
            build_gemini4_neon_prompt(options(PromptSurface::Terminal, &["read", "web_search"]));
        assert!(with.contains(GEMINI_4_SEARCH_GROUNDING));
        let without =
            build_gemini4_neon_prompt(options(PromptSurface::Terminal, &["read", "edit"]));
        assert!(!without.contains("## Search Grounding"));
    }

    #[test]
    fn the_prompt_uses_the_gemini_workstation_wording() {
        let prompt = build_gemini4_neon_prompt(options(PromptSurface::Terminal, &["read"]));
        assert!(
            prompt.contains(
                "Code you write may target another machine; code you run always runs here."
            )
        );
        assert!(!prompt.contains("EXECUTION HAPPENS HERE"));
    }
}
