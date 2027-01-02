use maho_ext_config_reload::watch_engine::*;
use std::{fs, sync::Arc, time::Duration};
#[tokio::test]
async fn injected_clock_and_event_source_gate_debounce_without_wall_time() {
    use maho_ext_config_reload::watch_event_source::{FsWatchEventSource, NativeEventCallback};
    use std::sync::Mutex;
    struct Clock {
        armed: tokio::sync::mpsc::UnboundedSender<tokio::time::Instant>,
        release: Arc<tokio::sync::Notify>,
    }
    impl WatchClock for Clock {
        fn now(&self) -> tokio::time::Instant {
            tokio::time::Instant::now()
        }
        fn sleep_until(
            &self,
            deadline: tokio::time::Instant,
        ) -> futures::future::BoxFuture<'static, ()> {
            assert!(self.armed.send(deadline).is_ok());
            let release = Arc::clone(&self.release);
            Box::pin(async move { release.notified().await })
        }
    }
    // Given
    let root = tempfile::tempdir().unwrap();
    let callback: Arc<Mutex<Option<NativeEventCallback>>> = Arc::default();
    let registered = Arc::clone(&callback);
    let source = FsWatchEventSource::with_factory(Arc::new(move |_, _, listener| {
        *registered.lock().unwrap() = Some(listener);
        Ok(Box::new(()))
    }));
    let mut engine = NativeWatchEngine::with_source(
        vec![WatchTarget {
            id: "fixture".into(),
            kind: WatchKind::Dir,
            path: root.path().into(),
            allow_list: None,
            filter: None,
            directory_filter: None,
        }],
        Arc::new(|error| panic!("{error}")),
        Duration::from_secs(100),
        source,
    )
    .unwrap();
    let (armed, mut timer) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Notify::new());
    engine.set_clock(Arc::new(Clock {
        armed,
        release: Arc::clone(&release),
    }));
    let path = root.path().join("settings.json");
    std::fs::write(&path, "{}").unwrap();
    {
        let mut callback = callback
            .lock()
            .expect("watch callback mutex must remain unpoisoned");
        let listener = callback
            .as_mut()
            .expect("watch factory must register the callback");
        listener(Ok(
            notify::Event::new(notify::EventKind::Any).add_path(path.clone())
        ));
    }
    // When
    let change = engine.next_change_async();
    tokio::pin!(change);
    tokio::select! {
        result = &mut change => panic!("debounce returned before clock release: {}", result.is_ok()),
        timer = timer.recv() => assert!(timer.is_some()),
    }
    release.notify_one();
    let actual = tokio::time::timeout(Duration::from_secs(5), &mut change)
        .await
        .unwrap()
        .unwrap();
    // Then
    assert_eq!(actual.created, [path]);
}

#[tokio::test]
async fn repeated_close_joins_the_original_pending_disposal() {
    // Given
    let root = tempfile::tempdir().unwrap();
    let mut engine = NativeWatchEngine::with_source(
        vec![WatchTarget {
            id: "fixture".into(),
            kind: WatchKind::Dir,
            path: root.path().into(),
            allow_list: None,
            filter: None,
            directory_filter: None,
        }],
        Arc::new(|error| panic!("{error}")),
        Duration::ZERO,
        maho_ext_config_reload::watch_event_source::FsWatchEventSource::default(),
    )
    .unwrap();
    let first = engine.close_async();
    // When
    let repeated = engine.close_async();
    tokio::time::timeout(Duration::from_secs(5), repeated)
        .await
        .unwrap()
        .unwrap();
    // Then
    use futures::FutureExt;
    assert_eq!(first.now_or_never(), Some(Ok(())));
}

