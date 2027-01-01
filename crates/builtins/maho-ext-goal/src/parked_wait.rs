use crate::cache_warm::{GOAL_CACHE_WARMUP_ENTRY_TYPE, GoalCacheWarmMetrics};
use crate::wait_progress::ResumptionChannelCounts;
use maho_ext_api::SessionEntry;
use serde_json::Value;

/// Records a wait that no cache-warm card stands for: kept across a turn, or without a timer under
/// `/goal-wake lanes` (senpi dbe3480ea).
pub const GOAL_WAIT_PARKED_ENTRY_TYPE: &str = "goal-wait-parked";

#[derive(Clone, Debug, PartialEq)]
pub struct ParkedGoalTimer {
    pub iteration: f64,
    pub delay_ms: f64,
    pub due_at_ms: f64,
    pub cache: Option<GoalCacheWarmMetrics>,
    pub quiet: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ParkedGoalWait {
    /// Absent while `/goal-wake lanes` parks the re-check.
    pub timer: Option<ParkedGoalTimer>,
    /// What the goal waited for, by source; empty on entries written before sources were recorded.
    pub wake_sources: ResumptionChannelCounts,
    /// Notices about those channels the model has already read.
    pub told_notices: Vec<String>,
}

/// Finds the wait a retired extension generation or an ended host left parked for `goal_id`, so the
/// next one goes on with that same wait instead of starting a new one. The branch tail is
/// authoritative: any message after the last wait entry means a turn ran since, so nothing is parked
/// any more.
pub fn find_parked_goal_wait(entries: &[SessionEntry], goal_id: &str) -> Option<ParkedGoalWait> {
    for entry in entries.iter().rev() {
        if entry.kind == "message" || entry.kind == "custom_message" {
            return None;
        }
        if entry.kind != "custom" {
            continue;
        }
        let custom_type = entry.data.get("customType").and_then(Value::as_str);
        if custom_type == Some(GOAL_CACHE_WARMUP_ENTRY_TYPE) {
            let data = entry.data.get("data")?;
            let wait = parse_parked_wait(data, goal_id)?;
            return (wait.timer.is_some()
                && data.get("phase").and_then(Value::as_str) == Some("scheduled"))
            .then_some(wait);
        }
        if custom_type == Some(GOAL_WAIT_PARKED_ENTRY_TYPE) {
            return parse_parked_wait(entry.data.get("data")?, goal_id);
        }
    }
    None
}
fn number(value: &Value, field: &str) -> Option<f64> {
    value
        .get(field)?
        .as_f64()
        .filter(|number| number.is_finite())
}
fn parse_timer(data: &Value) -> Option<ParkedGoalTimer> {
    let iteration = number(data, "iteration")?;
    if iteration.fract() != 0.0 || iteration < 1.0 {
        return None;
    }
    let delay_ms = number(data, "delayMs")?;
    if delay_ms <= 0.0 {
        return None;
    }
    let due_at_ms = number(data, "dueAtMs")?;
    let cache = data.get("cache").and_then(|cache| {
        Some(GoalCacheWarmMetrics {
            cached_tokens: number(cache, "cachedTokens")?,
            ttl_seconds: number(cache, "ttlSeconds"),
            cache_lifetime: cache
                .get("cacheLifetime")
                .and_then(Value::as_str)
                .map(str::to_owned),
            estimated_saved_usd: number(cache, "estimatedSavedUsd"),
        })
    });
    Some(ParkedGoalTimer {
        iteration,
        delay_ms,
        due_at_ms,
        cache,
        quiet: data.get("quiet").and_then(Value::as_bool) == Some(true),
    })
}
fn parse_counts(value: Option<&Value>) -> ResumptionChannelCounts {
    value
        .and_then(Value::as_object)
        .map_or_else(ResumptionChannelCounts::new, |counts| {
            counts
                .iter()
                .filter_map(|(source, count)| {
                    let count = count.as_f64()?;
                    (count.is_finite() && count.fract() == 0.0 && count > 0.0)
                        .then(|| (source.clone(), count))
                })
                .collect()
        })
}
fn parse_strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
}
fn parse_parked_wait(data: &Value, goal_id: &str) -> Option<ParkedGoalWait> {
    if data.get("goalId").and_then(Value::as_str) != Some(goal_id) {
        return None;
    }
    Some(ParkedGoalWait {
        timer: parse_timer(data),
        wake_sources: parse_counts(data.get("wakeSources")),
        told_notices: parse_strings(data.get("toldNotices")),
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    fn entry(kind: &str, data: Value) -> SessionEntry {
        SessionEntry {
            id: "e".into(),
            parent_id: None,
            timestamp: "0".into(),
            kind: kind.into(),
            data,
        }
    }
    fn scheduled(goal_id: &str) -> SessionEntry {
        entry(
            "custom",
            serde_json::json!({"customType":GOAL_CACHE_WARMUP_ENTRY_TYPE,"data":{"phase":"scheduled","goalId":goal_id,"iteration":2,"delayMs":270000,"dueAtMs":400000,"cache":{"cachedTokens":120000,"ttlSeconds":300.5}}}),
        )
    }
    fn parked(goal_id: &str, data: Value) -> SessionEntry {
        let mut entry = entry(
            "custom",
            serde_json::json!({"customType":GOAL_WAIT_PARKED_ENTRY_TYPE,"data":{"goalId":goal_id,"wakeSources":{"senpi-task":1},"toldNotices":["stalled:terminal-monitors:m1"]}}),
        );
        for (key, value) in data.as_object().expect("object") {
            entry.data["data"][key.as_str()] = value.clone();
        }
        entry
    }
    #[test]
    fn restores_parked_wait_and_fractional_cache_ttl() {
        let result = find_parked_goal_wait(&[scheduled("g")], "g").unwrap();
        let timer = result.timer.unwrap();
        assert!((timer.iteration - 2.0).abs() < f64::EPSILON);
        assert!((timer.cache.unwrap().ttl_seconds.unwrap() - 300.5).abs() < f64::EPSILON);
        assert!(!timer.quiet);
    }
    #[test]
    fn a_kept_wait_after_a_turn_is_found_without_a_timer_and_keeps_its_sources_and_told_notices() {
        let result = find_parked_goal_wait(&[parked("g", serde_json::json!({}))], "g").unwrap();
        assert!(result.timer.is_none());
        assert_eq!(
            result.wake_sources,
            ResumptionChannelCounts::from([("senpi-task".to_owned(), 1.0)])
        );
        assert_eq!(result.told_notices, ["stalled:terminal-monitors:m1"]);
        let timed = find_parked_goal_wait(
            &[parked(
                "g",
                serde_json::json!({"iteration":3,"delayMs":3600000,"dueAtMs":5000000,"quiet":true}),
            )],
            "g",
        )
        .unwrap();
        let timer = timed.timer.unwrap();
        assert_eq!(timer.iteration, 3.0);
        assert!(timer.quiet);
    }
    #[test]
    fn a_parked_wait_for_another_goal_or_before_a_newer_message_is_not_restored() {
        assert!(find_parked_goal_wait(&[parked("other", serde_json::json!({}))], "g").is_none());
        assert!(
            find_parked_goal_wait(
                &[
                    parked("g", serde_json::json!({})),
                    entry("message", Value::Null)
                ],
                "g"
            )
            .is_none()
        );
    }
    #[test]
    fn a_cache_warm_entry_that_is_not_scheduled_parks_nothing() {
        let mut resumed = scheduled("g");
        resumed.data["data"]["phase"] = serde_json::json!("resumed");
        assert!(find_parked_goal_wait(&[resumed], "g").is_none());
    }
    #[test]
    fn newer_message_invalidates_wait() {
        let result = find_parked_goal_wait(&[scheduled("g"), entry("message", Value::Null)], "g");
        assert!(result.is_none());
    }
    #[test]
    fn newer_custom_message_invalidates_wait() {
        let result =
            find_parked_goal_wait(&[scheduled("g"), entry("custom_message", Value::Null)], "g");
        assert!(result.is_none());
    }
    #[test]
    fn latest_other_goal_wait_does_not_restore_older_one() {
        let result = find_parked_goal_wait(&[scheduled("g"), scheduled("other")], "g");
        assert!(result.is_none());
    }
    #[test]
    fn unrelated_custom_entry_is_skipped() {
        let result = find_parked_goal_wait(
            &[
                scheduled("g"),
                entry("custom", serde_json::json!({"customType":"other"})),
            ],
            "g",
        );
        assert!(result.is_some());
    }
    #[test]
    fn malformed_delay_invalidates_wait() {
        let mut entry = scheduled("g");
        entry.data["data"]["delayMs"] = serde_json::json!(0);
        let result = find_parked_goal_wait(&[entry], "g");
        assert!(result.is_none());
    }
    #[test]
    fn fractional_iteration_invalidates_wait() {
        let mut entry = scheduled("g");
        entry.data["data"]["iteration"] = serde_json::json!(1.5);
        let result = find_parked_goal_wait(&[entry], "g");
        assert!(result.is_none());
    }
    #[test]
    fn malformed_optional_cache_is_ignored() {
        let mut entry = scheduled("g");
        entry.data["data"]["cache"] = serde_json::json!({"cachedTokens":"bad"});
        let result = find_parked_goal_wait(&[entry], "g").unwrap();
        assert!(result.timer.unwrap().cache.is_none());
    }
}
