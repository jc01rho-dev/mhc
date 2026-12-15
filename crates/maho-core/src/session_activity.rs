//! Port of senpi packages/coding-agent/src/core/session-activity.ts.
//!
//! The session activity contract every occupancy decision shares. Busy means work the session OWNS
//! that must outlive an idle-eviction decision - not merely a streaming turn.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::lifecycle_wait_items::{WaitSourceItems, normalize_wait_items, wake_source_items};

#[derive(Debug, Clone)]
struct WakeSourceRecord {
    active_count: f64,
    /// How many of the `active_count` items a reopen of the session re-arms (persistent terminal monitors).
    restorable_count: f64,
    children: bool,
    detail: WaitSourceItems,
}

/// Live counts of extension-published wake sources, keyed by source name.
#[derive(Debug, Clone, Default)]
pub struct WakeSourceTracker {
    counts: BTreeMap<String, WakeSourceRecord>,
}

impl WakeSourceTracker {
    /// Folds one wake_source_state payload in. Unknown shapes are ignored: a malformed publisher
    /// must never flip a session to idle by accident.
    pub fn observe(&mut self, data: &Value) {
        let Some(object) = data.as_object() else {
            return;
        };
        let Some(source) = object
            .get("source")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return;
        };
        let Some(active_count) = object
            .get("activeCount")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
        else {
            return;
        };
        if active_count > 0.0 {
            self.counts.insert(
                source.to_owned(),
                WakeSourceRecord {
                    active_count,
                    restorable_count: object
                        .get("restorableCount")
                        .and_then(Value::as_f64)
                        .filter(|v| v.is_finite())
                        .map_or(0.0, |restorable| restorable.max(0.0).min(active_count)),
                    children: object.get("kind").and_then(Value::as_str) == Some("children"),
                    detail: normalize_wait_items(wake_source_items(data), None),
                },
            );
        } else {
            self.counts.remove(source);
        }
    }

    pub fn active_counts(&self) -> ActiveCounts {
        let mut counts = ActiveCounts::default();
        for record in self.counts.values() {
            if record.children {
                counts.children += record.active_count;
            } else {
                counts.background += record.active_count;
            }
        }
        counts
    }

    pub fn has_active(&self) -> bool {
        !self.counts.is_empty()
    }

    pub fn active_sources(&self) -> Vec<&str> {
        self.counts.keys().map(String::as_str).collect()
    }

    /// Sources holding live work a reopen of the session would not bring back (senpi#3872).
    pub fn unrestorable_sources(&self) -> Vec<&str> {
        self.counts
            .iter()
            .filter(|(_, record)| record.active_count > record.restorable_count)
            .map(|(name, _)| name.as_str())
            .collect()
    }

    /// Every live source with its count, kind and the labels of the items it published.
    pub fn details(&self) -> Vec<WakeSourceDetail> {
        self.counts
            .iter()
            .map(|(source, record)| WakeSourceDetail {
                source: source.clone(),
                active_count: record.active_count,
                children: record.children,
                labels: record
                    .detail
                    .items
                    .as_ref()
                    .map(|items| {
                        items
                            .iter()
                            .map(|item| item.description.clone().unwrap_or_else(|| item.id.clone()))
                            .collect()
                    })
                    .unwrap_or_default(),
            })
            .collect()
    }

    /// senpi `sourceCounts`: each live source with the count it last published (senpi#7283).
    pub fn source_counts(&self) -> BTreeMap<String, f64> {
        self.counts
            .iter()
            .map(|(name, record)| (name.clone(), record.active_count))
            .collect()
    }

    /// The named items a live source last published (normalized: deduped, sorted, capped).
    pub fn source_items(&self, source: &str) -> Option<&WaitSourceItems> {
        self.counts.get(source).map(|record| &record.detail)
    }
}

/// One live wake source: what it waits on, as the session's lifecycle reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct WakeSourceDetail {
    pub source: String,
    pub active_count: f64,
    /// A source of the session's own child tasks, not background work.
    pub children: bool,
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ActiveCounts {
    pub children: f64,
    pub background: f64,
}

/// In-session activity signals. Every field means work that must not be evicted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SessionActivitySnapshot {
    pub is_streaming: bool,
    pub is_bash_running: bool,
    pub is_compacting: bool,
    pub has_session_work: bool,
    pub has_active_wake_source: bool,
}

