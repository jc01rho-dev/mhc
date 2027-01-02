//! Concrete default factories shared by print, RPC and interactive startup.
use maho_ext_api::{Extension, ExtensionActions, ExtensionApi, ExtensionFailure};
use maho_ext_host::loader::{NativeAsyncExtensionFactory, NativeExtensionFactory};
use std::{rc::Rc, sync::Arc};

pub fn configure_rpc_html_theme_with_paths(
    session: &maho_core::agent_session::AgentSession,
    theme_paths: Vec<std::path::PathBuf>,
) {
    let agent_dir = std::path::PathBuf::from(session.agent_dir());
    let (registered, diagnostics) = super::startup_ui::load_theme_resources(
        theme_paths,
        maho_interactive::theme::detect_color_mode(),
    );
    for diagnostic in diagnostics {
        maho_core::output_guard::maho_write_stderr(&format!("{}\n", diagnostic.message));
    }
    let themes_dir = agent_dir.join("themes");
    let config_theme = session
        .with_settings_manager(|manager| manager.get_string("theme"))
        .unwrap_or_else(|| "dark".into());
    let colorfgbg = std::env::var("COLORFGBG").ok();
    let session_ref = session.weak_accessor();
    // senpi builds the export renderer with `getToolDefinition`, whose built-in `grep`/`find`
    // definitions carry their renderers.
    session.set_html_built_in_tool_renderers(Arc::new(|name: &str| {
        maho_interactive::tools::renderers::built_in_export_renderers(name)
    }));
    session.set_html_theme_resolver(Arc::new(move |requested| {
        let terminal_theme =
            maho_interactive::theme::detection::detect_terminal_background_from_env(
                colorfgbg.as_deref(),
            )
            .theme;
        let mut registry = maho_interactive::theme::registry::ThemeRegistry::new(
            themes_dir.clone(),
            "dark",
            maho_interactive::theme::detect_color_mode(),
        )
        .map_err(|error| error.to_string())?;
        // senpi `extendResources`: themes an extension discovered join the registered set.
        let discovered = session_ref()
            .map(|session| session.discovered_theme_paths())
            .unwrap_or_default();
        let (discovered, _) = super::startup_ui::load_theme_resources(
            discovered.into_iter().map(std::path::PathBuf::from),
            maho_interactive::theme::detect_color_mode(),
        );
        let mut themes = registered.clone();
        for theme in discovered {
            if !themes.iter().any(|known| known.name == theme.name) {
                themes.push(theme);
            }
        }
        registry
            .set_registered_themes(themes)
            .map_err(|error| error.to_string())?;
        // senpi `exportToHtml`: the first of the requested and configured themes that resolves;
        // when neither does, the export falls back to the default (terminal background) theme.
        let theme = [requested, Some(config_theme.as_str())]
            .into_iter()
            .flatten()
            .filter_map(|setting| {
                maho_interactive::theme::resolve_theme_setting(Some(setting), terminal_theme)
            })
            .find_map(|name| registry.load_theme(name).ok());
        let theme = match theme {
            Some(theme) => theme,
            None => registry
                .load_theme(terminal_theme.name())
                .map_err(|error| error.to_string())?,
        };
        let api_theme = maho_interactive::interactive_extension_ui::extension_theme(&theme);
        Ok((
            api_theme,
            Some((theme.resolved_colors(), theme.export_colors().clone())),
        ))
    }));
}

/// senpi `getDefaultSourceInfoForPath` (resource-loader.ts:1146-1153) and `createExtension`
/// (extensions/loader.ts:741-745): a `<builtin:...>` extension is a system-scope top-level resource.
pub fn builtin_source_info(path: &str) -> maho_ext_api::SourceInfo {
    maho_ext_api::SourceInfo {
        path: path.to_owned(),
        source: "builtin".into(),
        scope: maho_ext_api::SourceScope::System,
        origin: maho_ext_api::SourceOrigin::TopLevel,
        base_dir: None,
    }
}

fn factory<E: Extension + 'static>(name: &str, extension: E) -> NativeExtensionFactory {
    let path = format!("<builtin:{name}>");
    NativeExtensionFactory {
        source_info: builtin_source_info(&path),
        path,
        extension: Box::new(extension),
    }
}

/// Registers every history fold the session folds once while its file loads (senpi `foldAtLoad`):
/// the core reducers, the builtin extensions' reducers and the persona record. Idempotent, so each
/// entry point that can open a session file calls it before the open.
pub fn register_history_load_folds() {
    maho_core::session_history_reduce::register_load_folds();
    maho_ext_gpt_apply_patch::extension::register_history_load_folds();
    maho_ext_handoff_hint::index::register_history_load_folds();
    maho_ext_builtin_loose::prompt_url_widget::register_history_load_folds();
    maho_ext_ttsr::index::register_history_load_folds();
    maho_rpc::session_persona::register_history_load_folds();
    maho_core::session_history_reduce::fold_at_load(
        maho_ext_tool_search::activation_history::activation_markers_key(),
        maho_ext_tool_search::activation_history::activation_markers_initial,
        maho_ext_tool_search::activation_history::activation_markers_add,
    );
}

/// MIT profile: startup config notices (migration + load diagnostics), the config hot-reload watch,
/// the session-start model profile and the LSP tools (`maho-lsp`, linking through the `mhc-lsp`
/// daemon when it sits beside the executable), the subagent delegation tools (`maho-task`),
/// long-term memory (`maho-memory`), the browser/computer-use tools (`maho-browser`) and telemetry
/// (`maho-telemetry`: local usage ledger, opt-in OTLP export) and the read-only git tools
/// (`maho-git`); delegated tasks can run isolated (`maho-isolation`) and as teams with tmux/cmux
/// panes (`maho-team`); skill support (`maho-skills`: bundled root, `disabled_skills`, the `skill`
/// tool, `/skill`), the builtin MCP servers (`maho-mcp-builtins`) and the session gateway
/// (`maho-gateway`: `session_list`/`session_send`, inbox delivery) and project context files
/// (`maho-context-files`: `/init-deep`, session-start suggestion). The `omo` build mounts its
/// own equivalents through the omo glue (it has no browser/computer tools). `project_trusted` is
/// the session's project trust this runtime is built under (a trust change rebuilds it).
#[cfg(not(feature = "omo"))]
pub fn mit_config_factories(project_trusted: bool) -> Vec<NativeExtensionFactory> {
    vec![
        factory("config-notices", maho_config::ext::ConfigNotices::default()),
        factory(
            "config-hot-reload",
            maho_config::ext::ConfigHotReload::default(),
        ),
        factory("model-profile", maho_model_select::ModelProfileExtension),
        factory(
            "format",
            maho_format::FormatExtension::from_env(Some(std::path::PathBuf::from(
                maho_core::config::get_agent_dir(),
            ))),
        ),
        factory(
            "lsp",
            maho_lsp::extension::LspExtension::from_env(Some(std::path::PathBuf::from(
                maho_core::config::get_agent_dir(),
            ))),
        ),
        factory("task", super::delegation::extension(project_trusted)),
        factory(
            "workpool",
            maho_workpool::WorkerExtension {
                agent_dir: std::path::PathBuf::from(maho_core::config::get_agent_dir()),
                tasks: Some(super::delegation::extension(project_trusted)),
            },
        ),
        factory("memory", super::long_term_memory::extension()),
        factory("browser", super::browser_automation::extension()),
        factory("telemetry", super::usage_stats::extension()),
        factory("git", super::git_tools::extension()),
        factory("skills", super::skill_library::extension()),
        mit_keyword_factory(maho_config::process_env()),
        factory("mcp-builtins", super::builtin_mcp::extension()),
        factory("git-bash", maho_git_bash::GitBashMcpExtension),
        factory("ast-grep", maho_ast_grep::AstGrepExtension),
        factory("gateway", super::session_gateway::extension()),
        factory("context-files", super::project_context::extension()),
        factory("approval-gates", maho_approval_gates::ApprovalGates),
        factory("side-panel", maho_side_panel::SidePanelExtension::default()),
        factory(
            "feedback",
            maho_feedback::FeedbackExtension::with_product_version(
                option_env!("MHC_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")),
            ),
        ),
        factory(
            "x-search",
            maho_x_search::XSearchExtension::new(maho_core::config::get_agent_dir()),
        ),
        factory("eni", maho_ext_eni::EniExtension::new()),
    ]
}

#[cfg(not(feature = "omo"))]
fn mit_keyword_factory(env: maho_config::Env) -> NativeExtensionFactory {
    let legacy_child = env.contains_key("SENPI_TASK_MEMBER")
        || env
            .get("OMO_SENPI_TASK_RPC_CHILD")
            .is_some_and(|value| value == "1");
    factory(
        "ultrawork",
        maho_ultrawork::UltraworkExtension::default().with_keyword_policy(
            move |cwd| {
                let options = maho_config::LoadOptions::new(cwd).with_env(env.clone());
                maho_ultrawork::keyword_activation_allowed(&maho_config::load(&options).view)
            },
            legacy_child,
        ),
    )
}

pub fn async_factories(factories: Vec<NativeExtensionFactory>) -> Vec<NativeAsyncExtensionFactory> {
    factories
        .into_iter()
        .map(|factory| {
            let extension: Arc<dyn Extension> = Arc::from(factory.extension);
            NativeAsyncExtensionFactory {
                path: factory.path,
                source_info: factory.source_info,
                factory: Arc::new(move |api| {
                    extension.register(api);
                    Box::pin(async { Ok(()) })
                }),
            }
        })
        .collect()
}

/// The long-term memory engine's builtin id. The denylist turns it off; an allowlist does not need
/// to name it, because allowlists written while it was unselectable must not lose memory.
const MEMORY_ID: &str = "memory";

/// The builtins that connect to MCP servers or declare them: the client (configured, plugin, skill
/// and `--mcp-config` servers), then the declarations of context7 and grep_app, ast_grep and git_bash.
const MCP_IDS: &[&str] = &["mcp", "mcp-builtins", "ast-grep", "git-bash"];

/// The launch flags that leave extensions out of one run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExtensionSwitches {
    /// `--no-extensions`: no extension discovery; builtins and `-e` paths stay.
    pub no_extensions: bool,
    /// `--no-memory`: no long-term memory engine.
    pub no_memory: bool,
    /// `--no-mcp`: no MCP client and no builtin MCP server.
    pub no_mcp: bool,
}

/// Puts `--no-memory` and `--no-mcp` on the extension runtime, where every session this one starts
/// reads the mode it inherits (`ChildPermissions::read`). Registered before every builtin, so a
/// builtin's `SessionStart` handler already observes the flags.
struct InheritedSwitches(ExtensionSwitches);

impl Extension for InheritedSwitches {
    fn register(&self, api: &mut ExtensionApi) {
        for (flag, set) in [
            (maho_ext_api::NO_MEMORY_FLAG, self.0.no_memory),
            (maho_ext_api::NO_MCP_FLAG, self.0.no_mcp),
        ] {
            if set {
                api.set_flag(flag, maho_ext_api::FlagValue::Boolean(true));
            }
        }
    }
}

/// senpi `getActiveBuiltinExtensionIds` (`resource-loader.ts`): the settings allowlist
/// (`enabledBuiltinExtensions`) and denylist (`disabledBuiltinExtensions`) over the pinned builtin
/// ids and the bundled `codemode` extension.
pub struct BuiltinExtensionSelection {
    pub enabled: Option<Vec<String>>,
    pub disabled: Vec<String>,
}

impl BuiltinExtensionSelection {
    pub fn from_settings(settings: &maho_core::settings_manager::SettingsManager) -> Self {
        Self {
            enabled: settings.get_enabled_builtin_extensions(),
            disabled: settings.get_disabled_builtin_extensions(),
        }
    }

    /// Whether `id` loads; ids outside senpi's builtin and bundled sets are never filtered, except
    /// the delegation factories `task` and `workpool` (task-integration.md §15) and, by the
    /// denylist only, `memory`.
    pub fn is_active(&self, id: &str) -> bool {
        let disabled = self.disabled.iter().any(|candidate| candidate == id);
        if id == MEMORY_ID {
            return !disabled;
        }
        if !super::extension_registry::BUILTIN_EXTENSION_IDS.contains(&id) && id != "codemode" {
            return true;
        }
        self.enabled
            .as_ref()
            .is_none_or(|enabled| enabled.iter().any(|candidate| candidate == id))
            && !disabled
    }
}

