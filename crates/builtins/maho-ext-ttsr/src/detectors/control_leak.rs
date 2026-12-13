pub use super::leak_context::LeakContextKind;
use super::{
    leak_context::StreamContextTracker,
    token_grammar::{CandidateOutcome, CandidateParser, ControlToken, TokenFamily},
};
use crate::{
    stream_utils::{ScalarScanner, is_ascii_whitespace},
    types::{
        DetailValue, DetectorContext, DetectorMatch, DetectorRule, StreamDetector, TtsrStreamSource,
    },
};
use std::collections::BTreeMap;
const EVIDENCE_TTL_CHARS: usize = 2048;
const MARKUP_COLLIDING_SGML_NAMES: [&str; 2] = ["s", "mask"];
const QUOTED_EXAMPLE_SGML_NAMES: [&str; 1] = ["mask"];
#[derive(Clone, Debug)]
pub struct PendingControlEvidence {
    pub token_id: String,
    pub family: TokenFamily,
    pub start_offset: usize,
    pub end_offset: usize,
    pub quotation_like: bool,
    pub gap_length: usize,
    pub first_payload_offset: Option<usize>,
    pub expires_at_offset: usize,
}
struct TokenRun {
    token_id: String,
    family: TokenFamily,
    context: LeakContextKind,
    first_start_offset: usize,
    count: u32,
}
pub struct ControlLeakState {
    scanner: ScalarScanner,
    parser: CandidateParser,
    tracker: StreamContextTracker,
    run: Option<TokenRun>,
    whitespace_only_since_token: bool,
    whitespace_since_token: usize,
    pub pending_evidence: Option<PendingControlEvidence>,
    /// Every evidence pending at some point of the current delta, oldest first, so a collapse can see its own (senpi#3883).
    pub delta_evidence: Vec<PendingControlEvidence>,
    pub latched: Option<DetectorMatch>,
    /// Stream offset just past the token that completed the latched run, the leak's event (senpi#3883).
    pub latched_at: usize,
    pub current_offset: usize,
    open_markup: BTreeMap<String, Vec<usize>>,
    markup_run_token_id: Option<String>,
}
fn threshold(context: LeakContextKind) -> u32 {
    match context {
        LeakContextKind::Start => 3,
        LeakContextKind::Normal => 4,
        LeakContextKind::Quotation => 8,
    }
}
fn set_evidence(
    state: &mut ControlLeakState,
    evidence: PendingControlEvidence,
    replaces_pending: bool,
) {
    state.pending_evidence = Some(evidence.clone());
    if replaces_pending && !state.delta_evidence.is_empty() {
        if let Some(last) = state.delta_evidence.last_mut() {
            *last = evidence;
        }
    } else {
        state.delta_evidence.push(evidence);
    }
}
fn note_non_whitespace(state: &mut ControlLeakState, offset: usize) {
    let Some(evidence) = state.pending_evidence.clone() else {
        return;
    };
    if evidence.first_payload_offset.is_none() {
        set_evidence(
            state,
            PendingControlEvidence {
                gap_length: state.whitespace_since_token,
                first_payload_offset: Some(offset),
                ..evidence
            },
            true,
        );
    }
}
fn process_ground(state: &mut ControlLeakState, value: &[u16], offset: usize) {
    if value.len() == 1 && is_ascii_whitespace(value[0]) {
        if state.whitespace_since_token < 33 {
            state.whitespace_since_token += 1;
        }
    } else {
        state.whitespace_only_since_token = false;
        state.markup_run_token_id = None;
        note_non_whitespace(state, offset);
    }
    state.tracker.observe_ground(value);
}
fn process_reject(state: &mut ControlLeakState, text: &[u16], offset: usize) {
    state.whitespace_only_since_token = false;
    state.markup_run_token_id = None;
    note_non_whitespace(state, offset);
    state.tracker.observe_text(text);
}
fn is_colliding_markup(
    state: &mut ControlLeakState,
    token: &ControlToken,
    context: LeakContextKind,
) -> bool {
    if token.family != TokenFamily::Sgml {
        return false;
    }
    let closing = token.name.starts_with('/');
    let name = (if closing {
        &token.name[1..]
    } else {
        token.name.as_str()
    })
    .to_ascii_lowercase();
    if !MARKUP_COLLIDING_SGML_NAMES.contains(&name.as_str()) {
        return false;
    }
    let mut credits = state.open_markup.remove(&name).unwrap_or_default();
    credits.retain(|end| token.start_offset.saturating_sub(*end) <= EVIDENCE_TTL_CHARS);
    if closing {
        if credits.pop().is_some() {
            state.open_markup.insert(name, credits);
            return true;
        }
        state.open_markup.insert(name.clone(), credits);
        return context == LeakContextKind::Quotation
            && QUOTED_EXAMPLE_SGML_NAMES.contains(&name.as_str());
    }
    if context != LeakContextKind::Quotation
        && state.markup_run_token_id.as_deref() != Some(token.token_id.as_str())
    {
        credits.push(token.end_offset);
    }
    state.markup_run_token_id = Some(token.token_id.clone());
    state.open_markup.insert(name, credits);
    true
}
fn process_token(state: &mut ControlLeakState, token: ControlToken) {
    let context = state.tracker.classify(token.start_offset);
    if is_colliding_markup(state, &token, context) {
        let run_token_id = state.markup_run_token_id.take();
        let text = token.text.encode_utf16().collect::<Vec<_>>();
        process_reject(state, &text, token.start_offset);
        state.markup_run_token_id = run_token_id;
        return;
    }
    state.markup_run_token_id = None;
    note_non_whitespace(state, token.start_offset);
    if let Some(run) = &mut state.run
        && run.token_id == token.token_id
        && state.whitespace_only_since_token
        && state.whitespace_since_token <= 32
    {
        run.count += 1;
    } else {
        state.run = Some(TokenRun {
            token_id: token.token_id.clone(),
            family: token.family,
            context,
            first_start_offset: token.start_offset,
            count: 1,
        });
    }
    set_evidence(
        state,
        PendingControlEvidence {
            token_id: token.token_id,
            family: token.family,
            start_offset: token.start_offset,
            end_offset: token.end_offset,
            quotation_like: context == LeakContextKind::Quotation,
            gap_length: 0,
            first_payload_offset: None,
            expires_at_offset: token.end_offset + EVIDENCE_TTL_CHARS,
        },
        false,
    );
    state.whitespace_since_token = 0;
    state.whitespace_only_since_token = true;
    state
        .tracker
        .observe_text(&token.text.encode_utf16().collect::<Vec<_>>());
    if let Some(active) = &state.run
        // senpi#4621: one DSML tag outside a quotation is already a leak - a marker is never ordinary prose.
        && ((active.family == TokenFamily::Dsml && active.context != LeakContextKind::Quotation)
            || active.count >= threshold(active.context))
    {
        let context = match active.context {
            LeakContextKind::Start => "start",
            LeakContextKind::Normal => "normal",
            LeakContextKind::Quotation => "quotation",
        };
        state.latched = Some(DetectorMatch {
            rule: DetectorRule::ControlTokenLeak,
            reason: format!(
                "{}x {} run in {context} context",
                active.count, active.token_id
            ),
            anomaly_start_offset: active.first_start_offset,
            garbage_start_offset: active.first_start_offset,
            detail: [
                (
                    "tokenId".into(),
                    DetailValue::String(active.token_id.clone()),
                ),
                (
                    "family".into(),
                    DetailValue::String(active.family.as_str().into()),
                ),
                (
                    "occurrences".into(),
                    DetailValue::Number(f64::from(active.count)),
                ),
                ("context".into(), DetailValue::String(context.into())),
            ]
            .into(),
        });
        state.latched_at = token.end_offset;
    }
}
#[cfg(test)]
#[path = "control_leak_matrix_tests.rs"]
mod matrix_tests;
/// The evidence that was pending when the stream reached `offset` (a collapse event inside the current delta).
pub fn evidence_at(state: &ControlLeakState, offset: usize) -> Option<&PendingControlEvidence> {
    state
        .delta_evidence
        .iter()
        .rev()
        .find(|evidence| evidence.end_offset <= offset)
}
/// Whether control evidence makes a collapse a control-token leak. Only unquoted angle-bracket control tokens count: a
/// bracket label (`[MASK]`) or a token quoted in code is an annotation or an example, not a leak (senpi#3883). The
/// evidence age is judged at the collapse event, so every split of the same text gets the same answer.
pub fn corroborates_control_leak(
    evidence: &PendingControlEvidence,
    anomaly_start_offset: usize,
    collapse_event_offset: usize,
) -> bool {
    !evidence.quotation_like
        && evidence.family != TokenFamily::Bracket
        && collapse_event_offset <= evidence.expires_at_offset
        && evidence.gap_length <= 32
        && evidence.first_payload_offset == Some(anomaly_start_offset)
}
pub struct ControlLeakDetector;
pub fn create_control_leak_detector() -> ControlLeakDetector {
    ControlLeakDetector
}
impl StreamDetector<ControlLeakState> for ControlLeakDetector {
    fn create_state(&self) -> ControlLeakState {
        ControlLeakState {
            scanner: ScalarScanner::default(),
            parser: CandidateParser::default(),
            tracker: StreamContextTracker::default(),
            run: None,
            whitespace_only_since_token: true,
            whitespace_since_token: 0,
            pending_evidence: None,
            delta_evidence: Vec::new(),
            latched: None,
            latched_at: 0,
            current_offset: 0,
            open_markup: BTreeMap::new(),
            markup_run_token_id: None,
        }
    }
    fn check_delta(
        &self,
        state: &mut ControlLeakState,
        delta: &[u16],
        context: &DetectorContext,
    ) -> Option<DetectorMatch> {
        if state.latched.is_some() {
            return state.latched.clone();
        }
        state.delta_evidence = state.pending_evidence.clone().into_iter().collect();
        for entry in state.scanner.push(delta) {
            for outcome in state.parser.feed(&entry.value, entry.start_offset) {
                match outcome {
                    CandidateOutcome::Ground { value, offset } => {
                        process_ground(state, &value, offset)
                    }
                    CandidateOutcome::Reject { text, start_offset } => {
                        process_reject(state, &text, start_offset)
                    }
                    CandidateOutcome::Token { token } => {
                        if context.source == TtsrStreamSource::Tool
                            && matches!(token.family, TokenFamily::Sgml | TokenFamily::Dsml)
                        {
                            let text = token.text.encode_utf16().collect::<Vec<_>>();
                            process_reject(state, &text, token.start_offset);
                        } else {
                            process_token(state, token);
                        }
                    }
                }
            }
            if state.latched.is_some() {
                break;
            }
        }
        state.current_offset = state.scanner.offset();
        state.latched.clone()
    }
    fn flush(
        &self,
        state: &mut ControlLeakState,
        _context: &DetectorContext,
    ) -> Option<DetectorMatch> {
        state.latched.clone()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::TtsrStreamSource;
    fn context() -> DetectorContext {
        DetectorContext {
            source: TtsrStreamSource::Text,
            stream_key: "test".into(),
            generation: 1,
        }
    }
    fn run(text: &str) -> ControlLeakState {
        let detector = create_control_leak_detector();
        let mut state = detector.create_state();
        for unit in text.encode_utf16() {
            detector.check_delta(&mut state, &[unit], &context());
        }
        state
    }
    #[test]
    fn three_control_tokens_at_start_fire() {
        let state = run("<|im_start|> <|im_start|> <|im_start|>");
        assert_eq!(state.latched.unwrap().anomaly_start_offset, 0);
    }
    #[test]
    fn normal_context_requires_four_tokens() {
        let quiet = run("Ordinary prose. <|end|> <|end|> <|end|>");
        let loud = run("Ordinary prose. <|end|> <|end|> <|end|> <|end|>");
        assert!(quiet.latched.is_none());
        assert!(loud.latched.is_some());
    }
    #[test]
    fn short_analysis_preamble_is_start_context() {
        let state = run("Thinking... <|sep|> <|sep|> <|sep|>");
        assert_eq!(state.latched.unwrap().anomaly_start_offset, 12);
    }
    #[test]
    fn sgml_and_brackets_have_start_threshold() {
        for text in ["<bos> <bos> <bos>", "[PAD] [PAD] [PAD]", "</s> </s> </s>"] {
            let state = run(text);
            assert!(state.latched.is_some());
        }
    }
    #[test]
    fn offset_thirty_two_is_normal_context() {
        let state = run(&format!("{}<|end|> <|end|> <|end|>", " ".repeat(32)));
        assert!(state.latched.is_none());
    }
    #[test]
    fn quotations_require_eight_identical_tokens() {
        let quiet = run(&format!("```\n{}", ["<|end|>"; 7].join(" ")));
        let loud = run(&format!("```\n{}", ["<|end|>"; 8].join(" ")));
        assert!(quiet.latched.is_none());
        assert!(loud.latched.is_some());
    }
    #[test]
    fn adjacent_payload_corroborates() {
        let state = run("<|close|>\n!!!!");
        let evidence = state.pending_evidence.unwrap();
        assert_eq!(evidence.gap_length, 1);
        assert_eq!(evidence.first_payload_offset, Some(10));
        assert!(corroborates_control_leak(
            &evidence,
            10,
            state.current_offset
        ));
    }
    #[test]
    fn thirty_three_whitespace_gap_prevents_corroboration() {
        let state = run(&format!("<|close|>{}!", " ".repeat(33)));
        let evidence = state.pending_evidence.unwrap();
        assert!(!corroborates_control_leak(
            &evidence,
            42,
            state.current_offset
        ));
    }
    #[test]
    fn evidence_expires_after_exact_ttl_boundary() {
        let state = run("<|close|>!");
        let evidence = state.pending_evidence.unwrap();
        assert!(corroborates_control_leak(
            &evidence,
            9,
            evidence.expires_at_offset
        ));
        assert!(!corroborates_control_leak(
            &evidence,
            9,
            evidence.expires_at_offset + 1
        ));
    }
    #[test]
    fn no_payload_cannot_corroborate() {
        let state = run("<|close|>");
        let evidence = state.pending_evidence.unwrap();
        assert!(!corroborates_control_leak(
            &evidence,
            9,
            state.current_offset
        ));
    }
    #[test]
    fn ordinary_prose_breaks_payload_adjacency() {
        let state = run("<|close|> prose !!!");
        let evidence = state.pending_evidence.unwrap();
        assert!(!corroborates_control_leak(
            &evidence,
            16,
            state.current_offset
        ));
    }
    #[test]
    fn latched_detector_returns_same_match_on_late_delta_and_flush() {
        let detector = create_control_leak_detector();
        let mut state = detector.create_state();
        let first = detector.check_delta(
            &mut state,
            &"<bos> <bos> <bos>".encode_utf16().collect::<Vec<_>>(),
            &context(),
        );
        let later = detector.check_delta(&mut state, &[97], &context());
        let flushed = detector.flush(&mut state, &context());
        assert!(first.is_some());
        assert_eq!(first, later);
        assert_eq!(first, flushed);
    }
    #[test]
    fn tool_source_sgml_is_payload_not_a_leak() {
        let detector = create_control_leak_detector();
        let mut state = detector.create_state();
        let tool = DetectorContext {
            source: TtsrStreamSource::Tool,
            stream_key: "show_html_page:1".into(),
            generation: 1,
        };
        let html = "{\"html\":\"<s><s><s><s>old</s></s></s></s>\"}";
        for unit in html.encode_utf16() {
            assert!(detector.check_delta(&mut state, &[unit], &tool).is_none());
        }
        assert!(state.latched.is_none());
    }
    #[test]
    fn tool_source_control_and_bracket_runs_still_fire() {
        let detector = create_control_leak_detector();
        let mut state = detector.create_state();
        let tool = DetectorContext {
            source: TtsrStreamSource::Tool,
            stream_key: "write:1".into(),
            generation: 1,
        };
        let args = format!(
            "{{\"path\":\"a.txt\",\"content\":\"done {}\"}}",
            "<|im_end|>".repeat(6)
        );
        for unit in args.encode_utf16() {
            detector.check_delta(&mut state, &[unit], &tool);
        }
        assert!(state.latched.is_some());
    }

    /// senpi#4621: a DSML tag outside a quotation is a leak on its first occurrence, and a quoted example is not.
    #[test]
    fn a_dsml_tag_leaks_after_one_occurrence_outside_a_quotation() {
        let detector = create_control_leak_detector();
        let mut state = detector.create_state();
        let tag = "<\u{ff5f}DSML\u{ff5f}invoke name=\"read\">";
        for unit in tag.encode_utf16() {
            detector.check_delta(
                &mut state,
                &[unit],
                &DetectorContext {
                    source: TtsrStreamSource::Thinking,
                    stream_key: "thinking:1".into(),
                    generation: 1,
                },
            );
        }
        assert!(state.latched.is_some(), "one DSML tag is already a leak");
        // The same tag inside a fenced quotation is an example: no run reaches the threshold.
        let mut state = detector.create_state();
        let text = DetectorContext {
            source: TtsrStreamSource::Text,
            stream_key: "text:1".into(),
            generation: 1,
        };
        for unit in format!("```xml\n{tag}\n```").encode_utf16() {
            detector.check_delta(&mut state, &[unit], &text);
        }
        assert!(
            state.latched.is_none(),
            "a quoted DSML example is left alone"
        );
    }
}