#[tokio::test]
async fn async_native_events_use_signal_without_polling() {
    let root = tempfile::tempdir().unwrap();
    let mut engine = NativeWatchEngine::with_source(
        vec![WatchTarget {
            id: "fixture".into(),
            kind: WatchKind::DirRecursive,
            path: root.path().into(),
            allow_list: None,
            filter: None,
            directory_filter: None,
        }],
        Arc::new(|error| panic!("{error}")),
        Duration::ZERO,
        maho_ext_config_reload::watch_event_source::FsWatchEventSource::default(),
    )
    .unwrap();
    let path = root.path().join("settings.json");
    let staged = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(staged.path(), "{}").unwrap();
    std::fs::rename(staged.path(), &path).unwrap();
    let change = tokio::time::timeout(Duration::from_secs(5), engine.next_change_async())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(change.created, [path]);
    engine.close_async().await.unwrap();
    engine.close_async().await.unwrap();
}
#[test]
fn native_events_drive_hash_gated_changes() {
    let root = tempfile::tempdir().unwrap();
    let mut engine = NativeWatchEngine::with_debounce(
        vec![WatchTarget {
            id: "fixture".into(),
            kind: WatchKind::DirRecursive,
            path: root.path().into(),
            allow_list: None,
            filter: None,
            directory_filter: None,
        }],
        Arc::new(|error| panic!("{error}")),
        Duration::ZERO,
    )
    .unwrap();
    let file = root.path().join("settings.json");
    let staged = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(staged.path(), "{}").unwrap();
    std::fs::rename(staged.path(), &file).unwrap();
    let change = engine.next_change(Duration::from_secs(5)).unwrap();
    assert_eq!(change.created, [file]);
    engine.close().unwrap();
}
#[test]
fn native_config_change_reaches_validation_and_pending_registration() {
    use maho_ext_config_reload::{
        index::*, log::ConfigReloadLogger, routine_settings::refresh_settings_content_snapshots,
    };
    let root = tempfile::tempdir().unwrap();
    let settings = resolve_config_reload_settings(&serde_json::json!({}), &serde_json::json!({}));
    let targets = build_builtin_watch_targets(root.path(), root.path(), false, &settings, &[]);
    let watched = build_builtin_watch_targets(root.path(), root.path(), false, &settings, &[])
        .into_iter()
        .map(|active| active.target)
        .collect();
    let mut engine = NativeWatchEngine::with_debounce(
        watched,
        Arc::new(|error| panic!("{error}")),
        Duration::ZERO,
    )
    .unwrap();
    let mut contents = Default::default();
    refresh_settings_content_snapshots(&mut contents, root.path(), root.path());
    let path = root.path().join("keybindings.json");
    let staged = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(staged.path(), "{\"fixture\":\"ctrl+x\"}").unwrap();
    std::fs::rename(staged.path(), &path).unwrap();
    let change = engine.next_change(Duration::from_secs(5)).unwrap();
    let mut logger = ConfigReloadLogger::new(root.path(), None).unwrap();
    let paths = significant_changed_paths(
        &change.changed_paths,
        &engine.engine.get_baseline_snapshot(),
        &mut contents,
        root.path(),
        root.path(),
        &mut logger,
    );
    let groups = group_changed_paths(&paths, &targets, &[]);
    assert!(validate_builtin_paths(&groups["builtin"], root.path(), root.path()).is_empty());
    let mut pending = PendingChanges::default();
    pending.add("builtin", &groups["builtin"]);
    assert_eq!(pending.snapshot()[0].paths, [path]);
    assert_eq!(
        reload_admission(pending.is_empty(), false, true, false, false, true),
        ReloadAdmission::ProbeVeto
    );
    engine.close().unwrap();
}