fn builtin_id(path: &str) -> Option<&str> {
    path.strip_prefix("<builtin:")
        .and_then(|path| path.strip_suffix('>'))
}

/// Every builtin factory a runtime mounts, OAuth provider lanes included, filtered by the settings
/// selection and sorted into senpi's resource-loader order: `builtinExtensions` (MCP last), the bundled
/// and inline factories, then the global defaults senpi loads through `<agentDir>/extensions` shims.
pub fn assembled_factories(
    widget_sender: tokio::sync::mpsc::UnboundedSender<
        maho_interactive::interactive_extension_ui::UiRequest,
    >,
    parent: TaskParent,
    settings: &maho_core::settings_manager::SettingsManager,
    cwd: &std::path::Path,
    agent_dir: &str,
) -> Vec<NativeAsyncExtensionFactory> {
    assembled_factories_with_mcp_registry(
        widget_sender,
        parent,
        McpRegistryBinding::session_owned(),
        settings,
        cwd,
        agent_dir,
    )
}

/// The MCP connection registry a runtime's MCP extension leases from, and who owns it.
#[derive(Clone)]
pub struct McpRegistryBinding {
    registry: Arc<maho_ext_mcp::host_registry::HostMcpRegistry>,
    /// The sessions of this process own the registry: a quit or a reload disposes it (upstream
    /// `shouldDisposeMcpService`). A host-shared registry outlives every session.
    session_owned: bool,
}
impl McpRegistryBinding {
    /// A registry the sessions own. One binding is passed to the startup factories and to the
    /// runtime factory every session replacement rebuilds them with, so `/new`, `/resume` and
    /// `/fork` lease from the same registry (upstream's process-wide MCP service).
    pub fn session_owned() -> Self {
        Self {
            registry: Arc::default(),
            session_owned: true,
        }
    }
    /// senpi `resource-loader` `mcpRegistry`: the one registry a multi-session host shares.
    pub fn host_shared(registry: Arc<maho_ext_mcp::host_registry::HostMcpRegistry>) -> Self {
        Self {
            registry,
            session_owned: false,
        }
    }
}

