//! What a goal waits for, and what the model has to hear about those channels (senpi dbe3480ea).

use crate::wait_progress::ResumptionChannelCounts;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Sources whose channels senpi watches itself. Any other source is watched only while its reports carry
/// `stalled`, also when it is empty: that list says that its publisher looks for channels that can no
/// longer deliver.
const WATCHED_SOURCES: [&str; 2] = ["terminal-monitors", "terminal-background-sessions"];

/// One producer's channels. `awaited`: the count is the parked wait's, the source has not reported since the start.
#[derive(Clone, Default)]
struct Source {
    live: f64,
    stalled: BTreeSet<String>,
    children: bool,
    awaited: bool,
    watched: bool,
}

#[derive(Clone, Copy)]
struct Loss {
    from: f64,
    to: f64,
}

struct Notice {
    source: String,
    text: String,
}

struct StalledItem {
    id: String,
    description: Option<String>,
    reason: String,
}

struct SilentItem {
    id: String,
    description: Option<String>,
    since_ms: f64,
}

fn text(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str)
}

fn stalled_items(event: Option<&Value>) -> Vec<StalledItem> {
    event
        .and_then(|data| data.get("stalled"))
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |items| {
            items
                .iter()
                .filter_map(|item| {
                    Some(StalledItem {
                        id: text(item.get("id"))?.to_owned(),
                        description: text(item.get("description")).map(str::to_owned),
                        reason: text(item.get("reason")).unwrap_or_default().to_owned(),
                    })
                })
                .collect()
        })
}

fn silent_items(event: Option<&Value>) -> Vec<SilentItem> {
    event
        .and_then(|data| data.get("silent"))
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |items| {
            items
                .iter()
                .filter_map(|item| {
                    Some(SilentItem {
                        id: text(item.get("id"))?.to_owned(),
                        description: text(item.get("description")).map(str::to_owned),
                        since_ms: item.get("sinceMs").and_then(Value::as_f64)?,
                    })
                })
                .collect()
        })
}

fn event_kind(event: Option<&Value>) -> Option<&str> {
    text(event.and_then(|data| data.get("kind")))
}

fn count_text(count: f64) -> String {
    if count.fract() == 0.0 {
        format!("{}", count as u64)
    } else {
        maho_ai::utils::js::number_to_string(count)
    }
}

fn label(id: &str, description: Option<&str>) -> String {
    match description {
        None => id.to_owned(),
        Some(description) => format!("{id} ({description})"),
    }
}

fn iso_timestamp(since_ms: f64) -> String {
    chrono::DateTime::from_timestamp_millis(since_ms as i64)
        .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_else(|| count_text(since_ms))
}

fn stalled_key(source: &str, id: &str) -> String {
    format!("stalled:{source}:{id}")
}

/// Whether live channels are gone without a word. One that stalled in between is not: its own notice names it.
fn some_vanished(
    before_live: f64,
    before_stalled: &BTreeSet<String>,
    now_live: f64,
    now_stalled: &BTreeSet<String>,
) -> bool {
    let newly_stalled = now_stalled
        .iter()
        .filter(|id| !before_stalled.contains(*id))
        .count() as f64;
    now_live + newly_stalled < before_live
}

/// What a goal waits for. A wait may stay silent only while each of its channels can still deliver, so this owner
/// also keeps what the model has to hear: a channel that stalled, one that has been silent for long, a source that
/// did not come back after a restart, and a count that fell without anything being delivered.
#[derive(Default)]
pub struct WaitChannels {
    sources: BTreeMap<String, Source>,
    losses: BTreeMap<String, Loss>,
    total_before_loss: f64,
    /// Notices by channel; each is told once, and again only after the channel was fine in between.
    notices: BTreeMap<String, Notice>,
    told: BTreeSet<String>,
}

