use maho_core::{
    SourceOrigin, SourceScope,
    package_manager::{PathMetadata, ResolvedPaths, ResolvedResource},
};

use super::{
    UserExtensionErrorKind, configured_native_packages, discover,
    shadow_vendored_builtin_extensions, split_builtin_specifiers,
};

fn resource(path: &str, enabled: bool) -> ResolvedResource {
    ResolvedResource {
        path: path.to_owned(),
        enabled,
        metadata: PathMetadata {
            skill_provenance: None,
            source: "config".into(),
            scope: SourceScope::User,
            origin: SourceOrigin::TopLevel,
            base_dir: Some("/home/user/.omo/agent/extensions".into()),
        },
    }
}

#[test]
fn registered_native_identifier_produces_real_factory_with_source_provenance() {
    let paths = ResolvedPaths {
        extensions: vec![resource("/home/user/extensions/pi-ast-grep.rs", true)],
        ..Default::default()
    };
    let result = discover(&paths);

    assert!(result.errors.is_empty());
    assert_eq!(result.factories.len(), 1);
    assert_eq!(result.factories[0].path, "<user:pi-ast-grep>");
    assert_eq!(
        result.factories[0].source_info.path,
        paths.extensions[0].path
    );
    assert_eq!(result.factories[0].source_info.source, "config");
    assert_eq!(
        result.factories[0].source_info.scope,
        maho_ext_api::SourceScope::User
    );
    assert_eq!(
        result.factories[0].source_info.origin,
        maho_ext_api::SourceOrigin::TopLevel
    );
    assert_eq!(
        result.factories[0].source_info.base_dir.as_deref(),
        Some("/home/user/.omo/agent/extensions")
    );
}

#[test]
fn script_file_is_structurally_rejected_without_loading() {
    let paths = ResolvedPaths {
        extensions: vec![resource("/home/user/extensions/custom.ts", true)],
        ..Default::default()
    };
    let result = discover(&paths);

    assert!(result.factories.is_empty());
    assert_eq!(result.errors.len(), 1);
    assert_eq!(
        result.errors[0].kind,
        UserExtensionErrorKind::UnknownNativeExtension
    );
    assert_eq!(result.errors[0].path, paths.extensions[0].path);
}

#[test]
fn unregistered_native_identifier_is_reported_without_placeholder_factory() {
    let paths = ResolvedPaths {
        extensions: vec![resource("/home/user/extensions/unknown.rs", true)],
        ..Default::default()
    };
    let result = discover(&paths);

    assert!(result.factories.is_empty());
    assert_eq!(result.errors.len(), 1);
    assert_eq!(
        result.errors[0].kind,
        UserExtensionErrorKind::UnknownNativeExtension
    );
}

#[test]
fn disabled_resources_are_ignored_and_project_native_paths_are_supported() {
    let disabled = resource("/home/user/extensions/pi-ast-grep.rs", false);
    let mut project = resource("/work/extensions/pi-ast-grep.rs", true);
    project.metadata.scope = SourceScope::Project;
    let paths = ResolvedPaths {
        extensions: vec![disabled.clone(), project],
        ..Default::default()
    };
    let result = discover(&paths);

    assert_eq!(result.factories.len(), 1);
    assert!(result.errors.is_empty());
    assert_eq!(
        result.factories[0].source_info.scope,
        maho_ext_api::SourceScope::Project
    );
}

#[test]
fn cli_native_paths_keep_cli_source_and_temporary_trust_scope() {
    let mut cli = resource("/work/extension/pi-ast-grep.rs", true);
    cli.metadata.source = "cli".into();
    cli.metadata.scope = SourceScope::Temporary;
    let paths = ResolvedPaths {
        extensions: vec![cli],
        ..Default::default()
    };
    let result = discover(&paths);

    assert!(result.errors.is_empty());
    assert_eq!(result.factories.len(), 1);
    assert_eq!(result.factories[0].source_info.source, "cli");
    assert_eq!(
        result.factories[0].source_info.scope,
        maho_ext_api::SourceScope::Temporary
    );
}

#[test]
fn missing_local_cli_extension_path_is_reported_and_remote_sources_are_not() {
    let dir = tempfile::tempdir().expect("cli extension directory");
    std::fs::write(dir.path().join("present.rs"), "").expect("present extension file");
    let cwd = dir.path().to_string_lossy().into_owned();
    let errors = super::missing_extension_path_errors(
        &cwd,
        &["./typo".into(), "present.rs".into(), "npm:pkg".into()],
    );

    let resolved = dir.path().join("typo").to_string_lossy().into_owned();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].kind, UserExtensionErrorKind::MissingPath);
    assert_eq!(errors[0].path, resolved);
    assert_eq!(
        errors[0].message,
        format!("Extension path does not exist: {resolved}")
    );
}

#[cfg(not(feature = "omo"))]
#[test]
fn builtin_task_member_is_unknown_without_the_omo_feature() {
    let (sources, builtins) = split_builtin_specifiers(&[
        "builtin:task-member".to_owned(),
        "/opt/ext/pi-ast-grep.rs".to_owned(),
    ]);

    assert_eq!(sources, vec!["/opt/ext/pi-ast-grep.rs".to_owned()]);
    assert!(builtins.factories.is_empty());
    assert_eq!(builtins.errors.len(), 1);
    assert_eq!(
        builtins.errors[0].kind,
        UserExtensionErrorKind::UnknownNativeExtension
    );
    assert_eq!(builtins.errors[0].path, "builtin:task-member");
}

