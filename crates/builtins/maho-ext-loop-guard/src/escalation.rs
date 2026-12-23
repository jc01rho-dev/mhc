use crate::{
    detectors::LoopGuardDetection,
    policy::{BLOCK_NOTICE_THRESHOLD, HARD_STOP_BLOCK_THRESHOLD},
    tracker::ToolCallRecord,
};
use std::collections::BTreeMap;
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoopEscalationDecision {
    Allow,
    Block {
        tool_name: String,
        blocked_call_count: usize,
    },
    HardStop {
        tool_name: String,
        blocked_call_count: usize,
        announce: bool,
    },
}
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum EscalatingKind {
    Identical,
    Discovery,
}
#[derive(Clone, Debug)]
struct LoopEpisode {
    fingerprint: String,
    tool_name: String,
    admitted_notice_count: usize,
    blocked_call_count: usize,
    hard_stop_announced: bool,
}
#[derive(Default)]
pub struct LoopEscalation {
    episodes: BTreeMap<EscalatingKind, LoopEpisode>,
    block_attempts: BTreeMap<String, (EscalatingKind, String)>,
}
impl LoopEscalation {
    pub fn observe_attempt(&mut self, id: &str, record: ToolCallRecord) -> bool {
        self.block_attempts.remove(id);
        let mut armed: Option<(EscalatingKind, String)> = None;
        let mut armed_blocks = 0;
        let mut pattern_changed = false;
        let kinds: Vec<EscalatingKind> = self.episodes.keys().cloned().collect();
        for kind in kinds {
            let Some(episode) = self.episodes.get(&kind) else {
                continue;
            };
            let matches = episode.fingerprint == record.signature
                || (kind == EscalatingKind::Discovery
                    && episode.tool_name == record.tool_name
                    && record.args_json == "{}");
            if !matches {
                if let Some(ep) = self.episodes.remove(&kind) {
                    pattern_changed |= ep.hard_stop_announced;
                }
            } else if episode.admitted_notice_count >= BLOCK_NOTICE_THRESHOLD
                && episode.blocked_call_count >= armed_blocks
            {
                // The episode closest to its hard stop takes the block, so a second one arming never
                // delays it; `Discovery` comes last and wins a tie.
                armed_blocks = episode.blocked_call_count;
                armed = Some((kind, episode.fingerprint.clone()));
            }
        }
        if let Some(key) = armed {
            self.block_attempts.insert(id.into(), key);
        }
        pattern_changed
    }
    pub fn observe_notice(&mut self, detection: &LoopGuardDetection) {
        let (kind, tool_name, fingerprint) = match detection {
            LoopGuardDetection::Identical {
                tool_name,
                fingerprint,
                ..
            } => (
                EscalatingKind::Identical,
                tool_name.clone(),
                fingerprint.clone(),
            ),
            LoopGuardDetection::Discovery {
                tool_name,
                fingerprint,
                ..
            } => (
                EscalatingKind::Discovery,
                tool_name.clone(),
                fingerprint.clone(),
            ),
            _ => return,
        };
        let needs_new = self
            .episodes
            .get(&kind)
            .map(|e| e.fingerprint != fingerprint)
            .unwrap_or(true);
        if needs_new {
            self.episodes.insert(
                kind.clone(),
                LoopEpisode {
                    fingerprint: fingerprint.clone(),
                    tool_name,
                    admitted_notice_count: 0,
                    blocked_call_count: 0,
                    hard_stop_announced: false,
                },
            );
        }
        if let Some(episode) = self.episodes.get_mut(&kind) {
            episode.admitted_notice_count += 1;
        }
    }
    pub fn finish_turn(&mut self) {
        self.block_attempts.clear();
    }
    pub fn consume_tool_call(&mut self, id: &str) -> LoopEscalationDecision {
        let Some((kind, fingerprint)) = self.block_attempts.remove(id) else {
            return LoopEscalationDecision::Allow;
        };
        let Some(episode) = self.episodes.get_mut(&kind) else {
            return LoopEscalationDecision::Allow;
        };
        if episode.fingerprint != fingerprint {
            return LoopEscalationDecision::Allow;
        }
        episode.blocked_call_count += 1;
        if episode.blocked_call_count >= HARD_STOP_BLOCK_THRESHOLD {
            let announce = !episode.hard_stop_announced;
            episode.hard_stop_announced = true;
            return LoopEscalationDecision::HardStop {
                tool_name: episode.tool_name.clone(),
                blocked_call_count: episode.blocked_call_count,
                announce,
            };
        }
        LoopEscalationDecision::Block {
            tool_name: episode.tool_name.clone(),
            blocked_call_count: episode.blocked_call_count,
        }
    }
    pub fn reset(&mut self) {
        self.episodes.clear();
        self.block_attempts.clear();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::tracker::ToolCallTracker;
    fn armed() -> (LoopEscalation, ToolCallRecord) {
        let record = ToolCallTracker::default().record("read", None);
        let mut escalation = LoopEscalation::default();
        let detection = LoopGuardDetection::Identical {
            tool_name: "read".into(),
            count: 3,
            fingerprint: record.signature.clone(),
        };
        escalation.observe_notice(&detection);
        // As at execution start: the attempt is recorded first, then the notice it triggers.
        escalation.observe_attempt("activating", record.clone());
        escalation.observe_notice(&detection);
        assert_eq!(
            escalation.consume_tool_call("activating"),
            LoopEscalationDecision::Allow
        );
        (escalation, record)
    }
    /// Upstream: either discovery scope is blocked once the named scope was warned about twice.
    #[test]
    fn a_warned_discovery_loop_blocks_its_unscoped_call() {
        let mut tracker = ToolCallTracker::default();
        let named = tracker.record(
            "mcp_list_resources",
            Some(&serde_json::json!({"server": "srv"})),
        );
        let unscoped = tracker.record("mcp_list_resources", Some(&serde_json::json!({})));
        let mut escalation = LoopEscalation::default();
        let detection = LoopGuardDetection::Discovery {
            tool_name: "mcp_list_resources".into(),
            count: 3,
            fingerprint: named.signature,
        };
        escalation.observe_notice(&detection);
        escalation.observe_attempt("activating", unscoped.clone());
        escalation.observe_notice(&detection);
        assert_eq!(
            escalation.consume_tool_call("activating"),
            LoopEscalationDecision::Allow
        );
        escalation.observe_attempt("next", unscoped);
        assert!(matches!(
            escalation.consume_tool_call("next"),
            LoopEscalationDecision::Block {
                blocked_call_count: 1,
                ..
            }
        ));
    }
    #[test]
    fn block_begins_after_second_notice_call() {
        let (mut escalation, record) = armed();
        escalation.observe_attempt("next", record);
        let result = escalation.consume_tool_call("next");
        assert!(matches!(
            result,
            LoopEscalationDecision::Block {
                blocked_call_count: 1,
                ..
            }
        ));
    }
    #[test]
    fn hard_stop_announces_only_once() {
        let (mut escalation, record) = armed();
        let mut decisions = Vec::new();
        for i in 0..4 {
            let id = i.to_string();
            escalation.observe_attempt(&id, record.clone());
            decisions.push(escalation.consume_tool_call(&id));
        }
        assert!(matches!(
            decisions[2],
            LoopEscalationDecision::HardStop { announce: true, .. }
        ));
        assert!(matches!(
            decisions[3],
            LoopEscalationDecision::HardStop {
                announce: false,
                ..
            }
        ));
    }
    #[test]
    fn a_discovery_loop_arming_late_does_not_delay_the_hard_stop() {
        let (mut escalation, record) = armed();
        for id in ["first", "second"] {
            escalation.observe_attempt(id, record.clone());
            escalation.consume_tool_call(id);
        }
        let discovery = LoopGuardDetection::Discovery {
            tool_name: record.tool_name.clone(),
            count: 3,
            fingerprint: record.signature.clone(),
        };
        escalation.observe_notice(&discovery);
        escalation.observe_notice(&discovery);
        escalation.observe_attempt("third", record);
        assert!(matches!(
            escalation.consume_tool_call("third"),
            LoopEscalationDecision::HardStop {
                blocked_call_count: 3,
                ..
            }
        ));
    }
    #[test]
    fn changed_pattern_resets_episode() {
        let other = ToolCallTracker::default().record("bash", None);
        // Reported as a change only once a hard stop was announced: before that there is no hold to lift.
        for (blocked_calls, expected) in [(0, false), (3, true)] {
            let (mut escalation, record) = armed();
            for i in 0..blocked_calls {
                let id = i.to_string();
                escalation.observe_attempt(&id, record.clone());
                escalation.consume_tool_call(&id);
            }
            assert_eq!(escalation.observe_attempt("new", other.clone()), expected);
            assert_eq!(
                escalation.consume_tool_call("new"),
                LoopEscalationDecision::Allow
            );
            escalation.observe_attempt("again", record);
            assert_eq!(
                escalation.consume_tool_call("again"),
                LoopEscalationDecision::Allow
            );
        }
    }
    #[test]
    fn turn_end_discards_pending_attempts() {
        let (mut escalation, record) = armed();
        escalation.observe_attempt("pending", record);
        escalation.finish_turn();
        let result = escalation.consume_tool_call("pending");
        assert_eq!(result, LoopEscalationDecision::Allow);
    }
}
