//! Port of senpi packages/ai/src/tool-call-middleware/recovery-content-lifecycle.ts.

use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryContentKind {
    Text,
    Thinking,
    ToolCall,
}

impl RecoveryContentKind {
    /// The kind as senpi names it, for the diagnostic of a refused event.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Thinking => "thinking",
            Self::ToolCall => "toolCall",
        }
    }
}

/// The validator's state, for the diagnostic of an event it refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryContentSnapshot {
    pub active_index: Option<usize>,
    pub active_kind: Option<RecoveryContentKind>,
    pub last_started_index: i64,
}

#[derive(Clone, Copy)]
struct ActiveContent {
    inner_index: usize,
    kind: RecoveryContentKind,
}

/// Allows overlapping native calls while keeping text/thinking content sequential.
pub struct RecoveryContentLifecycle {
    active: Option<ActiveContent>,
    active_tool_calls: HashSet<usize>,
    last_started_inner_index: i64,
}

impl Default for RecoveryContentLifecycle {
    fn default() -> Self {
        Self::new()
    }
}

impl RecoveryContentLifecycle {
    pub fn new() -> Self {
        Self {
            active: None,
            active_tool_calls: HashSet::new(),
            last_started_inner_index: -1,
        }
    }

    pub fn can_start(&self, inner_index: usize, kind: RecoveryContentKind) -> bool {
        self.active.is_none()
            && inner_index as i64 > self.last_started_inner_index
            && (kind == RecoveryContentKind::ToolCall || self.active_tool_calls.is_empty())
    }

    pub fn start(&mut self, inner_index: usize, kind: RecoveryContentKind) {
        self.last_started_inner_index = inner_index as i64;
        if kind == RecoveryContentKind::ToolCall {
            self.active_tool_calls.insert(inner_index);
        } else {
            self.active = Some(ActiveContent { inner_index, kind });
        }
    }

    /// The validator's state, for the diagnostic of an event it refused.
    pub fn snapshot(&self) -> RecoveryContentSnapshot {
        RecoveryContentSnapshot {
            active_index: self.active.map(|active| active.inner_index),
            active_kind: self.active.map(|active| active.kind),
            last_started_index: self.last_started_inner_index,
        }
    }

    pub fn is_active(&self, inner_index: usize, kind: RecoveryContentKind) -> bool {
        if kind == RecoveryContentKind::ToolCall {
            return self.active_tool_calls.contains(&inner_index);
        }
        self.active
            .is_some_and(|active| active.inner_index == inner_index && active.kind == kind)
    }

    pub fn end(&mut self, inner_index: usize, kind: RecoveryContentKind) -> bool {
        if !self.is_active(inner_index, kind) {
            return false;
        }
        if kind == RecoveryContentKind::ToolCall {
            self.active_tool_calls.remove(&inner_index);
        } else {
            self.active = None;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn can_start_before_anything_has_run() {
        let lifecycle = RecoveryContentLifecycle::new();
        assert!(lifecycle.can_start(0, RecoveryContentKind::Text));
    }

    #[test]
    fn only_tool_calls_overlap() {
        let mut lifecycle = RecoveryContentLifecycle::new();
        lifecycle.start(0, RecoveryContentKind::ToolCall);
        assert!(!lifecycle.can_start(0, RecoveryContentKind::ToolCall));
        assert!(!lifecycle.can_start(1, RecoveryContentKind::Text));
        assert!(!lifecycle.can_start(1, RecoveryContentKind::Thinking));
        assert!(lifecycle.can_start(1, RecoveryContentKind::ToolCall));
        lifecycle.start(1, RecoveryContentKind::ToolCall);
        assert!(lifecycle.end(1, RecoveryContentKind::ToolCall));
        assert!(!lifecycle.can_start(2, RecoveryContentKind::Text));
        assert!(!lifecycle.can_start(1, RecoveryContentKind::ToolCall));
        assert!(lifecycle.end(0, RecoveryContentKind::ToolCall));
        assert_eq!(lifecycle.snapshot().last_started_index, 1);
        assert!(lifecycle.can_start(2, RecoveryContentKind::Text));
    }

    #[test]
    fn cannot_start_while_another_content_kind_is_active() {
        let mut lifecycle = RecoveryContentLifecycle::new();
        lifecycle.start(0, RecoveryContentKind::Text);
        assert!(!lifecycle.can_start(1, RecoveryContentKind::ToolCall));
    }

    #[test]
    fn cannot_restart_an_already_ended_index() {
        let mut lifecycle = RecoveryContentLifecycle::new();
        lifecycle.start(0, RecoveryContentKind::Text);
        assert!(lifecycle.end(0, RecoveryContentKind::Text));
        assert!(!lifecycle.can_start(0, RecoveryContentKind::Text));
        assert!(lifecycle.can_start(1, RecoveryContentKind::Text));
    }

    #[test]
    fn end_fails_for_a_mismatched_kind_or_index() {
        let mut lifecycle = RecoveryContentLifecycle::new();
        lifecycle.start(0, RecoveryContentKind::Text);
        assert!(!lifecycle.end(0, RecoveryContentKind::ToolCall));
        assert!(!lifecycle.end(1, RecoveryContentKind::Text));
        assert!(lifecycle.end(0, RecoveryContentKind::Text));
    }
}