/// senpi `resource-loader` `mcpRegistry`: a multi-session host passes its one shared
/// `HostMcpRegistry` so every session leases the same MCP connections.
pub fn assembled_factories_with_mcp_registry(
    widget_sender: tokio::sync::mpsc::UnboundedSender<
        maho_interactive::interactive_extension_ui::UiRequest,
    >,
    parent: TaskParent,
    mcp_registry: McpRegistryBinding,
    settings: &maho_core::settings_manager::SettingsManager,
    cwd: &std::path::Path,
    agent_dir: &str,
) -> Vec<NativeAsyncExtensionFactory> {
    let mut assembled = factories_with_mcp_registry(widget_sender, parent.clone(), mcp_registry);
    // Registers nothing unless the session context asks for `supervisor_tools = "work"`.
    assembled.push(super::supervisor_work_tools::supervisor_work_tools_factory());
    // The omo mount (task, memory, lsp, ... components from crates/omo) is linked only with the
    // `omo` feature; the MIT profile mounts the builtins alone.
    #[cfg(feature = "omo")]
    {
        let env = maho_support::env_vars().collect();
        let process_cwd = std::env::current_dir().unwrap_or_default();
        // The mount belongs to the session whose agent dir the caller injected, not to the
        // process-global default: on reload `agent_dir` is the live session's `context.agent_dir`.
        match super::omo_mount::OmoMount::for_parent(
            parent,
            &process_cwd,
            std::path::Path::new(agent_dir),
            env,
        ) {
            Ok(mount) => assembled.extend(async_factories(vec![mount.factory()])),
            Err(error) => assembled.push(NativeAsyncExtensionFactory {
                path: "<builtin:omo>".into(),
                source_info: builtin_source_info("<builtin:omo>"),
                factory: Arc::new(move |_| {
                    let error = error.clone();
                    Box::pin(async move { Err(ExtensionFailure::new(error)) })
                }),
            }),
        }
        // Session-start ast-grep provisioning (port of the upstream plugin hook). omo-only:
        // it links `omo-utils` and resolves against the omo config directory.
        assembled.extend(async_factories(vec![factory(
            "ast-grep-provision",
            super::ast_grep_provision::AstGrepProvisionExtension,
        )]));
    }
    // The MIT profile mounts the clean-room config and model-profile extensions instead
    // (`maho-config`, `maho-model-select`; docs/MIT-PROFILE.md).
    #[cfg(not(feature = "omo"))]
    {
        drop(parent);
        assembled.extend(async_factories(mit_config_factories(
            settings.is_project_trusted(),
        )));
    }
    assembled.extend(super::oauth_providers::runtime_oauth_factories(
        settings, cwd, agent_dir,
    ));
    let agent_dir_path = std::path::Path::new(agent_dir);
    if let Err(error) =
        super::global_default_shims::ensure_global_default_extensions(agent_dir_path)
    {
        maho_core::output_guard::maho_write_stderr(&format!(
            "Could not write default extension shims: {error}\n"
        ));
    }
    let active_defaults =
        super::global_default_shims::active_global_default_extension_ids(agent_dir_path);
    assembled.retain(|factory| {
        let id = builtin_id(&factory.path);
        !id.is_some_and(|id| {
            super::extension_registry::GLOBAL_DEFAULT_EXTENSION_IDS.contains(&id)
                && !active_defaults.contains(id)
        })
    });
    let paths: std::collections::BTreeSet<_> = assembled
        .iter()
        .map(|factory| factory.path.clone())
        .collect();
    let native = super::extension_registry::native_extension_factories_for(agent_dir_path)
        .into_iter()
        .filter(|factory| !paths.contains(&factory.path))
        .collect();
    assembled.extend(async_factories(native));
    // senpi `getHarnessExtensionSourceInfo` (resource-loader.ts:1472-1480): the global defaults load
    // through generated `<agentDir>/extensions` shims, a system-scope builtin based there.
    for factory in &mut assembled {
        if builtin_id(&factory.path)
            .is_some_and(|id| super::extension_registry::GLOBAL_DEFAULT_EXTENSION_IDS.contains(&id))
        {
            factory.source_info.base_dir = Some(
                agent_dir_path
                    .join("extensions")
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
    let selection = BuiltinExtensionSelection::from_settings(settings);
    assembled.retain(|factory| builtin_id(&factory.path).is_none_or(|id| selection.is_active(id)));
    // senpi `loadFinalExtensionSet` (resource-loader.ts:902-903, :933-949): builtin and inline
    // factories come first, then the path-loaded extensions, where the global defaults load through
    // their generated `<agentDir>/extensions/<id>` shims.
    assembled.sort_by_key(|factory| {
        let id = builtin_id(&factory.path);
        let builtin_count = super::extension_registry::BUILTIN_EXTENSION_IDS.len();
        if id
            .is_some_and(|id| super::extension_registry::GLOBAL_DEFAULT_EXTENSION_IDS.contains(&id))
        {
            builtin_count + 1
        } else {
            id.and_then(|id| {
                super::extension_registry::BUILTIN_EXTENSION_IDS
                    .iter()
                    .position(|candidate| *candidate == id)
            })
            .unwrap_or(builtin_count)
        }
    });
    assembled
}

/// senpi `noExtensions` (resource-loader.ts:701-703): only CLI paths load, so the auto-discovered
/// global default shims and the linked user ports are dropped; builtins and inline factories stay.
pub fn retain_no_extensions_factories(factories: &mut Vec<NativeAsyncExtensionFactory>) {
    factories.retain(|factory| {
        factory.source_info.source != "user"
            && !builtin_id(&factory.path).is_some_and(|id| {
                super::extension_registry::GLOBAL_DEFAULT_EXTENSION_IDS.contains(&id)
            })
    });
}

/// Applies `--no-memory` and `--no-mcp`: the named builtins never mount, so nothing of theirs runs.
fn apply_builtin_switches(
    factories: &mut Vec<NativeAsyncExtensionFactory>,
    switches: ExtensionSwitches,
) {
    factories.retain(|factory| {
        !builtin_id(&factory.path).is_some_and(|id| {
            (switches.no_memory && id == MEMORY_ID) || (switches.no_mcp && MCP_IDS.contains(&id))
        })
    });
    // First, so every builtin registers and handles `SessionStart` after the inherited flags exist.
    factories.splice(
        0..0,
        async_factories(vec![factory(
            "inherited-switches",
            InheritedSwitches(switches),
        )]),
    );
}

/// senpi resource-loader order after the builtins: discovered user/settings/`-e` extensions are
/// appended last. `--no-extensions` keeps only the `-e` paths (senpi `noExtensions` skips user and
/// settings paths, never builtins; explicit `-e` entries, including `builtin:<id>` linked entries
/// such as `builtin:task-member`, still load). Extensions that cannot load are returned beside the
/// factories: senpi `collectExtensionLoadDiagnostics` (main.ts:129-136) reports them as warnings and continues.
pub async fn with_user_extensions(
    mut factories: Vec<NativeAsyncExtensionFactory>,
    settings: &mut maho_core::settings_manager::SettingsManager,
    cwd: &str,
    agent_dir: &str,
    cli_extension_paths: &[String],
    switches: ExtensionSwitches,
) -> Result<
    (
        Vec<NativeAsyncExtensionFactory>,
        Vec<super::user_extensions::UserExtensionError>,
    ),
    String,
> {
    if switches.no_extensions {
        retain_no_extensions_factories(&mut factories);
    }
    apply_builtin_switches(&mut factories, switches);
    let discovery = super::user_extensions::resolve_and_discover(
        settings,
        cwd,
        agent_dir,
        cli_extension_paths,
        switches.no_extensions,
    )
    .await
    .map_err(|error| error.to_string())?;
    // Discovery applies the settings overrides, package filters and project scope, so it decides
    // which linked user ports load; each registers once, with the discovered provenance.
    factories.retain(|factory| !factory.path.starts_with("<user:"));
    factories.extend(discovery.factories);
    Ok((factories, discovery.errors))
}

/// senpi `collectExtensionLoadDiagnostics` message for one extension that could not load.
pub fn extension_load_failure_message(path: &str, error: &str) -> String {
    format!("Failed to load extension \"{path}\": {error}")
}

/// senpi `with_user_extensions` failures as runner load errors (reload has no startup warning list).
fn user_extension_load_error(
    error: super::user_extensions::UserExtensionError,
) -> maho_ext_api::ExtensionError {
    maho_ext_api::ExtensionError {
        error: extension_load_failure_message(&error.path, &error.message),
        extension_path: error.path,
        event: "load".into(),
        stack: None,
        user_facing: None,
    }
}

/// senpi `AgentSession.reload` -> `_resourceLoader.reload()` (resource-loader.ts:613-708) ->
/// `_buildRuntime`: every extension-runner recreate re-reads settings, re-applies the builtin
/// selection and global-default shims, re-resolves packages and user extensions, then loads the
/// final set. The factory list captured at startup is never reused.
pub fn reloading_runtime_factory(
    widget_sender: tokio::sync::mpsc::UnboundedSender<
        maho_interactive::interactive_extension_ui::UiRequest,
    >,
    parent: TaskParent,
    mcp_registry: McpRegistryBinding,
    cli_extension_paths: Vec<String>,
    switches: ExtensionSwitches,
    profile: maho_ext_api::ExtensionSessionProfile,
) -> maho_ext_host::runner::RuntimeFactory {
    Arc::new(move |context| {
        let cwd = context.cwd.to_string_lossy().into_owned();
        let agent_dir = context.agent_dir.to_string_lossy().into_owned();
        let mut settings = maho_core::settings_manager::SettingsManager::create(
            &cwd,
            &agent_dir,
            &maho_core::config::home_dir(),
            (context.is_project_trusted_fn)(),
        );
        let factories = assembled_factories_with_mcp_registry(
            widget_sender.clone(),
            parent.clone(),
            mcp_registry.clone(),
            &settings,
            std::path::Path::new(&cwd),
            &agent_dir,
        );
        let (cli_extension_paths, profile) = (cli_extension_paths.clone(), profile.clone());
        Box::pin(async move {
            let (factories, errors) = with_user_extensions(
                factories,
                &mut settings,
                &cwd,
                &agent_dir,
                &cli_extension_paths,
                switches,
            )
            .await
            .map_err(ExtensionFailure::new)?;
            let mut runner = maho_ext_host::runner::ExtensionRunner::from_async_factories(
                factories, context, profile,
            )
            .await?;
            for error in errors {
                runner.emit_error(user_extension_load_error(error));
            }
            Ok(runner)
        })
    })
}

pub fn factories(
    widget_sender: tokio::sync::mpsc::UnboundedSender<
        maho_interactive::interactive_extension_ui::UiRequest,
    >,
    parent: TaskParent,
) -> Vec<NativeAsyncExtensionFactory> {
    factories_with_mcp_registry(widget_sender, parent, McpRegistryBinding::session_owned())
}

pub fn factories_with_mcp_registry(
    widget_sender: tokio::sync::mpsc::UnboundedSender<
        maho_interactive::interactive_extension_ui::UiRequest,
    >,
    parent: TaskParent,
    mcp_registry: McpRegistryBinding,
) -> Vec<NativeAsyncExtensionFactory> {
    let fallback_parent = parent.clone();
    let help_widget_sender = widget_sender.clone();
    let history_widget_sender = widget_sender.clone();
    let file_widget_sender = widget_sender.clone();
    let file_render: maho_ext_builtin_loose::files::RenderBinding = Arc::new(move |_| {
        let sender = file_widget_sender.clone();
        Rc::new(move || {
            drop(sender.send(maho_interactive::interactive_extension_ui::UiRequest::WidgetFrame))
        })
    });
    let mcp_gate: Arc<std::sync::Mutex<Option<maho_ext_mcp::service::McpNativeToolSearchGate>>> =
        Arc::new(std::sync::Mutex::new(None));
    let tool_search_gate = mcp_gate.clone();
    let tool_search_service: Arc<
        std::sync::Mutex<Option<super::tool_search::SharedToolSearchService>>,
    > = Arc::new(std::sync::Mutex::new(None));
    let tool_search_slot = tool_search_service.clone();
    vec![
            #[cfg(windows)]
            factory("memory-report", super::memory_report_registry::MemoryReportCommand),
            factory("recommended-models", maho_ext_recommended_models::RecommendedModels),
            factory("relocate-session", maho_ext_relocate_session::RelocateSession),
            factory("permission-system", maho_ext_permission_system::PermissionSystem),
            factory("gpt-apply-patch", maho_ext_gpt_apply_patch::index::ApplyPatchExtension),
            factory("tool-search", ToolSearch { mcp_native_enabled: Arc::new(move || tool_search_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref().is_some_and(|gate| gate.enabled())), service: tool_search_slot }),
            factory("todowrite", Todo(widget_sender)),
            factory("websearch", maho_ext_websearch::index::WebsearchExtension { home: maho_core::config::home_dir().into(),
                provider_native_bypass: Arc::new(|model| {
                    if maho_ext_anthropic_web_search::supports_native_anthropic_web_search(model) {
                        return maho_ext_anthropic_web_search::parse_enabled(std::env::var("PI_ANTHROPIC_WEB_SEARCH").ok().as_deref());
                    }
                    maho_ext_openai_web_search::supports_native_openai_web_search(model)
                        && maho_ext_openai_web_search::parse_enabled(std::env::var("PI_OPENAI_WEB_SEARCH").ok().as_deref())
                }),
            }),
            factory("look-at", maho_ext_look_at::index::LookAtExtension {
                runner: maho_ext_look_at::runner::create_vision_runner(Arc::new(|ctx, model, context, options| ctx.model_registry.stream_simple(model, context, Some(options))),
                    Some(Arc::new(|bytes, mime, options| Box::pin(async move {
                        let prepared = super::super::utils::image_process::process_image(&bytes, &mime,
                            super::super::utils::image_process::ProcessImageOptions { auto_resize_images: Some(options.auto_resize_images), ..Default::default() }).await.map_err(ExtensionFailure::new)?;
                        Ok(maho_ext_look_at::image_input::ProcessedImage { data: prepared.data, mime_type: prepared.mime_type, hints: prepared.hints })
                    })))),
            }),
            factory("account", maho_ext_account::Account),
            factory("service-tier", maho_ext_builtin_loose::service_tier::ServiceTierExtension {
                host: Arc::new(ServiceTierHost),
            }),
            factory("reasoning", maho_ext_reasoning::Reasoning {
                host: Arc::new(super::reasoning_host::NativeReasoningHost::new(Arc::new({
                    let parent = parent.clone();
                    move || parent.get().and_then(|parent| parent())
                }))),
            }),
            factory("import-repro", maho_ext_builtin_loose::import_repro::ImportRepro {
                session_dir: Arc::new(|ctx| ctx.session_manager.get_session_dir().ok_or_else(|| ExtensionFailure::new("Session directory is unavailable"))),
                fetch: maho_ext_builtin_loose::import_repro::github_fetch(),
            }),
            factory("diff", maho_ext_builtin_loose::diff::Diff { render_binding: file_render.clone() }),
            factory("files", maho_ext_builtin_loose::files::Files { render_binding: file_render }),
            factory("prompt-url-widget", maho_ext_builtin_loose::prompt_url_widget::PromptUrlWidget),
            factory("tps", maho_ext_builtin_loose::tps::Tps),
            factory("redraws", maho_ext_builtin_loose::redraws::Redraws { full_redraws: Arc::new(|host| host.full_redraws()) }),
            factory("gpt-account", maho_ext_builtin_loose::gpt_account::GptAccount {
                open_browser: maho_ext_builtin_loose::oauth_login_interaction::platform_open_browser(),
                login: Arc::new({
                    let parent = parent.clone();
                    move |ctx| {
                        let session = parent.get().and_then(|parent| parent());
                        Box::pin(async move {
                            let session = session.ok_or_else(|| ExtensionFailure::new("No live session"))?;
                            super::gpt_account_host::login_account(&ctx, session.model_runtime()).await
                        })
                    }
                }),
            }),
            factory("ask-user", maho_ext_ask_user::AskUser),
            factory("video-in", maho_ext_video_in::VideoIn),
            factory("anthropic-web-search", maho_ext_anthropic_web_search::AnthropicWebSearch),
            factory("openai-web-search", maho_ext_openai_web_search::OpenAiWebSearch),
            factory("imagegen", maho_ext_imagegen::ImageGen::default()),
            factory("openai-image-gen", maho_ext_openai_image_gen::OpenAiImageGen),
            factory("herdr", maho_ext_herdr::Herdr),
            factory("btw", maho_ext_btw::Btw::default()),
            factory("cache-keepalive", maho_ext_cache_keepalive::CacheKeepalive::default()),
            factory("handoff-hint", maho_ext_handoff_hint::HandoffHint {
                settings: Arc::new({
                    let parent = parent.clone();
                    move || {
                        parent.get().and_then(|parent| parent())
                            .map(|session| session.with_settings_manager(|manager| manager.get_handoff_hint_settings()))
                            .map_or(maho_ext_handoff_hint::DEFAULT_HANDOFF_HINT_SETTINGS, |resolved| maho_ext_handoff_hint::HandoffHintSettings {
                                enabled: resolved.enabled, min_context_tokens: resolved.min_context_tokens, min_saving_usd: resolved.min_saving_usd,
                            })
                    }
                }),
                ..Default::default()
            }),
            factory("help", maho_ext_help::Help { display: maho_ext_help::native_display(maho_ext_help::HelpUiBindings {
                render: {
                    let render_sender = help_widget_sender.clone();
                    Arc::new(move |_| {
                        let widget_sender = render_sender.clone();
                        Rc::new(move || drop(widget_sender.send(maho_interactive::interactive_extension_ui::UiRequest::WidgetFrame)))
                    })
                },
                rows: Arc::new(|host: &dyn maho_ext_api::ExtensionTuiHost| {
                    let dimensions = host.dimensions_reader();
                    Rc::new(move || usize::from(dimensions().1))
                }),
                theme: Arc::new(|theme| {
                    maho_interactive::theme::Theme::builtin(
                        theme.name.as_deref().unwrap_or("dark"),
                        maho_interactive::theme::detect_color_mode(),
                    ).map_err(|error| maho_ext_api::ExtensionFailure::new(error.to_string()))
                }),
            }) }),
            factory("history-search", maho_ext_history_search::HistorySearch {
                session_dir: Arc::new(|ctx| ctx.session_manager.get_session_dir().ok_or_else(|| ExtensionFailure::new("History search requires a session directory"))),
                default_sessions_root: Arc::new(|| std::path::PathBuf::from(maho_core::config::get_agent_dir()).join("sessions")),
                select: maho_ext_history_search::native_selection(maho_ext_history_search::HistoryUiBindings {
                    render: Arc::new(move |_| {
                        let widget_sender = history_widget_sender.clone();
                        Rc::new(move || drop(widget_sender.send(maho_interactive::interactive_extension_ui::UiRequest::WidgetFrame)))
                    }),
                    theme: Arc::new(|theme| {
                        maho_interactive::theme::Theme::builtin(
                            theme.name.as_deref().unwrap_or("dark"),
                            maho_interactive::theme::detect_color_mode(),
                        ).map_err(|error| maho_ext_api::ExtensionFailure::new(error.to_string()))
                    }),
                }),
            }),
            factory("model-fallback", maho_ext_model_fallback::ModelFallback { is_using_oauth: Arc::new(move |model| {
                fallback_parent.get().and_then(|parent| parent()).is_some_and(|parent| parent.model_registry().is_using_oauth(model))
            }) }),
            factory("compaction", maho_ext_compaction::CompactionExtension),
            factory("webfetch", maho_ext_webfetch::index::WebfetchExtension),
            factory("rules", maho_ext_rules::Rules),
            factory("goal", maho_ext_goal::GoalExtension::default()),
            factory("stop", crate::cli::stop_extension::StopExtension),
            factory("codemode", Codemode { parent: parent.clone() }),
            // RESERVED (assembly, sequential): the builtin-mcps owner's native MCP declaration is
            // added here once its source receipt lands; this is the MCP declaration seam the plan
            // marks integrator-owned. Do not integrate from a summary.
            factory("mcp", Mcp { gate: mcp_gate.clone(), tool_search: tool_search_service.clone(), session_owned: mcp_registry.session_owned, registry: mcp_registry.registry }),
        ].into_iter().map(|factory| {
            let extension: Arc<dyn Extension> = Arc::from(factory.extension);
            NativeAsyncExtensionFactory { path: factory.path, source_info: factory.source_info,
                factory: Arc::new(move |api| { extension.register(api); Box::pin(async { Ok(()) }) }) }
        }).collect()
}

/// Builtins an in-process task child does not load. omo's child loader (`createChildResourceLoader`) loads every
/// builtin and turns only `ask-user` off, through its flag. Here a child also runs no hooks, and it uses the
/// parent's own model runtime and MCP tools: loading the provider lanes or `mcp` again would register the
/// parent's providers a second time and start a second set of MCP servers.
pub const TASK_CHILD_EXCLUDED_BUILTINS: [&str; 6] = [
    "hooks",
    "mcp",
    "claude-sdk-oauth",
    "cursor-cli-oauth",
    "vertex-model-garden",
    "google-per-user-quota",
];

/// The builtin extensions of one in-process task child, new instances for every child, in senpi's builtin order.
/// User, project and inline extensions are never among them. `env_passthrough` is the parent's `bashEnvScrub`
/// rule. With `bash_sandboxed` the terminal is left out: its PTY commands cannot run in the `bashSandbox`
/// wrapper, so the child keeps the plain, sandboxed bash.
pub fn task_child_factories(
    parent: TaskParent,
    settings: &maho_core::settings_manager::SettingsManager,
    env_passthrough: Option<Vec<String>>,
    bash_sandboxed: bool,
) -> Vec<NativeAsyncExtensionFactory> {
    // No interface reads the child's widget frames; a send to the closed channel is dropped.
    let (widget_sender, _) = tokio::sync::mpsc::unbounded_channel();
    let mut assembled = factories(widget_sender, parent);
    let mounted: std::collections::BTreeSet<String> = assembled
        .iter()
        .map(|factory| factory.path.clone())
        .collect();
    let selection = BuiltinExtensionSelection::from_settings(settings);
    let loads = |id: &str| {
        !TASK_CHILD_EXCLUDED_BUILTINS.contains(&id)
            && !super::extension_registry::GLOBAL_DEFAULT_EXTENSION_IDS.contains(&id)
            && selection.is_active(id)
    };
    // An extension the child does not load is not even constructed.
    let mut native: Vec<NativeExtensionFactory> = super::extension_registry::builtin_extensions()
        .iter()
        .filter(|entry| entry.id != "terminal" && loads(entry.id))
        .filter_map(|entry| {
            let path = format!("<builtin:{}>", entry.id);
            (!mounted.contains(&path)).then(|| NativeExtensionFactory {
                source_info: builtin_source_info(&path),
                path,
                extension: (entry.factory)(),
            })
        })
        .collect();
    if !bash_sandboxed && loads("terminal") {
        native.push(factory(
            "terminal",
            maho_ext_terminal::extension::TaskChildTerminalExtension { env_passthrough },
        ));
    }
    assembled.extend(async_factories(native));
    assembled.retain(|factory| builtin_id(&factory.path).is_some_and(loads));
    assembled.sort_by_key(|factory| {
        let order = &super::extension_registry::BUILTIN_EXTENSION_IDS;
        builtin_id(&factory.path)
            .and_then(|id| order.iter().position(|candidate| *candidate == id))
            .unwrap_or(order.len())
    });
    assembled
}

#[doc(hidden)]
pub struct ServiceTierHost;
impl maho_ext_builtin_loose::service_tier::ServiceTierHost for ServiceTierHost {
    fn catalog_tier(&self, model: &maho_ext_api::Model) -> Option<maho_ext_api::ServiceTier> {
        model.service_tier.map(|tier| match tier {
            maho_ai::types::ServiceTierPreference::Auto => maho_ext_api::ServiceTier::Auto,
            maho_ai::types::ServiceTierPreference::Flex => maho_ext_api::ServiceTier::Flex,
            maho_ai::types::ServiceTierPreference::Priority => maho_ext_api::ServiceTier::Priority,
            maho_ai::types::ServiceTierPreference::Ultrafast => {
                maho_ext_api::ServiceTier::Ultrafast
            }
        })
    }
    fn upstream_id(&self, model: &maho_ext_api::Model) -> String {
        model
            .upstream_model_id
            .clone()
            .unwrap_or_else(|| model.id.clone())
    }
    fn remembered(
        &self,
        ctx: &maho_ext_api::ExtensionContext,
        model: &maho_ext_api::Model,
    ) -> Result<Option<maho_ext_api::ServiceTier>, ExtensionFailure> {
        let manager = maho_core::settings_manager::SettingsManager::create(
            &ctx.cwd.to_string_lossy(),
            &ctx.agent_dir.to_string_lossy(),
            &maho_core::config::home_dir(),
            (ctx.is_project_trusted_fn)(),
        );
        Ok(manager
            .get_model_service_tier(&model.provider, &model.id)
            .and_then(parse_service_tier))
    }
    fn global_tier(
        &self,
        ctx: &maho_ext_api::ExtensionContext,
    ) -> Result<Option<maho_ext_api::ServiceTier>, ExtensionFailure> {
        let manager = maho_core::settings_manager::SettingsManager::create(
            &ctx.cwd.to_string_lossy(),
            &ctx.agent_dir.to_string_lossy(),
            &maho_core::config::home_dir(),
            (ctx.is_project_trusted_fn)(),
        );
        Ok(manager
            .get_string("openai.serviceTier")
            .as_deref()
            .and_then(parse_service_tier))
    }
    fn persist<'a>(
        &'a self,
        ctx: &'a maho_ext_api::ExtensionContext,
        model: &'a maho_ext_api::Model,
        tier: maho_ext_api::ServiceTier,
    ) -> maho_ext_api::ExtensionFuture<'a, ()> {
        Box::pin(async move {
            let mut manager = maho_core::settings_manager::SettingsManager::create(
                &ctx.cwd.to_string_lossy(),
                &ctx.agent_dir.to_string_lossy(),
                &maho_core::config::home_dir(),
                (ctx.is_project_trusted_fn)(),
            );
            let tier = match tier {
                maho_ext_api::ServiceTier::Auto => "auto",
                maho_ext_api::ServiceTier::Flex => "flex",
                maho_ext_api::ServiceTier::Priority => "priority",
                maho_ext_api::ServiceTier::Ultrafast => "ultrafast",
            };
            manager
                .set_model_service_tier(&model.provider, &model.id, tier)
                .map_err(ExtensionFailure::new)
        })
    }
}
fn parse_service_tier(tier: &str) -> Option<maho_ext_api::ServiceTier> {
    match tier {
        "auto" => Some(maho_ext_api::ServiceTier::Auto),
        "flex" => Some(maho_ext_api::ServiceTier::Flex),
        "priority" => Some(maho_ext_api::ServiceTier::Priority),
        "ultrafast" => Some(maho_ext_api::ServiceTier::Ultrafast),
        _ => None,
    }
}

pub fn test_service_tier_host() -> impl maho_ext_builtin_loose::service_tier::ServiceTierHost {
    ServiceTierHost
}

struct RuntimeActions(maho_ext_api::ExtensionRuntime);
pub type TaskParent = Arc<
    std::sync::OnceLock<
        Arc<dyn Fn() -> Option<maho_core::agent_session::AgentSession> + Send + Sync>,
    >,
>;
#[cfg(feature = "omo")]
struct Task {
    parent: TaskParent,
    runtime: Arc<maho_omo::OmoRuntime>,
    /// Retained engine keyed by the (cwd, resolved omo config) it was composed from. Upstream
    /// rebuilds the engine on every `register` (index.ts `loadConfig({ cwd })`); natively the engine
    /// is retained across re-registration and rebuilt only when that fingerprint changes.
    engine: Arc<
        std::sync::Mutex<
            Option<(
                std::path::PathBuf,
                serde_json::Value,
                maho_omo_task::engine::TaskEngine,
            )>,
        >,
    >,
    coordinator: Arc<maho_omo::task_coordinator::TaskCoordinator>,
    environment: std::collections::BTreeMap<String, String>,
}

/// OmOMeow gateway workers carry one of these markers; plain mhc sessions do not.
#[cfg(feature = "omo")]
pub(crate) fn omomeow_local_child_limit(
    environment: &std::collections::BTreeMap<String, String>,
) -> Option<usize> {
    let marked = |name: &str| environment.get(name).is_some_and(|value| !value.is_empty());
    (marked("OMOMEOW_TASK_ID") || marked("OMOMEOW_FLEET_RUN")).then_some(3)
}

#[cfg(feature = "omo")]
pub fn task_entry(
    parent: TaskParent,
    environment: std::collections::BTreeMap<String, String>,
) -> maho_omo::OmoSenpiComponent {
    let engine = Arc::new(std::sync::Mutex::new(None));
    let coordinator = Arc::new(std::sync::OnceLock::new());
    maho_omo::OmoSenpiComponent::from_context_register("task", move |api, runtime| {
        let coordinator = coordinator
            .get_or_init(|| {
                Arc::new(maho_omo::task_coordinator::TaskCoordinator(
                    runtime.context().idle_coordinator.clone(),
                ))
            })
            .clone();
        Task {
            parent: parent.clone(),
            runtime: Arc::new(runtime.clone()),
            engine: engine.clone(),
            coordinator,
            environment: environment.clone(),
        }
        .register(api);
    })
}
#[cfg(feature = "omo")]
struct Registry(Arc<dyn maho_ext_api::ModelRegistry>);
#[cfg(feature = "omo")]
impl senpi_task::host::SenpiModelRegistry for Registry {
    fn get_available(&self) -> Result<serde_json::Value, senpi_task::host::HostError> {
        serde_json::to_value(self.0.get_available()).map_err(|error| senpi_task::host::HostError {
            message: error.to_string(),
        })
    }
    fn find(&self, provider: &str, model: &str) -> Option<serde_json::Value> {
        self.0
            .find(provider, model)
            .map(|model| serde_json::to_value(model).expect("model serialization"))
    }
    // omo #16731/#16732: the task manager's spawn-plan recheck refreshes the live extension
    // catalog through the host registry. The manager is synchronous and runs off the async tool
    // runtime, so drive the async refresh on a short-lived current-thread worker, the same bridge
    // the memory facts/reflection launchers use.
    fn catalog_refresh_supported(&self) -> bool {
        self.0.catalog_refresh_supported()
    }
    fn refresh_catalog_blocking(
        &self,
        options: senpi_task::host::CatalogRefreshOptions,
    ) -> Result<senpi_task::host::CatalogRefreshReport, senpi_task::host::HostError> {
        let registry = self.0.clone();
        let joined = std::thread::scope(|scope| {
            scope
                .spawn(
                    move || -> Result<maho_ai::models::ModelsRefreshResult, String> {
                        let runtime = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .map_err(|error| error.to_string())?;
                        runtime.block_on(async move {
                            let result = tokio::time::timeout(
                                std::time::Duration::from_millis(15_000),
                                registry.refresh(maho_ai::models::ModelsRefreshOptions {
                                    allow_network: Some(options.allow_network),
                                    force: Some(options.force),
                                    ..Default::default()
                                }),
                            )
                            .await
                            .map_err(|_| {
                                "model catalog refresh timed out after 15000ms".to_string()
                            })?
                            .map_err(|failure| failure.message)?;
                            Ok(result)
                        })
                    },
                )
                .join()
        });
        match joined {
            Ok(Ok(result)) => Ok(senpi_task::host::CatalogRefreshReport {
                errors: result
                    .errors
                    .into_iter()
                    .map(|(provider, error)| (provider, error.message))
                    .collect(),
            }),
            Ok(Err(message)) => Err(senpi_task::host::HostError { message }),
            Err(_) => Err(senpi_task::host::HostError {
                message: "catalog refresh worker panicked".to_string(),
            }),
        }
    }
}
/// What one child task's cancel adds to the Task owner's `session_stop` answer (senpi#7084): a cancelled task is
/// stopped; one that is gone, already finished or on another run epoch is no failure; a cancel that waits on the
/// child's host or errors is listed as not stopped, so a child that may still run is never reported as ended.
#[cfg(feature = "omo")]
pub fn record_task_cancel(
    answer: &mut maho_ext_api::SessionStopOwnerAnswer,
    task_id: &str,
    outcome: Result<senpi_task::steering::CancelOutcome, senpi_task::steering::SteeringError>,
) {
    use senpi_task::steering::CancelOutcome;
    match outcome {
        Ok(CancelOutcome::Cancelled { .. }) => answer.stopped.push(format!("task {task_id}")),
        Ok(
            CancelOutcome::NotFound { .. }
            | CancelOutcome::Noop { .. }
            | CancelOutcome::Stale { .. },
        ) => {}
        Ok(CancelOutcome::CancelPending { reason, .. }) => answer.failed.push(format!(
            "task {task_id}: the cancel waits on its host ({reason})"
        )),
        Err(error) => answer.failed.push(format!("task {task_id}: {error}")),
    }
}
#[cfg(all(test, feature = "omo"))]
mod task_stop_tests {
    use super::record_task_cancel;
    use senpi_task::state::TaskStatus::{Completed, Running};
    use senpi_task::steering::{CancelOutcome, SteeringError};

    fn recorded(outcome: Result<CancelOutcome, SteeringError>) -> (Vec<String>, Vec<String>) {
        let mut answer = maho_ext_api::SessionStopOwnerAnswer::default();
        record_task_cancel(&mut answer, "t1", outcome);
        (answer.stopped, answer.failed)
    }

    #[test]
    fn a_cancelled_task_is_stopped() {
        let (stopped, failed) = recorded(Ok(CancelOutcome::Cancelled {
            task_id: "t1".into(),
            previous_status: Running,
        }));
        assert_eq!(stopped, ["task t1"]);
        assert!(failed.is_empty());
    }

    #[test]
    fn a_task_that_is_gone_or_finished_is_neither_stopped_nor_failed() {
        for outcome in [
            CancelOutcome::NotFound {
                reason: "gone".into(),
            },
            CancelOutcome::Noop {
                task_id: "t1".into(),
                status: Completed,
                reason: "done".into(),
            },
            CancelOutcome::Stale {
                task_id: "t1".into(),
                status: Running,
                run_epoch: 2,
                reason: "epoch".into(),
            },
        ] {
            assert_eq!(
                recorded(Ok(outcome)),
                (Vec::<String>::new(), Vec::<String>::new())
            );
        }
    }

    #[test]
    fn a_pending_or_erroring_cancel_is_listed_as_not_stopped() {
        let pending = CancelOutcome::CancelPending {
            task_id: "t1".into(),
            previous_status: Running,
            reason: "connection down".into(),
        };
        let (stopped, failed) = recorded(Ok(pending));
        assert!(stopped.is_empty() && failed.len() == 1, "{failed:?}");
        assert!(
            failed[0].contains("t1") && failed[0].contains("connection down"),
            "{failed:?}"
        );

        let error = SteeringError::Host(senpi_task::host::HostError {
            message: "store is locked".into(),
        });
        let (stopped, failed) = recorded(Err(error));
        assert!(stopped.is_empty() && failed.len() == 1, "{failed:?}");
        assert!(
            failed[0].contains("t1") && failed[0].contains("store is locked"),
            "{failed:?}"
        );
    }
}
#[cfg(feature = "omo")]
impl Extension for Task {
    fn register(&self, api: &mut maho_ext_api::ExtensionApi) {
        // pin `task/index.ts:51,61-71`: registerTaskFlags runs at load time (after the member-process
        // early return) so `--omo-task`/`--omo-task-usage-hint` are known extension flags.
        if !senpi_task::team::member_extension::identity::is_team_member_process_from_env() {
            maho_omo_task::registration::register_task_flags(api);
        }
        let parent = self.parent.clone();
        let registered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let shared = self.runtime.clone();
        let flag_runtime = api.runtime.clone();
        let engine_slot = self.engine.clone();
        let coordinator = self.coordinator.clone();
        let environment = self.environment.clone();
        let actions = Arc::new(TaskActions(parent.clone()));
        let registration = Arc::new(std::sync::Mutex::new(maho_ext_api::ExtensionApi::new(
            maho_ext_api::LoadedExtension::new(
                &api.registered.identity.path,
                api.registered.registration_cwd.clone(),
                api.registered.source_info.clone(),
            ),
            api.profile.clone(),
            api.events.clone(),
            api.runtime.clone(),
        )));
        api.on(maho_ext_api::EventKind::SessionStart, Arc::new(move |event, ctx| {
            let parent = parent.clone(); let registered = registered.clone(); let registration = registration.clone();
            let actions = actions.clone();
            let shared = shared.clone(); let engine_slot = engine_slot.clone();
            let coordinator = coordinator.clone(); let environment = environment.clone(); let flag_runtime = flag_runtime.clone();
            let local_child_limit = omomeow_local_child_limit(&environment);
            Box::pin(async move {
                let mut bound_context = ctx.clone(); shared.bind(&mut bound_context);
                let ctx = &bound_context;
                let Some(parent) = parent.get().and_then(|parent| parent()) else { return Ok(maho_ext_api::EventResult::None); };
                if registered.load(std::sync::atomic::Ordering::Acquire) { return Ok(maho_ext_api::EventResult::None); }
                let executor = tokio::runtime::Handle::current(); let weak = parent.weak_accessor();
                let workpool_ref = Arc::new(std::sync::OnceLock::<std::sync::Weak<tokio::sync::Mutex<senpi_task::workpool::engine::WorkpoolEngine>>>::new());
                let event_ref = workpool_ref.clone();
                let event_executor = executor.clone();
                let workpool_events: super::task_runners::WorkpoolEvents = Arc::new(move |event| {
                    if !matches!(event.kind, senpi_task::workpool::types::WorkpoolEventKind::ItemResult | senpi_task::workpool::types::WorkpoolEventKind::WorkerIdle | senpi_task::workpool::types::WorkpoolEventKind::AdmissionFailed) { return; }
                    let Some(engine) = event_ref.get().and_then(std::sync::Weak::upgrade) else { return; };
                    event_executor.spawn(async move {
                        if let Err(error) = engine.lock().await.flush_aggregate(&event.pool_id) {
                            maho_core::output_guard::maho_write_stderr(&format!("Workpool aggregate failed: {error}\n"));
                        }
                    });
                });
                let parent_registry = super::task_runners::live_parent_registry(weak.clone());
                // pin `engine-runners.ts` `buildProcessChildRunner`: a process child starts with `--no-extensions`, so the
                // parent's own `-e`/`--extension` entries (a provider extension among them) reach it and its task host.
                let inherited_extensions = senpi_task::runners::rpc::parent_extensions::parse_extension_entries(&maho_support::args_lossy().collect::<Vec<_>>());
                let native = super::task_runners::native_rpc_options(
                    std::env::current_exe().map_err(|error| ExtensionFailure::new(error.to_string()))?,
                    &maho_core::config::get_agent_dir(), environment.clone(), inherited_extensions.clone());
                // Children inherit the parent's effective preset (CLI flag, else project/global `permissionPreset`) only when explicitly non-default; a default parent leaves children on the default (full-access).
                let explicit_preset = {
                    let cli = match flag_runtime.get_flag("permission-preset") {
                        Some(maho_ext_api::FlagValue::String(value)) => maho_ext_permission_system::cli::parse_permission_preset_flag(&value),
                        _ => None,
                    };
                    let home = maho_core::config::home_dir();
                    // senpi#8324: the project file is read whatever was decided, so a declined project's narrowing reaches children too.
                    let manager = maho_core::settings_manager::SettingsManager::create(&ctx.cwd.to_string_lossy(), &ctx.agent_dir.to_string_lossy(), &home, true);
                    maho_ext_permission_system::settings::explicit_non_default_preset(&manager, cli, ctx.is_project_trusted())
                        .and_then(|preset| serde_json::to_value(preset).ok())
                        .and_then(|value| value.as_str().map(str::to_owned))
                };
                let mut native = super::task_runners::with_inherited_permission_preset(native, explicit_preset);
                let (config, live_config, dispatch_policy) =
                    super::task_runners::live_omo_config(&ctx.cwd, &environment);
                // Hold every task launch to the stricter of the list the session started with and
                // the live one (omo:544c3915b2): a reload that widens cannot widen the running
                // session, a reload that narrows holds the next launch at once. The live list is read
                // fresh at every dispatch, not from the planner's 250 ms cache.
                let started_allowed = senpi_task::child_model_scope::allowed_providers_from_config(&config);
                let allowed_config = dispatch_policy;
                let allowed_providers: senpi_task::child_model_scope::AllowedProvidersGetter = Arc::new(move || {
                    let live = senpi_task::child_model_scope::allowed_providers_from_config(&allowed_config());
                    senpi_task::child_model_scope::stricter_allowed_providers(started_allowed.clone(), live)
                });
                // omo.json `task.parent_model_fallback: false` holds process children to their designated chain (omo #12006).
                native.designated_chain_only = config["task"]["parent_model_fallback"].as_bool() == Some(false);
                native.allowed_providers = Some(allowed_providers.clone());
                let scope_registry = parent_registry.clone();
                native.model_scope_source = Some(Arc::new(move || {
                    scope_registry()
                        .map(|registry| registry.available_models())
                        .unwrap_or_default()
                }));
                let process = super::task_runners::authenticated_rpc_options(native, weak.clone());
                // pin `engine-runners.ts:62`: the in-process cap derives from the resolved `task.max_depth` (default 1, as `engine.rs`).
                let max_depth = config["task"]["max_depth"].as_u64().and_then(|depth| u32::try_from(depth).ok()).unwrap_or(1);
                let mut runners = maho_omo_task::engine_runners::build_task_runners(maho_omo_task::engine_runners::TaskRunnerBuildOptions {
                    shared_parent_tools: Vec::new(), get_shared_parent_tools: Some(super::task_runners::live_parent_tools(weak, executor.clone())), max_depth,
                    create_session: super::task_session::factory_with_workpool_events(executor.clone(), parent.weak_accessor(), Some(workpool_events.clone())), parent_registry, rpc_options: process.clone(),
                    // omo.json `exclude_models` reaches every in-process and process child from here.
                    exclude_models: config["exclude_models"].as_array().map(|patterns| patterns.iter().filter_map(|pattern| pattern.as_str().map(str::to_owned)).collect()).unwrap_or_default(),
                    allowed_providers: Some(allowed_providers.clone()),
                });
                let host_assembly = super::task_host::HostAssembly { session_context: registration.lock().unwrap_or_else(std::sync::PoisonError::into_inner).profile.session_context.clone(), turns: Default::default(), runtime: executor.clone(), agent_dir: ctx.agent_dir.clone(), parent: parent.weak_accessor(), inherited_extensions, allowed_providers: Some(allowed_providers.clone()) };
                runners.process = super::task_host::select_runner(host_assembly.clone(), &config, runners.process);
                let registry: Arc<dyn senpi_task::host::SenpiModelRegistry> = Arc::new(Registry(ctx.model_registry.clone()));
                let routing_registry = registry.clone();
                let engine = {
                    let mut slot = engine_slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    let stale = slot.as_ref().is_none_or(|(cwd, retained, _)| *cwd != ctx.cwd || *retained != config);
                    if stale {
                        let engine = maho_omo_task::engine::compose_task_engine_with_live_config_and_local_child_limit(maho_omo_task::engine::ComposeTaskEngineDeps {
                            cwd: ctx.cwd.clone(), config: config.clone(), runners, actions: actions.clone(), coordinator: Some(coordinator.clone()),
                            resolve_registry: Arc::new(move || Some(registry.clone())),
                            host_transport: Some(super::host_transport::create_cli_host_transport_with_agent_dir(executor.clone(), Some(ctx.agent_dir.clone()))),
                        }, Some(Arc::new(super::task_host::HostRespawn { runner: Default::default(), assembly: host_assembly.clone(), settings: config.clone(), fallback: maho_omo_task::engine_runners::build_rpc_respawn_runner(process) })), live_config, local_child_limit);
                        *slot = Some((ctx.cwd.clone(), config, engine));
                    }
                    let Some((_, _, engine)) = slot.as_ref() else { return Err(ExtensionFailure::new("task engine slot empty after composition")); };
                    super::omo_mount::retained_engine(engine)
                };
                let handlers = {
                    let mut api = registration.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    // A memory reflection/facts child runs one short print turn inside its memory
                    // worktree; a host it warmed would outlive the run and keep recreating `.omo/`
                    // there after the orphan sweep removed it.
                    if !maho_omo_memory::index::is_memory_child_process(&environment) {
                        let role_context=api.profile.session_context.clone();
                        let warm_parent = parent.weak_accessor(); let id_parent = warm_parent.clone(); let cwd_parent = warm_parent.clone();
                        let records = engine.manager.clone(); let admission = host_assembly.clone();
                        maho_omo_task::host_prewarm::wire_host_prewarm(&mut api, Arc::new(maho_omo_task::host_prewarm::HostPrewarmEngine {
                            process_runner: Some(engine.config["task"]["process_runner"].as_str().unwrap_or("host").to_owned()),
                            default_execution_mode: engine.config["task"]["default_execution_mode"].as_str().map(str::to_owned),
                            host_shard_prewarm: engine.config["task"]["host_shard_prewarm"].as_str().map(str::to_owned),
                            resume_children: engine.config["task"]["resume_children"].as_bool(), reattach_on_reconcile: engine.config["task"]["reattach_on_reconcile"].as_bool(), residency_max_children: None,
                            platform: if cfg!(windows) {"win32"} else {std::env::consts::OS}.into(), state_dir: engine.store.state_dir().to_string_lossy().into_owned(),
                            session_role: Arc::new(move ||senpi_task::runners::rpc_host::session_role::read_session_role(&serde_json::json!({"sessionContext":role_context}), &maho_support::env_vars().collect())),
                            session_id: Arc::new(move ||id_parent().map(|session|session.session_id())), cwd: Arc::new(move ||cwd_parent().map(|session|session.cwd()).unwrap_or_default()),
                            host: Arc::new(super::task_host::PrewarmHost(host_assembly.clone())),
                            admit_task_store: Arc::new(move |_,store|admission.admit(store.into()).map_err(|error|eprintln!("host prewarm admission: {error}")).is_ok()),
                            list_records: Arc::new(move ||records.list(&senpi_task::manager::types::ListScope::All).into_iter().map(|entry|entry.record).collect()),
                            on_log: Arc::new(|message|eprintln!("{message}")), is_preview: Arc::new(|payload|matches!(payload, maho_ext_api::ExtensionEvent::BeforeAgentStart(event) if event.preview)),
                        }));
                    }
                    let ownership = senpi_task::team::liveness_ownership::TeamMemberOwnershipDeps {
                        state_dir: senpi_task::store::StateDirConfig { project_dir: ctx.cwd.clone(), task_state_dir: Some(engine.store.state_dir().into()) },
                        team_bounds: super::task_session::configured_team_bounds(&engine.config)?, load_runtime_state: None,
                    };
                    let manager = engine.manager.clone();
                    let stop_manager = manager.clone();
                    api.on(
                        maho_ext_api::EventKind::SessionStop,
                        Arc::new(move |_event, stop_ctx| {
                            let stop_manager = stop_manager.clone();
                            // The caller is the session this stop runs for, read from the stop's own context: the
                            // extension stays registered across a session switch, so an id captured at registration
                            // would name a session that is gone.
                            let stop_caller = stop_ctx.session_manager.session_id().to_owned();
                            Box::pin(async move {
                                let records = stop_manager
                                    .list(&senpi_task::manager::types::ListScope::ParentSession(stop_caller))
                                    .into_iter()
                                    .filter(|entry| entry.record.status == senpi_task::state::TaskStatus::Running || entry.record.status == senpi_task::state::TaskStatus::Pending)
                                    .map(|entry| entry.record.task_id)
                                    .collect::<Vec<_>>();
                                let mut answer = maho_ext_api::SessionStopOwnerAnswer::default();
                                for task_id in records {
                                    let outcome = stop_manager.cancel_task(
                                        &task_id,
                                        Some("Stopped by session stop"),
                                        senpi_task::steering::CancelOptions {
                                            abort: senpi_task::steering::CancelAbort::Request,
                                            expected_run_epoch: None,
                                        },
                                    );
                                    record_task_cancel(&mut answer, &task_id, outcome);
                                }
                                Ok(maho_ext_api::EventResult::SessionStop(answer))
                            })
                        }),
                    );
                    let tool_manager = manager.clone();
                    let tool_executor = tokio::runtime::Handle::current();
                    let spawn = senpi_task::tools::task::execute_spec::TaskToolDeps {
                        start: Some(Arc::new(move |spec, names| tool_manager.start_prepared(spec, |spec, plan, mode| {
                            let existing = spec.member_scoped_tools.as_deref().unwrap_or_default().iter().map(|tool| tool.name().to_owned()).collect();
                            let tools = tool_executor.block_on(super::kernel_tools_host::capture_requested_tools(
                                names.to_vec(), mode, spec.subagent_type.clone().or_else(|| plan.agent_type.clone()),
                                plan.tool_allowlist.clone(), plan.tool_denylist.clone(), existing,
                            )).map_err(|error| error.message)?;
                            spec.member_scoped_tools = Some(tools);
                            Ok(())
                        }))),
                        resolve_ancestry: Some(Arc::new(move |session| manager.list(&senpi_task::manager::types::ListScope::All).into_iter()
                            .find(|entry| entry.record.child_session_id.as_deref() == Some(session))
                            .map(|entry| senpi_task::tools::task::execute_spec::TaskAncestry { root_session_id: entry.record.root_session_id, depth: u64::from(entry.record.depth) }))),
                        // pin `task/index.ts:102` + `task-skill-loader.ts:31-47`: the loader's default resolves the
                        // packaged skill roots (`OMO_BUNDLED_SKILLS_DIR` override, then `skills-conditional`).
                        load_skills: Some(maho_omo_task::task_skill_loader::create_task_skill_loader(maho_omo_task::task_skill_loader::TaskSkillLoaderOptions {
                            home_dir: maho_core::config::home_dir().into(), agent_dir: maho_core::config::get_agent_dir().into(),
                            plugin_skills_dirs: None, env: Some(environment.clone()), logger: Some(shared.logger()),
                            load_settings: None,
                        })),
                        agents: engine.agents.iter().map(|(name, agent)| (name.clone(), senpi_task::tools::task::execute_spec::TaskAgentDefinition { execution_mode: agent.execution_mode.clone() })).collect(),
                        omo_config: senpi_task::tools::task::execute_spec::TaskOmoConfig {
                            agents: engine.config.get("agents").and_then(serde_json::Value::as_object).map(|agents| agents.iter().map(|(name, config)| {
                                (name.clone(), senpi_task::tools::task::execute_spec::TaskOmoAgentConfig {
                                    execution_mode: config.get("execution_mode").and_then(serde_json::Value::as_str).and_then(senpi_task::manager::execution_mode::ExecutionMode::parse),
                                })
                            }).collect()).unwrap_or_default(),
                            task: Some(senpi_task::tools::task::execute_spec::TaskOmoTaskConfig {
                                default_execution_mode: engine.config["task"]["default_execution_mode"].as_str().and_then(senpi_task::manager::execution_mode::ExecutionMode::parse),
                                isolation: task_omo_isolation_config(&engine.config),
                            }),
                        },
                    };
                    let team_ownership = senpi_task::team::liveness_ownership::TeamMemberOwnershipDeps {
                        state_dir: ownership.state_dir.clone(), team_bounds: ownership.team_bounds, load_runtime_state: None,
                    };
                    let member = senpi_task::team::member_extension::identity::is_team_member_process_from_env();
                    let sweep_env: std::collections::BTreeMap<String, String> = maho_support::env_vars().collect();
                    let packaged = lsp_daemon::paths::packaged_runtime_defaults();
                    let logger = shared.logger();
                    let info_log = logger.clone();
                    let warn_log = logger.clone();
                    let sweep = maho_omo_task::process_sweep::production_process_sweep_options(
                        sweep_env,
                        packaged,
                        Arc::new(move |m: &str| info_log.info(m, None)),
                        Arc::new(move |m: &str| warn_log.warn(m, None)),
                    );
                    if let Some(component) = maho_omo_task::component::TaskComponent::register_with_process_sweep(&mut api, engine, spawn, ownership, member, sweep)? {
                        maho_omo_task::model_routing_rpc::wire_model_routing_rpc(&mut api, super::task_runners::model_routing_rpc_deps(ctx.cwd.clone(), environment.clone(), routing_registry, &component.engine))?;
                        let mut workpools = senpi_task::workpool::engine::WorkpoolEngine::with_events(
                            component.engine.store.state_dir(), maho_omo_task::workpool_admission::from_engine(&component.engine),
                            workpool_events,
                        );
                        let aggregate_coordinator = coordinator.0.clone();
                        workpools.set_aggregate_port(Arc::new(move |message: senpi_task::workpool::aggregate::WorkpoolAggregateMessage, receipts: senpi_task::workpool::aggregate::WorkpoolAggregateReceipts| {
                            let ack = receipts.ack.clone();
                            let fail = receipts.fail.clone();
                            let accepted = aggregate_coordinator.enqueue(idle_injection::IdleInjection {
                                key: format!("workpool-aggregate:{}:{}", message.pool_id, message.generation),
                                source: idle_injection::IdleInjectionSource::WorkpoolAggregate,
                                custom_type: Some("workpool-aggregate".into()),
                                content: serde_json::to_string(&message.results).map_err(|error| error.to_string())?,
                                display: Some(false), passive: Some(false), details: Some({
                                    let mut details = serde_json::to_value(&message).map_err(|error| error.to_string())?;
                                    details["runRef"] = serde_json::json!({"kind": "workpool", "id": message.pool_id});
                                    details
                                }),
                                on_flushed: Some(ack), on_delivery_failed: Some(Arc::new(move |error| fail(Some(error.to_owned())))),
                            });
                            if !accepted { return Err("idle-injection coordinator retired on session shutdown; injection not delivered".into()); }
                            aggregate_coordinator.flush_soon();
                            Ok(())
                        }));
                        let workpools = Arc::new(tokio::sync::Mutex::new(workpools));
                        workpool_ref.set(Arc::downgrade(&workpools)).map_err(|_| ExtensionFailure::new("Workpool host already initialized"))?;
                        workpools.try_lock().map_err(|error| ExtensionFailure::new(error.to_string()))?.recover().map_err(|error| ExtensionFailure::new(error.to_string()))?;
                        let shutdown_pools = workpools.clone();
                        // Registered after the component (so a skipped component leaves no workpool host), but
                        // kept first in the shutdown chain so pools stop dispatching before task teardown.
                        api.registered.handlers.entry(maho_ext_api::EventKind::SessionShutdown).or_default().insert(0, Arc::new(move |_, _| {
                            let pools = shutdown_pools.clone();
                            Box::pin(async move {
                                pools.lock().await.dispose();
                                Ok(maho_ext_api::EventResult::None)
                            })
                        }));
                        maho_omo_task::workpool_tool::register_workpool_tool(&mut api, Arc::new(maho_omo_task::workpool_backend::NativeWorkpoolBackend {
                            engine: workpools.clone(),
                            resolve_kernel_tools: Arc::new(|names, spec| Box::pin(async move {
                                super::kernel_tools_host::capture_pool_tools(names, &spec).await
                            })),
                        }));
                        component.bind_eval_workpools(&mut api, workpools)?;
                        super::task_session::mount_team_runtime(&mut api, &component, team_ownership, actions.clone(), coordinator.clone())?;
                    }
                    let handlers = std::mem::take(&mut api.registered.handlers);
                    for (kind, handlers) in handlers {
                        for original in handlers {
                            let runtime = shared.clone();
                            api.on(kind, Arc::new(move |event, context| {
                                let original = original.clone(); let runtime = runtime.clone();
                                let mut context = context.clone(); runtime.bind(&mut context);
                                Box::pin(async move {
                                    let future = original(event, &context);
                                    runtime.first_poll_in_turn(future).await
                                })
                            }));
                        }
                    }
                    api.registered.handlers.get(&maho_ext_api::EventKind::SessionStart).cloned().unwrap_or_default()
                };
                registered.store(true, std::sync::atomic::Ordering::Release);
                let mut captured = shared.captured_tools();
                captured.extend(registration.lock().unwrap_or_else(std::sync::PoisonError::into_inner).registered.tools.iter().map(|tool| tool.definition.clone()));
                shared.capture_tools(captured);
                for handler in handlers { handler(event, ctx).await?; }
                Ok(maho_ext_api::EventResult::None)
            })
        }));
    }
}
/// The RESOLVED `task.isolation` block (enabled/backend/merge/apply) of the omo config, as the task
/// tool's `omoConfig.task.isolation` (omo-config-core `OmoTaskIsolationSchema`; the resolved config
/// already carries the schema defaults, so an absent key stays absent here).
#[cfg(feature = "omo")]
pub fn task_omo_isolation_config(
    config: &serde_json::Value,
) -> Option<senpi_task::tools::task::execute_spec::TaskOmoIsolationConfig> {
    let isolation = config.get("task")?.get("isolation")?;
    Some(
        senpi_task::tools::task::execute_spec::TaskOmoIsolationConfig {
            enabled: isolation
                .get("enabled")
                .and_then(serde_json::Value::as_bool),
            backend: isolation
                .get("backend")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            merge: isolation
                .get("merge")
                .and_then(serde_json::Value::as_str)
                .map(|merge| {
                    if merge == "branch" {
                        senpi_task::state::IsolationMergeMode::Branch
                    } else {
                        senpi_task::state::IsolationMergeMode::Patch
                    }
                }),
            apply: isolation.get("apply").and_then(serde_json::Value::as_bool),
        },
    )
}
#[cfg(feature = "omo")]
pub(super) struct TaskActions(pub(super) TaskParent);
#[cfg(feature = "omo")]
impl TaskActions {
    fn actions(&self) -> Result<Arc<dyn ExtensionActions>, ExtensionFailure> {
        self.0
            .get()
            .and_then(|parent| parent())
            .map(|parent| parent.extension_actions())
            .ok_or_else(|| ExtensionFailure::new("Task parent retired"))
    }
}
#[cfg(feature = "omo")]
impl ExtensionActions for TaskActions {
    fn send_message(
        &self,
        message: maho_ext_api::CustomMessage,
        options: maho_ext_api::SendMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        self.actions()?.send_message(message, options)
    }
    fn send_message_with_receipt(
        &self,
        message: maho_ext_api::CustomMessage,
        options: maho_ext_api::SendMessageOptions,
    ) -> Result<maho_ext_api::MessageDeliveryReceipt, ExtensionFailure> {
        self.actions()?.send_message_with_receipt(message, options)
    }
    fn send_user_message(
        &self,
        content: maho_ext_api::UserMessageContent,
        options: maho_ext_api::SendUserMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        self.actions()?.send_user_message(content, options)
    }
    fn append_entry(
        &self,
        kind: &str,
        data: Option<maho_ext_api::JsonValue>,
    ) -> Result<(), ExtensionFailure> {
        self.actions()?.append_entry(kind, data)
    }
    fn get_all_tools(&self) -> Result<Vec<maho_ext_api::ToolInfo>, ExtensionFailure> {
        self.actions()?.get_all_tools()
    }
    fn excluded_tool_names(&self) -> Result<Vec<String>, ExtensionFailure> {
        self.actions()?.excluded_tool_names()
    }
}
struct Codemode {
    parent: TaskParent,
}
struct Images;
impl maho_codemode::tool::image_resize::EvalImageSdk for Images {
    fn resize_image<'a>(
        &'a self,
        bytes: Vec<u8>,
        mime: &'a str,
        max_bytes: Option<usize>,
    ) -> maho_codemode::tool::image_resize::ImageFuture<
        'a,
        Option<maho_codemode::tool::image_resize::ResizedImage>,
    > {
        Box::pin(async move {
            // senpi `resizeEvalImage`: `resizeImage()` returning null keeps the original image with
            // no note, and the only note is `formatDimensionNote(resized)`.
            let mut resize = super::super::utils::image_resize::ImageResizeOptions::default();
            if let Some(max_bytes) = max_bytes {
                resize.max_bytes = max_bytes as f64;
            }
            let Some(resized) =
                super::super::utils::image_resize::resize_image(&bytes, mime, resize).await
            else {
                return Ok(None);
            };
            let dimension_note = super::super::utils::image_resize::format_dimension_note(&resized)
                .unwrap_or_default();
            Ok(Some(maho_codemode::tool::image_resize::ResizedImage {
                data: resized.data,
                mime_type: resized.mime_type,
                dimension_note,
            }))
        })
    }
    fn convert_to_png<'a>(
        &'a self,
        data: &'a str,
        mime_type: &'a str,
    ) -> maho_codemode::tool::image_resize::ImageFuture<
        'a,
        Option<maho_codemode::tool::image_resize::EvalImageContent>,
    > {
        Box::pin(async move {
            Ok(
                super::super::utils::image_convert::convert_to_png(data, mime_type).map(|image| {
                    maho_codemode::tool::image_resize::EvalImageContent {
                        data: image.data,
                        mime_type: image.mime_type,
                    }
                }),
            )
        })
    }
}
impl Extension for Codemode {
    fn register(&self, api: &mut maho_ext_api::ExtensionApi) {
        let env_passthrough = self
            .parent
            .get()
            .and_then(|p| p())
            .map(|s| s.with_settings_manager(|m| m.get_bash_env_scrub_passthrough()))
            .unwrap_or_else(|| {
                maho_core::settings_manager::SettingsManager::create(
                    &api.registered.registration_cwd.to_string_lossy(),
                    &maho_core::config::get_agent_dir(),
                    &maho_core::config::home_dir(),
                    true,
                )
                .get_bash_env_scrub_passthrough()
            });
        if let Err(error) = maho_codemode::register(
            api,
            maho_codemode::CodemodeExtensionOptions {
                image_sdk: Arc::new(Images),
                complete: Arc::new(|request, context| {
                    Box::pin(super::codemode_services::complete(request, context))
                }),
                home_dir: maho_core::config::home_dir().into(),
                environment: maho_support::env_vars().collect(),
                js_runtime: maho_codemode::extension::runtime_info::probe_js_runtime_info(
                    &maho_support::env_vars().collect(),
                ),
                env_passthrough,
                kernel_shell_windows: None,
                kernel_shell_is_file: None,
            },
        ) {
            std::panic::panic_any(error);
        }
    }
}
impl RuntimeActions {
    fn actions(&self) -> Result<Arc<dyn ExtensionActions>, ExtensionFailure> {
        self.0.message_actions()
    }
}
impl ExtensionActions for RuntimeActions {
    fn send_message(
        &self,
        message: maho_ext_api::CustomMessage,
        options: maho_ext_api::SendMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        self.actions()?.send_message(message, options)
    }
    fn send_message_with_receipt(
        &self,
        message: maho_ext_api::CustomMessage,
        options: maho_ext_api::SendMessageOptions,
    ) -> Result<maho_ext_api::MessageDeliveryReceipt, ExtensionFailure> {
        self.actions()?.send_message_with_receipt(message, options)
    }
    fn send_user_message(
        &self,
        content: maho_ext_api::UserMessageContent,
        options: maho_ext_api::SendUserMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        self.actions()?.send_user_message(content, options)
    }
    fn append_entry(
        &self,
        kind: &str,
        data: Option<maho_ext_api::JsonValue>,
    ) -> Result<(), ExtensionFailure> {
        self.actions()?.append_entry(kind, data)
    }
    fn get_all_tools(&self) -> Result<Vec<maho_ext_api::ToolInfo>, ExtensionFailure> {
        self.actions()?.get_all_tools()
    }
    fn excluded_tool_names(&self) -> Result<Vec<String>, ExtensionFailure> {
        self.actions()?.excluded_tool_names()
    }
}
struct ToolSearch {
    mcp_native_enabled: Arc<dyn Fn() -> bool + Send + Sync>,
    service: Arc<std::sync::Mutex<Option<super::tool_search::SharedToolSearchService>>>,
}
impl Extension for ToolSearch {
    fn register(&self, api: &mut maho_ext_api::ExtensionApi) {
        // Create the ONE shared tool-search service and publish it for the MCP factory, so the
        // tool_search tool, the MCP catalog feed, the native gate and the adapter all read it.
        let service = maho_ext_tool_search::service::ToolSearchService::new(
            api.runtime.clone(),
            Arc::new(RuntimeActions(api.runtime.clone())),
        );
        let handles = service.registration_handles();
        let service = Arc::new(tokio::sync::Mutex::new(service));
        let extension = maho_ext_tool_search::index::ToolSearchExtension {
            actions: Arc::new(RuntimeActions(api.runtime.clone())),
            mcp_native_enabled: self.mcp_native_enabled.clone(),
        };
        if let Err(error) = extension.register_with_service(api, service.clone(), handles) {
            std::panic::panic_any(error);
        }
        *self
            .service
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(service);
    }
}
struct Mcp {
    gate: Arc<std::sync::Mutex<Option<maho_ext_mcp::service::McpNativeToolSearchGate>>>,
    tool_search: Arc<std::sync::Mutex<Option<super::tool_search::SharedToolSearchService>>>,
    /// The host's registry, or one this factory keeps for every runtime it registers (each
    /// session replacement registers the extension again).
    registry: Arc<maho_ext_mcp::host_registry::HostMcpRegistry>,
    /// No host registry was passed, so the sessions of this factory own `registry`.
    session_owned: bool,
}
/// Upstream `shouldDisposeMcpService`: only a quit or a reload ends the factory-owned registry.
fn registry_ends_with(event: &maho_ext_api::ExtensionEvent) -> bool {
    matches!(
        event,
        maho_ext_api::ExtensionEvent::SessionShutdown(shutdown)
            if matches!(
                shutdown.reason,
                maho_ext_api::SessionReason::Quit | maho_ext_api::SessionReason::Reload
            )
    )
}
/// Distinct lease owner per session service on a host-shared registry (senpi passes the
/// `McpService` instance itself as the owner).
static NEXT_MCP_OWNER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
impl Extension for Mcp {
    fn register(&self, api: &mut maho_ext_api::ExtensionApi) {
        let tool_search = self
            .tool_search
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let owner = NEXT_MCP_OWNER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let registry = self.registry.clone();
        let extension = maho_ext_mcp::index::McpExtension {
            registry: registry.clone(),
            owner,
            tool_search,
        };
        let service = extension.register_with_service(api);
        // A host-shared registry outlives every session: the service's own shutdown detaches this
        // owner's leases. The factory's own registry is torn down when its sessions end (quit) or the
        // runtime reloads, as upstream `shouldDisposeMcpService` disposes its service. A new, resumed
        // or forked session re-attaches to the connections the replaced one released, as upstream's
        // process-wide service keeps them, instead of closing and reconnecting every server.
        if self.session_owned {
            api.on(
                maho_ext_api::EventKind::SessionShutdown,
                Arc::new(move |event, _| {
                    let registry = registry.clone();
                    let dispose = registry_ends_with(event);
                    Box::pin(async move {
                        if dispose {
                            registry.dispose().await.map_err(|error| {
                                maho_ext_api::ExtensionFailure::new(error.to_string())
                            })?;
                        }
                        Ok(maho_ext_api::EventResult::None)
                    })
                }),
            );
        }
        if let Ok(service) = service.try_lock() {
            *self
                .gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(service.native_tool_search_gate());
        }
    }
}
struct Todo(
    tokio::sync::mpsc::UnboundedSender<maho_interactive::interactive_extension_ui::UiRequest>,
);
impl Extension for Todo {
    fn register(&self, api: &mut maho_ext_api::ExtensionApi) {
        let ui_requests = self.0.clone();
        maho_ext_todotools::index::NativeTodotoolsExtension {
            actions: Arc::new(RuntimeActions(api.runtime.clone())),
            widget_sender: self.0.clone(),
            copy_markdown: Arc::new(move |text| {
                let ui_requests = ui_requests.clone();
                Box::pin(async move {
                    super::super::utils::clipboard::copy_text(&text)
                        .await
                        .and_then(|copy| {
                            maho_interactive::interactive_extension_ui::hand_copy_to_terminal(
                                &copy,
                                &ui_requests,
                            )
                        })
                        .map_err(ExtensionFailure::new)
                })
            }),
        }
        .register(api);
    }
}

