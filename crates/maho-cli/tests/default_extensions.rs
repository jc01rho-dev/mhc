use maho_ext_api::Extension;
use std::path::Path;

#[cfg(windows)]
#[tokio::test]
async fn memory_report_command_loads_from_default_factories_without_model_tools() {
    let root = tempfile::tempdir().expect("isolated factory directory");
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut factories = maho_cli::cli::default_extensions::factories(
        sender,
        std::sync::Arc::new(std::sync::OnceLock::new()),
    );
    maho_cli::cli::default_extensions::retain_no_extensions_factories(&mut factories);
    factories.retain(|factory| factory.path == "<builtin:memory-report>");

    let loaded =
        maho_ext_host::loader::load_extensions_async(factories, root.path(), Default::default())
            .await;

    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
    assert_eq!(loaded.extensions.len(), 1);
    let extension = &loaded.extensions[0];
    assert_eq!(extension.commands.len(), 1);
    assert_eq!(extension.commands[0].name, "memory-report");
    assert!(extension.tools.is_empty());
}

#[tokio::test]
async fn concrete_default_factories_register_tools_and_commands() {
    let root = tempfile::tempdir().expect("isolated factory directory");
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    let factories = maho_cli::cli::default_extensions::factories(
        sender,
        std::sync::Arc::new(std::sync::OnceLock::new()),
    );
    let search = factories
        .iter()
        .find(|factory| factory.path == "<builtin:tool-search>")
        .expect("native search factory");
    assert_eq!(search.source_info.source, "builtin");
    assert_eq!(search.source_info.path, search.path);
    let loaded =
        maho_ext_host::loader::load_extensions_async(factories, root.path(), Default::default())
            .await;
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
    let commands = loaded
        .extensions
        .iter()
        .flat_map(|extension| &extension.commands)
        .map(|command| command.name.as_str())
        .collect::<Vec<_>>();
    for command in [
        "account",
        "answer",
        "fallback",
        "goal",
        "rules",
        "reload-rules",
        "help",
        "history",
        "mcp",
        "todo",
    ] {
        assert!(
            commands.contains(&command),
            "Missing command {command}: {commands:?}"
        );
    }
    let names = loaded
        .extensions
        .iter()
        .map(|extension| extension.identity.path.as_str())
        .collect::<Vec<_>>();
    assert!(
        names.contains(&"<builtin:service-tier>"),
        "Missing builtin:service-tier: {names:?}"
    );
    for id in [
        "reasoning",
        "redraws",
        "import-repro",
        "gpt-account",
        "diff",
        "files",
        "prompt-url-widget",
        "tps",
    ] {
        assert_eq!(
            names
                .iter()
                .filter(|path| **path == format!("<builtin:{id}>"))
                .count(),
            1
        );
    }
    for path in [
        "<builtin:codemode>",
        "<builtin:compaction>",
        "<builtin:webfetch>",
        "<builtin:websearch>",
        "<builtin:rules>",
        "<builtin:goal>",
        "<builtin:look-at>",
    ] {
        assert!(names.contains(&path), "Missing factory {path}");
    }
    let tools = loaded
        .extensions
        .iter()
        .flat_map(|extension| &extension.tools)
        .map(|tool| tool.definition.name.as_str())
        .collect::<Vec<_>>();
    for name in [
        "eval",
        "look_at",
        "todo",
        "webfetch",
        "web_search",
        "create_goal",
        "update_goal",
        "get_goal",
    ] {
        assert!(tools.contains(&name), "Missing tool {name}: {tools:?}");
    }
}