/// A watched `.omo` and the config file inside it can arrive in separate batches: the directory's
/// event alone is a bare directory change, and the file may be written after the directory was
/// scanned but before its own watch exists, so no event ever names it. The engine must still report
/// that file. The fake watcher writes the file at the moment the directory's watch is created, the
/// latest point the race allows, and never raises an event for it.
#[tokio::test]
async fn file_written_before_a_new_directory_watch_is_still_reported() {
    use maho_ext_config_reload::watch_event_source::{FsWatchEventSource, NativeEventCallback};
    use std::{collections::BTreeMap, path::PathBuf, sync::Mutex};
    let root = tempfile::tempdir().unwrap();
    let omo = root.path().join(".omo");
    let config = omo.join("omo.jsonc");
    let callbacks: Arc<Mutex<BTreeMap<PathBuf, NativeEventCallback>>> = Arc::default();
    let registered = Arc::clone(&callbacks);
    let late_config = config.clone();
    let source = FsWatchEventSource::with_factory(Arc::new(move |path, _, listener| {
        if path.file_name().is_some_and(|name| name == ".omo") {
            std::fs::write(&late_config, "{}")?;
        }
        registered
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), listener);
        Ok(Box::new(()))
    }));
    let target = WatchTarget {
        id: "fixture".into(),
        kind: WatchKind::DirRecursive,
        path: root.path().into(),
        allow_list: Some(vec![".omo".into()]),
        filter: None,
        directory_filter: None,
    };
    let mut engine = NativeWatchEngine::with_source(
        vec![target],
        Arc::new(|error| panic!("{error}")),
        Duration::ZERO,
        source,
    )
    .unwrap();
    std::fs::create_dir(&omo).unwrap();
    {
        let mut callbacks = callbacks.lock().unwrap();
        let listener = callbacks
            .get_mut(root.path())
            .expect("root watch registered");
        listener(Ok(notify::Event::new(notify::EventKind::Create(
            notify::event::CreateKind::Folder,
        ))
        .add_path(omo.clone())));
    }
    let directory = tokio::time::timeout(Duration::from_secs(5), engine.next_change_async())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(directory.changed_paths, std::slice::from_ref(&omo));
    assert_eq!(directory.directories, std::slice::from_ref(&omo));
    let file = tokio::time::timeout(Duration::from_secs(5), engine.next_change_async())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(file.created, [config]);
    assert!(file.directories.is_empty());
    engine.close_async().await.unwrap();
}
/// senpi#9524: on macOS a target that names its entries is stat-polled on those entries; the
/// directory above the project is never handed to FSEvents.
#[tokio::test]
async fn darwin_engine_polls_named_entries_instead_of_watching_the_directory() {
    use maho_ext_config_reload::watch_event_source::FsWatchEventSource;
    let root = tempfile::tempdir().unwrap();
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&calls);
    let source = FsWatchEventSource::with_platform_factory(
        "darwin",
        Arc::new(move |path, _, _| {
            recorded.lock().unwrap().push(path.to_path_buf());
            Ok(Box::new(()))
        }),
    );
    let target = WatchTarget {
        id: "presence".into(),
        kind: WatchKind::Dir,
        path: root.path().into(),
        allow_list: Some(vec![".omo".into()]),
        filter: None,
        directory_filter: None,
    };
    let mut engine = NativeWatchEngine::with_source(
        vec![target],
        Arc::new(|error| panic!("{error}")),
        Duration::ZERO,
        source,
    )
    .unwrap();
    assert!(calls.lock().unwrap().is_empty());
    std::fs::create_dir(root.path().join(".omo")).unwrap();
    let change = tokio::time::timeout(Duration::from_secs(5), engine.next_change_async())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(change.created, [root.path().join(".omo")]);
    assert!(calls.lock().unwrap().is_empty());
    engine.close_async().await.unwrap();
}
/// A recursive target naming `.omo` still watches only `.omo`'s own directory once it exists.
#[tokio::test]
async fn darwin_engine_watches_only_the_discovered_directory_below_a_named_entry() {
    use maho_ext_config_reload::watch_event_source::FsWatchEventSource;
    let root = tempfile::tempdir().unwrap();
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&calls);
    let source = FsWatchEventSource::with_platform_factory(
        "darwin",
        Arc::new(move |path, _, _| {
            recorded.lock().unwrap().push(path.to_path_buf());
            Ok(Box::new(()))
        }),
    );
    let target = WatchTarget {
        id: "presence".into(),
        kind: WatchKind::DirRecursive,
        path: root.path().into(),
        allow_list: Some(vec![".omo".into()]),
        filter: None,
        directory_filter: None,
    };
    let mut engine = NativeWatchEngine::with_source(
        vec![target],
        Arc::new(|error| panic!("{error}")),
        Duration::ZERO,
        source,
    )
    .unwrap();
    assert!(calls.lock().unwrap().is_empty());
    std::fs::create_dir(root.path().join(".omo")).unwrap();
    let change = tokio::time::timeout(Duration::from_secs(5), engine.next_change_async())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(change.created, [root.path().join(".omo")]);
    assert_eq!(*calls.lock().unwrap(), [root.path().join(".omo")]);
    engine.close_async().await.unwrap();
}
/// One directory is shared by a target that names an entry in it and by one that needs all of it.
#[tokio::test]
async fn darwin_engine_watches_a_whole_directory_any_of_its_targets_needs() {
    use maho_ext_config_reload::watch_event_source::FsWatchEventSource;
    let target = |kind, path: std::path::PathBuf, allow_list: Option<&str>| WatchTarget {
        id: "fixture".into(),
        kind,
        path,
        allow_list: allow_list.map(|entry| vec![entry.into()]),
        filter: None,
        directory_filter: None,
    };
    for created_later in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join(".omo");
        if !created_later {
            std::fs::create_dir(&nested).unwrap();
        }
        let (watched, mut watches) = tokio::sync::mpsc::unbounded_channel();
        let source = FsWatchEventSource::with_platform_factory(
            "darwin",
            Arc::new(move |path, _, _| {
                watched.send(path.to_path_buf()).unwrap();
                Ok(Box::new(()))
            }),
        );
        let mut engine = NativeWatchEngine::with_source(
            vec![
                target(WatchKind::DirRecursive, root.path().into(), Some(".omo")),
                target(WatchKind::Dir, nested.clone(), Some("settings.json")),
            ],
            Arc::new(|error| panic!("{error}")),
            Duration::ZERO,
            source,
        )
        .unwrap();
        if created_later {
            assert!(watches.try_recv().is_err(), "only names are polled yet");
            std::fs::create_dir(&nested).unwrap();
            tokio::time::timeout(Duration::from_secs(5), engine.next_change_async())
                .await
                .unwrap()
                .unwrap();
        }
        assert_eq!(watches.try_recv().unwrap(), nested);
        assert!(watches.try_recv().is_err());
        engine.close_async().await.unwrap();
    }
    let root = tempfile::tempdir().unwrap();
    let (watched, mut watches) = tokio::sync::mpsc::unbounded_channel();
    let source = FsWatchEventSource::with_platform_factory(
        "darwin",
        Arc::new(move |path, _, _| {
            watched.send(path.to_path_buf()).unwrap();
            Ok(Box::new(()))
        }),
    );
    let mut engine = NativeWatchEngine::with_source(
        vec![
            target(WatchKind::Dir, root.path().into(), Some(".omo")),
            target(WatchKind::Dir, root.path().into(), None),
        ],
        Arc::new(|error| panic!("{error}")),
        Duration::ZERO,
        source,
    )
    .unwrap();
    assert_eq!(watches.try_recv().unwrap(), root.path());
    engine.close_async().await.unwrap();
}
/// A target below a directory whose other target names its entries is noticed through that
/// directory, so its own first component is polled there as well.
#[tokio::test]
async fn darwin_engine_polls_the_names_leading_to_targets_below_a_named_directory() {
    use maho_ext_config_reload::watch_event_source::FsWatchEventSource;
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join(".claude");
    let file = root.path().join("AGENTS.md");
    let target = |path: std::path::PathBuf, allow_list| WatchTarget {
        id: "fixture".into(),
        kind: WatchKind::Dir,
        path,
        allow_list,
        filter: None,
        directory_filter: None,
    };
    let (watched, mut watches) = tokio::sync::mpsc::unbounded_channel();
    let source = FsWatchEventSource::with_platform_factory(
        "darwin",
        Arc::new(move |path, _, _| {
            watched.send(path.to_path_buf()).unwrap();
            Ok(Box::new(()))
        }),
    );
    let mut engine = NativeWatchEngine::with_source(
        vec![
            target(root.path().into(), Some(vec![".omo".into()])),
            target(directory.clone(), None),
            target(file.clone(), None),
        ],
        Arc::new(|error| panic!("{error}")),
        Duration::ZERO,
        source,
    )
    .unwrap();
    assert_eq!(watches.try_recv().unwrap(), directory);
    assert_eq!(watches.try_recv().unwrap(), file);
    assert!(watches.try_recv().is_err(), "the parent is only polled");
    // Both arrive by rename, so no poll can see them half written.
    let staged = tempfile::tempdir().unwrap();
    let staged_directory = staged.path().join(".claude");
    std::fs::create_dir(&staged_directory).unwrap();
    std::fs::write(staged_directory.join("settings.json"), "{}").unwrap();
    std::fs::rename(&staged_directory, &directory).unwrap();
    let change = tokio::time::timeout(Duration::from_secs(5), engine.next_change_async())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(change.created, [directory.join("settings.json")]);
    let staged_file = staged.path().join("AGENTS.md");
    std::fs::write(&staged_file, "rules").unwrap();
    std::fs::rename(&staged_file, &file).unwrap();
    let change = tokio::time::timeout(Duration::from_secs(5), engine.next_change_async())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(change.created, [file]);
    engine.close_async().await.unwrap();
}

