//! Recall excerpts (pin `recall/excerpt.ts`): the body window a candidate shows. Building one
//! collapses the whole body's whitespace, so selection builds them only for the candidates it
//! returns.
//!
//! Lengths and offsets count characters, so a slice can never split a surrogate pair.

/// Excerpt window length. Internal, deliberately not a config knob.
pub(crate) const EXCERPT_CHARS: usize = 200;

/// The body region centred on the first query-term match, or the body head when no query term
/// matches the body. Each later term list is searched only when no earlier list matches.
///
/// The first match alone is not always the passage that answers the query: a generic word early in
/// the body can hide a later sentence holding several planned words and the caveat they qualify. So
/// the window also considers starting at every later occurrence and keeps the passage holding the
/// most distinct terms whole, starting at the earliest term of the tightest such span. Only a
/// strictly higher coverage replaces the first-match window.
///
/// The sweep keeps one cursor per term instead of a list of every hit, so its cost is bounded by the
/// body length times the term count.
pub(crate) fn build_excerpt(body: &str, term_lists: &[&[String]]) -> String {
    let normalized = collapse_whitespace(body);
    if normalized.is_empty() {
        return String::new();
    }
    let text = FoldedText::new(&normalized);
    let size = text.len();
    let Some(matched) = first_matching_group(&text, term_lists) else {
        return text.slice(&normalized, 0, EXCERPT_CHARS);
    };

    let (base_start, base_end) = window_around(matched.index, matched.length, size);
    let first: Vec<Option<usize>> = matched.terms.iter().map(|term| Some(term.first)).collect();
    let baseline = window_choice(&matched.terms, base_start, base_end, &first);
    if baseline.coverage == matched.terms.len() {
        return text.slice(&normalized, base_start, base_end);
    }

    // (coverage, span start, span length) of the best window that beats the first-match one.
    let mut best: Option<(usize, usize, usize)> = None;
    let mut consider = |choice: WindowChoice| {
        if choice.coverage <= baseline.coverage {
            return;
        }
        let span = choice.span_end.saturating_sub(choice.span_start);
        let better = best.is_none_or(|(coverage, start, best_span)| {
            choice.coverage > coverage
                || (choice.coverage == coverage
                    && (span < best_span || (span == best_span && choice.span_start < start)))
        });
        if better {
            best = Some((choice.coverage, choice.span_start, span));
        }
    };
    // A candidate start past `last_start` is the same body-end window every time; evaluate it once.
    let last_start = size.saturating_sub(EXCERPT_CHARS);
    let mut next = first;
    while let Some(start) = next.iter().flatten().copied().min() {
        if start > last_start {
            break;
        }
        consider(window_choice(
            &matched.terms,
            start,
            start + EXCERPT_CHARS,
            &next,
        ));
        for (cursor, term) in next.iter_mut().zip(&matched.terms) {
            if *cursor == Some(start) {
                *cursor = text.find(&term.needle, start + 1);
            }
        }
    }
    if last_start > 0 {
        let tail: Vec<Option<usize>> = matched
            .terms
            .iter()
            .map(|term| text.find(&term.needle, last_start))
            .collect();
        consider(window_choice(&matched.terms, last_start, size, &tail));
    }
    match best {
        None => text.slice(&normalized, base_start, base_end),
        Some((_, start, _)) => text.slice(&normalized, start, start + EXCERPT_CHARS),
    }
}

fn collapse_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Lowercasing that keeps one character per character, so a hit offset addresses the same slice of
/// the original text. A character whose lowercase form is longer keeps its original form.
fn fold_case_preserving_length(text: &str) -> String {
    let lowered = text.to_lowercase();
    if lowered.chars().count() == text.chars().count() {
        return lowered;
    }
    text.chars()
        .map(|character| {
            let mut lower = character.to_lowercase();
            match (lower.next(), lower.next()) {
                (Some(single), None) => single,
                _ => character,
            }
        })
        .collect()
}

/// The folded body with the byte offset of every character, plus one past the end.
struct FoldedText {
    lowered: String,
    starts: Vec<usize>,
}

