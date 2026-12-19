use maho_ext_api::{
    AgentToolResult, ExecuteToolError, ExecuteToolOptions, ExtensionApi, ExtensionFailure,
    JsonValue, ToolContext,
};

const TOP_LEVEL_ONLY_TOOL_REFUSALS: [(&str, &str); 1] = [(
    "show_html_page",
    "show_html_page cannot run inside eval: a page shown from a cell never reaches the reader. Build the HTML in the cell if you like, then call show_html_page directly as its own tool call.",
)];

pub fn top_level_only_tool_refusal(tool_name: &str) -> Option<&'static str> {
    TOP_LEVEL_ONLY_TOOL_REFUSALS
        .iter()
        .find_map(|(name, refusal)| (*name == tool_name).then_some(*refusal))
}

pub async fn execute_tool(
    api: &ExtensionApi,
    tool_name: &str,
    params: JsonValue,
    mut options: ExecuteToolOptions,
) -> Result<AgentToolResult, ExecuteToolError> {
    if let Some(refusal) = top_level_only_tool_refusal(tool_name) {
        return Err(ExecuteToolError {
            code: maho_ext_api::ExecuteToolErrorCode::Blocked,
            tool_name: tool_name.into(),
            message: refusal.into(),
            active_tools: Vec::new(),
        });
    }
    options.activate_inactive_tool = Some(true);
    api.execute_tool(tool_name, params, options).await
}

pub fn is_tool_available(
    api: &ExtensionApi,
    name: &str,
    active_tools: Option<&[String]>,
) -> Result<bool, ExtensionFailure> {
    match active_tools {
        Some(tools) => Ok(tools.iter().any(|tool| tool == name)),
        None => Ok(reachable_tools_of(api)?.iter().any(|tool| tool == name)),
    }
}

/// senpi `reachableToolNames(pi)` (senpi#6276): the active tools plus the eval-exposed ones. The registry is
/// read best-effort, as upstream's `registeredTools`: an unreadable one adds nothing.
pub fn reachable_tools_of(api: &ExtensionApi) -> Result<Vec<String>, ExtensionFailure> {
    let active = api.get_active_tools()?;
    let all = api
        .get_all_tools()
        .unwrap_or_default()
        .into_iter()
        .map(crate::bridges::schema_bridge::EvalSchemaToolInfo::from)
        .collect::<Vec<_>>();
    Ok(super::reachable_tools::reachable_tool_names(&active, &all))
}

pub fn enabled_languages_from(
    settings: &crate::config::settings::CodemodeSettings,
    available: bool,
) -> crate::config::settings::Languages {
    crate::config::settings::Languages {
        js: settings.languages.js && available,
    }
}

pub fn session_id_from(event: &JsonValue) -> String {
    event
        .get("sessionId")
        .and_then(JsonValue::as_str)
        .map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_owned)
}

pub struct RuntimeExecuteTool {
    pub api: std::sync::Arc<ExtensionApi>,
    pub active_tools: Vec<String>,
}

impl crate::bridges::output_bridge::OutputExecuteTool for RuntimeExecuteTool {
    fn is_tool_available(&self, name: &str) -> Option<bool> {
        Some(self.active_tools.iter().any(|tool| tool == name))
    }

    fn execute_tool<'a>(
        &'a self,
        name: &'a str,
        params: JsonValue,
        options: ExecuteToolOptions,
    ) -> maho_ext_api::ExecuteToolFuture<'a> {
        Box::pin(execute_tool(&self.api, name, params, options))
    }
}

pub struct RuntimePreparationOptions<'a> {
    pub cwd: &'a std::path::Path,
    pub home_dir: &'a std::path::Path,
    pub environment: &'a crate::config::settings::Environment,
    pub event: &'a JsonValue,
    pub session_file: Option<&'a std::path::Path>,
    pub js_runtime: crate::tool::types::EvalRuntimeInfo,
    /// senpi codemode `projectTrusted`: the session's decided trust. `false` keeps the project's
    /// `codemode.json` unread.
    pub project_trusted: bool,
}

