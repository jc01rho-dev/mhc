//! senpi `todo-near-match.ts`: exact, display-tag-normalized and fuzzy task/phase matching.
use crate::todo_call_decode::js_trim;
use crate::todo_types::{TodoItem, TodoPhase, TodoStatus};
use regex::Regex;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::LazyLock;

/// Similarity floor of the one near-match the resolver accepts (from the labelled near-match study).
pub const NEAR_THRESHOLD: f64 = 0.9;
/// Lead over the runner-up required before a near-match is unambiguous.
pub const NEAR_MARGIN: f64 = 0.2;
/// Lowest similarity that still earns a suggestion in a refusal.
pub const SUGGESTION_FLOOR: f64 = 0.5;

const JS_WS: &str = r"[\x09-\x0d\x20\x{a0}\x{1680}\x{2000}-\x{200a}\x{2028}\x{2029}\x{202f}\x{205f}\x{3000}\x{feff}]";

static LEADING_CHECKBOX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"^(?:[-*]{JS_WS}+)?\[(?:{JS_WS}|x|X|✓|•|×)\]{JS_WS}+"
    ))
    .unwrap_or_else(|error| panic!("invalid leading checkbox regex: {error}"))
});
static TRAILING_STATUS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"{JS_WS}+\[(?:pending|in_progress|completed|abandoned|cancelled)\](?:{JS_WS}+\([^()]*\))?$"
    ))
    .unwrap_or_else(|error| panic!("invalid trailing status regex: {error}"))
});
static TRAILING_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"{JS_WS}+\((?:in progress|dropped)\)$"))
        .unwrap_or_else(|error| panic!("invalid trailing tag regex: {error}"))
});
static WS_RUN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"{JS_WS}+"))
        .unwrap_or_else(|error| panic!("invalid whitespace regex: {error}"))
});

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskMatch {
    Exact {
        content: String,
    },
    Near {
        content: String,
    },
    AmbiguousExact {
        content: String,
        phases: Vec<String>,
    },
    AmbiguousNear {
        candidates: Vec<String>,
    },
    Missing {
        suggestion: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PhaseMatch {
    Exact { name: String },
    Near { name: String },
    Ambiguous { names: Vec<String> },
    AmbiguousNear { names: Vec<String> },
    Missing { suggestion: Option<String> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MatchOptions {
    pub near: bool,
    pub near_open_only: bool,
}

/// The text as written: ANSI colour codes and surrounding whitespace are never part of a task.
fn plain_text(text: &str) -> String {
    let stripped = maho_tools::ansi::strip_ansi(text);
    js_trim(&stripped).to_owned()
}

/// Removes the tags rendered todo results put around a task (`- [ ] `, `[✓] `, ` (in progress)`,
/// ` [pending] (Phase)`): a model copying a task from a result copies them too.
pub fn strip_display_tags(text: &str) -> String {
    let plain = plain_text(text);
    let leading = LEADING_CHECKBOX.replace(&plain, "");
    let trailing_status = TRAILING_STATUS.replace(&leading, "");
    let trailing_tag = TRAILING_TAG.replace(&trailing_status, "");
    js_trim(&trailing_tag).to_owned()
}

fn normalized_for_match(text: &str) -> String {
    WS_RUN
        .replace_all(&strip_display_tags(text), " ")
        .to_lowercase()
}

pub fn similarity(left: &str, right: &str) -> f64 {
    let left_normalized = normalized_for_match(left);
    let right_normalized = normalized_for_match(right);
    let a: Vec<u16> = left_normalized.encode_utf16().collect();
    let b: Vec<u16> = right_normalized.encode_utf16().collect();
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if a == b {
        return 1.0;
    }
    if a.len() < 2 || b.len() < 2 {
        return 0.0;
    }
    let mut pairs: HashMap<(u16, u16), i32> = HashMap::new();
    for pair in a.windows(2) {
        *pairs.entry((pair[0], pair[1])).or_insert(0) += 1;
    }
    let mut overlap = 0usize;
    for pair in b.windows(2) {
        if let Some(count) = pairs.get_mut(&(pair[0], pair[1]))
            && *count > 0
        {
            overlap += 1;
            *count -= 1;
        }
    }
    (2 * overlap) as f64 / (a.len() + b.len() - 2) as f64
}

fn suggestion_score(candidate: &str, query: &str) -> f64 {
    let candidate_normalized = normalized_for_match(candidate);
    let query_normalized = normalized_for_match(query);
    if candidate_normalized.is_empty() || query_normalized.is_empty() {
        return 0.0;
    }
    if candidate_normalized.contains(&query_normalized)
        || query_normalized.contains(&candidate_normalized)
    {
        return 1.0;
    }
    similarity(candidate, query)
}

fn best_suggestion(candidates: &[String], query: &str) -> Option<String> {
    let mut best: Option<(String, f64)> = None;
    for candidate in candidates {
        let score = suggestion_score(candidate, query);
        if score >= SUGGESTION_FLOOR
            && best
                .as_ref()
                .is_none_or(|(_, best_score)| score > *best_score)
        {
            best = Some((candidate.clone(), score));
        }
    }
    best.map(|(text, _)| text)
}

enum NearDecision {
    Near,
    AmbiguousNear,
    Missing,
}

/// SAFETY-DIVERGENCE(senpi `todo-near-match.ts`): upstream measures the margin only against candidates that also
/// reach the threshold, so of two tasks that differ in a number the closer one is changed without a word.
fn near_decision(candidates: &[String], query: &str) -> NearDecision {
    let mut scores: Vec<f64> = candidates
        .iter()
        .map(|candidate| similarity(candidate, query))
        .collect();
    scores.sort_by(|left, right| right.partial_cmp(left).unwrap_or(Ordering::Equal));
    let best_score = scores.first().copied().unwrap_or(0.0);
    if best_score < NEAR_THRESHOLD {
        return NearDecision::Missing;
    }
    let runner_up_score = scores.get(1).copied().unwrap_or(0.0);
    if best_score - runner_up_score >= NEAR_MARGIN {
        NearDecision::Near
    } else {
        NearDecision::AmbiguousNear
    }
}

/// Candidates equal to the query once display tags, case and whitespace runs are set aside.
fn normalized_matches(candidates: &[String], query: &str) -> Vec<String> {
    let wanted = normalized_for_match(query);
    if wanted.is_empty() {
        return Vec::new();
    }
    candidates
        .iter()
        .filter(|candidate| normalized_for_match(candidate.as_str()) == wanted)
        .cloned()
        .collect()
}

fn is_open(item: &TodoItem) -> bool {
    matches!(item.status, TodoStatus::Pending | TodoStatus::InProgress)
}

/// Resolves a task text: exact as written (ANSI codes and outer whitespace aside), else (when `near`
/// allows it) the unique candidate equal once display tags, case and whitespace are set aside, else
/// the one strongly similar candidate with a clear margin.
pub fn match_task(phases: &[TodoPhase], text: &str, options: MatchOptions) -> TaskMatch {
    let located: Vec<(&TodoPhase, &TodoItem)> = phases
        .iter()
        .flat_map(|phase| phase.tasks.iter().map(move |task| (phase, task)))
        .collect();
    let plain = plain_text(text);
    let exact: Vec<(&TodoPhase, &TodoItem)> = located
        .iter()
        .copied()
        .filter(|entry| plain_text(&entry.1.content) == plain)
        .collect();
    if exact.len() == 1 {
        return TaskMatch::Exact {
            content: exact[0].1.content.clone(),
        };
    }
    if exact.len() > 1 {
        let content = exact[0].1.content.clone();
        let mut exact_phases: Vec<String> = Vec::new();
        for entry in &exact {
            if !exact_phases.contains(&entry.0.name) {
                exact_phases.push(entry.0.name.clone());
            }
        }
        return TaskMatch::AmbiguousExact {
            content,
            phases: exact_phases,
        };
    }
    let suggestions: Vec<String> = located
        .iter()
        .map(|entry| entry.1.content.clone())
        .collect();
    if !options.near {
        return TaskMatch::Missing {
            suggestion: best_suggestion(&suggestions, text),
        };
    }
    let near_pool: Vec<String> = located
        .iter()
        .copied()
        .filter(|entry| !options.near_open_only || is_open(entry.1))
        .map(|entry| entry.1.content.clone())
        .collect();
    let normalized = normalized_matches(&near_pool, text);
    if normalized.len() == 1 {
        return TaskMatch::Near {
            content: normalized[0].clone(),
        };
    }
    if normalized.len() > 1 {
        return TaskMatch::AmbiguousNear {
            candidates: normalized,
        };
    }
    match near_decision(&near_pool, text) {
        NearDecision::Near => {
            let mut best: Option<(String, f64)> = None;
            for candidate in &near_pool {
                let score = similarity(candidate, text);
                if best
                    .as_ref()
                    .is_none_or(|(_, best_score)| score > *best_score)
                {
                    best = Some((candidate.clone(), score));
                }
            }
            if let Some((content, _)) = best {
                return TaskMatch::Near { content };
            }
        }
        NearDecision::AmbiguousNear => {
            let mut top = f64::NEG_INFINITY;
            for candidate in &near_pool {
                let score = similarity(candidate, text);
                if score > top {
                    top = score;
                }
            }
            let candidates: Vec<String> = near_pool
                .iter()
                .filter(|candidate| top - similarity(candidate.as_str(), text) < NEAR_MARGIN)
                .cloned()
                .collect();
            return TaskMatch::AmbiguousNear { candidates };
        }
        NearDecision::Missing => {}
    }
    TaskMatch::Missing {
        suggestion: best_suggestion(&suggestions, text),
    }
}

/// Resolves a phase name like `match_task`: exact, else (when `near` allows it) a unique
/// case/whitespace-only difference or the one strongly similar name. `rm` passes `near: false`.
pub fn match_phase(phases: &[TodoPhase], name: &str, options: MatchOptions) -> PhaseMatch {
    let names: Vec<String> = phases.iter().map(|phase| phase.name.clone()).collect();
    let plain = plain_text(name);
    let exact: Vec<&TodoPhase> = phases
        .iter()
        .filter(|phase| plain_text(&phase.name) == plain)
        .collect();
    if exact.len() == 1 {
        return PhaseMatch::Exact {
            name: exact[0].name.clone(),
        };
    }
    if exact.len() > 1 {
        return PhaseMatch::Ambiguous {
            names: exact.iter().map(|phase| phase.name.clone()).collect(),
        };
    }
    if !options.near {
        return PhaseMatch::Missing {
            suggestion: best_suggestion(&names, name),
        };
    }
    let normalized = normalized_matches(&names, name);
    if normalized.len() == 1 {
        return PhaseMatch::Near {
            name: normalized[0].clone(),
        };
    }
    if normalized.len() > 1 {
        return PhaseMatch::AmbiguousNear { names: normalized };
    }
    match near_decision(&names, name) {
        NearDecision::Near => {
            let mut best: Option<(String, f64)> = None;
            for candidate in &names {
                let score = similarity(candidate, name);
                if best
                    .as_ref()
                    .is_none_or(|(_, best_score)| score > *best_score)
                {
                    best = Some((candidate.clone(), score));
                }
            }
            if let Some((best_name, _)) = best {
                return PhaseMatch::Near { name: best_name };
            }
        }
        NearDecision::AmbiguousNear => {
            let mut top = f64::NEG_INFINITY;
            for candidate in &names {
                let score = similarity(candidate, name);
                if score > top {
                    top = score;
                }
            }
            let matched: Vec<String> = names
                .iter()
                .filter(|candidate| top - similarity(candidate.as_str(), name) < NEAR_MARGIN)
                .cloned()
                .collect();
            return PhaseMatch::AmbiguousNear { names: matched };
        }
        NearDecision::Missing => {}
    }
    PhaseMatch::Missing {
        suggestion: best_suggestion(&names, name),
    }
}
