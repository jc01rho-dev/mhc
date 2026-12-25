//! Port of `dynamic-prompt/handoff.ts`.
use super::{PromptSurface, SharedSections};

pub const HANDOFF_LANGUAGE_RULE: &str = "Keep the labels Ask, wanted, For you, Now, and Next exactly as written; write everything else - the routing line, slot contents, todo labels, and the reply itself - in the user's language (the one their instructions name, else the one they write in), with Now and Next repeating the todo labels verbatim.";
pub const FULL_HANDOFF_LANGUAGE_RULE: &str = HANDOFF_LANGUAGE_RULE;

pub const FULL_HANDOFF_LABEL_RULE: &str = "Keep the labels Ask, wanted, For you, Now, and Next exactly as written, with Now and Next repeating the todo labels verbatim.";

pub const REPLY_LANGUAGE_RULE_TERMINAL: &str = "Write every reply in the user's language (the one their instructions name, else the one they write in), the routing line, handoff slots, and todo labels included; only the handoff labels stay as written.";
pub const REPLY_LANGUAGE_RULE_APP: &str = "Write every reply in the user's language (the one their instructions name, else the one they write in), handoff slots and todo labels included; only the handoff labels stay as written.";

pub const fn reply_language_rule(surface: PromptSurface) -> &'static str {
    match surface {
        PromptSurface::Terminal => REPLY_LANGUAGE_RULE_TERMINAL,
        PromptSurface::App | PromptSurface::Chat => REPLY_LANGUAGE_RULE_APP,
    }
}

/// The app surface has no routing line, so its language rule drops that clause; kept as the same
/// derivation upstream uses so the two rules cannot drift apart.
fn app_handoff_language_rule() -> String {
    HANDOFF_LANGUAGE_RULE.replace("the routing line, ", "")
}

const HANDOFF_MOMENTS_TERMINAL: &str = "A handoff is a multi-task todo list's creation (in the message that creates it, after the routing line, or the next one), each todo phase change, a blocker or plan change, and the end of a turn that changed something; the routing line is not one, and an answer stays an answer, even after tool calls.";
const HANDOFF_MOMENTS_APP: &str = "A handoff is a multi-task todo list's creation (in the message that creates it or the next one), each todo phase change, a blocker or plan change, and the end of a turn that changed something; an answer stays an answer, even after tool calls.";

pub const CHAT_REPLY_RULE: &str = "Each reply is posted as a chat message to the people in the conversation. Write the answer itself in their language, with no status block, todo labels, or progress ledger; the plan and its progress live in the todo tool only.";

/// `## Replies` section rendered in place of the handoff block on `chat`.
pub fn chat_replies_section() -> String {
    format!("## Replies\n\n{CHAT_REPLY_RULE}")
}

pub const CHAT_FINAL_MESSAGE: &str = "The final message is the answer itself";

/// The `"on-change"` brief-update rule (Claude Opus 5.6, senpi#9393).
const ON_CHANGE_UPDATE_RULE: &str = "Between handoffs, write one line when a finding changes the picture or you launch something slow.";

/// `briefUpdatesBetweenHandoffs`: no narration between handoffs, the every-wave brief update
/// (Claude Fable 5.1/5.2 and Claude Opus 5.5, senpi#2681 / senpi#7113), or the `"on-change"` line
/// (Claude Opus 5.6, senpi#9393).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BriefUpdatesBetweenHandoffs {
    #[default]
    Off,
    EveryWave,
    OnChange,
}

/// `HandoffSectionOptions`.
#[derive(Debug, Clone, Copy, Default)]
pub struct HandoffSectionOptions {
    /// The caller's core already states a text-only turn-end rule ("check your last paragraph"),
    /// so the block drops its own "a Next with nothing after it is a defect" clause instead of
    /// stating that rule twice.
    pub turn_end_rule_stated_elsewhere: bool,
    /// The caller's core states the reply language in its Style section (`reply_language_rule`), so the block
    /// keeps only the label half of its language rule (senpi#7113 / senpi#7114).
    pub language_rule_stated_elsewhere: bool,
    /// The model under-reports during long tool chains by default (Claude Fable 5.1 guide, "Ask for
    /// user-facing progress updates": remove narration-suppressing lines, then say when user-facing
    /// text is wanted and what each update contains), so the quiet-between-handoffs sentence becomes
    /// a brief-update instruction naming the moment and the shape. Rendered only by the Claude Fable
    /// 5.1 preset (senpi#2681). `OnChange` asks for the line only when a finding changes the picture
    /// or something slow starts (Claude Opus 5.6, senpi#9393).
    pub brief_updates_between_handoffs: BriefUpdatesBetweenHandoffs,
    /// The app surface has no routing line, so the block stops referring to one; chat has no block at all.
    pub surface: PromptSurface,
    pub shared_sections: Option<SharedSections>,
}

