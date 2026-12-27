pub use super::sandbox_contracts::{SandboxError, SandboxPolicy, SandboxTransform};
use super::sandbox_platform::{PathSandboxInput, build_path_sandbox_transform};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};
/// The memory root that owns `path` when `path` follows the `<memory-root>/agents/<id>/...`
/// layout ([`memory_core::identity::layout`]). `None` for a path outside that layout.
pub fn memory_root_of(path: &Path) -> Option<&Path> {
    // The `agents` level is the one directly above an identity directory whose child is the repo or
    // the runtime tree, so an identity or subdirectory named `agents` never wins over it.
    let structural = path
        .ancestors()
        .filter(|candidate| {
            candidate
                .file_name()
                .is_some_and(|name| name == memory_core::identity::layout::AGENTS_DIRNAME)
        })
        .find(|candidate| {
            let mut parts = path
                .strip_prefix(candidate)
                .ok()
                .into_iter()
                .flat_map(Path::components);
            let Some(std::path::Component::Normal(_identity)) = parts.next() else {
                return false;
            };
            matches!(
                parts.next(),
                Some(std::path::Component::Normal(name))
                    if name == memory_core::identity::layout::REPO_DIRNAME
                        || name == memory_core::identity::layout::RUNTIME_DIRNAME
            )
        });
    let agents = structural.or_else(|| {
        path.ancestors().find(|candidate| {
            candidate
                .file_name()
                .is_some_and(|name| name == memory_core::identity::layout::AGENTS_DIRNAME)
        })
    });
    agents.and_then(Path::parent)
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
            .filter(|value| !value.is_empty())
            .or_else(|| env.get("APPDATA").filter(|value| !value.is_empty()))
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

/// Code and configuration a lane child must never write: every logical slot plus the running
/// versioned install tree when it does not contain the agent home.
pub fn protected_agent_paths(agent_dir: &Path) -> Vec<PathBuf> {
    protected_agent_paths_for(agent_dir, std::env::current_exe().ok().as_deref())
}
fn protected_agent_paths_for(agent_dir: &Path, executable: Option<&Path>) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = [
        "extensions",
        "skills",
        "bin",
        "settings.json",
        "settings.jsonc",
    ]
    .iter()
    .map(|name| agent_dir.join(name))
    .collect();
    if let Some(install) = executable.and_then(super::sandbox_platform::versioned_install_root)
        && install != Path::new("/")
        && !agent_dir.starts_with(&install)
        && !omo_home_of(agent_dir).is_some_and(|omo| omo.starts_with(&install))
    {
        paths.push(install);
    }
    paths
}

/// Agent-home state subdirectories a sandboxed lane child may write (never the protected slots).
pub fn agent_state_dirs(agent_dir: &Path) -> Vec<PathBuf> {
    let names = [
        "sessions",
        "logs",
        "session-spawns",
        "tool-children",
        "kill-guard",
        "process-crashes",
        "omo-senpi",
        "cache",
        "tmp",
    ];
    names
        .iter()
        .map(|name| agent_dir.join(name))
        .filter(|path| path.exists())
        .collect()
}
/// The `~/.omo` state directory (not the configuration) that exists under the agent home.
pub fn omo_state_dirs(agent_dir: &Path) -> Vec<PathBuf> {
    omo_home_of(agent_dir)
        .map(|home| home.join("omo-senpi"))
        .filter(|path| path.exists())
        .into_iter()
        .collect()
}