// `builtin:task-member` is the omo task port's member extension (MIT profile: unknown).
#[cfg(feature = "omo")]
#[test]
fn builtin_cli_specifiers_resolve_to_linked_factories_and_keep_other_sources() {
    let (sources, builtins) = split_builtin_specifiers(&[
        "builtin:task-member".to_owned(),
        "/opt/ext/pi-ast-grep.rs".to_owned(),
        "builtin:missing".to_owned(),
    ]);

    assert_eq!(sources, vec!["/opt/ext/pi-ast-grep.rs".to_owned()]);
    assert_eq!(builtins.factories.len(), 1);
    assert_eq!(builtins.factories[0].path, "<builtin:task-member>");
    assert_eq!(builtins.factories[0].source_info.source, "cli");
    assert_eq!(builtins.errors.len(), 1);
    assert_eq!(
        builtins.errors[0].kind,
        UserExtensionErrorKind::UnknownNativeExtension
    );
    assert_eq!(builtins.errors[0].path, "builtin:missing");
}

#[test]
fn package_entries_do_not_map_to_a_port_and_generated_shims_are_provided() {
    let root = tempfile::tempdir().expect("fixture root");
    let package = root.path().join("git/pi-ast-grep");
    std::fs::create_dir_all(package.join("src")).expect("package dir");
    std::fs::write(package.join("package.json"), r#"{"name":"pi-ast-grep"}"#).expect("manifest");
    std::fs::write(package.join("src/index.ts"), "").expect("entry");
    let shim = root.path().join("diff.js");
    std::fs::write(
        &shim,
        format!(
            "{}export {{ default }} from \"builtin:diff\";\n",
            maho_core::generated_shim_banner::generated_shim_banner()
        ),
    )
    .expect("shim");
    let paths = ResolvedPaths {
        extensions: [package.join("src/index.ts"), shim]
            .iter()
            .map(|path| resource(&path.to_string_lossy(), true))
            .collect(),
        ..Default::default()
    };
    let result = discover(&paths);

    assert!(result.factories.is_empty());
    assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
    assert_eq!(
        result.errors[0].kind,
        UserExtensionErrorKind::UnknownNativeExtension
    );
    assert_eq!(
        result.errors[0].message,
        "No statically registered native extension named 'index'"
    );
}

#[test]
fn gateway_model_provider_entry_resolves_to_the_omomeow_port() {
    let paths = ResolvedPaths {
        extensions: vec![resource(
            "/home/user/Work/omo-nyang/src/model-provider.ts",
            true,
        )],
        ..Default::default()
    };
    let result = discover(&paths);

    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!(result.factories.len(), 1);
    assert_eq!(result.factories[0].path, "<user:model-provider>");
    assert_eq!(
        result.factories[0].source_info.path,
        paths.extensions[0].path
    );
}

#[test]
fn builtin_native_specifier_resolves_to_the_linked_port() {
    let (sources, builtins) = split_builtin_specifiers(&["builtin:pi-ast-grep".to_owned()]);

    assert!(sources.is_empty());
    assert_eq!(builtins.factories.len(), 1);
    assert_eq!(builtins.factories[0].path, "<builtin:pi-ast-grep>");
    assert!(builtins.errors.is_empty(), "{:?}", builtins.errors);
}

/// By path or by bare package name, the port loads only while builtin `goal` is disabled.
#[test]
fn pi_goal_yields_to_the_active_builtin_goal() {
    let selection = |disabled: &[&str]| crate::cli::default_extensions::BuiltinExtensionSelection {
        enabled: None,
        disabled: disabled.iter().map(|id| (*id).to_owned()).collect(),
    };
    let by_path = |disabled: &[&str], source: &str| {
        let mut goal = resource("/home/user/extensions/pi-goal.ts", true);
        goal.metadata.source = source.into();
        let mut paths = ResolvedPaths {
            extensions: vec![goal],
            ..Default::default()
        };
        shadow_vendored_builtin_extensions(&mut paths.extensions, &selection(disabled));
        discover(&paths).factories.len()
    };
    assert_eq!(by_path(&[], "settings"), 0);
    assert_eq!(by_path(&[], "cli"), 0);
    assert_eq!(by_path(&["goal"], "settings"), 1);

    let serde_json::Value::Object(settings) =
        serde_json::json!({"packages": ["pi-goal", "pi-ast-grep"]})
    else {
        unreachable!("an object literal");
    };
    let settings = maho_core::settings_manager::SettingsManager::in_memory(settings, false);
    let by_name = |disabled: &[&str]| -> Vec<&'static str> {
        configured_native_packages(&settings, &selection(disabled))
            .into_iter()
            .map(|(native, _)| native.id)
            .collect()
    };
    assert_eq!(by_name(&[]), ["pi-ast-grep"]);
    assert_eq!(by_name(&["goal"]), ["pi-goal", "pi-ast-grep"]);
}