#[test]
fn closed_filters_still_report_a_tracked_directorys_deleted_source() {
    use maho_ext_config_reload::watch_event_source::{FsWatchEventSource, NativeEventCallback};
    use std::{
        collections::BTreeMap,
        fs,
        path::{Path, PathBuf},
        sync::{
            Mutex,
            atomic::{AtomicBool, Ordering},
        },
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let demo = root.join("demo");
    let source = demo.join("SKILL.md");
    fs::create_dir_all(demo.join("logs")).unwrap();
    fs::write(&source, "skill").unwrap();
    fs::write(demo.join("logs/run.log"), "ignored").unwrap();
    let callbacks: Arc<Mutex<BTreeMap<PathBuf, NativeEventCallback>>> = Arc::default();
    let registered = Arc::clone(&callbacks);
    let events = FsWatchEventSource::with_factory(Arc::new(move |path, _, listener| {
        registered
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), listener);
        Ok(Box::new(()))
    }));
    let open = Arc::new(AtomicBool::new(true));
    let files = Arc::clone(&open);
    let dirs = Arc::clone(&open);
    let target = WatchTarget {
        id: "fixture".into(),
        kind: WatchKind::DirRecursive,
        path: root.into(),
        allow_list: None,
        filter: Some(Arc::new(move |path| {
            files.load(Ordering::Relaxed) && path.ends_with("SKILL.md")
        })),
        directory_filter: Some(Arc::new(move |path| {
            dirs.load(Ordering::Relaxed) && path == Path::new("demo")
        })),
    };
    let mut engine = NativeWatchEngine::with_source(
        vec![target],
        Arc::new(|error| panic!("{error}")),
        Duration::ZERO,
        events,
    )
    .unwrap();
    assert_eq!(
        engine
            .engine
            .get_baseline_snapshot()
            .into_keys()
            .collect::<Vec<_>>(),
        std::slice::from_ref(&source)
    );
    assert_eq!(
        engine.engine.watched_directories(),
        [root.to_owned(), demo.clone()].into()
    );
    open.store(false, Ordering::Relaxed);
    fs::remove_dir_all(&demo).unwrap();
    {
        let mut callbacks = callbacks.lock().expect("registered callbacks");
        let callback = callbacks.get_mut(root).expect("root subscription");
        callback(Ok(notify::Event::new(notify::EventKind::Any).add_path(demo)));
    }
    let change = engine.next_change(Duration::from_secs(5)).unwrap();
    assert_eq!(change.deleted, [source]);
    assert_eq!(
        engine.engine.watched_directories(),
        [root.to_owned()].into()
    );
}

