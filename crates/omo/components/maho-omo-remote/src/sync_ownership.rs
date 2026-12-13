//! Port of omo `packages/omo-native/sync-ownership-cli.ts` (omo v5.1.90, PR #15570):
//! `mhc sync ownership` and `mhc sync ownership set-aside [--repo]`.
//!
//! The memories memory sync cannot place in an account, and the person's choice for one of them:
//! `set-aside` records that this memory stays on this device; nothing leaves it. The choice is
//! recorded in the memory repository itself (memory-core's `sync/engine/ownership.rs`), where the
//! engine reads it at its next cycle. Uploading that memory to the account is a later verb.

use std::path::{Path, PathBuf};

use memory_core::identity::layout::{AGENTS_DIRNAME, REPO_DIRNAME, resolve_memory_root};
use memory_core::sync::engine::ownership::{
    DecideResult, OwnershipChoice, PlacedRepo, Undecided, decide_ownership, list_undecided,
};

use crate::context::RemoteContext;
use crate::exit::RemoteExit;
use crate::usage::is_help_flag;

const USAGE: &str = "usage: mhc sync ownership [set-aside] [--repo <path>]\n\n  ownership             the memories waiting for an account choice\n  set-aside             set one aside on this device; nothing is uploaded\n    --repo <path>       the memory repository, when more than one waits";

const NOT_A_MEMORY_REPOSITORY: &str = "That path is not one of this device's memory repositories.";
const NO_WAITING_MEMORY: &str = "No memory on this device is waiting for this choice.";

/// This device's memory repositories, as the verbs place them: `<memoryRoot>/agents/<id>/repo`.
pub struct MemoryRepos {
    memory_root: PathBuf,
}

impl MemoryRepos {
    pub fn new(memory_root: PathBuf) -> Self {
        Self { memory_root }
    }

    fn agents_dir(&self) -> PathBuf {
        self.memory_root.join(AGENTS_DIRNAME)
    }

    /// `path` as one of this device's memory repositories, or `None`: a path outside the agents
    /// directory, or not exactly `<id>/repo` under it, is not one.
    pub fn repo_at(&self, path: &Path) -> Option<PathBuf> {
        let agents = memory_core::fs::resilient::canonicalize(&self.agents_dir()).ok()?;
        let canonical = memory_core::fs::resilient::canonicalize(path).ok()?;
        let relative = canonical.strip_prefix(&agents).ok()?;
        let mut parts = relative.components();
        let _id = parts.next()?;
        match (parts.next(), parts.next()) {
            (Some(component), None) if component.as_os_str() == REPO_DIRNAME => Some(canonical),
            _ => None,
        }
    }

    fn place(&self, repo: &Path) -> Option<PlacedRepo> {
        let canonical = memory_core::fs::resilient::canonicalize(repo).ok()?;
        let placed = self.repo_at(&canonical)?;
        Some(PlacedRepo {
            still_placed: placed == canonical,
            repo: placed,
        })
    }

    /// Every repository waiting for a choice for `account`, in name order.
    pub fn waiting(&self, account: &str) -> Result<Vec<Undecided>, String> {
        list_undecided(&self.memory_root, account, |repo| self.place(repo))
            .map_err(|error| error.to_string())
    }

    /// The waiting repository at `repo`, if it waits for `account`.
    pub fn waiting_at(&self, repo: &Path, account: &str) -> Result<Option<Undecided>, String> {
        let placed = self
            .repo_at(repo)
            .ok_or("That path is not one of this device's memory repositories.")?;
        let waiting = self.waiting(account)?;
        Ok(waiting.into_iter().find(|entry| entry.repo == placed))
    }

    pub fn decide(
        &self,
        repo: &Path,
        account: &str,
        choice: OwnershipChoice,
        files: u64,
    ) -> Result<DecideResult, String> {
        decide_ownership(&repo.join(".git"), account, choice, files)
            .map_err(|error| error.to_string())
    }
}

/// The account this device's stored sign-in names, or the reason there is none: ownership is a
/// choice of the signed-in account, never of the relay's local name.
async fn signed_in_account(
    store: &dyn crate::account_store::AccountCredentialStore,
) -> Result<String, String> {
    match store.read().await {
        Ok(Some(credentials)) => credentials
            .effective_account_id()
            .map(str::to_owned)
            .ok_or_else(|| "Not signed in to an account. Run `mhc login` first.".to_owned()),
        Ok(None) => Err("Not signed in. Run `mhc login` first.".to_owned()),
        Err(error) => Err(error.message().to_owned()),
    }
}

fn memory_repos() -> MemoryRepos {
    let env: std::collections::BTreeMap<String, String> =
        maho_core::config::current_env().into_iter().collect();
    let cwd = std::env::current_dir().unwrap_or_default();
    MemoryRepos::new(resolve_memory_root(&env, &cwd))
}

fn render_recorded(ctx: &RemoteContext, choice: OwnershipChoice) -> i32 {
    ctx.out(match choice {
        OwnershipChoice::Use => {
            "Recorded. Memory sync uploads this memory to your account at its next run."
        }
        OwnershipChoice::SetAside => {
            "Recorded. Memory sync sets this memory aside at its next run; nothing leaves this device."
        }
    });
    RemoteExit::Ok.code()
}

