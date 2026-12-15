//! Port of senpi `packages/coding-agent/src/core/background-set.ts` (senpi#7862): the session's live background set.
//!
//! Detached eval cells and background bash sessions are the work that keeps running after a turn ended. Both
//! producers already publish it as `wake_source_state` snapshots; this is the one projection of those snapshots an
//! RPC client reads (`list_background`, the `background_set` event).
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What one background item is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundItemKind {
    /// A detached eval cell (`senpi-codemode`).
    EvalCell,
    /// A background bash session (`terminal-background-sessions`).
    BashSession,
}

impl BackgroundItemKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EvalCell => "eval_cell",
            Self::BashSession => "bash_session",
        }
    }
}

/// One item of the live background set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundItem {
    pub kind: BackgroundItemKind,
    pub id: String,
    pub description: String,
    /// Epoch milliseconds; 0 when the producer did not say.
    pub started_at_ms: f64,
}

/// The session's live background set, as a client reads it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundSet {
    pub items: Vec<BackgroundItem>,
    /// Items past the per-source listing bound; a background stop still stops them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omitted_items: Option<u64>,
}

/// The wake sources whose items are the set, with the kind each one's items are. The source names are the
/// producers' cross-package contract (`maho-codemode`'s `SENPI_CODEMODE_WAKE_SOURCE`, the terminal builtin's
/// background-session snapshot).
pub const BACKGROUND_SOURCES: &[(&str, BackgroundItemKind)] = &[
    ("senpi-codemode", BackgroundItemKind::EvalCell),
    (
        "terminal-background-sessions",
        BackgroundItemKind::BashSession,
    ),
];

/// Whether `source` publishes background work rather than waiting on something else.
pub fn is_background_source(source: &str) -> bool {
    BACKGROUND_SOURCES.iter().any(|(name, _)| *name == source)
}

/// The set from each source's latest snapshot: every item in start order, then kind and id.
/// `items_of` answers one source's latest published items (`AgentSession::wake_source_items`).
pub fn project_background_set(
    items_of: impl Fn(&str) -> Option<crate::lifecycle_wait_items::WaitSourceItems>,
) -> BackgroundSet {
    let mut items = Vec::new();
    let mut omitted = 0u64;
    for (source, kind) in BACKGROUND_SOURCES {
        let Some(detail) = items_of(source) else {
            continue;
        };
        omitted += detail.omitted_items.unwrap_or(0);
        for item in detail.items.unwrap_or_default() {
            items.push(BackgroundItem {
                kind: *kind,
                description: item.description.clone().unwrap_or_else(|| item.id.clone()),
                id: item.id,
                started_at_ms: item.started_at_ms.unwrap_or(0.0),
            });
        }
    }
    items.sort_by(|a, b| {
        a.started_at_ms
            .total_cmp(&b.started_at_ms)
            .then(a.kind.cmp(&b.kind))
            .then_with(|| a.id.cmp(&b.id))
    });
    BackgroundSet {
        items,
        omitted_items: (omitted > 0).then_some(omitted),
    }
}

impl BackgroundSet {
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| serde_json::json!({"items": []}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifecycle_wait_items::{WaitSourceItems, WakeSourceStateItem};

    fn items(entries: &[(&str, Option<&str>, Option<f64>)]) -> WaitSourceItems {
        WaitSourceItems {
            items: Some(
                entries
                    .iter()
                    .map(|(id, description, started_at_ms)| WakeSourceStateItem {
                        id: (*id).to_owned(),
                        description: description.map(str::to_owned),
                        started_at_ms: *started_at_ms,
                    })
                    .collect(),
            ),
            omitted_items: None,
        }
    }

    /// 7862 "projects each source's latest snapshot into one list in start order".
    #[test]
    fn the_set_is_every_source_in_start_order_then_kind_and_id() {
        let codemode = items(&[
            ("cell-b", Some("await fetch()"), Some(2000.0)),
            ("cell-a", None, Some(1000.0)),
        ]);
        let terminal = items(&[
            ("bash-2", Some("npm test"), None),
            ("bash-1", Some("tail -f"), Some(1000.0)),
        ]);
        let set = project_background_set(|source| match source {
            "senpi-codemode" => Some(codemode.clone()),
            "terminal-background-sessions" => Some(terminal.clone()),
            _ => None,
        });
        // `None` start counts as 0, so bash-2 leads; ties break by kind (eval_cell before bash_session), then id.
        assert_eq!(
            set.items
                .iter()
                .map(|item| (item.kind.as_str(), item.id.as_str()))
                .collect::<Vec<_>>(),
            [
                ("bash_session", "bash-2"),
                ("eval_cell", "cell-a"),
                ("bash_session", "bash-1"),
                ("eval_cell", "cell-b"),
            ]
        );
        // A missing description falls back to the id.
        assert_eq!(set.items[1].description, "cell-a");
        assert_eq!(set.items[0].started_at_ms, 0.0);
        assert_eq!(set.omitted_items, None);
    }

    /// 7862 "counts the items past the listing bound without listing them".
    #[test]
    fn omitted_items_are_summed_across_sources_and_left_out_of_the_items() {
        let mut codemode = items(&[("cell-a", None, Some(1.0))]);
        codemode.omitted_items = Some(3);
        let mut terminal = items(&[("bash-1", None, Some(2.0))]);
        terminal.omitted_items = Some(2);
        let set = project_background_set(|source| match source {
            "senpi-codemode" => Some(codemode.clone()),
            "terminal-background-sessions" => Some(terminal.clone()),
            _ => None,
        });
        assert_eq!(set.items.len(), 2);
        assert_eq!(set.omitted_items, Some(5));
        // A set with nothing live carries an empty list, never a missing one.
        assert_eq!(
            project_background_set(|_| None).to_value(),
            serde_json::json!({"items": []})
        );
    }

    #[test]
    fn only_the_two_producer_sources_are_background_work() {
        assert!(is_background_source("senpi-codemode"));
        assert!(is_background_source("terminal-background-sessions"));
        assert!(!is_background_source("ask-user"));
        assert!(!is_background_source("terminal-monitors"));
    }
}