impl WaitChannels {
    pub fn report(&mut self, source: &str, active_count: f64, event: Option<&Value>) {
        let total_before = self.total();
        let before = self.sources.get(source).cloned();
        let stalled = stalled_items(event);
        let silent = silent_items(event);
        let live = (active_count - stalled.len() as f64).max(0.0);
        let children = event_kind(event) == Some("children")
            || (event_kind(event).is_none() && source == "senpi-task");
        let watched = WATCHED_SOURCES.contains(&source)
            || event.is_some_and(|data| data.get("stalled").is_some());
        let stalled_ids: BTreeSet<String> = stalled.iter().map(|item| item.id.clone()).collect();
        self.sources.insert(
            source.into(),
            Source {
                live,
                stalled: stalled_ids.clone(),
                children,
                awaited: false,
                watched,
            },
        );
        let mut notices: BTreeMap<String, String> = BTreeMap::new();
        for item in &stalled {
            notices.insert(
                stalled_key(source, &item.id),
                format!(
                    "{} can no longer deliver: {}.",
                    label(&item.id, item.description.as_deref()),
                    item.reason
                ),
            );
        }
        for item in &silent {
            notices.insert(
                format!("silent:{source}:{}:{}", item.id, count_text(item.since_ms)),
                format!(
                    "{} has produced nothing since {}. It may still be working: look at it.",
                    label(&item.id, item.description.as_deref()),
                    iso_timestamp(item.since_ms)
                ),
            );
        }
        let stale: Vec<String> = self
            .notices
            .iter()
            .filter(|(key, notice)| notice.source == source && !notices.contains_key(*key))
            .map(|(key, _)| key.clone())
            .collect();
        for key in stale {
            self.notices.remove(&key);
            self.told.remove(&key);
        }
        for (key, notice) in notices {
            self.notices.insert(
                key,
                Notice {
                    source: source.into(),
                    text: notice,
                },
            );
        }
        // The wait is over, and what its last channels had to say may still be on the way: a monitor holds its lines back
        // for a moment. Only after a restart can nothing come any more.
        let before_awaited = before.as_ref().is_some_and(|before| before.awaited);
        let before_live = before.as_ref().map_or(0.0, |before| before.live);
        let before_stalled = before
            .as_ref()
            .map_or_else(BTreeSet::new, |before| before.stalled.clone());
        // Only a report that actually drained a non-awaited live channel explains the earlier losses;
        // an unrelated source reporting `0 -> 0` must not erase the loss of a restored wait.
        if total_before > 0.0 && self.total() == 0.0 && !before_awaited {
            self.losses.clear();
        } else if some_vanished(before_live, &before_stalled, live, &stalled_ids) {
            if self.losses.is_empty() {
                self.total_before_loss = total_before;
            }
            let from = self
                .losses
                .get(source)
                .map_or(before_live, |loss| loss.from);
            self.losses.insert(source.into(), Loss { from, to: live });
        } else if live >= self.losses.get(source).map_or(0.0, |loss| loss.from) {
            self.losses.remove(source);
        }
    }

    /// After a restart: the parked wait's sources count as live until they report, and one that reported less has lost some.
    pub fn expect(&mut self, parked: &ResumptionChannelCounts, told: &[String]) {
        self.told = told.iter().cloned().collect();
        for (source, from) in parked {
            let known = self.sources.get(source).cloned();
            let prefix = stalled_key(source, "");
            let stalled: BTreeSet<String> = told
                .iter()
                .filter(|key| key.starts_with(&prefix))
                .map(|key| key[prefix.len()..].to_owned())
                .collect();
            match known {
                None => {
                    // The parked wait was as long as its sources allowed; what this source allows now is decided by its report.
                    self.sources.insert(
                        source.clone(),
                        Source {
                            live: *from,
                            stalled,
                            children: source == "senpi-task",
                            awaited: *from > 0.0,
                            watched: true,
                        },
                    );
                }
                Some(known) => {
                    if some_vanished(*from, &stalled, known.live, &known.stalled) {
                        self.losses.insert(
                            source.clone(),
                            Loss {
                                from: *from,
                                to: known.live,
                            },
                        );
                    }
                }
            }
        }
        self.total_before_loss = parked.values().sum();
    }

    pub fn awaits_reports(&self) -> bool {
        self.sources.values().any(|source| source.awaited)
    }

    /// Sources that never reported after the restart cannot be waited for any longer.
    pub fn give_up_on_unreported(&mut self) {
        for (source, state) in self.sources.iter_mut() {
            if !state.awaited {
                continue;
            }
            state.live = 0.0;
            state.awaited = false;
            self.notices.insert(
                format!("unreported:{source}"),
                Notice {
                    source: source.clone(),
                    text: format!("{source} has not reported since the session started again."),
                },
            );
        }
    }

    /// A turn heard by itself that these channels stalled: their own notice was among its messages.
    pub fn note_told(&mut self, source: &str, ids: &[String]) {
        for id in ids {
            self.told.insert(stalled_key(source, id));
        }
    }

    /// A count that fell is explained by the turn that starts now.
    pub fn explain_losses(&mut self) {
        self.losses.clear();
    }

