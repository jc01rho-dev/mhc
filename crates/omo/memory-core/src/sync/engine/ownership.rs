//! The person's answer to an older journal no record of the service can place (the ownership
//! surface of omo#14491, as `sync.ownership.list` and `sync.ownership.setAside` read it).
//!
//! Upstream: packages/memory-core/src/sync/engine/ownership-decision.ts and ownership-apply.ts
//! (omo v5.1.90, PR #15570), the notice and decision files only. While the engine cannot tell
//! which account a device's memory belongs to, it writes a notice naming the signed-in account and
//! how many memory files a "use" would upload; the person answers outside the engine, with a
//! decision for that same account, and the engine applies it at its next cycle. "Set aside" moves
//! nothing off the device. A decision naming another account is never applied.
//!
//! The fork has the undecided state, but only in the sense this module defines it: no engine code
//! in the Rust fork writes the notice yet (the account claim in `journal.rs` `claim_account` gives a
//! journal to the signed-in account and parks another account's pending ops, it never leaves one
//! undecided), so `list` answers empty until the engine writes one. The notice and decision files
//! are read and written here in the same place upstream keeps them, `<gitDir>/omo-sync-undecided.json`
//! and `<gitDir>/omo-sync-ownership.json`, so an engine that writes a notice is listed and answered.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::atomic::{read_json, remove_atomic, write_json};
use super::error::EngineResult;
use crate::fs::resilient;
use crate::identity::layout::{AGENTS_DIRNAME, build_identity_paths};

pub const UNDECIDED_FILE: &str = "omo-sync-undecided.json";
pub const DECISION_FILE: &str = "omo-sync-ownership.json";

/// The notice an engine leaves when it cannot place a repository's memory in an account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UndecidedNotice {
    pub account: String,
    pub files: u64,
    pub at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnershipChoice {
    Use,
    SetAside,
}

impl OwnershipChoice {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Use => "use",
            Self::SetAside => "set_aside",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnershipDecision {
    pub account: String,
    pub decision: OwnershipChoice,
    pub files: u64,
}

/// What recording the person's decision did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecideResult {
    Recorded,
    NotUndecided,
    OtherAccount { account: String },
    Changed { files: u64 },
}

/// A scanned repository as the caller resolved it: the repository and the check its notice read
/// re-runs at the point of use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacedRepo {
    pub repo: PathBuf,
    /// Whether the repository is still this device's memory repository where the caller read it.
    pub still_placed: bool,
}

/// The memory repository whose engine waits for the choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Undecided {
    pub repo: PathBuf,
    pub notice: UndecidedNotice,
}

pub fn read_undecided(git_dir: &Path, still_placed: bool) -> EngineResult<Option<UndecidedNotice>> {
    if !still_placed {
        return Ok(None);
    }
    read_json(&git_dir.join(UNDECIDED_FILE), None)
}

/// Every memory repository under `memory_root` whose engine waits for a choice for `account`, in
/// name order. `place`, when given, resolves each scanned repository (`None` skips it) and says
/// whether it is still there; an entry that moved during that read is skipped.
pub fn list_undecided(
    memory_root: &Path,
    account: &str,
    place: impl Fn(&Path) -> Option<PlacedRepo>,
) -> EngineResult<Vec<Undecided>> {
    let mut names = match resilient::read_dir_names(&memory_root.join(AGENTS_DIRNAME)) {
        Ok(names) => names,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error.into()),
    };
    names.sort();
    let mut waiting = Vec::new();
    for name in names {
        let repo = build_identity_paths(memory_root, &name).repo;
        let Some(placed) = place(&repo) else {
            continue;
        };
        let Some(notice) = read_undecided(&placed.repo.join(".git"), placed.still_placed)? else {
            continue;
        };
        if notice.account == account {
            waiting.push(Undecided {
                repo: placed.repo,
                notice,
            });
        }
    }
    Ok(waiting)
}

/// Records the person's decision for the repository whose engine is waiting on one. Refuses unless
/// that engine's notice names the same account and, for "use", the same file count the person
/// confirmed.
pub fn decide_ownership(
    git_dir: &Path,
    account: &str,
    decision: OwnershipChoice,
    confirmed_files: u64,
) -> EngineResult<DecideResult> {
    let Some(notice) = read_undecided(git_dir, true)? else {
        return Ok(DecideResult::NotUndecided);
    };
    if notice.account != account {
        return Ok(DecideResult::OtherAccount {
            account: notice.account,
        });
    }
    if decision == OwnershipChoice::Use && notice.files != confirmed_files {
        return Ok(DecideResult::Changed {
            files: notice.files,
        });
    }
    write_json(
        &git_dir.join(DECISION_FILE),
        &OwnershipDecision {
            account: account.to_owned(),
            decision,
            files: confirmed_files,
        },
    )?;
    Ok(DecideResult::Recorded)
}

/// The decision the engine may apply now for `account`, consumed: a decision naming another account
/// is dropped, and a "use" whose confirmed count no longer matches the files on disk is dropped.
pub fn take_decision(
    git_dir: &Path,
    account: &str,
    owned_files: u64,
) -> EngineResult<Option<OwnershipChoice>> {
    let path = git_dir.join(DECISION_FILE);
    let Some(record) = read_json::<Option<OwnershipDecision>>(&path, None)? else {
        return Ok(None);
    };
    remove_atomic(&path)?;
    if record.account != account {
        return Ok(None);
    }
    if record.decision == OwnershipChoice::Use && record.files != owned_files {
        return Ok(None);
    }
    Ok(Some(record.decision))
}

/// The journal no longer waits for the person: its notice and any decision recorded against it go.
pub fn settle_ownership(git_dir: &Path) -> EngineResult<()> {
    remove_atomic(&git_dir.join(UNDECIDED_FILE))?;
    remove_atomic(&git_dir.join(DECISION_FILE))
}

#[cfg(test)]
#[path = "ownership_tests.rs"]
mod tests;
