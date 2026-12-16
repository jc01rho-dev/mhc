pub use super::sandbox_contracts::{SandboxError, SandboxPolicy, SandboxTransform};
use super::sandbox_platform::{PathSandboxInput, build_path_sandbox_transform};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};
/// The memory root that owns `path` when `path` follows the `<memory-root>/agents/<id>/...`
/// layout ([`memory_core::identity::layout`]). `None` for a path outside that layout.
pub fn memory_root_of(path: &Path) -> Option<&Path> {
    path.ancestors()
        .find(|candidate| {
            candidate
                .file_name()
                .is_some_and(|name| name == memory_core::identity::layout::AGENTS_DIRNAME)
        })
        .and_then(Path::parent)
}

/// The `~/.omo` home a lane child writes its state in, when the agent dir lives inside it.
pub fn omo_home_of(agent_dir: &Path) -> Option<PathBuf> {
    agent_dir
        .ancestors()
        .find(|path| path.file_name().is_some_and(|name| name == ".omo"))
        .map(Path::to_path_buf)
}

/// The user cache directory a lane child may write (the mhc cache lives under it).
pub fn agent_cache_dir(env: &BTreeMap<String, String>, platform: &str) -> Option<PathBuf> {
    if platform == "win32" {
        return env
            .get("LOCALAPPDATA")
            .or_else(|| env.get("APPDATA"))
            .map(PathBuf::from);
    }
    if let Some(xdg) = env.get("XDG_CACHE_HOME").filter(|value| !value.is_empty())
        && Path::new(xdg).is_absolute()
    {
        return Some(PathBuf::from(xdg));
    }
    let home = env.get("HOME").filter(|value| !value.is_empty())?;
    Some(if platform == "darwin" {
        Path::new(home).join("Library").join("Caches")
    } else {
        Path::new(home).join(".cache")
    })
}

/// Code and configuration a lane child must never write even though its home is writable: the
/// running install tree, the extensions, skills and helper binaries the next session would run,
/// and the agent configuration. Only paths that exist are bound.
pub fn protected_agent_paths(agent_dir: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(executable) = std::env::current_exe()
        && let Some(version_dir) = executable.parent()
        && let Some(install) = version_dir.parent()
    {
        paths.push(install.to_path_buf());
    }
    paths.extend(
        ["extensions", "skills", "bin"]
            .iter()
            .map(|name| agent_dir.join(name))
            .filter(|path| path.exists()),
    );
    paths.extend(
        ["settings.json", "settings.jsonc"]
            .iter()
            .map(|name| agent_dir.join(name))
            .filter(|path| path.is_file()),
    );
    paths
}