pub struct PreparedRuntime {
    pub session_id: String,
    pub cwd: std::path::PathBuf,
    pub parallel_pool_width: u64,
    pub enabled_languages: crate::config::settings::Languages,
    pub runtimes: Vec<(
        crate::tool::types::EvalLanguage,
        crate::tool::types::EvalRuntimeInfo,
    )>,
    pub settings: crate::config::settings::CodemodeSettings,
    pub artifacts: crate::output::output_meta::SessionArtifactsDir,
    /// What was wrong with the codemode settings files, for [`report_settings_problems`].
    pub warnings: Vec<String>,
}

pub async fn prepare_runtime(
    options: RuntimePreparationOptions<'_>,
    detector: &mut crate::interpreters::detect::InterpreterDetector,
) -> Result<PreparedRuntime, std::io::Error> {
    use crate::config::settings::{load_codemode_settings_for_project, resolve_enabled_languages};
    let loaded =
        load_codemode_settings_for_project(options.cwd, options.home_dir, options.project_trusted)
            .await?;
    let warnings = loaded.warnings;
    let mut settings = loaded.settings;
    settings.languages = resolve_enabled_languages(&settings, options.environment);
    // senpi#8110: session start spawns no `--version` probe; it only resolves the kernel command.
    let detection = detector.peek(crate::tool::types::EvalLanguage::Js);
    let detected = matches!(
        &detection,
        crate::interpreters::detect::InterpreterDetection::Detected { .. }
    );
    let enabled_languages = enabled_languages_from(&settings, detected);
    let artifacts =
        crate::output::output_meta::resolve_session_artifacts_dir(options.session_file)?;
    let configured_width = settings.parallel_pool_width;
    let parallel_pool_width = if configured_width.is_finite() {
        configured_width.trunc().max(1.0) as u64
    } else {
        1
    };
    let runtimes = vec![(crate::tool::types::EvalLanguage::Js, options.js_runtime)];
    Ok(PreparedRuntime {
        session_id: session_id_from(options.event),
        cwd: options.cwd.into(),
        parallel_pool_width,
        enabled_languages,
        runtimes,
        settings,
        artifacts,
        warnings,
    })
}

/// Tells the user about problems in the codemode settings (senpi `reportSettingsProblems`): a
/// warning notification when there is a UI, otherwise a diagnostic line, one for each problem.
pub fn report_settings_problems(
    has_ui: bool,
    notify: &dyn Fn(&str),
    log: &dyn Fn(&str),
    problems: &[String],
) {
    for problem in problems {
        let line = format!("[senpi-codemode] {problem}");
        if has_ui {
            notify(&line);
        } else {
            log(&line);
        }
    }
}

pub struct RuntimeHostOptions {
    pub executor: std::sync::Arc<dyn crate::bridges::output_bridge::OutputExecuteTool>,
    pub active_tools: Vec<String>,
    pub list_tools: Option<crate::bridges::schema_bridge::EvalToolCatalog>,
    pub complete: crate::bridge::http_server::BridgeCompletionHandler,
    pub session_env: crate::kernels::session_env::SessionEnvironment,
}

pub struct SessionRuntime {
    pub session_id: String,
    pub cwd: std::path::PathBuf,
    pub parallel_pool_width: u64,
    pub manager: std::sync::Arc<super::session_manager::CodemodeSessionManager>,
    pub enabled_languages: crate::config::settings::Languages,
    pub runtimes: Vec<(
        crate::tool::types::EvalLanguage,
        crate::tool::types::EvalRuntimeInfo,
    )>,
    pub settings: crate::config::settings::CodemodeSettings,
    pub artifacts_dir: std::path::PathBuf,
    pub executor: std::sync::Arc<dyn crate::bridges::output_bridge::OutputExecuteTool>,
    pub spawns: bool,
}

pub async fn create_runtime(
    prepared: PreparedRuntime,
    host: RuntimeHostOptions,
) -> Result<SessionRuntime, std::io::Error> {
    create_runtime_with_factory(
        prepared,
        host,
        super::session_manager::CodemodeSessionManager::start,
    )
    .await
}