#[tokio::test]
async fn assembled_factories_preserve_sdk_and_cli_extensions_once() {
    let root = tempfile::tempdir().expect("isolated factory directory");
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    let settings =
        maho_core::settings_manager::SettingsManager::in_memory(Default::default(), false);
    let factories = maho_cli::cli::default_extensions::assembled_factories(
        sender,
        std::sync::Arc::new(std::sync::OnceLock::new()),
        &settings,
        root.path(),
        &root.path().to_string_lossy(),
    );
    let paths = factories
        .iter()
        .map(|factory| factory.path.clone())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(paths.len(), factories.len());
    for path in [
        "<builtin:gpt-apply-patch>",
        "<builtin:todowrite>",
        "<builtin:omo>",
        "<builtin:codemode>",
        "<builtin:hooks>",
        "<builtin:terminal>",
        "<builtin:claude-sdk-oauth>",
        "<builtin:cursor-cli-oauth>",
    ] {
        assert!(paths.contains(path), "Missing factory {path}");
    }
    let registered = factories
        .iter()
        .filter_map(|factory| {
            factory
                .path
                .strip_prefix("<builtin:")
                .and_then(|path| path.strip_suffix('>'))
        })
        .filter(|id| maho_cli::cli::extension_registry::BUILTIN_EXTENSION_IDS.contains(id))
        .collect::<Vec<_>>();
    let expected = maho_cli::cli::extension_registry::BUILTIN_EXTENSION_IDS
        .iter()
        .copied()
        .filter(|id| registered.contains(id))
        .collect::<Vec<_>>();
    assert_eq!(registered, expected);
    // senpi resource-loader.ts:933-949: global defaults load through agent-dir shims after every
    // builtin, bundled and inline factory.
    let defaults = factories
        .iter()
        .rev()
        .take(4)
        .rev()
        .map(|factory| factory.path.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        defaults,
        [
            "<builtin:diff>",
            "<builtin:files>",
            "<builtin:prompt-url-widget>",
            "<builtin:tps>"
        ]
    );
    let position = |path: &str| {
        factories
            .iter()
            .position(|factory| factory.path == path)
            .expect(path)
    };
    assert!(position("<builtin:mcp>") < position("<builtin:diff>"));
    assert!(position("<builtin:omo>") < position("<builtin:diff>"));
    let loaded =
        maho_ext_host::loader::load_extensions_async(factories, root.path(), Default::default())
            .await;
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
    assert_eq!(loaded.extensions.len(), paths.len());
}

#[tokio::test]
async fn oauth_lanes_sit_before_config_reload_and_mcp_stays_last_builtin() {
    let root = tempfile::tempdir().expect("isolated factory directory");
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    let settings =
        maho_core::settings_manager::SettingsManager::in_memory(Default::default(), false);
    let factories = maho_cli::cli::default_extensions::assembled_factories(
        sender,
        std::sync::Arc::new(std::sync::OnceLock::new()),
        &settings,
        root.path(),
        &root.path().to_string_lossy(),
    );
    let position = |path: &str| {
        factories
            .iter()
            .position(|factory| factory.path == path)
            .expect(path)
    };
    assert!(position("<builtin:gpt-account>") < position("<builtin:claude-sdk-oauth>"));
    assert!(position("<builtin:claude-sdk-oauth>") < position("<builtin:cursor-cli-oauth>"));
    assert!(position("<builtin:cursor-cli-oauth>") < position("<builtin:config-reload>"));
    let builtins = factories
        .iter()
        .filter(|factory| {
            factory
                .path
                .strip_prefix("<builtin:")
                .and_then(|id| id.strip_suffix('>'))
                .is_some_and(|id| {
                    maho_cli::cli::extension_registry::BUILTIN_EXTENSION_IDS.contains(&id)
                })
        })
        .collect::<Vec<_>>();
    assert_eq!(
        builtins.last().map(|factory| factory.path.as_str()),
        Some("<builtin:mcp>")
    );
}

#[tokio::test]
async fn no_extensions_drops_global_defaults_and_keeps_builtins() {
    let root = tempfile::tempdir().expect("isolated factory directory");
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    let settings =
        maho_core::settings_manager::SettingsManager::in_memory(Default::default(), false);
    let mut factories = maho_cli::cli::default_extensions::assembled_factories(
        sender,
        std::sync::Arc::new(std::sync::OnceLock::new()),
        &settings,
        root.path(),
        &root.path().to_string_lossy(),
    );
    maho_cli::cli::default_extensions::retain_no_extensions_factories(&mut factories);
    let paths = factories
        .iter()
        .map(|factory| factory.path.as_str())
        .collect::<Vec<_>>();
    for id in maho_cli::cli::extension_registry::GLOBAL_DEFAULT_EXTENSION_IDS {
        assert!(
            !paths.contains(&format!("<builtin:{id}>").as_str()),
            "{paths:?}"
        );
    }
    assert!(
        factories
            .iter()
            .all(|factory| factory.source_info.source != "user"),
        "{paths:?}"
    );
    assert!(
        paths.contains(&"<builtin:mcp>")
            && paths.contains(&"<builtin:codemode>")
            && paths.contains(&"<builtin:omo>"),
        "{paths:?}"
    );
}