#[cfg(test)]
mod mcp_registry_tests {
    use maho_ext_api::{ExtensionEvent, SessionReason, SessionShutdownEvent};
    use maho_ext_mcp::{
        config_schema::McpServerConfig, connection::ServerConnection, log::McpLogger,
    };
    use std::sync::{Arc, Mutex};

    fn shutdown(reason: SessionReason) -> ExtensionEvent {
        ExtensionEvent::SessionShutdown(SessionShutdownEvent {
            reason,
            target_session_file: None,
            signal: None,
            closed: false,
        })
    }

    /// Attaches one connection that no runtime owns, so only a registry dispose removes it.
    fn connect(binding: &super::McpRegistryBinding, dir: &std::path::Path) {
        binding
            .registry
            .attach(
                "key",
                u64::MAX,
                || {
                    ServerConnection::new(
                        "server",
                        McpServerConfig::default(),
                        None,
                        Arc::new(Mutex::new(
                            McpLogger::new("server", dir, None).expect("logger"),
                        )),
                    )
                },
                false,
            )
            .unwrap();
    }

    /// The reloading factory over `binding`, with the widget channel's receiver the caller keeps open.
    fn runtime_factory(
        binding: &super::McpRegistryBinding,
    ) -> (
        maho_ext_host::runner::RuntimeFactory,
        tokio::sync::mpsc::UnboundedReceiver<maho_interactive::interactive_extension_ui::UiRequest>,
    ) {
        let (widget_sender, widget_requests) = tokio::sync::mpsc::unbounded_channel();
        let factory = super::reloading_runtime_factory(
            widget_sender,
            Arc::new(std::sync::OnceLock::new()),
            binding.clone(),
            Vec::new(),
            super::ExtensionSwitches {
                no_extensions: true,
                ..Default::default()
            },
            maho_ext_api::ExtensionSessionProfile::default(),
        );
        (factory, widget_requests)
    }