pub async fn create_runtime_with_factory<F, Fut>(
    prepared: PreparedRuntime,
    host: RuntimeHostOptions,
    create: F,
) -> Result<SessionRuntime, std::io::Error>
where
    F: FnOnce(super::session_manager::CreateCodemodeSessionManagerOptions) -> Fut,
    Fut: std::future::Future<
            Output = Result<super::session_manager::CodemodeSessionManager, std::io::Error>,
        >,
{
    let spawns = host
        .active_tools
        .iter()
        .any(|name| name == &prepared.settings.task_tools.task);
    let manager = create(
        super::session_manager::CreateCodemodeSessionManagerOptions {
            session_id: prepared.session_id.clone(),
            cwd: prepared.cwd.clone(),
            settings: prepared.settings.clone(),
            local_roots: None,
            artifacts_dir: Some(prepared.artifacts.dir.clone()),
            session_env: Some(host.session_env),
            executor: host.executor.clone(),
            list_tools: host.list_tools,
            complete: host.complete,
        },
    )
    .await?;
    Ok(SessionRuntime {
        session_id: prepared.session_id,
        cwd: prepared.cwd,
        parallel_pool_width: prepared.parallel_pool_width,
        manager: std::sync::Arc::new(manager),
        enabled_languages: prepared.enabled_languages,
        runtimes: prepared.runtimes,
        settings: prepared.settings,
        artifacts_dir: prepared.artifacts.dir,
        executor: host.executor,
        spawns,
    })
}

/// Plain-session-env host builder. Extension callers with an `ExtensionContext` must use
/// [`runtime_host_from_api_with_env`] with `session_environment_from_extension_context` so the
/// kernel shell entry (senpi#3989) reaches the cells; this one exists only for generic
/// `ToolContext` hosts. Grep-confirmed callers: none besides this delegation.
#[deprecated(
    since = "0.0.0",
    note = "use runtime_host_from_api_with_env with session_environment_from_extension_context for ExtensionContext callers"
)]
pub fn runtime_host_from_api(
    api: std::sync::Arc<ExtensionApi>,
    context: &dyn ToolContext,
    complete: crate::bridge::http_server::BridgeCompletionHandler,
) -> Result<RuntimeHostOptions, ExtensionFailure> {
    runtime_host_from_api_with_env(
        api,
        complete,
        crate::kernels::session_env::session_environment_from_context(context),
    )
}

/// [`runtime_host_from_api`] with the session environment already resolved. The extension
/// entry point passes one carrying the kernel shell entry (senpi#3989); generic `ToolContext`
/// callers keep the plain session variables.
pub fn runtime_host_from_api_with_env(
    api: std::sync::Arc<ExtensionApi>,
    complete: crate::bridge::http_server::BridgeCompletionHandler,
    session_env: crate::kernels::session_env::SessionEnvironment,
) -> Result<RuntimeHostOptions, ExtensionFailure> {
    let active_tools = reachable_tools_of(&api)?;
    let executor = std::sync::Arc::new(RuntimeExecuteTool {
        api: api.clone(),
        active_tools: active_tools.clone(),
    });
    let list_tools = std::sync::Arc::new(move || {
        api.get_all_tools()
            .map(|tools| {
                tools
                    .into_iter()
                    .map(crate::bridges::schema_bridge::EvalSchemaToolInfo::from)
                    .collect()
            })
            .map_err(|error| error.to_string())
    });
    Ok(RuntimeHostOptions {
        executor,
        active_tools,
        list_tools: Some(list_tools),
        complete,
        session_env,
    })
}

#[cfg(test)]
mod tests {
    use super::report_settings_problems;
    use std::cell::RefCell;

    /// What `report_settings_problems` sends to the UI and to the diagnostic log.
    fn routed(has_ui: bool, problems: &[String]) -> (Vec<String>, Vec<String>) {
        let notified = RefCell::new(Vec::new());
        let logged = RefCell::new(Vec::new());
        report_settings_problems(
            has_ui,
            &|line| notified.borrow_mut().push(line.to_owned()),
            &|line| logged.borrow_mut().push(line.to_owned()),
            problems,
        );
        (notified.into_inner(), logged.into_inner())
    }

    #[test]
    fn settings_problems_are_notified_with_a_ui_and_logged_without_one() {
        let problems = ["first".to_owned(), "second".to_owned()];
        let (notified, logged) = routed(true, &problems);
        assert_eq!(notified.len(), 2);
        assert!(notified[0].contains("first") && notified[1].contains("second"));
        assert!(logged.is_empty());
        let (notified, logged) = routed(false, &problems);
        assert!(notified.is_empty());
        assert_eq!(logged.len(), 2);
        assert!(logged[0].contains("first") && logged[1].contains("second"));
    }
}
