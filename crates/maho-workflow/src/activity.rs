//! The footer status and the wake source of a session's workflow runs (the `omo-dag` value): how
//! many nodes of each run run, wait, are paused, finished or failed, and which runs keep the
//! parent waiting.
//!
//! [`dag_snapshot`] turns the runs into an [`ActivitySnapshot`] of plain data that a publisher of
//! the footer value or of wake-source events reads. The task extension has no such publisher in
//! this tree yet, so the snapshot types live here.
use crate::state::{NodeState, RunStatus, WorkflowRun};
use maho_ext_api::BackgroundTaskStatus;

/// One unit of work shown in the footer: a workflow run with its node counts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActivityUnit {
    pub id: String,
    /// Not settled yet: queued, running or stopped.
    pub active: bool,
    /// What the run adds to the footer value.
    pub counts: BackgroundTaskStatus,
}

/// One run the parent waits for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WakeItem {
    pub id: String,
    pub description: String,
    pub started_at_ms: u64,
}

/// What the runs report right now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActivitySnapshot {
    pub units: Vec<ActivityUnit>,
    /// Runs that keep the parent waiting, in the order of the runs.
    pub waiting: Vec<WakeItem>,
}

fn run_active(status: RunStatus) -> bool {
    matches!(
        status,
        RunStatus::Pending | RunStatus::Running | RunStatus::Paused
    )
}

fn node_counts(run: &WorkflowRun) -> BackgroundTaskStatus {
    let mut counts = BackgroundTaskStatus::default();
    for node in run.nodes.values() {
        counts.total += 1;
        match node.state {
            // A held run's unfinished nodes are paused, like held tasks.
            NodeState::Scheduled | NodeState::Running | NodeState::Pending | NodeState::Blocked
                if run.held =>
            {
                counts.paused += 1;
            }
            NodeState::Scheduled | NodeState::Running => counts.running += 1,
            NodeState::Pending | NodeState::Blocked => counts.queued += 1,
            NodeState::Paused => counts.paused += 1,
            NodeState::Completed | NodeState::Skipped => counts.completed += 1,
            NodeState::Failed => counts.failed += 1,
            NodeState::Cancelled => {}
        }
    }
    counts
}

/// One footer unit per run (its node counts) and one waiting child per active run. A run the user
/// stopped explicitly stays in the footer but is not waited for: only the user's resume restarts
/// it, so it must not keep the parent busy until then.
pub fn dag_snapshot(runs: &[WorkflowRun]) -> ActivitySnapshot {
    let mut snapshot = ActivitySnapshot::default();
    for run in runs {
        let active = run_active(run.status);
        if active && !run.user_paused {
            snapshot.waiting.push(WakeItem {
                id: run.run_id.clone(),
                description: run.name.clone(),
                started_at_ms: run.created_at,
            });
        }
        snapshot.units.push(ActivityUnit {
            id: run.run_id.clone(),
            active,
            counts: node_counts(run),
        });
    }
    snapshot
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::WorkflowDefinition;
    use crate::state::{NodeRecord, RECORD_VERSION};
    use serde_json::json;
    use std::collections::BTreeMap;

    fn run(id: &str, status: RunStatus, nodes: &[(&str, NodeState)]) -> WorkflowRun {
        let definition: WorkflowDefinition =
            serde_json::from_value(json!({"key": "k", "name": "n", "nodes": []}))
                .expect("definition");
        WorkflowRun {
            version: RECORD_VERSION,
            run_id: id.into(),
            key: "k".into(),
            name: format!("{id} name"),
            parent_session: "S".into(),
            root_session: None,
            parent_model: None,
            status,
            definition,
            fingerprint: "f".into(),
            nodes: nodes
                .iter()
                .map(|(node, state)| {
                    let mut record = NodeRecord::new(node, "p".into());
                    record.state = *state;
                    ((*node).to_owned(), record)
                })
                .collect::<BTreeMap<_, _>>(),
            created_at: 7,
            updated_at: 7,
            finished_at: None,
            error: None,
            amendments: 0,
            user_paused: false,
            held: false,
            guidance: Vec::new(),
            diagnostics: Vec::new(),
            warnings: Vec::new(),
            owner_pid: None,
            lease_at: 0,
        }
    }

    #[test]
    fn running_run_counts_its_nodes_and_waits_once() {
        let runs = [run(
            "wf_1",
            RunStatus::Running,
            &[
                ("a", NodeState::Running),
                ("b", NodeState::Pending),
                ("c", NodeState::Blocked),
            ],
        )];
        let snapshot = dag_snapshot(&runs);
        assert_eq!(
            snapshot.units[0].counts,
            BackgroundTaskStatus {
                running: 1,
                completed: 0,
                total: 3,
                queued: 2,
                paused: 0,
                failed: 0,
            }
        );
        assert_eq!(snapshot.waiting.len(), 1);
        assert_eq!(snapshot.waiting[0].id, "wf_1");
        assert_eq!(snapshot.waiting[0].description, "wf_1 name");
        assert_eq!(snapshot.waiting[0].started_at_ms, 7);
    }

    #[test]
    fn node_states_map_to_footer_fields() {
        let runs = [run(
            "wf_2",
            RunStatus::Paused,
            &[
                ("a", NodeState::Scheduled),
                ("b", NodeState::Paused),
                ("c", NodeState::Completed),
                ("d", NodeState::Skipped),
                ("e", NodeState::Failed),
                ("f", NodeState::Cancelled),
            ],
        )];
        let snapshot = dag_snapshot(&runs);
        let unit = &snapshot.units[0];
        assert!(unit.active);
        assert_eq!(
            unit.counts,
            BackgroundTaskStatus {
                running: 1,
                completed: 2,
                total: 6,
                queued: 0,
                paused: 1,
                failed: 1,
            }
        );
        let settled = [run(
            "wf_3",
            RunStatus::Completed,
            &[("a", NodeState::Completed)],
        )];
        let snapshot = dag_snapshot(&settled);
        assert!(!snapshot.units[0].active);
        assert!(snapshot.waiting.is_empty());
    }

    /// A run the user paused explicitly stays in the footer but does not keep the parent waiting.
    #[test]
    fn user_paused_run_is_shown_but_not_waited_for() {
        // Given a run the user stopped.
        let mut stopped = run("wf_4", RunStatus::Paused, &[("a", NodeState::Paused)]);
        stopped.user_paused = true;
        // When the snapshot is taken.
        let snapshot = dag_snapshot(&[stopped]);
        // Then its unit shows the paused node and nothing is waited for.
        assert!(snapshot.units[0].active);
        assert_eq!(snapshot.units[0].counts.paused, 1);
        assert!(snapshot.waiting.is_empty());
    }

    /// RevTask #7: the unfinished nodes of a held run count as paused, like held tasks.
    #[test]
    fn held_run_counts_unfinished_nodes_as_paused() {
        let mut held = run(
            "wf_5",
            RunStatus::Paused,
            &[
                ("a", NodeState::Running),
                ("b", NodeState::Blocked),
                ("c", NodeState::Completed),
            ],
        );
        held.held = true;
        let snapshot = dag_snapshot(&[held]);
        assert_eq!(snapshot.units[0].counts.paused, 2);
        assert_eq!(snapshot.units[0].counts.running, 0);
        assert_eq!(snapshot.waiting.len(), 1);
    }
}
