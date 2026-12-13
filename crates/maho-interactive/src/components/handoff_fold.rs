//! Port of senpi `packages/coding-agent/src/modes/interactive/components/handoff-fold.ts`.
//!
//! Finds the handoff block (`Ask: ... - wanted: ... For you: ... Now: ... Next: ...`, or the GPT
//! presets' `... You need: ... Now: ... Next: ...`) in an assistant text so the transcript can fold
//! its bookkeeping into one muted line (senpi#3323). The labels stay English by prompt contract,
//! so they are matched literally; the slot contents are any language.
//!
//! The parsing itself lives in `maho-rpc::handoff_blocks` (senpi#4077): maho-interactive already
//! depends on maho-rpc, so parsing there cannot be reused back here without a dependency cycle.
//! This module re-exports it so the fold's call sites stay unchanged.

pub use maho_rpc::handoff_blocks::{AssistantTextSegment, HandoffSegment, split_handoff_blocks};
#[cfg(test)]
mod tests {
    //! Port of the `splitHandoffBlocks` cases of senpi `assistant-message-handoff-fold.test.ts`.

    use super::*;

    const BLOCK: &str = "Ask: fix the login redirect - wanted: users land on the dashboard. For you: the redirect now reads the saved path; 12 tests pass. Now: Post milestones and report. Next: Open the PR.";
    const GPT_BLOCK: &str = "Redirect fixed and the login works for every user. You need: 3/3 done, no blockers. Now: Report the fix. Next: none.";

    fn text(text: &str) -> Vec<AssistantTextSegment> {
        vec![AssistantTextSegment::Text(text.to_string())]
    }

    fn handoff(segment: &AssistantTextSegment) -> &HandoffSegment {
        match segment {
            AssistantTextSegment::Handoff(handoff) => handoff,
            AssistantTextSegment::Text(text) => {
                panic!("expected a handoff block, got text {text:?}")
            }
        }
    }

    #[test]
    fn a_plain_answer_is_one_text_segment() {
        let input = "The function parses the header.\n\nNow: it also checks the length.";
        assert_eq!(split_handoff_blocks(input), text(input));
    }

    #[test]
    fn finds_the_block_and_its_slots_between_prose_paragraphs() {
        let segments = split_handoff_blocks(&format!("Intro line.\n\n{BLOCK}\n\nDetail after."));
        assert_eq!(segments.len(), 3);
        assert_eq!(
            segments[0],
            AssistantTextSegment::Text("Intro line.".to_string())
        );
        assert_eq!(
            segments[2],
            AssistantTextSegment::Text("Detail after.".to_string())
        );
        let block = handoff(&segments[1]);
        assert_eq!(
            block.answer.as_deref(),
            Some("the redirect now reads the saved path; 12 tests pass.")
        );
        assert_eq!(block.now.as_deref(), Some("Post milestones and report."));
        assert_eq!(block.next.as_deref(), Some("Open the PR."));
    }

    #[test]
    fn the_gpt_presets_block_keeps_its_outcome_sentence_as_the_answer() {
        let segments = split_handoff_blocks(GPT_BLOCK);
        let block = handoff(&segments[0]);
        assert_eq!(
            block.answer.as_deref(),
            Some("Redirect fixed and the login works for every user. 3/3 done, no blockers.")
        );
        assert_eq!(block.now.as_deref(), Some("Report the fix."));
        assert_eq!(block.next.as_deref(), Some("none."));
    }

    #[test]
    fn prose_that_only_uses_the_labels_stays_text() {
        for input in [
            "You need: Node 22. Now: run install. Next: run tests.",
            "Setup is short. Next: run tests. Now: run install. You need: Node 22.",
            "For you: a gift. Now: open it. Next: say thanks.",
            "Ask: nothing. Now: rest. Next: sleep.",
        ] {
            assert_eq!(split_handoff_blocks(input), text(input), "{input}");
        }
    }

    #[test]
    fn a_for_you_that_opens_with_a_bullet_list_keeps_its_markers() {
        let input = "Ask: tidy up - wanted: clean tree. For you:\n- removed the temp dir\n- kept the worktree\nNow: none. Next: none.";
        let segments = split_handoff_blocks(input);
        assert_eq!(
            handoff(&segments[0]).answer.as_deref(),
            Some("- removed the temp dir\n- kept the worktree")
        );
    }

    #[test]
    fn a_block_still_streaming_stays_text_until_next_arrives() {
        let partial = "Ask: fix it - wanted: fixed. For you: done. Now: a.";
        assert_eq!(split_handoff_blocks(partial), text(partial));
    }

    #[test]
    fn a_block_inside_a_code_fence_stays_text() {
        let input = format!("```\n{BLOCK}\n```");
        assert_eq!(split_handoff_blocks(&input), text(&input));
    }
}
