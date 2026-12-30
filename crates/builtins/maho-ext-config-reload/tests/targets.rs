use maho_ext_config_reload::index::{build_builtin_watch_targets, resolve_config_reload_settings};
use maho_ext_config_reload::{
    index::{build_external_watch_targets, group_changed_paths},
    protocol::*,
};
use serde_json::json;
#[test]
fn external_file_filters_and_literal_dot_directory_are_grouped() {
    let root = tempfile::tempdir().unwrap();
    let registrations = vec![ConfigWatchRegistration {
        id: "external".into(),
        display_name: "fixture".into(),
        targets: vec![
            ConfigWatchTarget {
                path: "./settings.json".into(),
                kind: ConfigWatchTargetKind::File,
                filter_globs: None,
            },
            ConfigWatchTarget {
                path: ".".into(),
                kind: ConfigWatchTargetKind::Dir,
                filter_globs: Some(vec!["/.omo".into()]),
            },
        ],
    }];
    let targets = build_external_watch_targets(root.path(), &registrations);
    assert_eq!(
        targets[1].target.allow_list.as_ref().unwrap(),
        &[std::path::PathBuf::from(".omo")]
    );
    let paths = vec![
        root.path().join("settings.json"),
        root.path().join(".omo"),
        root.path().join("unmatched"),
    ];
    let groups = group_changed_paths(&paths, &targets, &[]);
    assert_eq!(groups["external"], paths[..2]);
    assert_eq!(groups["builtin"], paths[2..]);
}
#[test]
fn missing_resources_use_parent_presence_and_untrusted_project_is_omitted() {
    let root = tempfile::tempdir().unwrap();
    let agent = root.path().join("agent");
    std::fs::create_dir(&agent).unwrap();
    let settings = resolve_config_reload_settings(&json!({}), &json!({}));
    let targets = build_builtin_watch_targets(root.path(), &agent, false, &settings, &[]);
    assert_eq!(targets.len(), 3);
    assert!(
        targets
            .iter()
            .all(|target| !target.target.id.contains("project"))
    );
    assert_eq!(
        targets
            .iter()
            .filter(|target| target.rearm_on_creation.is_some())
            .count(),
        2
    );
}
#[test]
fn trusted_project_presence_watches_config_name() {
    let root = tempfile::tempdir().unwrap();
    let settings = resolve_config_reload_settings(&json!({}), &json!({}));
    let targets = build_builtin_watch_targets(root.path(), root.path(), true, &settings, &[]);
    let presence = targets
        .iter()
        .find(|target| target.target.id == "builtin-project-presence")
        .unwrap();
    assert!(presence.rearm_on_creation.is_some());
    assert_eq!(presence.target.allow_list.as_ref().unwrap().len(), 1);
}
#[test]
#[cfg(unix)]
fn symlink_resource_uses_presence_target_instead_of_following_directory() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), root.path().join("prompts")).unwrap();
    let settings = resolve_config_reload_settings(&json!({}), &json!({}));
    let targets = build_builtin_watch_targets(root.path(), root.path(), false, &settings, &[]);
    let prompts = targets
        .iter()
        .find(|target| target.target.id == "builtin-global-prompts-presence")
        .unwrap();
    assert_eq!(prompts.rearm_on_creation, Some(root.path().join("prompts")));
}
#[test]
#[cfg(unix)]
fn skill_and_external_paths_resolve_like_senpi_resolve_path() {
    use maho_ext_config_reload::index::resolve_watch_path;
    let root = tempfile::tempdir().unwrap();
    let home = maho_core::config::home_dir();
    assert_eq!(
        resolve_watch_path("  ./skills ", root.path()),
        root.path().join("skills")
    );
    assert_eq!(
        resolve_watch_path("~/my-skills", root.path()),
        std::path::Path::new(&home).join("my-skills")
    );
    assert_eq!(
        resolve_watch_path("file:///tmp/skills", root.path()),
        std::path::PathBuf::from("/tmp/skills")
    );
    assert_eq!(
        resolve_watch_path("a/../b", root.path()),
        root.path().join("b")
    );
}
#[test]
fn rearmed_project_container_is_skipped_by_presence_group() {
    let root = tempfile::tempdir().unwrap();
    let settings = resolve_config_reload_settings(&json!({}), &json!({}));
    let targets = build_builtin_watch_targets(root.path(), root.path(), true, &settings, &[]);
    let container = root.path().join(maho_core::config::config_dir_name());
    let paths = vec![container.clone()];
    assert_eq!(
        group_changed_paths(&paths, &targets, &[]).get("builtin"),
        Some(&paths)
    );
    assert!(group_changed_paths(&paths, &targets, &[container]).is_empty());
}

