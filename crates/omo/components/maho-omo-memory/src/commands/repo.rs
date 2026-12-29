//! Git repo helpers shared by the memory commands.
//! Port of `components/memory/commands/repo.ts` at pin 77f3067f1.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::worker::spawn_supervisor_support::install_memory_hooks as install_hooks;
use memory_core::git::{
    GitError, GitExec, GitExecOptions, GitExecResult, GitHookInstaller, GitMemoryRepo,
    GitMemoryRepoOptions, system_git_exec,
};

use super::types::{MemoryCommandDeps, MemoryCommandIdentity};

const RAW_GIT_TIMEOUT_MS: u64 = 30_000;

pub fn open_repo(
    deps: &MemoryCommandDeps,
    identity: &MemoryCommandIdentity,
) -> Result<GitMemoryRepo, String> {
    let installer: GitHookInstaller =
        Arc::new(|dir: &Path| install_hooks(dir).map(|_| ()).map_err(GitError::Io));
    let options = GitMemoryRepoOptions {
        dir: identity.identity_paths.repo.clone(),
        agent_id: identity.identity.clone(),
        exec: deps.exec.clone(),
        install_hooks: Some(installer),
    };
    GitMemoryRepo::new(options).map_err(|error| error.to_string())
}

/// Raw git for read-only queries `GitMemoryRepo` does not expose (diff, worktree list).
pub fn run_git(
    deps: &MemoryCommandDeps,
    dir: &Path,
    argv: &[&str],
) -> std::io::Result<GitExecResult> {
    let exec: Arc<dyn GitExec> = deps.exec.clone().unwrap_or_else(system_git_exec);
    let argv: Vec<String> = argv.iter().map(|arg| (*arg).to_owned()).collect();
    let mut env: BTreeMap<String, String> = maho_support::env_vars()
        .filter(|(name, _)| !maho_support::is_repository_env(name))
        .collect();
    env.insert("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned());
    exec.run(
        &argv,
        &GitExecOptions {
            cwd: dir.to_path_buf(),
            timeout_ms: RAW_GIT_TIMEOUT_MS,
            env,
            stdin: None,
        },
    )
}

pub fn short_sha(sha: &str) -> String {
    sha.chars().take(8).collect()
}

/// True only when an initialized git repo exists; shelling out otherwise throws ENOENT.
pub fn has_git_repo(identity: &MemoryCommandIdentity) -> bool {
    repo_git_dir(identity).exists()
}

pub fn repo_git_dir(identity: &MemoryCommandIdentity) -> PathBuf {
    identity.identity_paths.repo.join(".git")
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::commands::test_support::{FakeDepsOverrides, fake_deps};

    #[derive(Default)]
    struct RecordedEnv(Mutex<BTreeMap<String, String>>);

    impl GitExec for RecordedEnv {
        fn run(&self, _: &[String], options: &GitExecOptions) -> std::io::Result<GitExecResult> {
            *self.0.lock().expect("recorded") = options.env.clone();
            Ok(GitExecResult {
                code: 0,
                stdout: String::new(),
                stderr: String::new(),
                termination: None,
            })
        }
    }

    #[test]
    fn raw_git_drops_an_inherited_repository_and_keeps_configuration() {
        const CHILD: &str = "MAHO_TEST_RAW_GIT_ENV";
        if std::env::var_os(CHILD).is_some() {
            let recorded = Arc::new(RecordedEnv::default());
            let overrides = FakeDepsOverrides {
                exec: Some(recorded.clone()),
                ..Default::default()
            };
            run_git(
                &fake_deps(None, overrides).deps,
                Path::new("."),
                &["status"],
            )
            .expect("run");
            let env = recorded.0.lock().expect("recorded");
            assert_eq!(env.get("GIT_DIR"), None);
            assert_eq!(env.get("GIT_INDEX_FILE"), None);
            assert_eq!(env.get("GIT_CONFIG_COUNT").map(String::as_str), Some("0"));
            assert_eq!(
                env.get("GIT_TERMINAL_PROMPT").map(String::as_str),
                Some("0")
            );
            return;
        }
        // The inherited variables are set on a child process: this process's environment is shared.
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "commands::repo::tests::raw_git_drops_an_inherited_repository_and_keeps_configuration",
            ])
            .env(CHILD, "1")
            .env("GIT_DIR", "elsewhere")
            .env("GIT_INDEX_FILE", "elsewhere")
            .env("GIT_CONFIG_COUNT", "0")
            .output()
            .expect("child test");

        assert!(output.status.success(), "{output:?}");
        // A filter that matched nothing would also exit successfully.
        let report = String::from_utf8_lossy(&output.stdout);
        assert!(report.contains("1 passed"), "{report}");
    }
}