#[tokio::test]
async fn settings_allowlist_and_denylist_filter_builtin_ids_only() {
    let root = tempfile::tempdir().expect("isolated factory directory");
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    // senpi resource-loader.ts:1211 filters only `builtinExtensions`/bundled ids; global defaults
    // (`tps`, builtin/index.ts:55) load through agent-dir shims and ignore the denylist.
    let global =
        serde_json::json!({"disabledBuiltinExtensions":["redraws","cursor-cli-oauth","tps"]});
    let settings = maho_core::settings_manager::SettingsManager::in_memory(
        global.as_object().expect("object").clone(),
        false,
    );
    let factories = maho_cli::cli::default_extensions::assembled_factories(
        sender,
        std::sync::Arc::new(std::sync::OnceLock::new()),
        &settings,
        root.path(),
        &root.path().to_string_lossy(),
    );
    let paths = factories
        .iter()
        .map(|factory| factory.path.as_str())
        .collect::<Vec<_>>();
    assert!(
        !paths.contains(&"<builtin:redraws>") && !paths.contains(&"<builtin:cursor-cli-oauth>"),
        "{paths:?}"
    );
    assert!(paths.contains(&"<builtin:tps>"), "{paths:?}");
    assert!(
        paths.contains(&"<builtin:claude-sdk-oauth>")
            && paths.contains(&"<builtin:omo>")
            && !paths.contains(&"<inline:llama.cpp>"),
        "{paths:?}"
    );
    let allow = maho_cli::cli::default_extensions::BuiltinExtensionSelection {
        enabled: Some(vec!["mcp".into()]),
        disabled: Vec::new(),
    };
    assert!(
        allow.is_active("mcp")
            && !allow.is_active("help")
            && !allow.is_active("codemode")
            && allow.is_active("omo")
    );
}

#[tokio::test]
async fn task_component_registers_session_start_handler_for_non_member() {
    let parent: maho_cli::cli::default_extensions::TaskParent =
        std::sync::Arc::new(std::sync::OnceLock::new());
    let mut env = std::collections::BTreeMap::new();
    env.insert("HOME".to_string(), "/tmp".to_string());
    let component = maho_cli::cli::default_extensions::task_entry(parent, env);
    assert_eq!(component.name, "task");

    let mut api = maho_ext_api::ExtensionApi::new(
        maho_ext_api::LoadedExtension::new(
            "test",
            std::path::PathBuf::from("/tmp"),
            maho_ext_api::SourceInfo::default(),
        ),
        maho_ext_api::ExtensionSessionProfile::default(),
        maho_ext_api::EventBus::default(),
        maho_ext_api::ExtensionRuntime::default(),
    );
    let omo = maho_omo::OmoExtension::new(vec![component]);
    omo.register(&mut api);

    // The task entrypoint registers a SessionStart handler on the host api.
    // When SessionStart fires, it registers the inner TaskComponent and process sweep.
    assert!(
        api.registered
            .handlers
            .contains_key(&maho_ext_api::EventKind::SessionStart),
        "SessionStart handler must be registered on host api"
    );
    let host_start_handlers = &api.registered.handlers[&maho_ext_api::EventKind::SessionStart];
    assert!(!host_start_handlers.is_empty());
}

#[cfg(feature = "omo")]
#[tokio::test]
async fn ast_grep_provision_registers_a_session_start_handler() {
    let mut api = maho_ext_api::ExtensionApi::new(
        maho_ext_api::LoadedExtension::new(
            "test",
            std::path::PathBuf::from("/tmp"),
            maho_ext_api::SourceInfo::default(),
        ),
        maho_ext_api::ExtensionSessionProfile::default(),
        maho_ext_api::EventBus::default(),
        maho_ext_api::ExtensionRuntime::default(),
    );
    maho_cli::cli::ast_grep_provision::AstGrepProvisionExtension.register(&mut api);

    let handlers = api
        .registered
        .handlers
        .get(&maho_ext_api::EventKind::SessionStart)
        .expect("session-start handler");
    assert_eq!(handlers.len(), 1, "exactly one provisioning hook");
    assert!(
        !api.registered
            .handlers
            .contains_key(&maho_ext_api::EventKind::ToolResult),
        "provisioning must react to session start only"
    );
}