    fn context(root: &std::path::Path) -> maho_ext_api::ExtensionContext {
        crate::cli::project_trust::project_trust_extension_context_with(
            &root.to_string_lossy(),
            &root.join("agent").to_string_lossy(),
            maho_core::project_trust::AppMode::Interactive,
            Arc::new(crate::cli::project_trust::ProjectTrustUi {
                mode: maho_core::project_trust::AppMode::Interactive,
                has_ui: false,
                select: Arc::new(|_: &str, _: &[String]| None),
                input: Arc::new(|_: &str, _: Option<&str>| None),
            }),
            false,
        )
    }

    /// Upstream keeps its process-wide MCP service across a new, resumed or forked session and
    /// disposes it only on quit or reload. Every runtime a session replacement rebuilds through the
    /// reloading factory leases from the one registry the factory was given, and quit disposes it.
    #[tokio::test]
    async fn session_replacements_keep_one_registry_that_quit_disposes() {
        let root = tempfile::tempdir().expect("project dir");
        let binding = super::McpRegistryBinding::session_owned();
        connect(&binding, root.path());
        let (factory, _widget_requests) = runtime_factory(&binding);
        let mut runner = factory(context(root.path()))
            .await
            .expect("startup runtime");
        runner.set_runtime_factory(factory.clone());
        for reason in [
            SessionReason::New,
            SessionReason::Resume,
            SessionReason::Fork,
        ] {
            runner.emit(shutdown(reason)).await.expect("shutdown");
            assert_eq!(binding.registry.size(), 1, "{reason:?} keeps the registry");
            runner = runner
                .recreate_with_context(context(root.path()))
                .await
                .expect("replacement runtime");
        }
        runner
            .emit(shutdown(SessionReason::Quit))
            .await
            .expect("quit");
        assert_eq!(
            binding.registry.size(),
            0,
            "the replacement runtime's quit disposes the same registry"
        );
    }

