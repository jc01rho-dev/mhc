//! The ownership notice and decision files over real temporary directories.
//!
//! Source: packages/memory-core/src/sync/engine/engine-ownership-decision.test.ts and the
//! `listUndecided` cases of packages/omo-native/test/sdk-sync-ownership.test.ts (omo v5.1.90).

use std::path::{Path, PathBuf};

use super::{
    DECISION_FILE, DecideResult, OwnershipChoice, OwnershipDecision, PlacedRepo, UNDECIDED_FILE,
    UndecidedNotice, decide_ownership, list_undecided, read_undecided, settle_ownership,
    take_decision,
};
use crate::sync::engine::atomic::{read_json, write_json};

fn notice(account: &str, files: u64) -> UndecidedNotice {
    UndecidedNotice {
        account: account.to_owned(),
        files,
        at: 1,
    }
}

/// A memory root with one repository per id, each with a `.git` directory.
fn memory_root(ids: &[&str]) -> Result<(tempfile::TempDir, PathBuf), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let memory_root = root.path().join("memory");
    for id in ids {
        let git = crate::identity::layout::build_identity_paths(&memory_root, id)
            .repo
            .join(".git");
        std::fs::create_dir_all(&git)?;
    }
    Ok((root, memory_root))
}

fn place(repo: &Path) -> Option<PlacedRepo> {
    Some(PlacedRepo {
        repo: repo.to_path_buf(),
        still_placed: true,
    })
}

#[test]
fn test_list_undecided_when_two_repos_wait_for_this_account_then_both_in_name_order_and_another_accounts_skipped()
-> Result<(), Box<dyn std::error::Error>> {
    let (_root, memory_root) = memory_root(&["b-agent", "a-agent", "c-agent"])?;
    for (id, account) in [
        ("b-agent", "acc_a"),
        ("a-agent", "acc_a"),
        ("c-agent", "acc_b"),
    ] {
        let git = crate::identity::layout::build_identity_paths(&memory_root, id)
            .repo
            .join(".git");
        write_json(&git.join(UNDECIDED_FILE), &notice(account, 3))?;
    }
    let waiting = list_undecided(&memory_root, "acc_a", place)?;
    let ids: Vec<String> = waiting
        .iter()
        .map(|entry| {
            entry
                .repo
                .parent()
                .and_then(|root| root.file_name())
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default()
        })
        .collect();
    assert_eq!(ids, vec!["a-agent".to_owned(), "b-agent".to_owned()]);
    assert_eq!(waiting[0].notice, notice("acc_a", 3));
    Ok(())
}

#[test]
fn test_list_undecided_when_a_repo_moved_during_the_read_then_it_is_skipped()
-> Result<(), Box<dyn std::error::Error>> {
    let (_root, memory_root) = memory_root(&["a-agent"])?;
    let git = crate::identity::layout::build_identity_paths(&memory_root, "a-agent")
        .repo
        .join(".git");
    write_json(&git.join(UNDECIDED_FILE), &notice("acc_a", 1))?;
    let waiting = list_undecided(&memory_root, "acc_a", |repo| {
        Some(PlacedRepo {
            repo: repo.to_path_buf(),
            still_placed: false,
        })
    })?;
    assert!(waiting.is_empty());
    // A root that is not there at all is no waiting memory, not an error.
    assert!(list_undecided(&memory_root.join("absent"), "acc_a", place)?.is_empty());
    Ok(())
}

#[test]
fn test_decide_ownership_when_the_notice_names_this_account_and_the_count_then_recorded()
-> Result<(), Box<dyn std::error::Error>> {
    let git = tempfile::tempdir()?;
    write_json(&git.path().join(UNDECIDED_FILE), &notice("acc_a", 4))?;
    assert_eq!(
        decide_ownership(git.path(), "acc_a", OwnershipChoice::SetAside, 0)?,
        DecideResult::Recorded
    );
    assert_eq!(
        read_json::<Option<OwnershipDecision>>(&git.path().join(DECISION_FILE), None)?,
        Some(OwnershipDecision {
            account: "acc_a".to_owned(),
            decision: OwnershipChoice::SetAside,
            files: 0,
        })
    );
    Ok(())
}