impl FoldedText {
    fn new(normalized: &str) -> Self {
        let lowered = fold_case_preserving_length(normalized);
        let starts = lowered
            .char_indices()
            .map(|(offset, _)| offset)
            .chain(std::iter::once(lowered.len()))
            .collect();
        Self { lowered, starts }
    }

    fn len(&self) -> usize {
        self.starts.len() - 1
    }

    /// The character index of the first occurrence of `needle` at or after character `from`.
    fn find(&self, needle: &str, from: usize) -> Option<usize> {
        #[cfg(test)]
        SEARCHES.with(|searches| searches.set(searches.get() + 1));
        let offset = *self.starts.get(from)?;
        let found = self.lowered[offset..].find(needle)? + offset;
        self.starts.binary_search(&found).ok()
    }

    /// Characters `start..end` of `original`, which has one character per folded character.
    fn slice(&self, original: &str, start: usize, end: usize) -> String {
        original
            .chars()
            .skip(start)
            .take(end.min(self.len()).saturating_sub(start))
            .collect::<String>()
            .trim()
            .to_string()
    }
}

#[cfg(test)]
thread_local! {
    /// Searches made on this thread, for the sweep-cost test.
    static SEARCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct TermMatch {
    needle: String,
    length: usize,
    first: usize,
}

struct FirstMatch {
    terms: Vec<TermMatch>,
    index: usize,
    length: usize,
}

struct WindowChoice {
    /// Distinct terms the window holds whole.
    coverage: usize,
    /// Start and end (exclusive) of the earliest-to-latest covered term; meaningless at coverage 0.
    span_start: usize,
    span_end: usize,
}

/// Every term of the first list that matches the body, plus that list's earliest match. Later lists
/// stay unsearched, which keeps a query's own words ahead of the added terms.
fn first_matching_group(text: &FoldedText, term_lists: &[&[String]]) -> Option<FirstMatch> {
    for list in term_lists {
        let mut seen: Vec<String> = Vec::new();
        let mut terms: Vec<TermMatch> = Vec::new();
        let mut earliest: Option<(usize, usize)> = None;
        for term in *list {
            let needle = fold_case_preserving_length(&collapse_whitespace(term));
            if needle.is_empty() || seen.contains(&needle) {
                continue;
            }
            seen.push(needle.clone());
            let Some(first) = text.find(&needle, 0) else {
                continue;
            };
            let length = needle.chars().count();
            if earliest.is_none_or(|(index, _)| first < index) {
                earliest = Some((first, length));
            }
            terms.push(TermMatch {
                needle,
                length,
                first,
            });
        }
        if let Some((index, length)) = earliest {
            return Some(FirstMatch {
                terms,
                index,
                length,
            });
        }
    }
    None
}

/// The window centred on the earliest match and clamped inside the body.
fn window_around(index: usize, length: usize, size: usize) -> (usize, usize) {
    let start = index.saturating_sub(EXCERPT_CHARS.saturating_sub(length) / 2);
    let end = size.min(start + EXCERPT_CHARS);
    (end.saturating_sub(EXCERPT_CHARS), end)
}

/// Distinct terms the window holds WHOLE and the span they occupy; a cut-off word does not count.
/// `positions` holds each term's first occurrence at or after `start`, `None` once exhausted, so an
/// exhausted term is never searched for again.
fn window_choice(
    terms: &[TermMatch],
    start: usize,
    end: usize,
    positions: &[Option<usize>],
) -> WindowChoice {
    let mut choice = WindowChoice {
        coverage: 0,
        span_start: usize::MAX,
        span_end: 0,
    };
    for (term, position) in terms.iter().zip(positions) {
        let Some(occurrence) = *position else {
            continue;
        };
        if occurrence < start || occurrence + term.length > end {
            continue;
        }
        choice.coverage += 1;
        choice.span_start = choice.span_start.min(occurrence);
        choice.span_end = choice.span_end.max(occurrence + term.length);
    }
    choice
}

#[cfg(test)]
#[path = "excerpt_tests.rs"]
mod tests;