/// The complete session-owned activity predicate.
pub fn is_session_busy_snapshot(snapshot: SessionActivitySnapshot) -> bool {
    snapshot.is_streaming
        || snapshot.is_bash_running
        || snapshot.is_compacting
        || snapshot.has_session_work
        || snapshot.has_active_wake_source
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_published_source_marks_the_session_busy() {
        let mut tracker = WakeSourceTracker::default();
        assert!(!tracker.has_active());
        tracker.observe(&json!({ "source": "terminal", "activeCount": 2 }));
        assert!(tracker.has_active());
        assert_eq!(tracker.active_sources(), vec!["terminal"]);
        assert_eq!(
            tracker.source_counts(),
            BTreeMap::from([("terminal".to_owned(), 2.0)])
        );
    }

    #[test]
    fn a_zero_count_clears_the_source() {
        let mut tracker = WakeSourceTracker::default();
        tracker.observe(&json!({ "source": "terminal", "activeCount": 1 }));
        tracker.observe(&json!({ "source": "terminal", "activeCount": 0 }));
        assert!(!tracker.has_active());
    }

    #[test]
    fn malformed_payloads_are_ignored() {
        let mut tracker = WakeSourceTracker::default();
        tracker.observe(&json!(null));
        tracker.observe(&json!("nope"));
        tracker.observe(&json!({ "source": "", "activeCount": 1 }));
        tracker.observe(&json!({ "source": "x" }));
        tracker.observe(&json!({ "source": "x", "activeCount": "1" }));
        assert!(!tracker.has_active());
    }

    #[test]
    fn counts_preserve_kinds_and_fractional_publishers() {
        let mut tracker = WakeSourceTracker::default();
        tracker.observe(&json!({"source":"child", "activeCount":2, "kind":"children"}));
        tracker.observe(&json!({"source":"monitor", "activeCount":1.5}));
        assert_eq!(
            tracker.active_counts(),
            ActiveCounts {
                children: 2.0,
                background: 1.5
            }
        );
        tracker.observe(&json!({"source":"child", "activeCount":3, "kind":"unknown"}));
        assert_eq!(
            tracker.active_counts(),
            ActiveCounts {
                children: 0.0,
                background: 4.5
            }
        );
        tracker.observe(&json!({"source":"monitor", "activeCount":0}));
        assert_eq!(tracker.active_counts().background, 3.0);
    }

    #[test]
    fn details_name_each_live_source_with_its_count_kind_and_labels() {
        let mut tracker = WakeSourceTracker::default();
        tracker.observe(&json!({"source":"terminal","activeCount":2,"items":[{"id":"b"},{"id":"a","description":"tail"}]}));
        tracker.observe(&json!({"source":"child","activeCount":1,"kind":"children"}));

        let details = tracker.details();

        assert_eq!(
            details,
            vec![
                WakeSourceDetail {
                    source: "child".into(),
                    active_count: 1.0,
                    children: true,
                    labels: vec![],
                },
                WakeSourceDetail {
                    source: "terminal".into(),
                    active_count: 2.0,
                    children: false,
                    labels: vec!["tail".into(), "b".into()],
                },
            ]
        );
    }

    #[test]
    fn named_items_are_kept_next_to_the_count() {
        let mut tracker = WakeSourceTracker::default();
        tracker.observe(&json!({"source":"terminal","activeCount":2,"items":[{"id":"b"},{"id":"a","description":"tail"}]}));
        tracker.observe(&json!({"source":"legacy","activeCount":1,"monitors":[{"id":"m"}]}));
        let items = tracker
            .source_items("terminal")
            .and_then(|d| d.items.clone())
            .expect("items");
        assert_eq!(
            items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(items[0].description.as_deref(), Some("tail"));
        assert_eq!(
            tracker
                .source_items("legacy")
                .and_then(|d| d.items.as_ref())
                .map(Vec::len),
            Some(1)
        );
        assert_eq!(tracker.active_counts().background, 3.0);
    }

    #[test]
    fn a_source_prefers_its_items_over_the_legacy_monitors_list() {
        let mut tracker = WakeSourceTracker::default();
        tracker.observe(&json!({"source":"terminal-monitors","activeCount":1,"items":[{"id":"mon_new"}],"monitors":[{"id":"mon_legacy"}]}));
        tracker.observe(
            &json!({"source":"legacy-monitors","activeCount":1,"monitors":[{"id":"mon_only"}]}),
        );
        let ids = |source: &str| {
            tracker
                .source_items(source)
                .and_then(|detail| detail.items.as_ref())
                .map(|items| items.iter().map(|item| item.id.clone()).collect::<Vec<_>>())
        };
        assert_eq!(ids("terminal-monitors"), Some(vec!["mon_new".to_owned()]));
        assert_eq!(ids("legacy-monitors"), Some(vec!["mon_only".to_owned()]));
    }

    #[test]
    fn restorable_work_never_counts_as_unrestorable() {
        let mut tracker = WakeSourceTracker::default();
        tracker.observe(&json!({"source":"terminal-monitors","activeCount":2,"restorableCount":2}));
        tracker.observe(&json!({"source":"terminal-background-sessions","activeCount":1}));
        assert_eq!(
            tracker.unrestorable_sources(),
            vec!["terminal-background-sessions"]
        );
        tracker.observe(&json!({"source":"terminal-monitors","activeCount":3,"restorableCount":2}));
        assert_eq!(
            tracker.unrestorable_sources(),
            vec!["terminal-background-sessions", "terminal-monitors"]
        );
        // A restorable count is clamped to the active count and ignored when it is not a number.
        tracker.observe(&json!({"source":"terminal-monitors","activeCount":1,"restorableCount":9}));
        tracker.observe(
            &json!({"source":"terminal-background-sessions","activeCount":1,"restorableCount":"1"}),
        );
        assert_eq!(
            tracker.unrestorable_sources(),
            vec!["terminal-background-sessions"]
        );
        assert_eq!(tracker.active_sources().len(), 2);
    }

    #[test]
    fn any_single_field_makes_the_snapshot_busy() {
        assert!(!is_session_busy_snapshot(SessionActivitySnapshot::default()));
        for snapshot in [
            SessionActivitySnapshot {
                is_streaming: true,
                ..Default::default()
            },
            SessionActivitySnapshot {
                is_bash_running: true,
                ..Default::default()
            },
            SessionActivitySnapshot {
                is_compacting: true,
                ..Default::default()
            },
            SessionActivitySnapshot {
                has_session_work: true,
                ..Default::default()
            },
            SessionActivitySnapshot {
                has_active_wake_source: true,
                ..Default::default()
            },
        ] {
            assert!(is_session_busy_snapshot(snapshot));
        }
    }
}