async fn wait_for(engine: &mut NativeWatchEngine, path: &std::path::Path) -> RealChange {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let change = tokio::time::timeout(remaining, engine.next_change_async())
            .await
            .expect("a change was reported before the deadline")
            .expect("the engine reports the next change");
        if change.changed_paths.iter().any(|changed| changed == path) {
            return change;
        }
    }
}

/// senpi 66c616d7c3: the target itself may be a link, such as an agent directory kept in a
/// dotfiles repository.
#[cfg(unix)]
#[test]
fn reads_a_target_that_is_a_link_and_reports_nothing_when_it_looks_again() {
    let root = tempfile::tempdir().unwrap();
    let real = root.path().join("real");
    fs::create_dir(&real).unwrap();
    fs::write(real.join("settings.json"), "one").unwrap();
    let agent = root.path().join("agent");
    std::os::unix::fs::symlink(&real, &agent).unwrap();
    let target = WatchTarget {
        id: "settings".into(),
        kind: WatchKind::Dir,
        path: agent.clone(),
        allow_list: Some(vec!["settings.json".into()]),
        filter: None,
        directory_filter: None,
    };
    let mut engine = ConfigReloadWatchEngine::new(vec![target]).unwrap();
    assert_eq!(
        engine
            .get_baseline_snapshot()
            .into_keys()
            .collect::<Vec<_>>(),
        [agent.join("settings.json")]
    );
    assert!(engine.evaluate().unwrap().changed_paths.is_empty());
}

/// senpi 08cd813590, 66c616d7c3: a folder replaced at the same path is watched again.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn replaced_child_folder_is_watched_again() {
    let root = tempfile::tempdir().unwrap();
    let target_path = root.path().join("skills");
    let skill = target_path.join("one");
    fs::create_dir_all(&skill).unwrap();
    fs::write(skill.join("SKILL.md"), "first").unwrap();
    let target = WatchTarget {
        id: "skills".into(),
        kind: WatchKind::DirRecursive,
        path: target_path,
        allow_list: None,
        filter: None,
        directory_filter: None,
    };
    let mut engine = NativeWatchEngine::with_debounce(
        vec![target],
        Arc::new(|error| panic!("{error}")),
        Duration::ZERO,
    )
    .unwrap();
    let staged = root.path().join("next");
    fs::create_dir(&staged).unwrap();
    fs::write(staged.join("SKILL.md"), "second").unwrap();
    fs::rename(&skill, root.path().join("previous")).unwrap();
    fs::rename(&staged, &skill).unwrap();
    fs::remove_dir_all(root.path().join("previous")).unwrap();
    wait_for(&mut engine, &skill.join("SKILL.md")).await;
    fs::write(skill.join("SKILL.md"), "third").unwrap();
    wait_for(&mut engine, &skill.join("SKILL.md")).await;
    engine.close_async().await.unwrap();
}

/// senpi 08cd813590: a target swapped as a whole is watched again.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn swapped_target_folder_is_watched_again() {
    let root = tempfile::tempdir().unwrap();
    let target_path = root.path().join("skills");
    fs::create_dir_all(&target_path).unwrap();
    fs::write(target_path.join("a.md"), "first").unwrap();
    let target = WatchTarget {
        id: "skills".into(),
        kind: WatchKind::DirRecursive,
        path: target_path.clone(),
        allow_list: None,
        filter: None,
        directory_filter: None,
    };
    let mut engine = NativeWatchEngine::with_debounce(
        vec![target],
        Arc::new(|error| panic!("{error}")),
        Duration::ZERO,
    )
    .unwrap();
    let staged = root.path().join("next");
    fs::create_dir(&staged).unwrap();
    fs::write(staged.join("a.md"), "second").unwrap();
    fs::rename(&target_path, root.path().join("previous")).unwrap();
    fs::rename(&staged, &target_path).unwrap();
    fs::remove_dir_all(root.path().join("previous")).unwrap();
    wait_for(&mut engine, &target_path.join("a.md")).await;
    fs::write(target_path.join("a.md"), "third").unwrap();
    wait_for(&mut engine, &target_path.join("a.md")).await;
    engine.close_async().await.unwrap();
}

/// senpi 66c616d7c3: a target missing when the engine starts is waited for.
#[tokio::test]
async fn missing_target_at_start_is_waited_for_and_watched_when_it_appears() {
    let root = tempfile::tempdir().unwrap();
    let target_path = root.path().join("skills");
    let file = target_path.join("one").join("SKILL.md");
    let target = WatchTarget {
        id: "skills".into(),
        kind: WatchKind::DirRecursive,
        path: target_path.clone(),
        allow_list: None,
        filter: None,
        directory_filter: None,
    };
    let mut engine =
        NativeWatchEngine::with_debounce(vec![target], Arc::new(|_| {}), Duration::ZERO).unwrap();
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, "first").unwrap();
    wait_for(&mut engine, &file).await;
    fs::write(&file, "second").unwrap();
    wait_for(&mut engine, &file).await;
    engine.close_async().await.unwrap();
}

