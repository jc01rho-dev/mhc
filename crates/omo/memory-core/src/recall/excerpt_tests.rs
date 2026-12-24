use std::collections::BTreeSet;

use super::{EXCERPT_CHARS, SEARCHES, build_excerpt};
use crate::recall::planner::plan_recall_queries;
use crate::recall::provider::RecallDocument;
use crate::recall::select::{SelectRecallOptions, select_recall_candidates};
use crate::recall::strategy::RecallStrategy;

// The discovery fixture: an early generic word repeats a planned query word, and the answer plus its
// caveat sit past the window the first match would centre on.
const ANSWER: &str = "Orchard lantern calibration: use mode two except in winter.";
const DECOY: &str = "Orchard history: This trial ended.";
const STRATEGIES: [RecallStrategy; 3] = [
    RecallStrategy::Substring,
    RecallStrategy::Bm25,
    RecallStrategy::Hybrid,
];

fn notes() -> String {
    vec!["A seasonal background note."; 6].join(" ")
}

fn doc(path: &str, description: &str, body: &str) -> RecallDocument {
    RecallDocument {
        path: path.to_string(),
        description: description.to_string(),
        body: body.into(),
    }
}

fn orchard(body: &str) -> RecallDocument {
    doc("reference/orchard.md", "Seasonal trial notes", body)
}

fn planned() -> Vec<String> {
    plan_recall_queries(&["orchard lantern calibration".to_string()], None)
}

fn words(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

fn first_excerpt(
    documents: &[RecallDocument],
    queries: &[String],
    strategy: Option<RecallStrategy>,
) -> (String, String) {
    let candidates = select_recall_candidates(
        documents,
        queries,
        &SelectRecallOptions {
            max_items: 5,
            surfaced: BTreeSet::new(),
            exclude_paths: None,
            strategy,
            expansions: None,
        },
    );
    let first = candidates.first().expect("a candidate");
    (first.path.clone(), first.excerpt.clone())
}

#[test]
fn an_early_generic_word_does_not_hide_the_answer_and_its_caveat() {
    let documents = [orchard(&format!("{DECOY} {} {ANSWER}", notes()))];
    for strategy in STRATEGIES {
        let (_, excerpt) = first_excerpt(&documents, &planned(), Some(strategy));
        assert!(excerpt.contains(ANSWER), "{strategy:?}: {excerpt}");
    }
}

#[test]
fn a_large_corpus_carries_the_later_answer() {
    let mut documents = vec![orchard(&format!("{DECOY} {} {ANSWER}", notes()))];
    documents.extend((0..219).map(|index| {
        doc(
            &format!("archive/seasonal-{index:03}.md"),
            "Archive",
            &format!("unrelated seasonal note {index}"),
        )
    }));
    let (path, excerpt) = first_excerpt(&documents, &planned(), None);
    assert_eq!(path, "reference/orchard.md");
    assert!(excerpt.contains(ANSWER), "{excerpt}");
}

#[test]
fn a_hit_only_in_the_description_keeps_the_body_head() {
    let body = "A neutral body with none of the planned words.";
    let documents = [doc(
        "reference/described.md",
        "orchard lantern calibration",
        body,
    )];
    for strategy in STRATEGIES {
        let (_, excerpt) = first_excerpt(&documents, &planned(), Some(strategy));
        assert_eq!(excerpt, body, "{strategy:?}");
    }
}

#[test]
fn a_lone_early_match_still_anchors_the_excerpt() {
    let documents = [orchard(&format!("{DECOY} {} {ANSWER}", notes()))];
    for strategy in STRATEGIES {
        let (_, excerpt) = first_excerpt(&documents, &words(&["orchard"]), Some(strategy));
        assert!(
            excerpt.contains("Orchard history"),
            "{strategy:?}: {excerpt}"
        );
        assert!(!excerpt.contains("use mode two"), "{strategy:?}: {excerpt}");
    }
}

#[test]
fn the_winning_window_clamps_to_the_body_end() {
    let body = format!(
        "{DECOY} {}{ANSWER}",
        "A seasonal background note. ".repeat(20)
    );
    let (_, excerpt) = first_excerpt(
        &[orchard(&body)],
        &planned(),
        Some(RecallStrategy::Substring),
    );
    assert!(excerpt.ends_with(ANSWER), "{excerpt}");
    assert!(excerpt.chars().count() <= EXCERPT_CHARS);
}

#[test]
fn a_word_the_window_cuts_off_does_not_count() {
    // "lantern" sits whole inside the first window; "calibration" starts at 190 and is cut at 200.
    let head = "Orchard history: This trial ended. ";
    let early = format!(
        "{head}{}lantern {}calibration",
        "x".repeat(150 - head.len()),
        "y".repeat(190 - (150 + "lantern ".len()))
    );
    let body = format!("{early} {}{ANSWER}", "z ".repeat(40));
    assert_eq!(body.find("calibration"), Some(190));
    let (_, excerpt) = first_excerpt(
        &[orchard(&body)],
        &words(&["orchard", "lantern", "calibration"]),
        Some(RecallStrategy::Substring),
    );
    assert!(excerpt.contains(ANSWER), "{excerpt}");
}

#[test]
fn lowercasing_that_changes_length_keeps_the_window_on_the_match() {
    let body = format!("{} kubernetes rollout drain", "İ".repeat(250));
    let excerpt = build_excerpt(&body, &[&words(&["kubernetes"])]);
    assert!(excerpt.contains("kubernetes rollout"), "{excerpt}");
}

#[test]
fn a_term_repeated_thousands_of_times_does_not_stop_the_sweep() {
    let body = format!("{}{ANSWER}", "orchard ".repeat(3000));
    let excerpt = build_excerpt(&body, &[&words(&["orchard", "lantern", "calibration"])]);
    assert!(excerpt.contains(ANSWER), "{excerpt}");
}

#[test]
fn a_later_window_stays_single_spaced_and_capped() {
    let body = format!("{DECOY}\n\n{}\n{ANSWER}", notes());
    let excerpt = build_excerpt(&body, &[&words(&["orchard", "lantern", "calibration"])]);
    assert!(excerpt.contains(ANSWER), "{excerpt}");
    assert!(!excerpt.contains("  ") && !excerpt.contains('\n'));
    assert!(excerpt.chars().count() <= EXCERPT_CHARS);
}

#[test]
fn an_exhausted_term_is_not_searched_for_again() {
    // "rare" occurs once, more than a window before every "common".
    let common_hits = 500;
    let body = format!(
        "rare {} {}",
        "x".repeat(260),
        (0..common_hits)
            .map(|index| format!("common{index}"))
            .collect::<Vec<_>>()
            .join(" ")
    );
    SEARCHES.with(|searches| searches.set(0));
    let excerpt = build_excerpt(&body, &[&words(&["rare", "common"])]);
    let searches = SEARCHES.with(std::cell::Cell::get);
    assert!(excerpt.starts_with("rare"), "{excerpt}");
    assert!(searches <= common_hits + 16, "{searches} searches");
}