#[test]
fn skill_watch_tracks_only_discovery_sources_for_configured_and_project_skills() {
    use maho_ext_config_reload::watch_engine::ConfigReloadWatchEngine;
    use std::{collections::BTreeSet, fs};

    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().join("project");
    let agent = temp.path().join("agent");
    let project = cwd
        .join(maho_core::config::config_dir_name())
        .join("skills");
    let configured = agent.join("skills");
    for root in [&configured, &project] {
        for file in [
            "demo/SKILL.md",
            "demo/run.log",
            "demo/notes.md",
            "demo/logs/SKILL.md",
            "group/inner/SKILL.md",
            "group/notes.md",
            "notes.md",
            "state.json",
            ".hidden.md",
            ".cache/SKILL.md",
            "node_modules/pkg/SKILL.md",
            ".gitignore",
            "group/.GitIgnore",
            "demo/.fdignore",
        ] {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "initial").unwrap();
        }
    }
    let settings = resolve_config_reload_settings(&json!({}), &json!({}));
    let targets = build_builtin_watch_targets(
        &cwd,
        &agent,
        true,
        &settings,
        std::slice::from_ref(&configured),
    );
    for (id, root) in [
        ("builtin-skill-0", &configured),
        ("builtin-project-skills", &project),
    ] {
        let target = targets
            .iter()
            .find(|active| active.target.id == id)
            .unwrap()
            .target
            .clone();
        let mut engine = ConfigReloadWatchEngine::new(vec![target]).unwrap();
        let baseline: BTreeSet<_> = engine.get_baseline_snapshot().into_keys().collect();
        let expected: BTreeSet<_> = [
            "demo/SKILL.md",
            "group/inner/SKILL.md",
            "notes.md",
            ".gitignore",
            "group/.GitIgnore",
            "demo/.fdignore",
        ]
        .map(|file| root.join(file))
        .into();
        assert_eq!(baseline, expected);
        assert!(
            !engine
                .watched_directories()
                .contains(&root.join("demo/logs"))
        );
        let log = root.join("demo/run.log");
        fs::write(&log, "next log entry").unwrap();
        assert!(
            engine
                .evaluate_affected(&[log].into())
                .unwrap()
                .changed_paths
                .is_empty()
        );
        let source = root.join("demo/SKILL.md");
        fs::write(&source, "new description").unwrap();
        assert_eq!(engine.evaluate().unwrap().changed_paths, [source]);
        fs::write(root.join("SKILL.md"), "root is now a skill").unwrap();
        engine.evaluate().unwrap();
        assert!(!engine.watched_directories().contains(&root.join("demo")));
        assert!(
            !engine
                .get_baseline_snapshot()
                .contains_key(&root.join("notes.md"))
        );
        assert!(
            engine
                .get_baseline_snapshot()
                .contains_key(&root.join("SKILL.md"))
        );
    }
}

#[test]
fn creating_watched_skill_folders_only_rearms_but_new_sources_still_group() {
    use std::fs;
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().join("project");
    let agent = temp.path().join("agent");
    fs::create_dir(&cwd).unwrap();
    fs::create_dir(&agent).unwrap();
    let intermediate = agent.join("nested");
    let configured = intermediate.join("skills");
    let project = cwd
        .join(maho_core::config::config_dir_name())
        .join("skills");
    let settings = resolve_config_reload_settings(&json!({}), &json!({}));
    let build = || {
        build_builtin_watch_targets(
            &cwd,
            &agent,
            true,
            &settings,
            std::slice::from_ref(&configured),
        )
    };
    let targets = build();
    assert!(
        targets
            .iter()
            .any(|t| t.rearm_on_creation.as_ref() == Some(&intermediate))
    );
    fs::create_dir(&intermediate).unwrap();
    let paths = std::slice::from_ref(&intermediate);
    assert!(group_changed_paths(paths, &build(), paths).is_empty());
    fs::create_dir(&configured).unwrap();
    fs::create_dir_all(&project).unwrap();
    for root in [&configured, &project] {
        let targets = build();
        let source = root.join("SKILL.md");
        fs::write(&source, "new skill").unwrap();
        let changes = [root.to_path_buf(), source.clone()];
        assert_eq!(
            group_changed_paths(&changes, &targets, std::slice::from_ref(root))["builtin"],
            [source]
        );
    }
}

#[test]
fn extension_watch_does_not_hash_a_file_just_because_it_would_scan_a_directory_of_that_name() {
    use maho_ext_config_reload::watch_engine::ConfigReloadWatchEngine;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("extensions");
    std::fs::create_dir_all(root.join("demo")).unwrap();
    std::fs::write(root.join("runtime.log"), "state").unwrap();
    std::fs::write(root.join("demo/index.ts"), "source").unwrap();
    let settings = resolve_config_reload_settings(&json!({}), &json!({}));
    let targets = build_builtin_watch_targets(temp.path(), temp.path(), false, &settings, &[]);
    let extension = targets
        .into_iter()
        .find(|active| active.target.id == "builtin-global-extensions")
        .unwrap();
    let engine = ConfigReloadWatchEngine::new(vec![extension.target]).unwrap();
    let snapshot = engine.get_baseline_snapshot();
    assert!(snapshot.contains_key(&root.join("demo/index.ts")));
    assert!(!snapshot.contains_key(&root.join("runtime.log")));
}