fn render_decided(ctx: &RemoteContext, result: DecideResult, choice: OwnershipChoice) -> i32 {
    match result {
        DecideResult::Recorded => render_recorded(ctx, choice),
        DecideResult::NotUndecided => {
            ctx.err(NO_WAITING_MEMORY);
            RemoteExit::Failed.code()
        }
        DecideResult::OtherAccount { account } => {
            ctx.err(&format!(
                "This memory is waiting for another account ({account}), not the one signed in. Nothing was recorded."
            ));
            RemoteExit::Failed.code()
        }
        DecideResult::Changed { files } => {
            ctx.err(&format!(
                "The memory changed since it was counted (now {files} files). Nothing was recorded."
            ));
            RemoteExit::Failed.code()
        }
    }
}

fn render_waiting(ctx: &RemoteContext, waiting: &[Undecided]) -> i32 {
    if waiting.is_empty() {
        ctx.out("No memory on this device is waiting for an account choice.");
    }
    for entry in waiting {
        ctx.out(&format!(
            "{}: {} memory files wait for a choice for the signed-in account",
            entry.repo.display(),
            entry.notice.files
        ));
    }
    RemoteExit::Ok.code()
}

fn render_ambiguous(ctx: &RemoteContext, waiting: &[Undecided]) -> i32 {
    ctx.err("More than one memory is waiting for this choice; name one with --repo:");
    for entry in waiting {
        ctx.err(&format!(
            "  {} ({} memory files)",
            entry.repo.display(),
            entry.notice.files
        ));
    }
    RemoteExit::Failed.code()
}

/// `mhc sync ownership [set-aside] [--repo <path>]`; the process exit code.
pub async fn run_ownership(
    ctx: &RemoteContext,
    args: &[String],
    store: &dyn crate::account_store::AccountCredentialStore,
) -> i32 {
    let mut command: Option<&str> = None;
    let mut repo: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        index += 1;
        match arg {
            "--repo" => {
                let Some(value) = args.get(index) else {
                    ctx.err("mhc sync ownership: --repo needs a path");
                    ctx.err(USAGE);
                    return RemoteExit::Usage.code();
                };
                repo = Some(value.clone());
                index += 1;
            }
            other if is_help_flag(other) => {
                ctx.out(USAGE);
                return RemoteExit::Ok.code();
            }
            "set-aside" if command.is_none() => command = Some("set-aside"),
            other => {
                ctx.err(&format!("mhc sync ownership: unknown argument {other}"));
                ctx.err(USAGE);
                return RemoteExit::Usage.code();
            }
        }
    }
    let account = match signed_in_account(store).await {
        Ok(account) => account,
        Err(reason) => {
            ctx.err(&reason);
            return RemoteExit::Failed.code();
        }
    };
    let repos = memory_repos();
    let named = repo.as_deref().map(Path::new);
    match command {
        None => list(ctx, &repos, &account, named),
        Some(_) => set_aside(ctx, &repos, &account, named),
    }
}

fn list(ctx: &RemoteContext, repos: &MemoryRepos, account: &str, named: Option<&Path>) -> i32 {
    if let Some(named) = named {
        let Some(path) = repos.repo_at(named) else {
            ctx.err(NOT_A_MEMORY_REPOSITORY);
            return RemoteExit::Failed.code();
        };
        return match repos.waiting_at(&path, account) {
            Ok(waiting) => render_waiting(ctx, waiting.as_slice()),
            Err(reason) => refused(ctx, &reason),
        };
    }
    match repos.waiting(account) {
        Ok(waiting) => render_waiting(ctx, &waiting),
        Err(reason) => refused(ctx, &reason),
    }
}

fn set_aside(ctx: &RemoteContext, repos: &MemoryRepos, account: &str, named: Option<&Path>) -> i32 {
    let target = match named {
        Some(named) => match repos.repo_at(named) {
            Some(path) => path,
            None => {
                ctx.err(&format!("{NOT_A_MEMORY_REPOSITORY} Nothing was recorded."));
                return RemoteExit::Failed.code();
            }
        },
        None => match repos.waiting(account) {
            Ok(waiting) => match waiting.as_slice() {
                [] => {
                    ctx.err(NO_WAITING_MEMORY);
                    return RemoteExit::Failed.code();
                }
                [only] => only.repo.clone(),
                _ => return render_ambiguous(ctx, &waiting),
            },
            Err(reason) => return refused(ctx, &reason),
        },
    };
    match repos.decide(&target, account, OwnershipChoice::SetAside, 0) {
        Ok(result) => render_decided(ctx, result, OwnershipChoice::SetAside),
        Err(reason) => refused(ctx, &reason),
    }
}

fn refused(ctx: &RemoteContext, reason: &str) -> i32 {
    ctx.err(reason);
    RemoteExit::Failed.code()
}

#[cfg(test)]
#[path = "sync_ownership_tests.rs"]
mod tests;