/// senpi 01eec8c064: a folder behind a linked config file inside the target is watched and
/// watched again after it is swapped.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn linked_folder_inside_the_target_is_watched_and_swapped() {
    let root = tempfile::tempdir().unwrap();
    let profiles = root.path().join("skills").join("profiles");
    fs::create_dir_all(&profiles).unwrap();
    fs::write(profiles.join("settings.json"), "first").unwrap();
    let link = root.path().join("settings.json");
    std::os::unix::fs::symlink(profiles.join("settings.json"), &link).unwrap();
    let target = WatchTarget {
        id: "json".into(),
        kind: WatchKind::Dir,
        path: root.path().into(),
        allow_list: Some(vec!["settings.json".into()]),
        filter: None,
        directory_filter: None,
    };
    let mut engine = NativeWatchEngine::with_debounce(
        vec![target],
        Arc::new(|error| panic!("{error}")),
        Duration::ZERO,
    )
    .unwrap();
    let staged = root.path().join("next-profiles");
    fs::create_dir(&staged).unwrap();
    fs::write(staged.join("settings.json"), "second").unwrap();
    fs::rename(&profiles, root.path().join("previous-profiles")).unwrap();
    fs::rename(&staged, &profiles).unwrap();
    fs::remove_dir_all(root.path().join("previous-profiles")).unwrap();
    wait_for(&mut engine, &link).await;
    fs::write(profiles.join("settings.json"), "third").unwrap();
    wait_for(&mut engine, &link).await;
    engine.close_async().await.unwrap();
}

/// senpi 08cd813590, 66c616d7c3: an edit made between the scan of a replaced directory and its
/// new watch is reported once.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn edit_between_the_scan_and_the_new_watch_is_reported_once() {
    use maho_ext_config_reload::watch_event_source::{FsWatchEventSource, NativeEventCallback};
    use std::{
        collections::BTreeMap,
        path::PathBuf,
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };
    let root = tempfile::tempdir().unwrap();
    let skill = root.path().join("skill");
    fs::create_dir(&skill).unwrap();
    let source_file = skill.join("SKILL.md");
    fs::write(&source_file, "first").unwrap();
    let callbacks: Arc<Mutex<BTreeMap<PathBuf, NativeEventCallback>>> = Arc::default();
    let registered = Arc::clone(&callbacks);
    let watched_skill = skill.clone();
    let watches = Arc::new(AtomicUsize::new(0));
    let watch_count = Arc::clone(&watches);
    let source = FsWatchEventSource::with_factory(Arc::new(move |path, _, listener| {
        if path == watched_skill.as_path() && watch_count.fetch_add(1, Ordering::SeqCst) == 1 {
            fs::write(watched_skill.join("SKILL.md"), "third")?;
        }
        registered
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), listener);
        Ok(Box::new(()))
    }));
    let target = WatchTarget {
        id: "skills".into(),
        kind: WatchKind::DirRecursive,
        path: root.path().into(),
        allow_list: None,
        filter: None,
        directory_filter: None,
    };
    let mut engine = NativeWatchEngine::with_source(
        vec![target],
        Arc::new(|error| panic!("{error}")),
        Duration::ZERO,
        source,
    )
    .unwrap();
    fs::rename(&skill, root.path().join("previous")).unwrap();
    fs::create_dir(&skill).unwrap();
    fs::write(&source_file, "second").unwrap();
    fs::remove_dir_all(root.path().join("previous")).unwrap();
    {
        let mut callbacks = callbacks.lock().unwrap();
        let listener = callbacks
            .get_mut(root.path())
            .expect("root watch registered");
        listener(Ok(notify::Event::new(notify::EventKind::Modify(
            notify::event::ModifyKind::Name(notify::event::RenameMode::Any),
        ))
        .add_path(skill.clone())));
    }
    wait_for(&mut engine, &source_file).await;
    wait_for(&mut engine, &source_file).await;
    assert!(engine.engine.evaluate().unwrap().changed_paths.is_empty());
    engine.close_async().await.unwrap();
}

