//! The cut search of senpi's resume slice planner (`planResumeSlice` and
//! `planAtEarliestFittingUserTurn` in the builtin compaction extension's `resume-slice.ts`,
//! senpi#3447 and #1873). senpi's agent-session.ts imports that planner. maho-core cannot depend on
//! `maho-ext-compaction`, so the planner there and `AgentSession::reduce_for_switch_target` share
//! this search, each previewing a slice its own way.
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
/// `keep_budget` is what the window leaves the kept context, in tokens charged at `token_scale`
/// reported tokens per estimated token. The cut targets are per-message estimates, so it is
/// converted; the first target is the whole budget and each next one half of the last, down to the
/// least a slice keeps. `find_cut_point` keeps the entry that crosses its budget, so halving never
/// drops one oldest turn larger than the whole budget (senpi#3447): the earliest user turn whose
/// slice fits is the fallback.
pub fn plan_resume_slice_with<T>(
    entries: &mut Vec<Value>,
    boundary: usize,
    keep_budget: f64,
    token_scale: f64,
    mut plan_at: impl FnMut(&mut Vec<Value>, usize) -> Option<T>,
) -> Option<T> {
    if keep_budget < MIN_KEEP_TOKENS {
        return None;
    }
    let to_estimate = |tokens: f64| (tokens / token_scale).floor();
    let min_target = to_estimate(MIN_KEEP_TOKENS).max(1.0);
    let mut target = to_estimate(keep_budget);
    let mut last_cut = None;
    while target >= min_target {
        let cut = find_cut_point(entries.as_slice(), boundary, entries.len(), target as i64)
            .first_kept_entry_index;
        if last_cut != Some(cut) {
            last_cut = Some(cut);
            if let Some(plan) = plan_at(entries, cut) {
                return Some(plan);
            }
        }
        target = (target / 2.0).floor();
    }
    let user_turns = resume_slice_user_turns(entries.as_slice(), boundary);
    plan_at_earliest_fitting_user_turn(&user_turns, |cut| plan_at(entries, cut))
}

/// The user turns after `boundary` a resume slice may start at once `find_cut_point` has found no
/// cut that fits. `find_cut_point` keeps the entry that crosses its budget, so a single oldest turn
/// larger than the whole budget is never dropped by halving that budget; a cut at a user turn is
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
    fn the_halving_walk_offers_each_distinct_cut_once() {
        let mut entries = turns();
        let len = entries.len();
        let mut cuts = Vec::new();
        let plan =
            plan_resume_slice_with(&mut entries, 0, 20_000.0, 1.0, |_, cut| -> Option<usize> {
                cuts.push(cut);
                None
            });
        assert_eq!(plan, None, "no cut fits when the preview always refuses");
        assert!(cuts.len() > 1, "the budget halves more than once: {cuts:?}");
        assert!(
            cuts.windows(2).all(|pair| pair[0] < pair[1]),
            "a smaller budget keeps less, so the cut only moves later: {cuts:?}"
        );
        assert_eq!(
            entries.len(),
            len,
            "the search leaves the list as it found it"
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
            1.0,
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
            plan_resume_slice_with(&mut entries, 0, 2_000.0, 1.0, |_, cut| -> Option<usize> {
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
            plan_resume_slice_with(&mut entries, 0, 2_000.0, 1.0, |_, cut| -> Option<usize> {
                (cut == 2).then_some(cut)
            });
        assert_eq!(plan, None, "a failed request is no repair");
    }
}
