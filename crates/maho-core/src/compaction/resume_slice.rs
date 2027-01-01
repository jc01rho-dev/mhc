//! The cut search of senpi's resume slice planner (`planResumeSlice` and
//! `planAtEarliestFittingUserTurn` in the builtin compaction extension's `resume-slice.ts`,
//! senpi#3447 and #1873). senpi's agent-session.ts imports that planner. maho-core cannot depend on
//! `maho-ext-compaction`, so the planner there and `AgentSession::reduce_for_switch_target` share
//! this search, each previewing a slice its own way.
use std::collections::HashMap;

use serde_json::Value;

use crate::compaction::compaction::find_cut_point;

/// The least a resume slice keeps, in charged tokens: a window with less than this left after its
/// fixed overhead gets no slice (senpi `MIN_KEEP_TOKENS`).
const MIN_KEEP_TOKENS: f64 = 1_024.0;

/// senpi `planResumeSlice`'s search with its preview step injected: the smallest reduction of
/// `entries` (from `boundary` on) whose slice fits. `plan_at` makes the plan for the slice that
/// starts at an entry index, `None` when that slice does not fit; it may push a preview entry onto
/// the list it is handed, but must pop it again.
///
/// `keep_budget` is what the window leaves the kept context, in charged tokens at `reported_scale`
/// reported tokens per estimated token (senpi#3447, #9737). The cut weighs messages by its own
/// estimate, not in reported tokens, so the target that fits is searched for: on either side of the
/// budget when the provider reported the scale (a larger one keeps more), and without making a plan
/// that fits larger on the guess when nothing was reported. A plan that drops nothing is no
/// reduction. `find_cut_point` keeps the entry that crosses its budget, so a single oldest turn
/// larger than the whole budget is never dropped by the search; the earliest user turn whose slice
/// fits is the fallback. The search below the budget starts at `MIN_KEEP_TOKENS` converted to the
/// cut's estimate, clamped to `1` so a scale below one never pushes it above the budget.
pub fn plan_resume_slice_with<T: Clone>(
    entries: &mut Vec<Value>,
    boundary: usize,
    keep_budget: f64,
    reported_scale: Option<f64>,
    mut plan_at: impl FnMut(&mut Vec<Value>, usize) -> Option<T>,
) -> Option<T> {
    if !keep_budget.is_finite() || keep_budget < MIN_KEEP_TOKENS {
        return None;
    }
    // Only a positive finite ratio is a reported scale; anything else is no report at all.
    let reported_scale = reported_scale.filter(|scale| scale.is_finite() && *scale > 0.0);
    let token_scale = reported_scale.unwrap_or(1.0);
    // `find_cut_point` compares an integer sum against the target, where JS compares it against a
    // number, so a fractional target rounds up (a sum of 100 is not >= 100.5, 101 is).
    let cut_target = |target: f64| -> i64 {
        if target.is_infinite() {
            i64::MAX
        } else {
            target.ceil().min(i64::MAX as f64) as i64
        }
    };
    let mut measured: HashMap<usize, Option<T>> = HashMap::new();
    let mut plan_for = |entries: &mut Vec<Value>, target: f64| -> Option<(usize, T)> {
        let cut = find_cut_point(
            entries.as_slice(),
            boundary,
            entries.len(),
            cut_target(target),
        )
        .first_kept_entry_index;
        // A plan that drops nothing is no reduction.
        if cut <= boundary {
            return None;
        }
        measured
            .entry(cut)
            .or_insert_with(|| plan_at(entries, cut))
            .clone()
            .map(|plan| (cut, plan))
    };
    let mut fitting = keep_budget;
    let mut too_large = keep_budget;
    let mut best = plan_for(&mut *entries, keep_budget);
    // Without a reported scale the measure is a guess that puts Korean text at about a quarter of
    // its real tokens, so a plan that fits by it is not made larger.
    if best.is_some() && reported_scale.is_none() {
        return best.map(|(_, plan)| plan);
    }
    // The cut weighs messages by its own estimate, not in reported tokens, so the target that
    // fits is searched for on either side of the budget: a larger one keeps more.
    if best.is_some() {
        if let Some((_, plan)) = plan_for(&mut *entries, f64::INFINITY) {
            return Some(plan);
        }
        let mut plan = best.clone();
        while let Some(current) = plan.take() {
            best = Some(current);
            fitting = too_large;
            too_large *= 2.0;
            plan = plan_for(&mut *entries, too_large);
        }
    } else {
        // A scale below one would divide MIN_KEEP_TOKENS upward, past the budget the search
        // already failed at; clamping it to one keeps the lower bound inside the budget.
        fitting = (MIN_KEEP_TOKENS / token_scale.max(1.0)).floor().max(1.0);
        best = plan_for(&mut *entries, fitting);
    }
    // To within 1/64 of the budget, which is less than one message usually weighs.
    while best.is_some() {
        if too_large - fitting <= (keep_budget / 64.0).max(1.0) {
            break;
        }
        let target = ((fitting + too_large) / 2.0).floor();
        match plan_for(&mut *entries, target) {
            Some((cut, plan)) => {
                best = Some((cut, plan));
                fitting = target;
            }
            None => too_large = target,
        }
    }
    if let Some((_, plan)) = best {
        return Some(plan);
    }
    let user_turns = resume_slice_user_turns(entries.as_slice(), boundary);
    plan_at_earliest_fitting_user_turn(&user_turns, |cut| plan_at(&mut *entries, cut))
}