/// senpi 08cd813590, 01eec8c064: with no file watch left, the engine compares by stat.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn stat_fallback_reports_changes_when_no_watch_is_left() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("settings.json");
    fs::write(&file, "one").unwrap();
    let errors = Arc::new(std::sync::Mutex::new(Vec::new()));
    let collected = Arc::clone(&errors);
    let source =
        maho_ext_config_reload::watch_event_source::FsWatchEventSource::with_platform_factory(
            "linux",
            Arc::new(|_, _, _| Err(notify::Error::new(notify::ErrorKind::MaxFilesWatch))),
        );
    let target = WatchTarget {
        id: "json".into(),
        kind: WatchKind::Dir,
        path: root.path().into(),
        allow_list: Some(vec!["settings.json".into()]),
        filter: None,
        directory_filter: None,
    };
    let mut engine = NativeWatchEngine::with_source(
        vec![target],
        Arc::new(move |error| collected.lock().unwrap().push(error)),
        Duration::ZERO,
        source,
    )
    .unwrap();
    // The fallback's own catch-up rescan sees nothing yet; the edit that follows is found by stat.
    assert!(
        engine
            .next_change(Duration::from_secs(5))
            .unwrap()
            .changed_paths
            .is_empty()
    );
    fs::write(&file, "two").unwrap();
    let change = tokio::time::timeout(Duration::from_secs(10), engine.next_change_async())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(change.changed_paths, [file]);
    assert!(
        errors
            .lock()
            .unwrap()
            .iter()
            .any(|error| error.is_watch_limit())
    );
    engine.close_async().await.unwrap();
}

/// senpi 01eec8c064: with no watch left, a named link beside its target still reports the
/// target's edit.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn stat_fallback_reports_an_edit_behind_a_linked_config_file() {
    let root = tempfile::tempdir().unwrap();
    let real = root.path().join("models.real.json");
    fs::write(&real, "first").unwrap();
    let link = root.path().join("models.json");
    std::os::unix::fs::symlink("models.real.json", &link).unwrap();
    let source =
        maho_ext_config_reload::watch_event_source::FsWatchEventSource::with_platform_factory(
            "linux",
            Arc::new(|_, _, _| Err(notify::Error::new(notify::ErrorKind::MaxFilesWatch))),
        );
    let target = WatchTarget {
        id: "json".into(),
        kind: WatchKind::Dir,
        path: root.path().into(),
        allow_list: Some(vec!["models.json".into()]),
        filter: None,
        directory_filter: None,
    };
    let mut engine =
        NativeWatchEngine::with_source(vec![target], Arc::new(|_| {}), Duration::ZERO, source)
            .unwrap();
    assert!(
        engine
            .next_change(Duration::from_secs(5))
            .unwrap()
            .changed_paths
            .is_empty()
    );
    fs::write(&real, "second").unwrap();
    let change = tokio::time::timeout(Duration::from_secs(10), engine.next_change_async())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(change.changed_paths, [link]);
    engine.close_async().await.unwrap();
}

/// senpi 01eec8c064: a link whose target disappears keeps its target folder watched, so the
/// target coming back is reported.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn linked_config_file_target_folder_survives_deletion_and_recreation() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let real = outside.path().join("settings.json");
    fs::write(&real, "one").unwrap();
    let link = root.path().join("settings.json");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let target = WatchTarget {
        id: "json".into(),
        kind: WatchKind::Dir,
        path: root.path().into(),
        allow_list: Some(vec!["settings.json".into()]),
        filter: None,
        directory_filter: None,
    };
    let mut engine = NativeWatchEngine::with_debounce(
        vec![target],
        Arc::new(|error| panic!("{error}")),
        Duration::ZERO,
    )
    .unwrap();
    fs::remove_file(&real).unwrap();
    wait_for(&mut engine, &link).await;
    fs::write(&real, "two").unwrap();
    wait_for(&mut engine, &link).await;
    engine.close_async().await.unwrap();
}

/// senpi 01eec8c064: a link chain keeps the final target folder watched when the target is deleted.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn linked_config_file_chain_survives_target_deletion_and_recreation() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let real = outside.path().join("real.json");
    fs::write(&real, "one").unwrap();
    let middle = outside.path().join("middle.json");
    std::os::unix::fs::symlink("real.json", &middle).unwrap();
    let link = root.path().join("settings.json");
    std::os::unix::fs::symlink(&middle, &link).unwrap();
    let target = WatchTarget {
        id: "json".into(),
        kind: WatchKind::Dir,
        path: root.path().into(),
        allow_list: Some(vec!["settings.json".into()]),
        filter: None,
        directory_filter: None,
    };
    let mut engine = NativeWatchEngine::with_debounce(
        vec![target],
        Arc::new(|error| panic!("{error}")),
        Duration::ZERO,
    )
    .unwrap();
    fs::remove_file(&real).unwrap();
    wait_for(&mut engine, &link).await;
    fs::write(&real, "two").unwrap();
    wait_for(&mut engine, &link).await;
    let real_second = outside.path().join("real2.json");
    fs::write(&real_second, "three").unwrap();
    fs::remove_file(&middle).unwrap();
    std::os::unix::fs::symlink("real2.json", &middle).unwrap();
    wait_for(&mut engine, &link).await;
    fs::write(&real_second, "four").unwrap();
    wait_for(&mut engine, &link).await;
    engine.close_async().await.unwrap();
}

