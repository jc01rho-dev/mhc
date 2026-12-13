//! The finished handoff blocks of an assistant message's visible text parts (senpi#4077).
//! The block parsing itself lives with the fold that renders it; this reads the same blocks back from a
//! stored or streamed reply so the JSON and RPC records can carry them as `handoffs`.
use maho_ai::types::{AssistantMessage, ContentBlock, TextAudience};
use std::sync::LazyLock;

use regex::Regex;

/// One block; a slot the block leaves empty is absent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffBlock {
    /// `claude`: `Ask:` [`wanted:`] `For you:` `Now:` `Next:`; `gpt`: an outcome sentence, then
    /// `You need:` `Now:` `Next:`.
    pub shape: HandoffShape,
    /// The block exactly as written (one trimmed paragraph), shown when the fold is open.
    pub block: String,
    pub ask: Option<String>,
    pub wanted: Option<String>,
    pub for_you: Option<String>,
    /// GPT shape: the sentence before `You need:`.
    pub outcome: Option<String>,
    pub you_need: Option<String>,
    /// What the reader needs, kept as answer text while the block is folded.
    pub answer: Option<String>,
    pub now: Option<String>,
    pub next: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffShape {
    Claude,
    Gpt,
}

/// A block found in an assistant message, with the index of the text part that holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageHandoffBlock {
    pub block: HandoffBlock,
    pub content_index: usize,
}

fn from_segment(segment: HandoffSegment) -> HandoffBlock {
    // The shape is decided by the slots that only its form carries, not by which slot happens to be filled:
    // a Claude block that omits Ask/For you/wanted but keeps Now/Next is still the Claude form.
    let shape = if segment.outcome.is_some() || segment.you_need.is_some() {
        HandoffShape::Gpt
    } else {
        HandoffShape::Claude
    };
    HandoffBlock {
        shape,
        block: segment.block,
        ask: segment.ask,
        wanted: segment.wanted,
        for_you: segment.for_you,
        outcome: segment.outcome,
        you_need: segment.you_need,
        answer: segment.answer,
        now: segment.now,
        next: segment.next,
    }
}

