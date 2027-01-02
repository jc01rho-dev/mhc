use crate::constants::{AGENT_ROW_CAP, TOOL_ROW_CAP};
use std::collections::HashMap;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelChildStatus {
    Queued,
    Running,
    Resuming,
    Ending,
    Finished,
    Failed,
    Cancelled,
}
impl PanelChildStatus {
    pub fn terminal(self) -> bool {
        matches!(self, Self::Finished | Self::Failed | Self::Cancelled)
    }
    pub fn running(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }
}
#[derive(Clone, Debug, PartialEq)]
pub struct PanelChild {
    pub id: String,
    pub name: String,
    pub status: PanelChildStatus,
    pub started_at: u64,
    pub finished_at: Option<u64>,
    pub activity: Option<String>,
    pub cost: Option<f64>,
    pub card: Vec<crate::types::PanelRow>,
    pub category: Option<String>,
    /// The model the child actually runs on (`provider/model:effort`), a fallback hop included (#10705).
    pub model: Option<String>,
    pub parked_reason: Option<String>,
    pub host: Option<String>,
    pub turns: Option<u64>,
    pub tokens: Option<u64>,
}
#[derive(Clone, Debug)]
pub struct PanelToolCall {
    pub name: String,
    pub detail: Option<String>,
    pub at: u64,
}
#[derive(Clone, Debug, Default)]
pub struct PanelChildUpdate {
    pub id: String,
    pub name: Option<String>,
    pub status: Option<PanelChildStatus>,
    pub model: Option<String>,
    pub started_at: Option<u64>,
    pub finished_at: Option<u64>,
    pub activity: Option<String>,
    pub cost: Option<f64>,
    pub card: Option<Vec<crate::types::PanelRow>>,
    pub category: Option<String>,
    pub parked_reason: Option<String>,
    pub host: Option<String>,
    pub turns: Option<u64>,
    pub tokens: Option<u64>,
}
#[derive(Clone, Debug, Default)]
pub struct PanelState {
    pub children: Vec<PanelChild>,
    pub tools: Vec<PanelToolCall>,
    pub child_spend: f64,
    /// Finished rows the cap pushed out, kept as each child's previous state so a re-upsert is not a new one.
    evicted: HashMap<String, PanelChild>,
    /// Spend lives apart from the capped rows: dropping a row must not forget, or recount, its cost.
    spend: HashMap<String, f64>,
}
impl From<PanelChild> for PanelChildUpdate {
    fn from(child: PanelChild) -> Self {
        Self {
            id: child.id,
            name: Some(child.name),
            status: Some(child.status),
            started_at: Some(child.started_at),
            finished_at: child.finished_at,
            activity: child.activity,
            cost: child.cost,
            card: Some(child.card),
            category: child.category,
            model: child.model,
            parked_reason: child.parked_reason,
            host: child.host,
            turns: child.turns,
            tokens: child.tokens,
        }
    }
}
impl PanelState {
    pub fn merge_child(&mut self, update: PanelChildUpdate, now: u64) -> bool {
        let previous = self
            .children
            .iter()
            .find(|child| child.id == update.id)
            .or_else(|| self.evicted.get(&update.id));
        let status = update
            .status
            .or_else(|| previous.map(|child| child.status))
            .unwrap_or(PanelChildStatus::Queued);
        let child = PanelChild {
            name: update
                .name
                .or_else(|| previous.map(|child| child.name.clone()))
                .unwrap_or_else(|| update.id.clone()),
            status,
            category: update
                .category
                .or_else(|| previous.and_then(|child| child.category.clone())),
            model: update
                .model
                .clone()
                .or_else(|| previous.and_then(|child| child.model.clone())),
            parked_reason: if matches!(
                status,
                PanelChildStatus::Resuming | PanelChildStatus::Ending
            ) {
                update
                    .parked_reason
                    .or_else(|| previous.and_then(|child| child.parked_reason.clone()))
            } else {
                None
            },
            host: update
                .host
                .or_else(|| previous.and_then(|child| child.host.clone())),
            turns: update
                .turns
                .or_else(|| previous.and_then(|child| child.turns)),
            tokens: update
                .tokens
                .or_else(|| previous.and_then(|child| child.tokens)),
            started_at: update
                .started_at
                .or_else(|| previous.map(|child| child.started_at))
                .unwrap_or(now),
            finished_at: update
                .finished_at
                .or_else(|| previous.and_then(|child| child.finished_at)),
            activity: update
                .activity
                .or_else(|| previous.and_then(|child| child.activity.clone())),
            cost: update
                .cost
                .or_else(|| previous.and_then(|child| child.cost)),
            card: update
                .card
                .or_else(|| previous.map(|child| child.card.clone()))
                .unwrap_or_default(),
            id: update.id,
        };
        self.upsert_child(child)
    }
    pub fn upsert_child(&mut self, child: PanelChild) -> bool {
        let previous = self
            .children
            .iter()
            .find(|c| c.id == child.id)
            .or_else(|| self.evicted.get(&child.id));
        if previous == Some(&child) {
            return false;
        }
        let previous_index = self.children.iter().position(|c| c.id == child.id);
        // A stopped child's cost is counted once per child: a later record replaces it, never adds to it.
        if child.status.terminal()
            && let Some(cost) = child.cost
        {
            self.spend.insert(child.id.clone(), cost);
        }
        self.evicted.remove(&child.id);
        if let Some(i) = previous_index {
            self.children[i] = child;
        } else {
            self.children.push(child);
        }
        self.child_spend = self.spend.values().copied().sum();
        while self.children.len() > AGENT_ROW_CAP {
            let oldest = self
                .children
                .iter()
                .enumerate()
                .filter(|(_, c)| c.status.terminal())
                .min_by_key(|(_, c)| c.finished_at.unwrap_or(c.started_at))
                .map(|(i, _)| i);
            if let Some(i) = oldest {
                let removed = self.children.remove(i);
                self.evicted.insert(removed.id.clone(), removed);
            } else {
                break;
            }
        }
        self.children.sort_by_key(|c| c.started_at);
        true
    }
    pub fn record_tool(&mut self, call: PanelToolCall) {
        self.tools.push(call);
        if self.tools.len() > TOOL_ROW_CAP {
            self.tools.drain(..self.tools.len() - TOOL_ROW_CAP);
        }
    }
    pub fn clear_tools(&mut self) {
        self.tools.clear();
    }
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn partial_updates_keep_known_fields_and_count_terminal_cost_once() {
        let mut state = PanelState::default();
        state.merge_child(
            PanelChildUpdate {
                id: "child".into(),
                name: Some("worker".into()),
                cost: Some(0.5),
                ..Default::default()
            },
            10,
        );
        assert!(state.merge_child(
            PanelChildUpdate {
                id: "child".into(),
                status: Some(PanelChildStatus::Finished),
                ..Default::default()
            },
            20
        ));
        assert_eq!(state.children[0].name, "worker");
        assert_eq!(state.children[0].started_at, 10);
        assert!((state.child_spend - 0.5).abs() < f64::EPSILON);
        assert!(!state.merge_child(
            PanelChildUpdate {
                id: "child".into(),
                status: Some(PanelChildStatus::Finished),
                ..Default::default()
            },
            30
        ));
        assert!((state.child_spend - 0.5).abs() < f64::EPSILON);
    }
    #[test]
    fn a_child_cost_is_counted_once_even_after_the_cap_drops_its_row() {
        let mut state = PanelState::default();
        let records: Vec<PanelChild> = (0..AGENT_ROW_CAP + 3)
            .map(|index| PanelChild {
                id: format!("c{index}"),
                name: String::new(),
                status: PanelChildStatus::Finished,
                started_at: index as u64,
                finished_at: Some(index as u64 + 1),
                activity: None,
                cost: Some(1.0),
                card: Vec::new(),
                category: None,
                model: None,
                parked_reason: None,
                host: None,
                turns: None,
                tokens: None,
            })
            .collect();
        for record in &records {
            state.upsert_child(record.clone());
        }
        let mut changes = 0;
        for _ in 0..2 {
            for record in &records {
                if state.upsert_child(record.clone()) {
                    changes += 1;
                }
            }
        }
        assert_eq!(state.child_spend, (AGENT_ROW_CAP + 3) as f64);
        assert_eq!(state.children.len(), AGENT_ROW_CAP);
        assert_eq!(changes, 0);
    }
    #[test]
    fn a_later_record_replaces_a_finished_childs_cost() {
        let mut state = PanelState::default();
        state.merge_child(
            PanelChildUpdate {
                id: "a".into(),
                status: Some(PanelChildStatus::Finished),
                started_at: Some(1),
                finished_at: Some(2),
                cost: Some(0.25),
                ..Default::default()
            },
            0,
        );
        state.merge_child(
            PanelChildUpdate {
                id: "a".into(),
                cost: Some(0.4),
                ..Default::default()
            },
            3,
        );
        assert!((state.child_spend - 0.4).abs() < 1e-9);
    }
    #[test]
    fn capacity_never_evicts_running_children() {
        let mut state = PanelState::default();
        for index in 0..AGENT_ROW_CAP + 1 {
            state.merge_child(
                PanelChildUpdate {
                    id: index.to_string(),
                    status: Some(PanelChildStatus::Running),
                    ..Default::default()
                },
                0,
            );
        }
        assert_eq!(state.children.len(), AGENT_ROW_CAP + 1);
        state.merge_child(
            PanelChildUpdate {
                id: "0".into(),
                status: Some(PanelChildStatus::Finished),
                ..Default::default()
            },
            0,
        );
        assert_eq!(state.children.len(), AGENT_ROW_CAP);
        assert!(
            state
                .children
                .iter()
                .all(|child| child.status == PanelChildStatus::Running)
        );
    }
}
