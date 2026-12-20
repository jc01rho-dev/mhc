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
    kind: EscalatingKind,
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
        let mut pattern_changed = false;
        let kinds: Vec<EscalatingKind> = self.episodes.keys().cloned().collect();
        for kind in kinds {
            let episode = self.episodes.get(&kind).unwrap();
            let matches = episode.fingerprint == record.signature
                || (kind == EscalatingKind::Discovery
                    && episode.tool_name == record.tool_name
                    && record.args_json == "{}");
            if !matches {
                if let Some(ep) = self.episodes.remove(&kind) {
                    pattern_changed |= ep.hard_stop_announced;
                }
            } else if episode.admitted_notice_count >= BLOCK_NOTICE_THRESHOLD
                && (armed.is_none() || kind == EscalatingKind::Discovery)
            {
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
                    kind: kind.clone(),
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
        escalation.observe_notice(&detection);
        escalation.observe_attempt("activating", record.clone());
        assert_eq!(
            escalation.consume_tool_call("activating"),
            LoopEscalationDecision::Allow
        );
        (escalation, record)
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
    fn changed_pattern_resets_episode() {
        let (mut escalation, _) = armed();
        let record = ToolCallTracker::default().record("bash", None);
        let changed = escalation.observe_attempt("new", record);
        let result = escalation.consume_tool_call("new");
        assert!(changed);
        assert_eq!(result, LoopEscalationDecision::Allow);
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