pub struct ReflectionSandboxInput<'a> {
    pub policy: SandboxPolicy,
    pub worktree_dir: &'a Path,
    pub git_common_dir: &'a Path,
    pub payload_paths: &'a [PathBuf],
    pub runtime_writes: &'a [PathBuf],
    pub foreign_roots: &'a [PathBuf],
    pub command: &'a str,
    pub env: &'a BTreeMap<String, String>,
    pub platform: &'a str,
    pub probe: Option<&'a dyn Fn(&str) -> super::sandbox_bwrap_probe::SandboxUsability>,
    /// Read-only paths inside the runtime writes: the memory root and the agent's code.
    pub protected_dirs: &'a [PathBuf],
}
pub fn build_sandbox_transform(
    input: &ReflectionSandboxInput<'_>,
    which: &dyn Fn(&str) -> Option<String>,
) -> Result<SandboxTransform, SandboxError> {
    let writable = [
        vec![input.worktree_dir.into(), input.git_common_dir.into()],
        input.runtime_writes.to_vec(),
    ]
    .concat();
    let session_executable = std::env::current_exe().ok();
    build_path_sandbox_transform(
        &PathSandboxInput {
            surface: "reflection",
            policy: input.policy,
            platform: input.platform,
            writable_dirs: &writable,
            readonly_dirs: &[],
            lock_paths: &[],
            payload_paths: input.payload_paths,
            fallback_dir: input.worktree_dir,
            foreign_roots: input.foreign_roots,
            command: input.command,
            env: input.env,
            session_executable: session_executable.as_deref(),
            probe: input.probe,
            protected_dirs: input.protected_dirs,
        },
        which,
    )
}
pub struct FactsSandboxInput<'a> {
    pub policy: SandboxPolicy,
    pub run_dir: &'a Path,
    pub payload: &'a Path,
    pub agent_dir: &'a Path,
    pub broker_dir: &'a Path,
    pub foreign_roots: &'a [PathBuf],
    pub command: &'a str,
    pub env: &'a BTreeMap<String, String>,
    pub platform: &'a str,
}
pub fn build_facts_sandbox_transform(
    input: &FactsSandboxInput<'_>,
    which: &dyn Fn(&str) -> Option<String>,
) -> Result<SandboxTransform, SandboxError> {
    let session_executable = std::env::current_exe().ok();
    // A facts child is a whole session: it writes its own state in the agent home and the cache,
    // but the memory root and the agent's code and configuration stay read-only, and the run
    // directory is re-granted on top of them.
    let mut writable = vec![input.run_dir.to_path_buf(), input.agent_dir.to_path_buf()];
    writable.extend(omo_home_of(input.agent_dir));
    writable.extend(agent_cache_dir(input.env, input.platform).filter(|cache| cache.exists()));
    writable.sort();
    writable.dedup();
    let mut protected = protected_agent_paths(input.agent_dir);
    protected.extend(memory_root_of(input.run_dir).map(Path::to_path_buf));
    protected.extend(
        input
            .env
            .get(memory_core::identity::layout::MEMORY_ROOT_ENV_VAR)
            .map(PathBuf::from),
    );
    protected.sort();
    protected.dedup();
    build_path_sandbox_transform(
        &PathSandboxInput {
            surface: "facts",
            policy: input.policy,
            platform: input.platform,
            writable_dirs: &writable,
            readonly_dirs: &[input.broker_dir.into()],
            lock_paths: &[
                input.agent_dir.join("settings.json.lock"),
                input.agent_dir.join("auth.json.lock"),
            ],
            payload_paths: &[input.payload.into()],
            fallback_dir: input.run_dir,
            foreign_roots: input.foreign_roots,
            command: input.command,
            env: input.env,
            session_executable: session_executable.as_deref(),
            probe: None,
            protected_dirs: &protected,
        },
        which,
    )
}
pub struct FactsSpawnSandboxInput<'a> {
    pub policy: SandboxPolicy,
    pub agent_dir: &'a Path,
    pub broker_dir: &'a Path,
    pub foreign_roots: &'a [PathBuf],
    pub platform: &'a str,
}
pub fn apply_facts_sandbox(
    mut args: crate::worker::spawn_types::FactsSpawnArgs,
    input: FactsSpawnSandboxInput<'_>,
    which: &dyn Fn(&str) -> Option<String>,
    warn: impl FnOnce(&str, &crate::worker::spawn_types::FactsSpawnArgs),
) -> Result<crate::worker::spawn_types::FactsSpawnArgs, SandboxError> {
    let FactsSpawnSandboxInput {
        policy,
        agent_dir,
        broker_dir,
        foreign_roots,
        platform,
    } = input;
    let transform = build_facts_sandbox_transform(
        &FactsSandboxInput {
            policy,
            run_dir: &args.paths.run_dir,
            payload: &args.paths.payload,
            agent_dir,
            broker_dir,
            foreign_roots,
            command: &args.command,
            env: &args.env,
            platform,
        },
        which,
    )?;
    if let Some(warning) = &transform.warning {
        warn(warning, &args);
    }
    let spawn = transform.apply(crate::sandbox_contracts::SandboxSpawnArgs {
        command: args.command,
        args: args.args,
        cwd: args.cwd,
        env: args.env,
    });
    args.command = spawn.command;
    args.args = spawn.args;
    args.cwd = spawn.cwd;
    args.env = spawn.env;
    Ok(args)
}
#[cfg(test)]
mod tests {
    use super::*;
    fn facts_args(root: &Path) -> crate::worker::spawn_types::FactsSpawnArgs {
        crate::worker::spawn_types::FactsSpawnArgs {
            run_id: "run".into(),
            attempt: 2,
            hard_deadline_at: 42.0,
            model: "p/m".into(),
            thinking: Some("low".into()),
            load_extensions: None,
            next_attempt: None,
            command: "/bin/sh".into(),
            args: vec!["-c".into(), "exit 0".into()],
            cwd: root.into(),
            env: BTreeMap::new(),
            paths: crate::worker::spawn_types::FactsSpawnPaths {
                run_dir: root.into(),
                payload: root.join("payload.json"),
                extraction: root.join("extraction.jsonl"),
            },
        }
    }
    #[test]
    fn facts_spawn_auto_warns_with_original_metadata() {
        let root = tempfile::tempdir().unwrap();
        let mut warned = false;
        let broker = root.path().join("lock-broker");
        std::fs::create_dir(&broker).unwrap();
        let args = apply_facts_sandbox(
            facts_args(root.path()),
            FactsSpawnSandboxInput {
                policy: SandboxPolicy::Auto,
                agent_dir: root.path(),
                broker_dir: &broker,
                foreign_roots: &[],
                platform: "linux",
            },
            &|_| None,
            |_, args| {
                warned = true;
                assert_eq!(args.run_id, "run");
                assert_eq!(args.attempt, 2);
                assert_eq!(args.model, "p/m");
                assert_eq!(args.command, "/bin/sh");
            },
        )
        .unwrap();
        assert!(warned);
        assert_eq!(args.hard_deadline_at, 42.0);
        assert_eq!(args.command, "/bin/sh");
        assert_eq!(args.paths.extraction, root.path().join("extraction.jsonl"));
    }
    #[test]
    fn facts_spawn_darwin_transforms_only_execution_fields() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("payload.json"), "{}").unwrap();
        let broker = root.path().join("lock-broker");
        std::fs::create_dir(&broker).unwrap();
        std::fs::create_dir(root.path().join("agent")).unwrap();
        let args = apply_facts_sandbox(
            facts_args(root.path()),
            FactsSpawnSandboxInput {
                policy: SandboxPolicy::Required,
                agent_dir: &root.path().join("agent"),
                broker_dir: &broker,
                foreign_roots: &[],
                platform: "darwin",
            },
            &|_| Some("sandbox-exec".into()),
            |_, _| panic!("unexpected degradation"),
        )
        .unwrap();
        assert_eq!(args.command, "sandbox-exec");
        assert_eq!(
            &args.args[args.args.len() - 4..],
            ["--", "/bin/sh", "-c", "exit 0"]
        );
        assert_eq!(args.run_id, "run");
        assert_eq!(args.attempt, 2);
        assert_eq!(args.thinking.as_deref(), Some("low"));
        assert_eq!(args.hard_deadline_at, 42.0);
        assert!(args.env.contains_key("TMPDIR"));
        assert_eq!(args.paths.payload, root.path().join("payload.json"));
    }
    /// The position of `--<flag> path path` in a bwrap prefix.
    fn bind_at(prefix: &[String], flag: &str, path: &Path) -> Option<usize> {
        let path = path.to_string_lossy().into_owned();
        prefix
            .windows(3)
            .position(|window| window[0] == flag && window[1] == path && window[2] == path)
    }
    /// The position of the last `--<flag> path path` in a bwrap prefix.
    fn bind_at_last(prefix: &[String], flag: &str, path: &Path) -> Option<usize> {
        let path = path.to_string_lossy().into_owned();
        prefix
            .windows(3)
            .rposition(|window| window[0] == flag && window[1] == path && window[2] == path)
    }
    /// Given the real layout of a reflection child (the memory root inside the writable agent
    /// home, the run paths inside the memory root), when the transform is applied, then the home is
    /// writable first, the memory root is read-only again and the run paths are writable again.
    #[test]
    fn reflection_child_layout_keeps_the_store_read_only_but_the_run_paths_writable() {
        // The layout is compared as canonical paths, so the temporary directory is canonical
        // too (macOS hands out a `/var` path whose target is `/private/var`).
        let root = tempfile::tempdir().unwrap();
        let canonical_root = root.path().canonicalize().unwrap();
        let root = tempfile::tempdir_in(canonical_root).unwrap();
        let memory = root.path().join(".omo/memory");
        let worktree = memory.join("agents/p/runtime/worktrees/run-1");
        let repo = memory.join("agents/p/repo");
        for dir in [&worktree, &repo] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let env = BTreeMap::new();
        let transform = build_sandbox_transform(
            &ReflectionSandboxInput {
                policy: SandboxPolicy::Required,
                worktree_dir: &worktree,
                git_common_dir: &repo,
                payload_paths: &[],
                runtime_writes: &[root.path().join(".omo").into()],
                foreign_roots: &[],
                command: "/bin/sh",
                env: &env,
                platform: "linux",
                probe: None,
                protected_dirs: std::slice::from_ref(&memory),
            },
            &|_| Some("bwrap".into()),
        )
        .unwrap();
        let args = transform.apply(super::super::sandbox_contracts::SandboxSpawnArgs {
            command: "/bin/sh".into(),
            args: vec![],
            cwd: worktree.clone(),
            env,
        });
        // The run paths are bound once as writable dirs and bound again after the memory root is
        // made read-only again, so the last bind of each is the one that decides access.
        let home = bind_at(&args.args, "--bind", &root.path().join(".omo")).expect("agent home");
        let store = bind_at(&args.args, "--ro-bind", &memory).expect("memory root");
        let run = bind_at(&args.args, "--bind", &worktree).expect("worktree");
        let last_run = bind_at_last(&args.args, "--bind", &worktree).expect("worktree last");
        assert!(home < store && store < run, "{:?}", args.args);
        assert!(store < last_run, "{:?}", args.args);
    }
    #[test]
    fn reflection_wraps_both_repo_and_common_directory() {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        let git = root.path().join("git");
        for path in [&work, &git] {
            std::fs::create_dir(path).unwrap();
        }
        let work =
            memory_core::support::paths::strip_verbatim_prefix(&work.canonicalize().unwrap());
        let git = memory_core::support::paths::strip_verbatim_prefix(&git.canonicalize().unwrap());
        let env = BTreeMap::new();
        let transform = build_sandbox_transform(
            &ReflectionSandboxInput {
                policy: SandboxPolicy::Required,
                worktree_dir: &work,
                git_common_dir: &git,
                payload_paths: &[],
                runtime_writes: &[],
                foreign_roots: &[],
                command: "/bin/sh",
                env: &env,
                platform: "linux",
                probe: None,
                protected_dirs: &[],
            },
            &|_| Some("bwrap".into()),
        )
        .unwrap();
        let args = transform.apply(super::super::sandbox_contracts::SandboxSpawnArgs {
            command: "/bin/sh".into(),
            args: vec![],
            cwd: work.clone(),
            env,
        });
        assert_eq!(
            args.args
                .iter()
                .filter(|arg| arg.as_str() == "--bind")
                .count(),
            2
        );
        assert!(args.args.contains(&git.to_string_lossy().into_owned()));
    }
    #[test]
    fn facts_linux_required_refuses_without_bwrap_and_auto_warns() {
        let root = tempfile::tempdir().unwrap();
        let env = BTreeMap::new();
        let broker = root.path().join("lock-broker");
        std::fs::create_dir(&broker).unwrap();
        let mut input = FactsSandboxInput {
            policy: SandboxPolicy::Required,
            run_dir: root.path(),
            payload: &root.path().join("payload"),
            agent_dir: root.path(),
            broker_dir: &broker,
            foreign_roots: &[],
            command: "/bin/sh",
            env: &env,
            platform: "linux",
        };
        assert!(matches!(
            build_facts_sandbox_transform(&input, &|_| None),
            Err(SandboxError::Unavailable { .. })
        ));
        input.policy = SandboxPolicy::Auto;
        let transform = build_facts_sandbox_transform(&input, &|_| None).unwrap();
        assert!(!transform.was_sandboxed);
        assert!(transform.warning.unwrap().contains("bwrap not found"));
    }
}