    /// A reload disposes the factory's registry, and the runtime it rebuilds leases from that same
    /// registry again: a connection attached after the reload is the one the rebuilt runtime's
    /// quit closes.
    #[tokio::test]
    async fn a_reloaded_runtime_keeps_leasing_from_the_registry_its_reload_disposed() {
        let root = tempfile::tempdir().expect("project dir");
        let binding = super::McpRegistryBinding::session_owned();
        connect(&binding, root.path());
        let (factory, _widget_requests) = runtime_factory(&binding);
        let mut runner = factory(context(root.path()))
            .await
            .expect("startup runtime");
        runner.set_runtime_factory(factory.clone());
        runner
            .emit(shutdown(SessionReason::Reload))
            .await
            .expect("reload");
        assert_eq!(binding.registry.size(), 0, "reload disposes the registry");
        let mut runner = runner
            .recreate_with_context(context(root.path()))
            .await
            .expect("reloaded runtime");
        connect(&binding, root.path());
        assert_eq!(
            binding.registry.size(),
            1,
            "the disposed registry accepts connections again"
        );
        runner
            .emit(shutdown(SessionReason::Quit))
            .await
            .expect("quit");
        assert_eq!(
            binding.registry.size(),
            0,
            "the reloaded runtime's quit disposes the same registry"
        );
    }

