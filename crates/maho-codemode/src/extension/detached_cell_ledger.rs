//! Port of `extension/detached-cell-ledger.ts` (senpi#10052).
//!
//! The detached cells whose end is still owed to the session, kept in its artifacts directory
//! (`<artifacts>/kernels/detached-cells.json`). A cell enters the file when it detaches and leaves
//! it once its notice went out, or once it ended with none to give (a full stop). A process that
//! dies leaves them there, so the next opening of the session can say what became of them. Like
//! the kernels' globals ledger it is a diagnostic: a file that cannot be read or written costs the
//! notice, nothing else.

use crate::tool::detached_cell_notification::EvalDetachedCellNotification;
use crate::tool::types::EvalLanguage;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// A detached cell whose end the session has not been told yet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwedCell {
    pub cell_id: String,
    pub language: EvalLanguage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

pub struct DetachedCellLedger {
    path: Option<PathBuf>,
    owed: BTreeMap<String, OwedCell>,
    inherited: Vec<OwedCell>,
}

impl DetachedCellLedger {
    pub fn in_memory() -> Self {
        Self {
            path: None,
            owed: BTreeMap::new(),
            inherited: Vec::new(),
        }
    }

    /// `artifacts_dir` is `None` for a session without a file: nothing can open it again.
    pub fn open(artifacts_dir: Option<&Path>) -> Self {
        let Some(artifacts_dir) = artifacts_dir else {
            return Self::in_memory();
        };
        let path = artifacts_dir.join("kernels").join("detached-cells.json");
        let inherited = read_owed(&path);
        Self {
            path: Some(path),
            owed: BTreeMap::new(),
            inherited,
        }
    }

    /// Cells an earlier process of this session left without an end. They stay in the file until
    /// [`Self::settle_inherited`].
    pub fn inherited(&self) -> &[OwedCell] {
        &self.inherited
    }

    pub fn settle_inherited(&mut self) {
        if self.inherited.is_empty() {
            return;
        }
        self.inherited.clear();
        self.write();
    }

    pub fn add(&mut self, cell: OwedCell) {
        self.owed.insert(cell.cell_id.clone(), cell);
        self.write();
    }

    pub fn settle(&mut self, cell_id: &str) {
        if self.owed.remove(cell_id).is_some() {
            self.write();
        }
    }

    /// PERF-DIVERGENCE(senpi detached-cell-ledger): upstream queues writes through a promise chain
    /// and `runEvalCell` awaits `ledgerWritten()` before returning the detached result; this port
    /// writes synchronously (a staged write plus rename of a few hundred bytes) in `add`, so the
    /// cell is on disk before the detached result is returned.
    fn write(&self) {
        let Some(path) = &self.path else {
            return;
        };
        let cells: Vec<&OwedCell> = self.inherited.iter().chain(self.owed.values()).collect();
        let text = serde_json::json!({ "cells": cells }).to_string();
        if let Err(error) = super::kernel_globals_ledger::write_ledger(path, &text) {
            maho_ext_api::diagnostic(&format!("detached cell ledger write failed: {error}"));
        }
    }
}

/// The notice a cell an earlier process left running gets at the next opening of the session.
pub fn lost_cell_notification(cell: &OwedCell) -> EvalDetachedCellNotification {
    let what = cell
        .summary
        .as_deref()
        .filter(|summary| !summary.is_empty())
        .map_or_else(String::new, |summary| format!(" (\"{summary}\")"));
    let language = match cell.language {
        EvalLanguage::Js => "js",
    };
    EvalDetachedCellNotification {
        cell_id: cell.cell_id.clone(),
        content: format!(
            "<system-reminder>Detached eval cell {} ({language}){what} was still running when the process that held this session ended without closing it.\nIts result is unknown. Part of its work may be done, and a program it started may still be running. Check what it did before you repeat anything that writes or sends.</system-reminder>",
            cell.cell_id
        ),
        images: Vec::new(),
    }
}

fn read_owed(path: &Path) -> Vec<OwedCell> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    let Some(cells) = parsed.get("cells").and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    cells
        .iter()
        .filter_map(|cell| serde_json::from_value::<OwedCell>(cell.clone()).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(id: &str, summary: Option<&str>) -> OwedCell {
        OwedCell {
            cell_id: id.into(),
            language: EvalLanguage::Js,
            summary: summary.map(str::to_owned),
        }
    }

    #[test]
    fn a_cell_an_earlier_process_left_is_named_at_the_next_opening() {
        let root = tempfile::tempdir().expect("temp dir");
        {
            let mut ledger = DetachedCellLedger::open(Some(root.path()));
            ledger.add(cell("cell-1", Some("long work")));
            // The process dies without settling the cell: the file is all that is left.
        }
        let mut reopened = DetachedCellLedger::open(Some(root.path()));
        assert_eq!(
            reopened.inherited().to_vec(),
            vec![cell("cell-1", Some("long work"))]
        );
        let notice = lost_cell_notification(&reopened.inherited()[0]);
        assert_eq!(notice.cell_id, "cell-1");
        assert!(
            notice
                .content
                .contains("Detached eval cell cell-1 (js) (\"long work\")")
        );
        assert!(notice.content.contains("Its result is unknown."));
        reopened.settle_inherited();
        assert!(
            DetachedCellLedger::open(Some(root.path()))
                .inherited()
                .is_empty()
        );
    }

    #[test]
    fn a_settled_cell_leaves_the_file_and_a_session_without_a_file_keeps_none() {
        let root = tempfile::tempdir().expect("temp dir");
        let mut ledger = DetachedCellLedger::open(Some(root.path()));
        ledger.add(cell("cell-1", None));
        ledger.add(cell("cell-2", Some("other")));
        ledger.settle("cell-1");
        assert_eq!(
            DetachedCellLedger::open(Some(root.path()))
                .inherited()
                .to_vec(),
            vec![cell("cell-2", Some("other"))]
        );
        let mut memory = DetachedCellLedger::open(None);
        memory.add(cell("cell-1", None));
        assert!(memory.inherited().is_empty());
    }
}
