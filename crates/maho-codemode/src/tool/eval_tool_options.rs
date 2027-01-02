use super::{
    cell_handler::CellCompletionHandler,
    detached_cell_manager::EvalDetachedCellManager,
    image_resize::EvalImageSdk,
    types::{EvalKernel, EvalKernelFuture, EvalLanguage, EvalRuntimeInfo, EvalToolInput},
};
use crate::{
    bridges::{output_bridge::OutputExecuteTool, schema_bridge::EvalToolCatalog},
    config::settings::CodemodeSettings,
    prompt::eval_prompt::EvalPromptOptions,
};
use maho_ai::utils::abort::AbortSignal;
use maho_ext_api::{
    AgentToolResult, EvalHandleHost, RunBackgroundJobRelease, RunBackgroundJobStop,
};
use maho_tools::definition::KernelPrelude;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
};

pub trait EvalKernelManager: Send + Sync {
    fn js_environments(&self) -> Option<Arc<crate::environments::js_environments::JsEnvironments>> {
        None
    }
    fn get_kernel(&self, language: EvalLanguage) -> EvalKernelFuture<'_, Arc<dyn EvalKernel>>;
    fn set_invocation_context(
        &self,
        _cell_id: &str,
        _context: EvalInvocationContext,
    ) -> Option<Box<dyn FnOnce() + Send>> {
        None
    }
    fn execution_tracker(
        &self,
    ) -> Option<&crate::extension::session_manager_proxy::SessionManagerProxy> {
        None
    }
}
pub type CellUpdateCallback = Arc<dyn Fn(AgentToolResult) + Send + Sync>;
pub type CellSettledCallback = Arc<dyn Fn(serde_json::Value) + Send + Sync>;
/// Records a detached eval cell as a run background job (senpi#7986); the returned release drops the record
/// once the cell ended on its own.
pub type DetachedCellJobRegistrar = Arc<
    dyn Fn(String, Option<String>, RunBackgroundJobStop) -> RunBackgroundJobRelease + Send + Sync,
>;
pub type ActiveKernelPreludes = Arc<dyn Fn() -> Result<Vec<KernelPrelude>, String> + Send + Sync>;
#[derive(Clone)]
pub struct EvalInvocationContext {
    pub model: Option<maho_ai::model::Model>,
    pub cwd: PathBuf,
    pub thinking_level: Option<maho_ai::types::ThinkingLevel>,
    pub goal_store_file: Option<PathBuf>,
}
pub struct CreateEvalToolOptions {
    /// Binds each cell to the session and turn its eval binding calls answer to (senpi#9093).
    pub bindings: Option<Arc<crate::bridge::host_call_contract::BindingSession>>,
    pub kernel_manager: Arc<dyn EvalKernelManager>,
    pub executor: Arc<dyn OutputExecuteTool>,
    pub list_tools: Option<EvalToolCatalog>,
    pub complete: Option<CellCompletionHandler>,
    pub settings: CodemodeSettings,
    pub artifacts_dir: Option<PathBuf>,
    pub image_sdk: Arc<dyn EvalImageSdk>,
    pub cell_manager: Arc<Mutex<EvalDetachedCellManager>>,
    pub on_cell_settled: Option<CellSettledCallback>,
    pub prompt: EvalPromptOptions,
    pub runtimes: HashMap<EvalLanguage, EvalRuntimeInfo>,
    pub mode: String,
    pub active_kernel_preludes: Option<ActiveKernelPreludes>,
    pub eval_handle_host: Option<Arc<dyn EvalHandleHost>>,
    pub owner_session_id: Option<String>,
    /// senpi#7986: records a detached cell as a job of the running turn, so `interrupt { background: "stop" }`
    /// stops and names it.
    pub register_detached_cell_job: Option<DetachedCellJobRegistrar>,
    pub completion_handles: Arc<crate::bridges::handles::CompletionHandleRegistry>,
    /// The codemode session's `ctx.resolveSecretForFill` (senpi#7945 `runtime.ctx`): read through the runtime at
    /// each call, so a reload's new context answers. `None` (no session runtime yet) answers `unavailable`.
    pub resolve_secret_for_fill: Option<crate::bridges::reserved_dispatch::SecretFillResolver>,
}

impl CreateEvalToolOptions {
    pub fn new(
        kernel_manager: Arc<dyn EvalKernelManager>,
        executor: Arc<dyn OutputExecuteTool>,
        cell_manager: Arc<Mutex<EvalDetachedCellManager>>,
        image_sdk: Arc<dyn EvalImageSdk>,
    ) -> Self {
        Self {
            bindings: None,
            kernel_manager,
            executor,
            list_tools: None,
            complete: None,
            settings: Default::default(),
            artifacts_dir: None,
            image_sdk,
            cell_manager,
            on_cell_settled: None,
            prompt: Default::default(),
            runtimes: HashMap::new(),
            mode: "print".into(),
            active_kernel_preludes: None,
            eval_handle_host: None,
            owner_session_id: None,
            register_detached_cell_job: None,
            completion_handles: Arc::new(Default::default()),
            resolve_secret_for_fill: None,
        }
    }
}

pub struct EvalCellInvocation {
    pub cell_id: String,
    pub input: EvalToolInput,
    pub signal: AbortSignal,
    pub steering_signal: Option<maho_ext_api::AbortSignal>,
    pub on_update: Option<CellUpdateCallback>,
    pub context: Option<EvalInvocationContext>,
    pub model: Option<maho_ai::model::Model>,
    pub mode: String,
    pub owner_session_id: Option<String>,
}