/// senpi 01eec8c064: a root file link whose target is deleted keeps its target folder watched, so
/// the target being recreated is reported again.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn root_file_link_survives_target_deletion_and_recreation() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let real = outside.path().join("settings.json");
    fs::write(&real, "one").unwrap();
    let link = root.path().join("settings.json");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let target = WatchTarget {
        id: "json".into(),
        kind: WatchKind::Dir,
        path: link.clone(),
        allow_list: None,
        filter: None,
        directory_filter: None,
    };
    let mut engine = NativeWatchEngine::with_debounce(
        vec![target],
        Arc::new(|error| panic!("{error}")),
        Duration::ZERO,
    )
    .unwrap();
    fs::remove_file(&real).unwrap();
    wait_for(&mut engine, &link).await;
    fs::write(&real, "two").unwrap();
    wait_for(&mut engine, &link).await;
    engine.close_async().await.unwrap();
}

/// senpi 01eec8c064: a root that is itself a file link is followed and watched.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn root_file_link_is_followed_and_watched() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let real = outside.path().join("settings.json");
    fs::write(&real, "one").unwrap();
    let link = root.path().join("settings.json");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let target = WatchTarget {
        id: "json".into(),
        kind: WatchKind::Dir,
        path: link.clone(),
        allow_list: None,
        filter: None,
        directory_filter: None,
    };
    let mut engine = NativeWatchEngine::with_debounce(
        vec![target],
        Arc::new(|error| panic!("{error}")),
        Duration::ZERO,
    )
    .unwrap();
    fs::write(&real, "two").unwrap();
    wait_for(&mut engine, &link).await;
    engine.close_async().await.unwrap();
}

/// On macOS and Windows a target missing at start is waited for by the stat poller; once the
/// directory appears, the subscription must move to a native OS watch instead of polling forever.
#[test]
fn missing_target_created_later_is_promoted_to_a_native_watch_on_macos_and_windows() {
    use maho_ext_config_reload::watch_event_source::FsWatchEventSource;
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    for platform in ["darwin", "win32"] {
        let root = tempfile::tempdir().unwrap();
        let target_path = root.path().join("skills");
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let errors = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&errors);
        let source = FsWatchEventSource::with_platform_factory(
            platform,
            Arc::new(move |path, _, _| {
                counted.fetch_add(1, Ordering::SeqCst);
                if !path.exists() {
                    return Err(notify::Error::new(notify::ErrorKind::PathNotFound));
                }
                Ok(Box::new(()))
            }),
        );
        let target = WatchTarget {
            id: "skills".into(),
            kind: WatchKind::DirRecursive,
            path: target_path.clone(),
            allow_list: None,
            filter: None,
            directory_filter: None,
        };
        let mut engine = NativeWatchEngine::with_source(
            vec![target],
            Arc::new(move |error| {
                recorded.lock().expect("errors").push(error);
            }),
            Duration::ZERO,
            source,
        )
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1, "{platform}");
        let staging = root.path().join("skills-staging");
        fs::create_dir_all(&staging).unwrap();
        let file = target_path.join("one.md");
        fs::write(staging.join("one.md"), "first").unwrap();
        fs::rename(&staging, &target_path).unwrap();
        let change = engine.next_change(Duration::from_secs(15)).unwrap();
        assert_eq!(change.created, [file], "{platform}");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "{platform}: a directory created after start must move to a native watch"
        );
        assert!(
            errors
                .lock()
                .expect("errors")
                .iter()
                .all(|error| error.code.as_deref() == Some("ENOENT")),
            "{platform}: only the initial missing path may be reported"
        );
        engine.close().unwrap();
    }
}

/// senpi 01eec8c064: a subscriber that did not ask for the stat check does not get it.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn stat_fallback_is_only_used_when_requested() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("settings.json");
    fs::write(&file, "one").unwrap();
    let (errors_tx, mut errors_rx) = tokio::sync::mpsc::unbounded_channel();
    let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
    let source =
        maho_ext_config_reload::watch_event_source::FsWatchEventSource::with_platform_factory(
            "linux",
            Arc::new(|_, _, _| Err(notify::Error::new(notify::ErrorKind::MaxFilesWatch))),
        );
    let mut subscription = source
        .subscribe(
            root.path().into(),
            false,
            Arc::new(move |event, path| {
                let _ = events_tx.send((event.to_owned(), path));
            }),
            Arc::new(move |error| {
                let _ = errors_tx.send(error);
            }),
        )
        .unwrap();
    subscription.ready().unwrap();
    let error = tokio::time::timeout(Duration::from_secs(5), errors_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(error.code.as_deref(), Some("ENOSPC"));
    fs::write(&file, "two").unwrap();
    // No poller or listener was kept for a subscriber that did not ask for the check, so its
    // event channel has no sender left rather than only reporting nothing for a while.
    assert!(matches!(
        events_rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
    ));
    subscription.close().unwrap();
}