/// The user turns after `boundary` a resume slice may start at once `find_cut_point` has found no
/// cut that fits. `find_cut_point` keeps the entry that crosses its budget, so a single oldest turn
/// larger than the whole budget is never dropped by the search; a cut at a user turn is
/// always boundary-safe. A cut must keep a completed assistant reply: reducing the conversation to
/// only the request that just failed is no repair (#1873), so a turn after the last completed reply
/// is not offered.
pub fn resume_slice_user_turns(entries: &[Value], boundary: usize) -> Vec<usize> {
    let Some(last_completed_reply) = entries.iter().rposition(|entry| {
        message_entry_role(entry) == Some("assistant")
            && !matches!(
                entry["message"]["stopReason"].as_str(),
                Some("error" | "aborted")
            )
    }) else {
        return Vec::new();
    };
    (boundary + 1..last_completed_reply)
        .filter(|&index| message_entry_role(&entries[index]) == Some("user"))
        .collect()
}

/// senpi `planAtEarliestFittingUserTurn`'s search over `resume_slice_user_turns`: the kept context
/// only shrinks as the cut moves later, so the earliest user turn whose slice fits is found by
/// binary search (senpi#3447). `plan_at` makes the plan for a slice that starts at an entry index,
/// `None` when that slice does not fit.
pub fn plan_at_earliest_fitting_user_turn<T>(
    user_turns: &[usize],
    mut plan_at: impl FnMut(usize) -> Option<T>,
) -> Option<T> {
    let (mut low, mut high) = (0, user_turns.len());
    let mut best = None;
    while low < high {
        let middle = low + (high - low) / 2;
        match plan_at(user_turns[middle]) {
            Some(plan) => {
                best = Some(plan);
                high = middle;
            }
            None => low = middle + 1,
        }
    }
    best
}