/// The finished handoff blocks of an assistant message's visible text parts, in order; empty when it has none.
/// Model-only text never holds one a reader sees, so it is skipped (senpi#4077).
pub fn find_handoff_blocks(message: &AssistantMessage) -> Vec<MessageHandoffBlock> {
    let mut blocks = Vec::new();
    for (content_index, part) in message.content.iter().enumerate() {
        let ContentBlock::Text(text) = part else {
            continue;
        };
        if text.audience == Some(TextAudience::Model) {
            continue;
        }
        for segment in split_handoff_blocks(text.text.trim()) {
            if let AssistantTextSegment::Handoff(segment) = segment {
                blocks.push(MessageHandoffBlock {
                    block: from_segment(segment),
                    content_index,
                });
            }
        }
    }
    blocks
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffSegment {
    /// The block exactly as written, shown when the fold is open; one trimmed paragraph.
    pub block: String,
    /// `claude`: `Ask:` [`wanted:`] `For you:` `Now:` `Next:`.
    pub ask: Option<String>,
    pub wanted: Option<String>,
    pub for_you: Option<String>,
    /// GPT shape: the sentence before `You need:`.
    pub outcome: Option<String>,
    pub you_need: Option<String>,
    /// What the reader needs, kept as answer text while the block is folded: the `For you:` slot, or for the GPT
    /// shape the outcome followed by the `You need:` slot.
    pub answer: Option<String>,
    pub now: Option<String>,
    pub next: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssistantTextSegment {
    Text(String),
    Handoff(HandoffSegment),
}

static LABEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:\*{1,2})?\b(Ask|wanted|For you|You need|Now|Next)(?:\*{1,2})?\s*[:\x{FF1A}](?:\*{1,2})?")
        .expect("valid handoff label regex")
});
static TRAILING_DASH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+-$").expect("valid trailing dash regex"));
static PARAGRAPH_BREAK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\n[ \t]*\n").expect("valid paragraph regex"));
static FENCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*(?:```|~~~)").expect("valid fence regex"));

/// The two label sequences the prompts produce, matched exactly so a paragraph that merely uses
/// some of these words ("You need: Node 22. Now: run install. Next: run tests.") stays prose.
const CLAUDE_SHAPES: [&str; 2] = ["Ask,wanted,For you,Now,Next", "Ask,For you,Now,Next"];
const GPT_SHAPE: &str = "You need,Now,Next";

struct LabelHit<'a> {
    label: &'a str,
    start: usize,
    end: usize,
}

fn labels_of(paragraph: &str) -> Vec<LabelHit<'_>> {
    LABEL
        .captures_iter(paragraph)
        .filter_map(|captures| {
            let whole = captures.get(0)?;
            Some(LabelHit {
                label: captures.get(1)?.as_str(),
                start: whole.start(),
                end: whole.end(),
            })
        })
        .collect()
}

fn slot(paragraph: &str, hits: &[LabelHit<'_>], label: &str) -> Option<String> {
    let at = hits.iter().position(|hit| hit.label == label)?;
    let start = hits[at].end;
    let end = hits.get(at + 1).map_or(paragraph.len(), |hit| hit.start);
    let text = TRAILING_DASH
        .replace(paragraph[start..end].trim(), "")
        .into_owned();
    (!text.is_empty()).then_some(text)
}

fn parse_handoff(paragraph: &str) -> Option<HandoffSegment> {
    let hits = labels_of(paragraph);
    let shape = hits
        .iter()
        .map(|hit| hit.label)
        .collect::<Vec<_>>()
        .join(",");
    let before_first = &paragraph[..hits.first().map_or(0, |hit| hit.start)];
    let now = slot(paragraph, &hits, "Now");
    let next = slot(paragraph, &hits, "Next");
    if CLAUDE_SHAPES.contains(&shape.as_str()) {
        if !before_first.trim().is_empty() {
            return None;
        }
        let for_you = slot(paragraph, &hits, "For you");
        return Some(HandoffSegment {
            block: paragraph.to_string(),
            ask: slot(paragraph, &hits, "Ask"),
            wanted: slot(paragraph, &hits, "wanted"),
            for_you: for_you.clone(),
            outcome: None,
            you_need: None,
            answer: for_you,
            now,
            next,
        });
    }
    if shape != GPT_SHAPE {
        return None;
    }
    let outcome = before_first.trim();
    if outcome.is_empty() {
        return None;
    }
    let you_need = slot(paragraph, &hits, "You need");
    let answer = match &you_need {
        None => outcome.to_string(),
        Some(needs) => format!("{outcome} {needs}"),
    };
    Some(HandoffSegment {
        block: paragraph.to_string(),
        ask: None,
        wanted: None,
        for_you: None,
        outcome: Some(outcome.to_string()),
        you_need,
        answer: Some(answer),
        now,
        next,
    })
}

/// Splits an assistant text into prose and handoff blocks. A block is one paragraph (blank-line
/// separated) whose labels are exactly `Ask:` [`wanted:`] `For you:` `Now:` `Next:`, or an outcome
/// sentence followed by exactly `You need:` `Now:` `Next:`; a paragraph inside a code fence never
/// counts. Text with no block comes back as one text segment. A block still streaming stays text
/// until its `Next:` arrives, then folds.
pub fn split_handoff_blocks(text: &str) -> Vec<AssistantTextSegment> {
    let mut segments = Vec::new();
    let mut prose: Vec<&str> = Vec::new();
    let mut in_fence = false;
    let flush = |prose: &mut Vec<&str>, segments: &mut Vec<AssistantTextSegment>| {
        let joined = prose.join("\n\n").trim().to_string();
        if !joined.is_empty() {
            segments.push(AssistantTextSegment::Text(joined));
        }
        prose.clear();
    };
    for paragraph in PARAGRAPH_BREAK.split(text) {
        let fences = FENCE.find_iter(paragraph).count();
        let handoff = if !in_fence && fences == 0 {
            parse_handoff(paragraph.trim())
        } else {
            None
        };
        if fences % 2 == 1 {
            in_fence = !in_fence;
        }
        match handoff {
            None => prose.push(paragraph),
            Some(handoff) => {
                flush(&mut prose, &mut segments);
                segments.push(AssistantTextSegment::Handoff(handoff));
            }
        }
    }
    flush(&mut prose, &mut segments);
    segments
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_ai::types::{ContentBlock, TextContent};

    fn assistant(parts: Vec<ContentBlock>) -> AssistantMessage {
        serde_json::from_value(serde_json::json!({
            "role": "assistant",
            "content": parts,
            "api": "openai-completions",
            "provider": "test",
            "model": "test",
            "usage": {"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},
            "stopReason": "stop",
            "timestamp": 0
        }))
        .expect("assistant fixture")
    }
    /// senpi#4077: the reply's handoff blocks are found by content index; model-only text never holds one.
    #[test]
    fn find_handoff_blocks_carries_the_claude_slots_and_skips_model_text() {
        let block = "Ask: fix it - wanted: fixed. For you: done. Now: a. Next: b.";
        let message = assistant(vec![
            ContentBlock::Text(TextContent {
                text: block.into(),
                audience: Some(TextAudience::Model),
                ..Default::default()
            }),
            ContentBlock::Text(TextContent {
                text: format!("intro\n\n{block}"),
                ..Default::default()
            }),
        ]);
        let blocks = find_handoff_blocks(&message);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].content_index, 1);
        assert_eq!(blocks[0].block.shape, HandoffShape::Claude);
        assert_eq!(blocks[0].block.ask.as_deref(), Some("fix it"));
        assert_eq!(blocks[0].block.wanted.as_deref(), Some("fixed."));
        assert_eq!(blocks[0].block.for_you.as_deref(), Some("done."));
        assert_eq!(blocks[0].block.answer.as_deref(), Some("done."));
    }
}
