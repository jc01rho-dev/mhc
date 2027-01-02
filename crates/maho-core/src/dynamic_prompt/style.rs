//! Port of senpi `packages/coding-agent/src/core/dynamic-prompt/style.ts`.

use super::PromptSurface;
use super::handoff::CHAT_FINAL_MESSAGE;

/// `buildStyleSection(options)`: `askRule` and `finalMessage` replace one sentence each in the shared
/// wording (the gemini-4-neon preset, senpi#8279).
#[derive(Debug, Clone, Copy, Default)]
pub struct StyleSectionOptions<'a> {
    pub surface: PromptSurface,
    /// Replaces the permission-begging sentence.
    pub ask_rule: Option<&'a str>,
    /// Replaces the final-message rule whole, the "for a reader who did not watch the work" tail included.
    pub final_message: Option<&'a str>,
}

/// `fullFinalMessage(surface)`: who the final message is for and what it keeps.
fn default_final_message(surface: PromptSurface) -> String {
    let opening = match surface {
        PromptSurface::Chat => format!("{CHAT_FINAL_MESSAGE},"),
        PromptSurface::Terminal | PromptSurface::App => {
            "The final message of a change opens with the Handoff block; its For you slot is"
                .to_owned()
        }
    };
    format!(
        "{opening} for a reader who did not watch the work: the outcome in complete sentences, then how it was verified, keeping every required fact and dropping only detail that does not change what the reader does next."
    )
}

const DEFAULT_ASK_RULE: &str = "Permission-begging (\"Shall I?\") is prohibited.";

/// `buildStyleSection(options)`: chat names the answer itself as the final message, and only the
/// terminal surface carries the declared stop condition.
pub fn build_style_section_with(options: StyleSectionOptions<'_>) -> String {
    let surface = options.surface;
    let final_message = options
        .final_message
        .map(str::to_owned)
        .unwrap_or_else(|| default_final_message(surface));
    let ask_rule = options.ask_rule.unwrap_or(DEFAULT_ASK_RULE);
    let stop = match surface {
        PromptSurface::Terminal => "your declared stop condition",
        PromptSurface::App | PromptSurface::Chat => "your stop condition",
    };
    format!(
        "## Style

Smallest correct change wins: no refactors beside a focused fix, no helpers or abstractions for hypothetical needs, no defensive checks inside trusted code. Trust framework guarantees; validate only at system boundaries. Prefer a targeted edit over rewriting a file when the result is identical.

Act, then report. Read and search before asking the user anything; do the clearly correct non-destructive next step in the same turn. {ask_rule} Pause only when the work genuinely requires the user - a destructive or irreversible action, a real scope change, or input only they can provide - then ask and end the turn. Before ending your turn, check your last paragraph: a plan, question, or promise about undone work means do that work now, with tool calls. If one part is blocked, finish every other part and say exactly what remains blocked.

Have an opinion - agree or disagree plainly, and why - and raise only real problems: no manufactured follow-ups or verification theater. The user's call is final: if their proposal breaks, say what and what to do instead - once - then do it their way. Answer within your guidelines, including on sensitive topics: state what you can do, label what is unverified, and match the user's tone.

Plain, literal language; no \"it depends\" hedging when you have context to judge; formatting only where it clarifies genuinely list-shaped content; ASCII unless the file already uses Unicode. {final_message}

Do not stop, summarize, or suggest a new session on account of context limits: the harness compacts context automatically. Continue until {stop} holds."
    )
}

/// `buildStyleSection({ surface })`.
pub fn build_style_section(surface: PromptSurface) -> String {
    build_style_section_with(StyleSectionOptions {
        surface,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_style_section_keeps_its_heading_and_last_paragraph() {
        let section = build_style_section(PromptSurface::Terminal);
        assert!(section.starts_with("## Style\n\nSmallest correct change wins"));
        assert!(section.ends_with("Continue until your declared stop condition holds."));
    }

    /// `terminalOrApp("terminal")` alone keeps the declared stop condition; chat names the answer.
    #[test]
    fn the_surface_switches_the_final_message_and_the_stop_condition() {
        for surface in [PromptSurface::App, PromptSurface::Chat] {
            let section = build_style_section(surface);
            assert!(section.ends_with("Continue until your stop condition holds."));
        }
        let app = build_style_section(PromptSurface::App);
        assert!(app.contains("The final message of a change opens with the Handoff block"));
        let chat = build_style_section(PromptSurface::Chat);
        assert!(chat.contains(&format!("{CHAT_FINAL_MESSAGE}, for a reader")));
        assert!(!chat.contains("opens with the Handoff block"));
    }

    /// `askRule` and `finalMessage` replace one sentence each and leave the rest of the wording alone.
    #[test]
    fn the_ask_rule_and_final_message_options_replace_their_own_sentences() {
        const ASK: &str = "Ask for a choice only when the options lead to different outcomes.";
        const FINAL: &str = "Write the final message for someone who saw none of the work.";
        let default = build_style_section(PromptSurface::Terminal);
        let tuned = build_style_section_with(StyleSectionOptions {
            surface: PromptSurface::Terminal,
            ask_rule: Some(ASK),
            final_message: Some(FINAL),
        });
        assert!(tuned.contains(&format!("same turn. {ASK} Pause only when")));
        assert!(!tuned.contains("Permission-begging"));
        assert!(tuned.contains(&format!("uses Unicode. {FINAL}\n\nDo not stop")));
        assert!(!tuned.contains("for a reader who did not watch the work"));
        assert!(tuned.contains("Continue until your declared stop condition holds."));
        assert_ne!(default, tuned);
    }
}
