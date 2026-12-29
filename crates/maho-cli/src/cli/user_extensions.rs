use std::{path::Path, sync::Arc};

use maho_core::{
    SourceOrigin, SourceScope,
    package_manager::{
        DefaultPackageManager, PackageManagerError, PackageManagerOptions, PathMetadata,
        ResolveSourcesOptions, ResolvedPaths, ResolvedResource,
    },
    settings_manager::SettingsManager,
    source_info,
};
use maho_ext_api::{Extension, SourceInfo};
use maho_ext_host::loader::NativeAsyncExtensionFactory;

use super::extension_registry;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserExtensionErrorKind {
    UnknownNativeExtension,
    MissingPath,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserExtensionError {
    pub path: String,
    pub kind: UserExtensionErrorKind,
    pub message: String,
}

#[derive(Default)]
pub struct UserExtensionDiscovery {
    pub factories: Vec<NativeAsyncExtensionFactory>,
    pub errors: Vec<UserExtensionError>,
}

fn extension_id(path: &str) -> Option<&str> {
    let path = Path::new(path);
    path.file_stem()?.to_str()
}

fn report(
    resource: &ResolvedResource,
    kind: UserExtensionErrorKind,
    message: impl Into<String>,
    errors: &mut Vec<UserExtensionError>,
) {
    errors.push(UserExtensionError {
        path: resource.path.clone(),
        kind,
        message: message.into(),
    });
}

fn source_info(resource: &ResolvedResource) -> SourceInfo {
    let info = source_info::create_source_info(&resource.path, &resource.metadata);
    SourceInfo {
        path: info.path,
        source: info.source,
        base_dir: info.base_dir,
        scope: match info.scope {
            source_info::SourceScope::User => maho_ext_api::SourceScope::User,
            source_info::SourceScope::Project => maho_ext_api::SourceScope::Project,
            source_info::SourceScope::Temporary => maho_ext_api::SourceScope::Temporary,
            source_info::SourceScope::System => maho_ext_api::SourceScope::System,
        },
        origin: match info.origin {
            source_info::SourceOrigin::Package => maho_ext_api::SourceOrigin::Package,
            source_info::SourceOrigin::TopLevel => maho_ext_api::SourceOrigin::TopLevel,
        },
    }
}

fn async_factory(
    resource: &ResolvedResource,
    extension: Box<dyn Extension>,
) -> NativeAsyncExtensionFactory {
    let path = resource.path.clone();
    let info = source_info(resource);
    let extension: Arc<dyn Extension> = Arc::from(extension);
    NativeAsyncExtensionFactory {
        path,
        source_info: info,
        factory: Arc::new(move |api| {
            extension.register(api);
            Box::pin(async { Ok(()) })
        }),
    }
}

fn package_source(package: &serde_json::Value) -> Option<&str> {
    package
        .as_str()
        .or_else(|| package.get("source").and_then(serde_json::Value::as_str))
}

/// `DefaultPackageManager::collect_package_resources` filter rules for a package with no files:
/// `autoload: false` keeps only explicitly matched files, and an `extensions` filter keeps
/// resources only when it is non-empty; an exclude (`!`/`-`) pattern drops the pathless native.
fn native_package_enabled(package: &serde_json::Value) -> bool {
    if package.get("autoload").and_then(serde_json::Value::as_bool) == Some(false) {
        return false;
    }
    match package
        .get("extensions")
        .and_then(serde_json::Value::as_array)
    {
        None => true,
        Some(patterns) => {
            !patterns.is_empty()
                && patterns
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .all(|pattern| !pattern.starts_with('!') && !pattern.starts_with('-'))
        }
    }
}

/// Native ports installed by bare package name instead of a TS file path. `pi-goal` yields to an active
/// builtin `goal`, as in [`shadow_vendored_builtin_extensions`].
fn configured_native_packages(
    settings_manager: &SettingsManager,
    selection: &super::default_extensions::BuiltinExtensionSelection,
) -> Vec<(&'static extension_registry::NativeExtension, SourceScope)> {
    let mut scopes = Vec::new();
    if settings_manager.is_project_trusted() {
        scopes.push((settings_manager.get_project(), SourceScope::Project));
    }
    scopes.push((settings_manager.get_global(), SourceScope::User));
    let mut seen = std::collections::BTreeSet::new();
    let mut result = Vec::new();
    for (settings, scope) in scopes {
        let Some(packages) = settings
            .get("packages")
            .and_then(serde_json::Value::as_array)
        else {
            continue;
        };
        for package in packages {
            let Some(source) = package_source(package) else {
                continue;
            };
            let Some(native) = extension_registry::user_extensions()
                .iter()
                .find(|native| native.id == source.trim())
            else {
                continue;
            };
            if seen.contains(native.id) || (native.id == PI_GOAL && selection.is_active("goal")) {
                continue;
            }
            // `dedupe_packages`: a project entry wins over the user entry unless it sets
            // `autoload: false`, which leaves the user entry in play.
            let autoload_off =
                package.get("autoload").and_then(serde_json::Value::as_bool) == Some(false);
            if !(autoload_off && scope == SourceScope::Project) {
                seen.insert(native.id);
            }
            if native_package_enabled(package) {
                result.push((native, scope));
            }
        }
    }
    result
}

fn direct_native_factory(
    native: &'static extension_registry::NativeExtension,
    scope: SourceScope,
) -> NativeAsyncExtensionFactory {
    let resource = ResolvedResource {
        path: format!("<user:{}>", native.id),
        enabled: true,
        metadata: PathMetadata {
            skill_provenance: None,
            source: "user".into(),
            scope,
            origin: SourceOrigin::TopLevel,
            base_dir: None,
        },
    };
    async_factory(&resource, (native.factory)())
}
pub(super) fn is_native_extension_path(path: &str) -> bool {
    if is_generated_shim(path) {
        return true;
    }
    extension_id(path).is_some_and(|id| {
        extension_registry::user_extensions()
            .iter()
            .any(|native| native.id == id)
    })
}

fn is_generated_shim(path: &str) -> bool {
    std::fs::read_to_string(path)
        .is_ok_and(|content| maho_core::generated_shim_banner::has_generated_shim_banner(&content))
}

pub fn discover(paths: &ResolvedPaths) -> UserExtensionDiscovery {
    let mut result = UserExtensionDiscovery::default();
    for resource in &paths.extensions {
        if !resource.enabled {
            continue;
        }
        if is_generated_shim(&resource.path) {
            continue;
        }
        let Some(id) = extension_id(&resource.path) else {
            report(
                resource,
                UserExtensionErrorKind::UnknownNativeExtension,
                "Extension path has no valid native identifier",
                &mut result.errors,
            );
            continue;
        };
        let Some(native) = extension_registry::user_extensions()
            .iter()
            .find(|native| native.id == id)
        else {
            report(
                resource,
                UserExtensionErrorKind::UnknownNativeExtension,
                format!("No statically registered native extension named '{id}'"),
                &mut result.errors,
            );
            continue;
        };
        if result
            .factories
            .iter()
            .any(|factory| factory.path == format!("<user:{}>", native.id))
        {
            continue;
        }
        let mut factory = async_factory(resource, (native.factory)());
        factory.path = format!("<user:{}>", native.id);
        result.factories.push(factory);
    }
    result
}

pub fn factories(
    paths: &ResolvedPaths,
) -> Result<Vec<NativeAsyncExtensionFactory>, Vec<UserExtensionError>> {
    let result = discover(paths);
    if result.errors.is_empty() {
        Ok(result.factories)
    } else {
        Err(result.errors)
    }
}

/// senpi `VENDORED_BUILTIN_EXTENSION_PACKAGES` (`resource-loader.ts`): third-party packages a builtin
/// already vendors. An installed copy is shadowed while its builtin is active.
pub const VENDORED_BUILTIN_EXTENSION_PACKAGES: [(&str, &str); 7] = [
    ("anthropic-bash", "pi-anthropic-bash"),
    ("anthropic-web-search", "pi-anthropic-web-search"),
    ("gpt-apply-patch", "pi-apply-patch"),
    ("bash-timeout", "pi-bash-timeout"),
    ("openai-web-search", "pi-openai-web-search"),
    ("todowrite", "pi-todotools"),
    ("codemode", "@code-yeongyu/senpi-codemode"),
];

/// The standalone goal port. Builtin `goal` takes over its stored goals, so beside it the port's tools
/// would answer "no goal" for the goal that the builtin keeps continuing.
const PI_GOAL: &str = "pi-goal";

/// senpi `shadowVendoredBuiltinExtensionPaths`: drop non-CLI extension paths whose nearest package
/// is a vendored copy of an active builtin.
/// A `pi-goal` path yields to an active builtin `goal` as well, also one named on the command line
/// (divergence from senpi).
pub fn shadow_vendored_builtin_extensions(
    resources: &mut Vec<ResolvedResource>,
    selection: &super::default_extensions::BuiltinExtensionSelection,
) {
    let shadowed: Vec<&str> = VENDORED_BUILTIN_EXTENSION_PACKAGES
        .iter()
        .filter(|(builtin, _)| selection.is_active(builtin))
        .map(|(_, package)| *package)
        .collect();
    let goal_active = selection.is_active("goal");
    resources.retain(|resource| {
        if goal_active && extension_id(&resource.path) == Some(PI_GOAL) {
            return false;
        }
        resource.metadata.source == "cli"
            || maho_core::package_identity::find_nearest_package_identity(&resource.path)
                .is_none_or(|identity| !shadowed.contains(&identity.package_name.as_str()))
    });
}

/// `builtin:<id>` names a natively linked entry a parent passes to a child process through
/// `--extension` (the native stand-in for an on-disk bundle path such as `omo-member.js`).
pub const BUILTIN_EXTENSION_SPECIFIER_PREFIX: &str = "builtin:";

fn builtin_cli_factory(
    specifier: &str,
    id: &str,
) -> Result<NativeAsyncExtensionFactory, UserExtensionError> {
    let linked: Option<Arc<dyn Extension>> = extension_registry::user_extensions()
        .iter()
        .find(|native| native.id == id)
        .map(|native| Arc::from((native.factory)()));
    // `task-member` is the omo task port's child-side extension, linked only with `omo`.
    #[cfg(feature = "omo")]
    let extension = linked.or_else(|| {
        (id == "task-member").then(|| {
            Arc::new(maho_omo_task::member_extension::TaskMemberExtension) as Arc<dyn Extension>
        })
    });
    #[cfg(not(feature = "omo"))]
    let extension = linked;
    let Some(extension) = extension else {
        return Err(UserExtensionError {
            path: specifier.to_owned(),
            kind: UserExtensionErrorKind::UnknownNativeExtension,
            message: format!("No natively linked extension named '{id}'"),
        });
    };
    let path = format!("<builtin:{id}>");
    Ok(NativeAsyncExtensionFactory {
        source_info: SourceInfo {
            path: path.clone(),
            source: "cli".into(),
            scope: maho_ext_api::SourceScope::Temporary,
            ..SourceInfo::default()
        },
        path,
        factory: Arc::new(move |api| {
            extension.register(api);
            Box::pin(async { Ok(()) })
        }),
    })
}

/// Splits `builtin:<id>` specifiers off the CLI `--extension` sources; they resolve to linked
/// factories instead of package-manager paths.
fn split_builtin_specifiers(
    cli_extension_paths: &[String],
) -> (Vec<String>, UserExtensionDiscovery) {
    let mut sources = Vec::new();
    let mut builtins = UserExtensionDiscovery::default();
    for source in cli_extension_paths {
        match source
            .trim()
            .strip_prefix(BUILTIN_EXTENSION_SPECIFIER_PREFIX)
        {
            Some(id) => match builtin_cli_factory(source, id) {
                Ok(factory) => builtins.factories.push(factory),
                Err(error) => builtins.errors.push(error),
            },
            None => sources.push(source.clone()),
        }
    }
    (sources, builtins)
}

async fn resolve_cli_extension_paths(
    manager: &DefaultPackageManager<'_>,
    sources: &[String],
) -> Result<Vec<ResolvedResource>, PackageManagerError> {
    if sources.is_empty() {
        return Ok(Vec::new());
    }
    let cli_paths = manager
        .resolve_extension_sources(
            sources,
            Some(ResolveSourcesOptions {
                local: false,
                temporary: true,
            }),
        )
        .await?;
    Ok(cli_paths
        .extensions
        .into_iter()
        .map(|mut resource| {
            resource.metadata.source = "cli".into();
            resource
        })
        .collect())
}

fn merge_discovery(
    mut discovery: UserExtensionDiscovery,
    builtins: UserExtensionDiscovery,
) -> UserExtensionDiscovery {
    discovery.factories.extend(builtins.factories);
    discovery.errors.extend(builtins.errors);
    discovery
}

pub async fn resolve_and_discover(
    settings_manager: &mut SettingsManager,
    cwd: &str,
    agent_dir: &str,
    cli_extension_paths: &[String],
    no_extensions: bool,
) -> Result<UserExtensionDiscovery, PackageManagerError> {
    let selection =
        super::default_extensions::BuiltinExtensionSelection::from_settings(settings_manager);
    let (sources, builtins) = split_builtin_specifiers(cli_extension_paths);
    // senpi resource-loader.ts:701-703: `noExtensions` loads only the CLI extension paths.
    // Reuse the host memoized package resolution when enabled so `session.load_resources()` hits
    // the warm memo instead of rescanning packages and auto-resource directories.
    let mut paths = if no_extensions {
        let manager = DefaultPackageManager::new(PackageManagerOptions {
            cwd,
            agent_dir,
            settings_manager,
        });
        let mut paths = ResolvedPaths::default();
        paths
            .extensions
            .extend(resolve_cli_extension_paths(&manager, &sources).await?);
        paths
    } else {
        let (mut resolved, cli) = maho_core::resource_loader::resolve_package_paths_memoized(
            cwd,
            agent_dir,
            settings_manager,
            &sources,
            false,
        )
        .await
        .map_err(PackageManagerError::Message)?;
        resolved
            .extensions
            .extend(cli.extensions.into_iter().map(|mut resource| {
                resource.metadata.source = "cli".into();
                resource
            }));
        resolved
    };
    shadow_vendored_builtin_extensions(&mut paths.extensions, &selection);
    let mut discovery = discover(&paths);
    if !no_extensions {
        for (native, scope) in configured_native_packages(settings_manager, &selection) {
            let path = format!("<user:{}>", native.id);
            if discovery
                .factories
                .iter()
                .any(|factory| factory.path == path)
            {
                continue;
            }
            discovery
                .factories
                .push(direct_native_factory(native, scope));
        }
    }
    // `builtin:<id>` specifiers are linked entries, not filesystem paths.
    discovery
        .errors
        .extend(missing_extension_path_errors(cwd, &sources));
    Ok(merge_discovery(discovery, builtins))
}

/// senpi resource-loader.ts:708-715: every local `-e` path that does not exist is reported as an
/// extension load error, `Extension path does not exist: <resolved>`.
pub fn missing_extension_path_errors(
    cwd: &str,
    cli_extension_paths: &[String],
) -> Vec<UserExtensionError> {
    let home = maho_core::config::home_dir();
    cli_extension_paths
        .iter()
        .filter(|path| maho_core::paths::is_local_path(path))
        .map(|path| {
            maho_core::paths::resolve_path(
                path,
                cwd,
                &maho_core::paths::PathInputOptions {
                    trim: true,
                    home_dir: Some(home.clone()),
                    ..Default::default()
                },
            )
        })
        .filter(|resolved| !Path::new(resolved).exists())
        .map(|resolved| UserExtensionError {
            message: format!("Extension path does not exist: {resolved}"),
            path: resolved,
            kind: UserExtensionErrorKind::MissingPath,
        })
        .collect()
}

#[cfg(test)]
#[path = "user_extensions_tests.rs"]
mod tests;