    /// senpi `resource-loader` `mcpRegistry`: a host-shared registry outlives every session of the
    /// runtime leasing from it, so neither a quit nor a reload disposes it.
    #[tokio::test]
    async fn quit_and_reload_leave_a_host_shared_registry_open() {
        let root = tempfile::tempdir().expect("project dir");
        let binding = super::McpRegistryBinding::host_shared(Arc::default());
        connect(&binding, root.path());
        let (factory, _widget_requests) = runtime_factory(&binding);
        for reason in [SessionReason::Reload, SessionReason::Quit] {
            let mut runner = factory(context(root.path())).await.expect("runtime");
            runner.emit(shutdown(reason)).await.expect("shutdown");
            assert_eq!(
                binding.registry.size(),
                1,
                "{reason:?} keeps the host registry"
            );
        }
    }

    #[test]
    fn only_quit_and_reload_end_the_factory_registry() {
        for (reason, ends) in [
            (SessionReason::Startup, false),
            (SessionReason::New, false),
            (SessionReason::Resume, false),
            (SessionReason::Fork, false),
            (SessionReason::Quit, true),
            (SessionReason::Reload, true),
        ] {
            assert_eq!(
                super::registry_ends_with(&shutdown(reason)),
                ends,
                "{reason:?}"
            );
        }
    }
}