    pub fn has_untold_notice(&self) -> bool {
        self.notices.keys().any(|key| !self.told.contains(key))
    }

    /// Something else may have taken a lost channel's place, such as the queue that holds its result.
    pub fn has_loss(&self) -> bool {
        !self.losses.is_empty() && self.total() < self.total_before_loss
    }

    /// What the next continuation has to say, each line once.
    pub fn take_notices(&mut self) -> Vec<String> {
        let mut texts: Vec<String> = self
            .notices
            .iter()
            .filter(|(key, _)| !self.told.contains(*key))
            .map(|(_, notice)| notice.text.clone())
            .collect();
        for key in self.notices.keys() {
            self.told.insert(key.clone());
        }
        if self.has_loss() {
            for (source, loss) in &self.losses {
                texts.push(format!(
                    "{source} went from {} to {} live channels and delivered nothing.",
                    count_text(loss.from),
                    count_text(loss.to)
                ));
            }
        }
        self.losses.clear();
        texts
    }

    pub fn told(&self) -> Vec<String> {
        self.told.iter().cloned().collect()
    }

    pub fn count(&self, source: &str) -> f64 {
        self.sources.get(source).map_or(0.0, |source| source.live)
    }

    pub fn total(&self) -> f64 {
        self.sources.values().map(|source| source.live).sum()
    }

    /// Whether every live channel is watched. Only then does silence mean that nothing happened.
    pub fn all_watched(&self) -> bool {
        self.sources
            .values()
            .all(|source| source.live == 0.0 || source.watched)
    }

    pub fn children(&self) -> f64 {
        self.sources
            .values()
            .filter(|source| source.children)
            .map(|source| source.live)
            .sum()
    }

    pub fn snapshot(&self) -> ResumptionChannelCounts {
        self.sources
            .iter()
            .map(|(source, state)| (source.clone(), state.live))
            .collect()
    }

    pub fn live(&self) -> Vec<String> {
        self.sources
            .iter()
            .filter(|(_, state)| state.live > 0.0)
            .map(|(source, _)| source.clone())
            .collect()
    }