/// The role of a `message` entry's message; any other entry has none.
fn message_entry_role(entry: &Value) -> Option<&str> {
    if entry["type"] != "message" {
        return None;
    }
    entry["message"]["role"].as_str()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A `message` entry the cut search reads as a turn start.
    fn user(id: &str, chars: usize) -> Value {
        json!({"type": "message", "id": id, "message": {"role": "user", "content": "x".repeat(chars), "timestamp": 0}})
    }

    fn reply(id: &str, stop_reason: &str) -> Value {
        json!({"type": "message", "id": id, "message": {"role": "assistant",
            "content": [{"type": "text", "text": "ok"}], "stopReason": stop_reason, "timestamp": 1}})
    }

    /// Twenty 6000-token turns: a 20000-token budget halves down to a handful of distinct cuts.
    fn turns() -> Vec<Value> {
        (0..20)
            .map(|index| user(&format!("e{index}"), 6_000))
            .collect()
    }

    #[test]
    fn a_plan_that_fits_at_the_budget_is_kept_when_no_scale_was_reported() {
        let mut entries = turns();
        let len = entries.len();
        let mut cuts = Vec::new();
        let plan =
            plan_resume_slice_with(&mut entries, 0, 20_000.0, None, |_, cut| -> Option<usize> {
                cuts.push(cut);
                Some(cut)
            });
        assert_eq!(plan, Some(16), "the cut at the budget fits and is kept");
        assert_eq!(
            cuts,
            vec![16],
            "without a reported scale no larger target is tried"
        );
        assert_eq!(
            entries.len(),
            len,
            "the search leaves the list as it found it"
        );
    }

    #[test]
    fn a_reported_scale_searches_above_the_budget_for_a_larger_fitting_cut() {
        // The cut weighs messages by its own estimate, so the target that fits is searched for:
        // with a reported scale a larger one keeps more, to the last turn that still drops something.
        let mut entries = turns();
        let plan = plan_resume_slice_with(
            &mut entries,
            0,
            20_000.0,
            Some(2.0),
            |_, cut| -> Option<usize> { (cut <= 18).then_some(cut) },
        );
        assert_eq!(
            plan,
            Some(1),
            "a target above the budget keeps every turn but the oldest"
        );
    }

    #[test]
    fn a_plan_that_does_not_fit_at_the_budget_searches_up_from_the_minimum() {
        let mut entries = turns();
        let plan =
            plan_resume_slice_with(&mut entries, 0, 20_000.0, None, |_, cut| -> Option<usize> {
                (cut >= 18).then_some(cut)
            });
        assert_eq!(
            plan,
            Some(18),
            "only the two newest turns fit, and the search stops there"
        );
    }

    #[test]
    fn a_plan_that_drops_nothing_at_the_budget_is_no_reduction() {
        // The budget covers the whole transcript, so the cut at it keeps every entry; the search
        // must still find a smaller target that drops something.
        let mut entries = turns();
        let mut cuts = Vec::new();
        let plan = plan_resume_slice_with(
            &mut entries,
            0,
            200_000.0,
            None,
            |_, cut| -> Option<usize> {
                cuts.push(cut);
                Some(cut)
            },
        );
        assert_eq!(
            plan,
            Some(1),
            "the largest fitting target still drops the oldest turn"
        );
        assert!(
            cuts.iter().all(|&cut| cut > 0),
            "a zero-drop plan is never planned: {cuts:?}"
        );
    }

    #[test]
    fn a_non_positive_reported_scale_is_no_scale() {
        let mut entries = turns();
        let mut cuts = Vec::new();
        let plan = plan_resume_slice_with(
            &mut entries,
            0,
            20_000.0,
            Some(0.0),
            |_, cut| -> Option<usize> {
                cuts.push(cut);
                Some(cut)
            },
        );
        assert_eq!(plan, Some(16));
        assert_eq!(
            cuts,
            vec![16],
            "a zero scale is no reported scale, so the budget plan stands"
        );
    }

    #[test]
    fn a_reported_scale_below_one_searches_within_the_budget() {
        // Twenty 100-token turns; a 1500-token budget with a 0.5 scale must not push the lower
        // bound (MIN_KEEP / scale) above the budget it already failed at.
        let mut entries: Vec<Value> = (0..20)
            .map(|index| user(&format!("e{index}"), 400))
            .collect();
        let plan = plan_resume_slice_with(
            &mut entries,
            0,
            1_500.0,
            Some(0.5),
            |_, cut| -> Option<usize> { (cut >= 6).then_some(cut) },
        );
        assert_eq!(
            plan,
            Some(6),
            "the search stays within the budget and finds the fitting cut"
        );
    }

    #[test]
    fn a_reported_scale_binary_searches_upward_to_the_largest_fitting_cut() {
        let mut entries = turns();
        let plan = plan_resume_slice_with(
            &mut entries,
            0,
            20_000.0,
            Some(2.0),
            |_, cut| -> Option<usize> { (cut >= 14).then_some(cut) },
        );
        assert_eq!(
            plan,
            Some(14),
            "the search climbs above the budget to the last cut that still fits"
        );
    }

    #[test]
    fn a_budget_below_the_minimum_offers_no_cut() {
        let mut entries = turns();
        let mut calls = 0;
        let plan = plan_resume_slice_with(
            &mut entries,
            0,
            MIN_KEEP_TOKENS - 1.0,
            None,
            |_, _| -> Option<usize> {
                calls += 1;
                None
            },
        );
        assert_eq!(plan, None);
        assert_eq!(calls, 0, "a window this small gets no slice at all");
    }

    #[test]
    fn the_fallback_offers_the_earliest_user_turn_that_fits() {
        // The oldest turn is larger than the whole budget, so `find_cut_point` keeps it at every
        // target and the halving never fits; only a cut at the later user turn does.
        let mut entries = vec![
            user("e0", 40_000),
            reply("a0", "stop"),
            user("e2", 400),
            reply("a2", "stop"),
        ];
        let mut offered = Vec::new();
        let plan =
            plan_resume_slice_with(&mut entries, 0, 2_000.0, None, |_, cut| -> Option<usize> {
                offered.push(cut);
                (cut == 2).then_some(cut)
            });
        assert_eq!(
            plan,
            Some(2),
            "the second user turn is the earliest that fits"
        );
        assert!(
            offered.contains(&2),
            "the fallback asks for the user turn: {offered:?}"
        );
    }

    #[test]
    fn the_fallback_offers_no_turn_after_the_last_completed_reply() {
        // The last user turn is the request that just failed: a cut there keeps nothing else.
        let mut entries = vec![
            user("e0", 40_000),
            reply("a0", "stop"),
            user("e2", 400),
            reply("a2", "error"),
        ];
        assert!(resume_slice_user_turns(&entries, 0).is_empty());
        let plan =
            plan_resume_slice_with(&mut entries, 0, 2_000.0, None, |_, cut| -> Option<usize> {
                (cut == 2).then_some(cut)
            });
        assert_eq!(plan, None, "a failed request is no repair");
    }
}