pub struct ReflectionSandboxInput<'a> {
    pub policy: SandboxPolicy,
    pub worktree_dir: &'a Path,
    pub payload_paths: &'a [PathBuf],
    pub runtime_writes: &'a [PathBuf],
    pub foreign_roots: &'a [PathBuf],
    pub command: &'a str,
    pub env: &'a BTreeMap<String, String>,
    pub platform: &'a str,
    pub probe: Option<&'a dyn Fn(&str) -> super::sandbox_bwrap_probe::SandboxUsability>,
    /// Read-only paths inside the runtime writes: the memory root and the agent's code.
    pub protected_dirs: &'a [PathBuf],
    /// Read-only paths under a writable directory (the lock broker socket directory).
    pub readonly_dirs: &'a [PathBuf],
}
pub fn build_sandbox_transform(
    input: &ReflectionSandboxInput<'_>,
    which: &dyn Fn(&str) -> Option<String>,
) -> Result<SandboxTransform, SandboxError> {
    // The child has no shell and the parent commits its edits, so nothing of the parent memory
    // repository or its git directory is writable: an edit by absolute path there would land outside the
    // run and leave the parent dirty. `child_write_confinement` narrows writes further and holds where no
    // OS sandbox runs.
    let writable = [
        vec![input.worktree_dir.into()],
        input.runtime_writes.to_vec(),
    ]
    .concat();
    let mut protected = input.protected_dirs.to_vec();
    protected.extend(memory_root_of(input.worktree_dir).map(Path::to_path_buf));
    protected.extend(
        input
            .env
            .get(memory_core::identity::layout::MEMORY_ROOT_ENV_VAR)
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from),
    );
    let session_executable = std::env::current_exe().ok();
    build_path_sandbox_transform(
        &PathSandboxInput {
            surface: "reflection",
            policy: input.policy,
            platform: input.platform,
            writable_dirs: &writable,
            readonly_dirs: input.readonly_dirs,
            lock_paths: &[],
            payload_paths: input.payload_paths,
            fallback_dir: input.worktree_dir,
            foreign_roots: input.foreign_roots,
            command: input.command,
            env: input.env,
            session_executable: session_executable.as_deref(),
            probe: input.probe,
            protected_dirs: &protected,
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
    let mut writable = vec![input.run_dir.to_path_buf()];
    writable.extend(agent_state_dirs(input.agent_dir));
    writable.extend(omo_state_dirs(input.agent_dir));
    writable.extend(agent_cache_dir(input.env, input.platform).filter(|cache| cache.exists()));
    let mut protected = protected_agent_paths(input.agent_dir);
    protected.extend(memory_root_of(input.run_dir).map(Path::to_path_buf));
    protected.extend(
        input
            .env
            .get(memory_core::identity::layout::MEMORY_ROOT_ENV_VAR)
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from),
    );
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
    #[cfg(unix)]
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
                payload_paths: &[],
                runtime_writes: &[root.path().join(".omo")],
                foreign_roots: &[],
                command: "/bin/sh",
                env: &env,
                platform: "linux",
                probe: None,
                protected_dirs: std::slice::from_ref(&memory),
                readonly_dirs: &[],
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
        // Rules are applied in path depth order, so the memory root is bound read-only after the
        // writable home and the run paths inside it are bound writable after that.
        let home = bind_at(&args.args, "--bind", &root.path().join(".omo")).expect("agent home");
        let store = bind_at(&args.args, "--ro-bind", &memory).expect("memory root");
        let last_run = bind_at_last(&args.args, "--bind", &worktree).expect("worktree last");
        assert!(home < store, "{:?}", args.args);
        assert!(store < last_run, "{:?}", args.args);
    }
    #[test]
    fn reflection_binds_the_worktree_and_never_the_parent_git_directory() {
        let root = tempfile::tempdir().unwrap();
        // One identity's store: the parent repository lies beside what the child may write.
        let create = |path: &str| {
            let path = root.path().join(path);
            std::fs::create_dir_all(&path).unwrap();
            memory_core::support::paths::strip_verbatim_prefix(&path.canonicalize().unwrap())
        };
        let work = create("agent/worktrees/run");
        let git = create("agent/repo/.git");
        let runtime_writes = [create("agent/runtime/run")];
        let env = BTreeMap::new();
        let transform = build_sandbox_transform(
            &ReflectionSandboxInput {
                policy: SandboxPolicy::Required,
                worktree_dir: &work,
                payload_paths: &[],
                runtime_writes: &runtime_writes,
                foreign_roots: &[],
                command: "/bin/sh",
                env: &env,
                platform: "linux",
                probe: None,
                protected_dirs: &[],
                readonly_dirs: &[],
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
        let writable: Vec<&Path> = args
            .args
            .windows(2)
            .filter(|pair| pair[0] == "--bind")
            .map(|pair| Path::new(&pair[1]))
            .collect();
        assert!(writable.contains(&work.as_path()), "{writable:?}");
        assert!(
            writable.contains(&runtime_writes[0].as_path()),
            "{writable:?}"
        );
        assert!(
            writable.iter().all(|bound| !git.starts_with(bound)),
            "{writable:?}"
        );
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
    const SLOTS: [&str; 5] = [
        "extensions",
        "skills",
        "bin",
        "settings.json",
        "settings.jsonc",
    ];
    #[test]
    fn memory_root_and_cache_helpers() {
        let root = Path::new("/home/p/.omo/memory");
        for path in [
            "agents/agent/runtime/worktrees/run-1",
            "agents/agents/repo",
            "agents/agents/runtime/facts/run/agents/sub",
        ] {
            assert_eq!(memory_root_of(&root.join(path)), Some(root), "{path}");
        }
        assert_eq!(memory_root_of(Path::new("/tmp/x/repo")), None);
        assert_eq!(
            omo_home_of(&root.join("agents/agent")),
            Some(PathBuf::from("/home/p/.omo"))
        );
        assert_eq!(omo_home_of(Path::new("/tmp/agent")), None);
        let win = BTreeMap::from([
            ("LOCALAPPDATA".to_string(), String::new()),
            ("APPDATA".to_string(), "/roaming".to_string()),
        ]);
        assert_eq!(
            agent_cache_dir(&win, "win32"),
            Some(PathBuf::from("/roaming"))
        );
        let home = BTreeMap::from([("HOME".to_string(), "/home/p".to_string())]);
        assert_eq!(
            agent_cache_dir(&home, "linux"),
            Some(PathBuf::from("/home/p/.cache"))
        );
        assert_eq!(agent_cache_dir(&BTreeMap::new(), "linux"), None);
    }
    #[test]
    fn protected_agent_paths_cover_slots_and_installs() {
        let root = tempfile::tempdir().unwrap();
        let agent = root.path().join("home/.omo/agent");
        std::fs::create_dir_all(&agent).unwrap();
        for name in SLOTS {
            assert!(
                protected_agent_paths_for(&agent, None).contains(&agent.join(name)),
                "{name}"
            );
        }
        let install = root.path().join("install");
        let home = root.path().join("home");
        for (base, exe) in [
            (&install, install.join("versions/v1/mhc")),
            (&home, home.join("versions/v1/mhc")),
        ] {
            std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
            std::fs::write(base.join("current.json"), "{}").unwrap();
            std::fs::write(&exe, b"").unwrap();
        }
        let installed = install.join("versions/v1/mhc");
        let home_exe = home.join("versions/v1/mhc");
        assert!(
            protected_agent_paths_for(&agent, Some(&installed))
                .contains(&install.canonicalize().unwrap())
        );
        assert!(!protected_agent_paths_for(&agent, Some(&home_exe)).contains(&home));
    }
    #[test]
    fn facts_child_writes_only_state_dirs_and_keeps_broker_read_only() {
        let root = tempfile::tempdir().unwrap();
        let agent = root.path().join(".omo/agent");
        let state = agent.join("sessions");
        let run_dir = root.path().join("memory/agents/p/runtime/facts/run-1");
        let broker = run_dir.join("lock-broker");
        for dir in [&state, &run_dir, &broker] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(agent.join("settings.json"), "{}").unwrap();
        let env = BTreeMap::new();
        let transform = build_facts_sandbox_transform(
            &FactsSandboxInput {
                policy: SandboxPolicy::Required,
                run_dir: &run_dir,
                payload: &run_dir.join("payload.json"),
                agent_dir: &agent,
                broker_dir: &broker,
                foreign_roots: &[],
                command: "/bin/sh",
                env: &env,
                platform: "linux",
            },
            &|_| Some("bwrap".into()),
        )
        .unwrap();
        let args = transform.apply(super::super::sandbox_contracts::SandboxSpawnArgs {
            command: "/bin/sh".into(),
            args: vec![],
            cwd: run_dir.clone(),
            env,
        });
        let canonical = |path: &Path| {
            memory_core::support::paths::strip_verbatim_prefix(&path.canonicalize().unwrap())
        };
        let (agent, state, run_dir, broker, memory) = (
            canonical(&agent),
            canonical(&state),
            canonical(&run_dir),
            canonical(&broker),
            canonical(&root.path().join("memory")),
        );
        assert_eq!(bind_at(&args.args, "--bind", &agent), None);
        assert!(bind_at(&args.args, "--bind", &state).is_some());
        let run = bind_at(&args.args, "--bind", &run_dir).expect("run");
        let ro = bind_at(&args.args, "--ro-bind", &broker).expect("broker");
        assert!(run < ro, "{:?}", args.args);
        assert_eq!(bind_at_last(&args.args, "--bind", &broker), None);
        assert_eq!(bind_at(&args.args, "--ro-bind", &memory), None);
    }
    #[cfg(unix)]
    #[test]
    fn darwin_profile_orders_by_depth_and_denies_slots() {
        let root = tempfile::tempdir().unwrap();
        let root_path = memory_core::support::paths::strip_verbatim_prefix(
            &root.path().canonicalize().unwrap(),
        );
        let memory = root_path.join(".omo/memory");
        let worktree = memory.join("agents/p/runtime/worktrees/run-1");
        let repo = memory.join("agents/p/repo");
        let agent = root_path.join(".omo/agent");
        for dir in [&worktree, &repo, &agent] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let target = root_path.join("real-settings.json");
        std::fs::write(&target, "{}").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, agent.join("settings.json")).unwrap();
        let env = BTreeMap::new();
        let transform = build_sandbox_transform(
            &ReflectionSandboxInput {
                policy: SandboxPolicy::Required,
                worktree_dir: &worktree,
                payload_paths: &[],
                runtime_writes: &[root_path.join(".omo")],
                foreign_roots: &[],
                command: "/bin/sh",
                env: &env,
                platform: "darwin",
                probe: None,
                protected_dirs: &protected_agent_paths(&agent),
                readonly_dirs: &[],
            },
            &|_| Some("sandbox-exec".into()),
        )
        .unwrap();
        let profile = transform.profile.unwrap();
        let quote = |path: &Path| {
            serde_json::Value::String(path.to_string_lossy().into_owned()).to_string()
        };
        let allow = |path: &Path| format!("(allow file-write* (subpath {}))", quote(path));
        let deny = |path: &Path| format!("(deny file-write* (subpath {}))", quote(path));
        let home = profile.find(&allow(&root_path.join(".omo"))).expect("home");
        let store = profile.find(&deny(&memory)).expect("store");
        let run = profile.find(&allow(&worktree)).expect("run");
        assert!(home < store && store < run, "{profile}");
        for name in SLOTS {
            assert!(profile.contains(&deny(&agent.join(name))), "{name}");
        }
        assert!(profile.contains(&deny(&target.canonicalize().unwrap())));
        assert!(profile.contains(&allow(&transform.temp_dir.clone().unwrap())));
    }
}