    pub fn clear(&mut self) {
        self.sources.clear();
        self.losses.clear();
        self.notices.clear();
        self.told.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_stalled_channel_is_told_once_and_counted_out_of_the_live_channels() {
        let mut channels = WaitChannels::default();
        channels.report(
            "terminal-monitors",
            2.0,
            Some(&json!({"source":"terminal-monitors","activeCount":2,"stalled":[{"id":"m1","description":"build","reason":"the monitor is paused and drops its output"}]})),
        );
        assert_eq!(channels.total(), 1.0);
        assert!(channels.has_untold_notice());
        assert_eq!(
            channels.take_notices(),
            ["m1 (build) can no longer deliver: the monitor is paused and drops its output."]
        );
        assert!(!channels.has_untold_notice());
        assert!(channels.take_notices().is_empty());
        // The channel is fine again, then stalls again: the notice is told again.
        channels.report(
            "terminal-monitors",
            2.0,
            Some(&json!({"source":"terminal-monitors","activeCount":2,"stalled":[]})),
        );
        channels.report(
            "terminal-monitors",
            2.0,
            Some(&json!({"source":"terminal-monitors","activeCount":2,"stalled":[{"id":"m1","reason":"paused"}]})),
        );
        assert_eq!(
            channels.take_notices(),
            ["m1 can no longer deliver: paused."]
        );
    }

    #[test]
    fn a_count_that_fell_without_a_word_is_a_loss_until_the_next_turn_explains_it() {
        let mut channels = WaitChannels::default();
        channels.report(
            "terminal-monitors",
            2.0,
            Some(&json!({"source":"terminal-monitors","activeCount":2})),
        );
        channels.report(
            "terminal-monitors",
            1.0,
            Some(&json!({"source":"terminal-monitors","activeCount":1})),
        );
        assert!(channels.has_loss());
        assert_eq!(
            channels.take_notices(),
            ["terminal-monitors went from 2 to 1 live channels and delivered nothing."]
        );
        assert!(!channels.has_loss());
        // A channel that stalled in between is named by its own notice, not as a loss.
        let mut stalled = WaitChannels::default();
        stalled.report(
            "terminal-monitors",
            2.0,
            Some(&json!({"source":"terminal-monitors","activeCount":2})),
        );
        stalled.report(
            "terminal-monitors",
            2.0,
            Some(&json!({"source":"terminal-monitors","activeCount":2,"stalled":[{"id":"m2","reason":"paused"}]})),
        );
        assert!(!stalled.has_loss());
        // The last channel ended: the wait is over and nothing is called lost.
        let mut drained = WaitChannels::default();
        drained.report(
            "senpi-task",
            1.0,
            Some(&json!({"source":"senpi-task","activeCount":1,"kind":"children"})),
        );
        drained.report(
            "senpi-task",
            0.0,
            Some(&json!({"source":"senpi-task","activeCount":0,"kind":"children"})),
        );
        assert!(!drained.has_loss());
        assert_eq!(drained.total(), 0.0);
    }

    #[test]
    fn only_sources_that_look_for_stalled_channels_are_watched_and_child_sources_count_as_lanes() {
        let mut channels = WaitChannels::default();
        channels.report(
            "terminal-monitors",
            1.0,
            Some(&json!({"source":"terminal-monitors","activeCount":1})),
        );
        assert!(channels.all_watched());
        channels.report(
            "custom",
            1.0,
            Some(&json!({"source":"custom","activeCount":1})),
        );
        assert!(!channels.all_watched());
        channels.report(
            "custom",
            1.0,
            Some(&json!({"source":"custom","activeCount":1,"stalled":[]})),
        );
        assert!(channels.all_watched());
        channels.report(
            "senpi-task",
            2.0,
            Some(&json!({"source":"senpi-task","activeCount":2,"kind":"children"})),
        );
        assert_eq!(channels.children(), 2.0);
        channels.report(
            "senpi-task",
            2.0,
            Some(&json!({"source":"senpi-task","activeCount":2})),
        );
        assert_eq!(
            channels.children(),
            2.0,
            "senpi-task reports without a kind are lanes too"
        );
        assert_eq!(
            channels.live(),
            vec![
                "custom".to_owned(),
                "senpi-task".to_owned(),
                "terminal-monitors".to_owned()
            ]
        );
    }

    #[test]
    fn after_a_restart_a_source_that_never_reports_is_given_up_and_a_smaller_report_is_a_loss() {
        let mut channels = WaitChannels::default();
        let parked = ResumptionChannelCounts::from([
            ("senpi-task".to_owned(), 2.0),
            ("terminal-monitors".to_owned(), 1.0),
        ]);
        channels.expect(&parked, &[]);
        assert!(channels.awaits_reports());
        assert_eq!(channels.total(), 3.0);
        channels.report(
            "senpi-task",
            1.0,
            Some(&json!({"source":"senpi-task","activeCount":1,"kind":"children"})),
        );
        assert!(
            channels.awaits_reports(),
            "the other source has still not reported"
        );
        assert!(channels.has_loss());
        channels.give_up_on_unreported();
        assert!(!channels.awaits_reports());
        assert_eq!(channels.total(), 1.0);
        assert_eq!(
            channels.take_notices(),
            [
                "terminal-monitors has not reported since the session started again.",
                "senpi-task went from 2 to 1 live channels and delivered nothing."
            ]
        );
    }

    #[test]
    fn an_unrelated_zero_report_does_not_erase_the_loss_of_a_restored_wait() {
        let mut channels = WaitChannels::default();
        let parked = ResumptionChannelCounts::from([("terminal-monitors".to_owned(), 1.0)]);
        channels.expect(&parked, &[]);
        channels.report(
            "terminal-monitors",
            0.0,
            Some(&json!({"source":"terminal-monitors","activeCount":0})),
        );
        assert!(channels.has_loss());
        channels.report(
            "custom",
            0.0,
            Some(&json!({"source":"custom","activeCount":0})),
        );
        assert!(
            channels.has_loss(),
            "an unrelated `0 -> 0` report is not the report that drained the wait"
        );
        assert_eq!(
            channels.take_notices(),
            ["terminal-monitors went from 1 to 0 live channels and delivered nothing."]
        );
    }
    #[test]
    fn silent_channels_are_told_with_their_instant() {
        let mut channels = WaitChannels::default();
        channels.report(
            "terminal-background-sessions",
            1.0,
            Some(&json!({"source":"terminal-background-sessions","activeCount":1,"silent":[{"id":"b1","sinceMs":0}]})),
        );
        assert_eq!(
            channels.take_notices(),
            [
                "b1 has produced nothing since 1970-01-01T00:00:00.000Z. It may still be working: look at it."
            ]
        );
    }
}