#[cfg(feature = "omo")]
#[tokio::test]
async fn ast_grep_provision_runtime_dir_matches_the_resolver_candidate() {
    let dir = maho_cli::cli::ast_grep_provision::runtime_dir_for_test();
    let slug = omo_utils::ast_grep::runtime_slug(
        omo_utils::runtime::node_platform(),
        omo_utils::runtime::node_arch(),
    );
    assert!(
        Path::new(&dir).ends_with(
            Path::new(".omo")
                .join("runtime")
                .join("ast-grep")
                .join(&slug)
        ),
        "provisioning target must be the resolver's OmoRuntime candidate, got {dir}"
    );
}

#[cfg(feature = "omo")]
#[test]
fn a_server_that_never_answers_ends_the_ast_grep_download_on_its_own() {
    use std::io::BufRead;
    let listener =
        std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind stalled download fixture");
    let address = listener.local_addr().expect("fixture address");
    let (release, released) = std::sync::mpsc::channel::<()>();
    let peer = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("stalled download request");
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .expect("bound request");
        let mut reader = std::io::BufReader::new(stream.try_clone().expect("clone stream"));
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).expect("read HTTP header") > 0);
            if line == "\r\n" {
                break;
            }
        }
        // Accept the request and answer nothing until the download has given up.
        released.recv().expect("stalled peer release");
        drop(stream);
    });
    let fetch = maho_cli::cli::ast_grep_provision::fetch_with(
        std::time::Duration::from_secs(2),
        std::time::Duration::from_millis(500),
    );
    let outcome = fetch(&format!("http://{address}/app.zip"));
    assert!(outcome.is_err(), "{outcome:?}");
    release.send(()).expect("release stalled peer");
    peer.join().expect("join stalled HTTP peer");
}

#[test]
fn the_resolved_isolation_block_reaches_the_task_tool_config() {
    use maho_cli::cli::default_extensions::task_omo_isolation_config;
    use senpi_task::{
        state::IsolationMergeMode, tools::task::execute_spec::TaskOmoIsolationConfig,
    };
    let resolved = serde_json::json!({"task": {"isolation": {
        "enabled": true, "backend": "reflink", "apply": false, "merge": "branch", "commits": "generic",
    }}});
    assert_eq!(
        task_omo_isolation_config(&resolved),
        Some(TaskOmoIsolationConfig {
            enabled: Some(true),
            backend: Some("reflink".to_owned()),
            merge: Some(IsolationMergeMode::Branch),
            apply: Some(false),
        })
    );
    let defaults = serde_json::json!({"task": {"isolation": {
        "enabled": false, "backend": "auto", "apply": true, "merge": "patch",
    }}});
    let mapped = task_omo_isolation_config(&defaults).expect("isolation block");
    assert_eq!(mapped.merge, Some(IsolationMergeMode::Patch));
    assert_eq!(mapped.enabled, Some(false));
    assert_eq!(mapped.apply, Some(true));
    assert_eq!(
        task_omo_isolation_config(&serde_json::json!({"task": {}})),
        None
    );
    assert_eq!(task_omo_isolation_config(&serde_json::json!({})), None);
}

struct NativePackageCase<'a> {
    global: &'a str,
    project: Option<&'a str>,
    project_trusted: bool,
    no_extensions: bool,
    extension_file: bool,
}

impl Default for NativePackageCase<'_> {
    fn default() -> Self {
        Self {
            global: r#"{"packages":["omo-cpa"]}"#,
            project: None,
            project_trusted: false,
            no_extensions: false,
            extension_file: false,
        }
    }
}