pub fn build_handoff_section(options: HandoffSectionOptions) -> String {
    let surface = options.surface;
    if surface == PromptSurface::Chat {
        return chat_replies_section();
    }
    let next_rule = if options.turn_end_rule_stated_elsewhere {
        "The Next you name is executed in this same response with tool calls."
    } else {
        "The Next you name is executed in this same response with tool calls; a Next with nothing after it is a defect."
    };
    let between_rule = match options.brief_updates_between_handoffs {
        BriefUpdatesBetweenHandoffs::OnChange => ON_CHANGE_UPDATE_RULE,
        BriefUpdatesBetweenHandoffs::EveryWave => {
            "Between handoffs, after each tool wave that changes what you know, write one line of reply text: what you found, then `Now: [task]. Next: [task].`"
        }
        BriefUpdatesBetweenHandoffs::Off => "Between handoffs, work without narration.",
    };
    let moment = if surface == PromptSurface::App {
        HANDOFF_MOMENTS_APP
    } else {
        HANDOFF_MOMENTS_TERMINAL
    };
    let language_rule = if options.language_rule_stated_elsewhere {
        FULL_HANDOFF_LABEL_RULE.to_owned()
    } else if surface == PromptSurface::App {
        app_handoff_language_rule()
    } else {
        HANDOFF_LANGUAGE_RULE.to_owned()
    };
    format!(
        "## Handoff\n\n{moment} Before writing one, weigh what the user originally asked for and what they would want to know right now; then state it in one short block:\n\nAsk: [the user's original request] - wanted: [the outcome they asked for]. For you: [what they need to know now - ledger N/M done, findings, blockers]. Now: [the todo task in progress]. Next: [the next open task].\n\n{language_rule} {next_rule} {between_rule}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_rendering_respects_each_prompt_surface() {
        let terminal = build_handoff_section(HandoffSectionOptions {
            turn_end_rule_stated_elsewhere: true,
            ..Default::default()
        });
        let app = build_handoff_section(HandoffSectionOptions {
            turn_end_rule_stated_elsewhere: true,
            surface: PromptSurface::App,
            ..Default::default()
        });
        let chat = build_handoff_section(HandoffSectionOptions {
            surface: PromptSurface::Chat,
            ..Default::default()
        });
        assert!(terminal.contains("after the routing line"));
        assert!(app.contains("Between handoffs"));
        assert!(!app.contains("routing line"));
        assert!(chat.starts_with("## Replies"));
        assert!(!chat.contains("Ask:"));
    }

    /// senpi#2681: only the preset that opts in gets the brief-update sentence, and it replaces
    /// the quiet-between-handoffs rule rather than joining it.
    #[test]
    fn brief_updates_between_handoffs_is_opt_in() {
        let quiet = build_handoff_section(HandoffSectionOptions::default());
        let brief = build_handoff_section(HandoffSectionOptions {
            brief_updates_between_handoffs: BriefUpdatesBetweenHandoffs::EveryWave,
            ..Default::default()
        });
        assert_ne!(quiet, brief);
        assert_eq!(brief.matches("Between handoffs").count(), 1);
        assert_eq!(quiet.matches("Between handoffs").count(), 1);
        assert!(!quiet.contains("Now: [task]. Next: [task]."));
        assert!(brief.contains("`Now: [task]. Next: [task].`"));
    }

    /// Claude Opus 5.6 (senpi#9393): `"on-change"` replaces both the quiet rule and the every-wave
    /// brief update with the one-line rule for a finding or a slow launch.
    #[test]
    fn on_change_brief_updates_replace_the_every_wave_rule() {
        let every_wave = build_handoff_section(HandoffSectionOptions {
            brief_updates_between_handoffs: BriefUpdatesBetweenHandoffs::EveryWave,
            ..Default::default()
        });
        let on_change = build_handoff_section(HandoffSectionOptions {
            brief_updates_between_handoffs: BriefUpdatesBetweenHandoffs::OnChange,
            ..Default::default()
        });
        assert_eq!(
            on_change
                .matches(
                    "Between handoffs, write one line when a finding changes the picture or you launch something slow."
                )
                .count(),
            1
        );
        assert_eq!(on_change.matches("Between handoffs").count(), 1);
        assert!(!on_change.contains("Now: [task]. Next: [task]."));
        assert!(!on_change.contains("work without narration"));
        assert_ne!(every_wave, on_change);
    }
}