#[test]
fn test_decide_ownership_when_nothing_waits_then_not_undecided_and_nothing_written()
-> Result<(), Box<dyn std::error::Error>> {
    let git = tempfile::tempdir()?;
    assert_eq!(
        decide_ownership(git.path(), "acc_a", OwnershipChoice::SetAside, 0)?,
        DecideResult::NotUndecided
    );
    assert!(!git.path().join(DECISION_FILE).exists());
    Ok(())
}

#[test]
fn test_decide_ownership_when_the_notice_names_another_account_then_refused_and_nothing_written()
-> Result<(), Box<dyn std::error::Error>> {
    let git = tempfile::tempdir()?;
    write_json(&git.path().join(UNDECIDED_FILE), &notice("acc_b", 2))?;
    assert_eq!(
        decide_ownership(git.path(), "acc_a", OwnershipChoice::Use, 2)?,
        DecideResult::OtherAccount {
            account: "acc_b".to_owned()
        }
    );
    assert!(!git.path().join(DECISION_FILE).exists());
    Ok(())
}

#[test]
fn test_decide_ownership_when_use_was_confirmed_for_another_count_then_changed_with_the_current_count()
-> Result<(), Box<dyn std::error::Error>> {
    let git = tempfile::tempdir()?;
    write_json(&git.path().join(UNDECIDED_FILE), &notice("acc_a", 5))?;
    assert_eq!(
        decide_ownership(git.path(), "acc_a", OwnershipChoice::Use, 4)?,
        DecideResult::Changed { files: 5 }
    );
    assert!(!git.path().join(DECISION_FILE).exists());
    Ok(())
}

#[test]
fn test_take_decision_when_recorded_for_this_account_then_returned_once_and_consumed()
-> Result<(), Box<dyn std::error::Error>> {
    let git = tempfile::tempdir()?;
    write_json(&git.path().join(UNDECIDED_FILE), &notice("acc_a", 2))?;
    decide_ownership(git.path(), "acc_a", OwnershipChoice::SetAside, 2)?;
    assert_eq!(
        take_decision(git.path(), "acc_a", 2)?,
        Some(OwnershipChoice::SetAside)
    );
    assert!(!git.path().join(DECISION_FILE).exists());
    assert_eq!(take_decision(git.path(), "acc_a", 2)?, None);
    Ok(())
}

#[test]
fn test_take_decision_when_another_account_or_a_stale_use_count_then_dropped()
-> Result<(), Box<dyn std::error::Error>> {
    let git = tempfile::tempdir()?;
    write_json(
        &git.path().join(DECISION_FILE),
        &OwnershipDecision {
            account: "acc_b".to_owned(),
            decision: OwnershipChoice::SetAside,
            files: 0,
        },
    )?;
    assert_eq!(take_decision(git.path(), "acc_a", 0)?, None);
    write_json(
        &git.path().join(DECISION_FILE),
        &OwnershipDecision {
            account: "acc_a".to_owned(),
            decision: OwnershipChoice::Use,
            files: 2,
        },
    )?;
    assert_eq!(take_decision(git.path(), "acc_a", 3)?, None);
    assert!(!git.path().join(DECISION_FILE).exists());
    Ok(())
}

#[test]
fn test_settle_ownership_when_a_notice_and_a_decision_exist_then_both_go()
-> Result<(), Box<dyn std::error::Error>> {
    let git = tempfile::tempdir()?;
    write_json(&git.path().join(UNDECIDED_FILE), &notice("acc_a", 1))?;
    write_json(
        &git.path().join(DECISION_FILE),
        &OwnershipDecision {
            account: "acc_a".to_owned(),
            decision: OwnershipChoice::Use,
            files: 1,
        },
    )?;
    settle_ownership(git.path())?;
    assert_eq!(read_undecided(git.path(), true)?, None);
    assert!(!git.path().join(DECISION_FILE).exists());
    // Settling twice is not an error.
    settle_ownership(git.path())?;
    Ok(())
}

#[test]
fn test_read_undecided_when_the_place_moved_then_none_even_though_a_notice_exists()
-> Result<(), Box<dyn std::error::Error>> {
    let git = tempfile::tempdir()?;
    write_json(&git.path().join(UNDECIDED_FILE), &notice("acc_a", 1))?;
    assert_eq!(read_undecided(git.path(), false)?, None);
    assert_eq!(read_undecided(git.path(), true)?, Some(notice("acc_a", 1)));
    Ok(())
}