/// How many factories for the `omo-cpa` port the assembled session loads, under any path.
async fn omo_cpa_factory_count(case: NativePackageCase<'_>) -> usize {
    let root = tempfile::tempdir().expect("isolated root");
    let project_dir = root.path().join("project");
    let agent_dir = root.path().join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent directory");
    std::fs::create_dir_all(&project_dir).expect("project directory");
    std::fs::write(agent_dir.join("settings.json"), case.global).expect("global settings");
    if let Some(project) = case.project {
        let config_dir = project_dir.join(maho_core::config::config_dir_name());
        std::fs::create_dir_all(&config_dir).expect("project config directory");
        std::fs::write(config_dir.join("settings.json"), project).expect("project settings");
    }
    if case.extension_file {
        std::fs::create_dir_all(agent_dir.join("extensions")).expect("extensions directory");
        std::fs::write(agent_dir.join("extensions/omo-cpa.ts"), "").expect("extension file");
    }
    let cwd = project_dir.to_string_lossy().into_owned();
    let home = root.path().to_string_lossy().into_owned();
    let agent = agent_dir.to_string_lossy().into_owned();
    let mut settings = maho_core::settings_manager::SettingsManager::create(
        &cwd,
        &agent,
        &home,
        case.project_trusted,
    );
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    let factories = maho_cli::cli::default_extensions::assembled_factories(
        sender,
        std::sync::Arc::new(std::sync::OnceLock::new()),
        &settings,
        &project_dir,
        &agent,
    );
    let (factories, errors) = maho_cli::cli::default_extensions::with_user_extensions(
        factories,
        &mut settings,
        &cwd,
        &agent,
        &[],
        maho_cli::cli::default_extensions::ExtensionSwitches {
            no_extensions: case.no_extensions,
            ..Default::default()
        },
    )
    .await
    .expect("resolve native package extension");
    assert!(errors.is_empty(), "{errors:?}");
    factories
        .iter()
        .filter(|factory| factory.path.contains("omo-cpa"))
        .count()
}

#[tokio::test]
async fn native_package_name_loads_its_linked_extension_without_a_path() {
    assert_eq!(omo_cpa_factory_count(NativePackageCase::default()).await, 1);
    let object_entry = NativePackageCase {
        global: r#"{"packages":[{"source":"omo-cpa"}]}"#,
        ..NativePackageCase::default()
    };
    assert_eq!(omo_cpa_factory_count(object_entry).await, 1);
}

#[tokio::test]
async fn native_package_name_is_skipped_by_no_extensions() {
    let case = NativePackageCase {
        no_extensions: true,
        ..NativePackageCase::default()
    };
    assert_eq!(omo_cpa_factory_count(case).await, 0);
}

#[tokio::test]
async fn native_package_name_reads_project_settings_only_when_trusted() {
    let project_only = |project_trusted| NativePackageCase {
        global: "{}",
        project: Some(r#"{"packages":["omo-cpa"]}"#),
        project_trusted,
        ..NativePackageCase::default()
    };
    assert_eq!(omo_cpa_factory_count(project_only(false)).await, 0);
    assert_eq!(omo_cpa_factory_count(project_only(true)).await, 1);
    let both_scopes = NativePackageCase {
        project: Some(r#"{"packages":["omo-cpa"]}"#),
        project_trusted: true,
        ..NativePackageCase::default()
    };
    assert_eq!(omo_cpa_factory_count(both_scopes).await, 1);
}

#[tokio::test]
async fn native_package_filter_disables_it_and_a_project_entry_overrides_the_user_entry() {
    let disabled = NativePackageCase {
        global: r#"{"packages":[{"source":"omo-cpa","extensions":[]}]}"#,
        ..NativePackageCase::default()
    };
    assert_eq!(omo_cpa_factory_count(disabled).await, 0);
    let project_disables = NativePackageCase {
        project: Some(r#"{"packages":[{"source":"omo-cpa","extensions":[]}]}"#),
        project_trusted: true,
        ..NativePackageCase::default()
    };
    assert_eq!(omo_cpa_factory_count(project_disables).await, 0);
    let project_autoload_off = NativePackageCase {
        project: Some(r#"{"packages":[{"source":"omo-cpa","autoload":false}]}"#),
        project_trusted: true,
        ..NativePackageCase::default()
    };
    assert_eq!(omo_cpa_factory_count(project_autoload_off).await, 1);
}

#[tokio::test]
async fn native_package_name_and_extension_file_register_it_once() {
    let file_only = NativePackageCase {
        global: "{}",
        extension_file: true,
        ..NativePackageCase::default()
    };
    assert_eq!(omo_cpa_factory_count(file_only).await, 1);
    let both = NativePackageCase {
        extension_file: true,
        ..NativePackageCase::default()
    };
    assert_eq!(omo_cpa_factory_count(both).await, 1);
}