#[cfg(all(test, feature = "omo"))]
mod local_child_limit_tests {
    use super::omomeow_local_child_limit;
    use std::collections::BTreeMap;

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn only_gateway_worker_markers_enable_the_local_child_limit() {
        assert_eq!(omomeow_local_child_limit(&env(&[])), None);
        assert_eq!(omomeow_local_child_limit(&env(&[("HOME", "/tmp")])), None);
        assert_eq!(
            omomeow_local_child_limit(&env(&[("OMOMEOW_TASK_ID", "")])),
            None
        );
        assert_eq!(
            omomeow_local_child_limit(&env(&[("OMOMEOW_TASK_ID", "task-1")])),
            Some(3)
        );
        assert_eq!(
            omomeow_local_child_limit(&env(&[("OMOMEOW_FLEET_RUN", "fleet-1")])),
            Some(3)
        );
    }
}

#[cfg(all(test, not(feature = "omo")))]
mod mit_tests {
    #[tokio::test]
    async fn mit_keyword_config_controls_directive_in_a_native_prompt() {
        use maho_test_support::faux::{FauxResponse, FauxScript};
        use maho_test_support::faux_session::FauxSession;
        use std::fs;

        let home = tempfile::tempdir().expect("isolated config home");
        let dir = home.path().join(".omo");
        fs::create_dir(&dir).expect("create config directory");
        let env: maho_config::Env =
            [("HOME".into(), home.path().to_string_lossy().into_owned())].into();
        for (list, expected) in [("[\"ultrawork\"]", true), ("[]", false)] {
            fs::write(
                dir.join("omo.jsonc"),
                format!(r#"{{"[native]":{{"keyword_detector":{{"enabled_expansions":{list}}}}}}}"#),
            )
            .expect("write native keyword policy");
            let result = FauxSession::new(FauxScript {
                name: "keyword-policy".into(),
                prompt: "ulw review the session export".into(),
                responses: vec![FauxResponse {
                    content: "Done.".into(),
                    stop_reason: "stop".into(),
                }],
            })
            .with_native_extension(super::mit_keyword_factory(env.clone()))
            .run_native()
            .await
            .expect("run the native keyword prompt");
            let messages = result["messages"].as_array().expect("session messages");
            assert!(
                messages
                    .iter()
                    .any(|message| message["role"] == "assistant")
            );
            assert_eq!(
                messages.iter().any(|message| {
                    message["customType"] == maho_ultrawork::DIRECTIVE_MESSAGE_TYPE
                }),
                expected,
                "allowlist {list}"
            );
        }
    }

    #[test]
    fn mit_profile_mounts_the_mit_extensions_in_order() {
        let paths: Vec<String> = super::mit_config_factories(false)
            .into_iter()
            .map(|factory| factory.path)
            .collect();
        assert_eq!(
            paths,
            [
                "<builtin:config-notices>",
                "<builtin:config-hot-reload>",
                "<builtin:model-profile>",
                "<builtin:format>",
                "<builtin:lsp>",
                "<builtin:task>",
                "<builtin:workpool>",
                "<builtin:memory>",
                "<builtin:browser>",
                "<builtin:telemetry>",
                "<builtin:git>",
                "<builtin:skills>",
                "<builtin:ultrawork>",
                "<builtin:mcp-builtins>",
                "<builtin:git-bash>",
                "<builtin:ast-grep>",
                "<builtin:gateway>",
                "<builtin:context-files>",
                "<builtin:approval-gates>",
                "<builtin:side-panel>",
                "<builtin:feedback>",
                "<builtin:x-search>",
                "<builtin:eni>"
            ]
        );
    }

    /// Issue #36: the denylist turns the memory engine off, and an allowlist that does not name it
    /// still does not.
    #[test]
    fn the_denylist_turns_the_memory_engine_off() {
        let disabled = super::BuiltinExtensionSelection {
            enabled: None,
            disabled: vec!["memory".into()],
        };
        assert!(!disabled.is_active("memory"));
        assert!(disabled.is_active("task"));
        let allowlist = super::BuiltinExtensionSelection {
            enabled: Some(vec!["task".into()]),
            disabled: Vec::new(),
        };
        assert!(
            allowlist.is_active("memory"),
            "an allowlist that does not name memory keeps it"
        );
        let both = super::BuiltinExtensionSelection {
            enabled: Some(vec!["memory".into()]),
            disabled: vec!["memory".into()],
        };
        assert!(!both.is_active("memory"));
    }

    /// Issues #36 and #38: each switch leaves out exactly its own builtins, `--no-extensions` keeps
    /// them all, and the two new switches reach the sessions this one starts.
    #[tokio::test]
    async fn the_memory_and_mcp_switches_unmount_their_builtins_and_are_inherited() {
        let (widget_sender, _widget_requests) = tokio::sync::mpsc::unbounded_channel();
        let mut all = super::factories(widget_sender, std::sync::Arc::default());
        all.extend(super::async_factories(super::mit_config_factories(false)));
        let memory = ["<builtin:memory>"];
        let mcp = [
            "<builtin:mcp>",
            "<builtin:mcp-builtins>",
            "<builtin:ast-grep>",
            "<builtin:git-bash>",
        ];
        let paths = |factories: &[super::NativeAsyncExtensionFactory]| {
            factories
                .iter()
                .map(|factory| factory.path.clone())
                .collect::<Vec<_>>()
        };
        let before = paths(&all);
        for path in memory.iter().chain(&mcp) {
            assert!(
                before.iter().any(|known| known == path),
                "{path} is mounted"
            );
        }
        for (switches, removed) in [
            (
                super::ExtensionSwitches {
                    no_extensions: true,
                    ..Default::default()
                },
                Vec::new(),
            ),
            (
                super::ExtensionSwitches {
                    no_memory: true,
                    ..Default::default()
                },
                memory.to_vec(),
            ),
            (
                super::ExtensionSwitches {
                    no_mcp: true,
                    ..Default::default()
                },
                mcp.to_vec(),
            ),
        ] {
            let mut kept = all.clone();
            super::apply_builtin_switches(&mut kept, switches);
            let after = paths(&kept);
            let gone: Vec<_> = before
                .iter()
                .map(String::as_str)
                .filter(|path| !after.iter().any(|kept| kept == path))
                .collect();
            let mut removed = removed;
            removed.sort_unstable_by_key(|path| before.iter().position(|known| known == path));
            assert_eq!(gone, removed, "{switches:?}");
            // Only the factory the switches added is loaded: it hands them on.
            let added: Vec<_> = kept
                .into_iter()
                .filter(|factory| !before.contains(&factory.path))
                .collect();
            let loaded = maho_ext_host::loader::load_extensions_async(
                added,
                std::path::Path::new("."),
                Default::default(),
            )
            .await;
            let inherited = maho_ext_api::ChildPermissions::read(&loaded.runtime).expect("live");
            assert_eq!(
                (inherited.no_memory, inherited.no_mcp),
                (switches.no_memory, switches.no_mcp)
            );
        }
    }

    /// A builtin registered after `inherited-switches` sees the flags at its own `SessionStart`:
    /// the switch extension is spliced in front of every builtin factory.
    struct LeadingObserver(
        std::sync::Arc<std::sync::Mutex<Option<maho_ext_api::ChildPermissions>>>,
    );
    impl maho_ext_api::Extension for LeadingObserver {
        fn register(&self, api: &mut maho_ext_api::ExtensionApi) {
            let runtime = api.runtime.clone();
            let observed = self.0.clone();
            api.on(
                maho_ext_api::EventKind::SessionStart,
                std::sync::Arc::new(move |_, _| {
                    let runtime = runtime.clone();
                    let observed = observed.clone();
                    Box::pin(async move {
                        *observed
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            maho_ext_api::ChildPermissions::read(&runtime).ok();
                        Ok(maho_ext_api::EventResult::None)
                    })
                }),
            );
        }
    }

    #[tokio::test]
    async fn a_leading_builtin_observes_the_inherited_switches_at_session_start() {
        use maho_core::project_trust::AppMode::Print;
        let observed = std::sync::Arc::new(std::sync::Mutex::new(None));
        let mut factories = super::async_factories(vec![super::factory(
            "leading-observer",
            LeadingObserver(observed.clone()),
        )]);
        super::apply_builtin_switches(
            &mut factories,
            super::ExtensionSwitches {
                no_memory: true,
                no_mcp: true,
                ..Default::default()
            },
        );
        assert_eq!(
            factories.first().map(|factory| factory.path.as_str()),
            Some("<builtin:inherited-switches>")
        );
        let context = crate::cli::project_trust::project_trust_extension_context_with(
            ".",
            ".",
            Print,
            std::sync::Arc::new(crate::cli::project_trust::ProjectTrustUi {
                mode: Print,
                has_ui: false,
                select: std::sync::Arc::new(|_: &str, _: &[String]| None),
                input: std::sync::Arc::new(|_: &str, _: Option<&str>| None),
            }),
            false,
        );
        let mut runner = maho_ext_host::runner::ExtensionRunner::from_async_factories(
            factories,
            context,
            maho_ext_api::ExtensionSessionProfile::default(),
        )
        .await
        .expect("runner");
        runner
            .emit(maho_ext_api::ExtensionEvent::SessionStart(
                maho_ext_api::SessionStartEvent {
                    sizes_only: false,
                    reason: maho_ext_api::SessionReason::Startup,
                    initial_model_provenance: None,
                    previous_session_file: None,
                    attended: None,
                },
            ))
            .await
            .expect("session start");
        let read = observed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .expect("the leading builtin observed the switches");
        assert!(read.no_memory && read.no_mcp);
    }
}
