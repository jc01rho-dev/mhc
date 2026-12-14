use super::{
    agent_bridge::{AgentBridge, AgentBridgeError, AgentBridgeOptions, AgentStatusEmitter},
    output_bridge::{OutputBridgeError, OutputExecuteTool, run_eval_output},
    schema_bridge::{EvalSchemaToolInfo, SchemaError, run_eval_schema},
};
use crate::bridge::reserved::{
    RESERVED_AGENT_TOOL, RESERVED_OUTPUT_TOOL, RESERVED_PACKAGES_INSTALL_TOOL,
    RESERVED_SCHEMA_TOOL, RESERVED_SECRET_FILL_TOOL,
};
use maho_ext_api::ExecuteToolOptions;
use serde_json::Value;
use std::sync::Arc;

pub struct ReservedDispatchContext<'a> {
    pub call_id: &'a str,
    pub args: &'a Value,
    pub executor: &'a dyn OutputExecuteTool,
    pub task_tool_name: &'a str,
    pub task_output_tool_name: &'a str,
    pub tools: Option<&'a [EvalSchemaToolInfo]>,
    pub execute_options: ExecuteToolOptions,
    pub emit_status: Option<AgentStatusEmitter>,
    pub agent_bridge: &'a AgentBridge,
    pub environments: Option<&'a dyn crate::bridges::packages_install::PackagesInstallEnvironments>,
    /// The session's `ctx.resolveSecretForFill` (senpi#7945). Only the JS kernel's own route carries it;
    /// every other caller answers `unavailable`.
    pub resolve_secret_for_fill: Option<SecretFillResolver>,
}

/// The session's fill-by-reference hook (senpi#7945). The value goes to the calling library only; the
/// session's scrub already holds it by the time this returns.
pub type SecretFillResolver = Arc<
    dyn Fn(
            maho_ext_api::SecretFillRequest,
            Option<maho_ext_api::SecretFillSignal>,
        ) -> maho_ext_api::ExtensionFuture<'static, maho_ext_api::SecretFillResolution>
        + Send
        + Sync,
>;

#[derive(Debug, thiserror::Error)]
pub enum ReservedDispatchError {
    #[error("tool_schema() unavailable: this session does not expose a tool catalog")]
    SchemaUnavailable,
    #[error("runReservedTool received a non-reserved tool name: {0}")]
    NotReserved(String),
    #[error(transparent)]
    Agent(#[from] AgentBridgeError),
    #[error(transparent)]
    Output(#[from] OutputBridgeError),
    #[error(transparent)]
    Schema(#[from] SchemaError),
    #[error(transparent)]
    Serialize(#[from] serde_json::Error),
    #[error(transparent)]
    PackagesInstall(#[from] crate::bridges::packages_install::PackagesInstallError),
    #[error("{0}")]
    SecretFill(String),
}

pub fn is_reserved_tool_name(name: &str) -> bool {
    matches!(
        name,
        RESERVED_AGENT_TOOL
            | RESERVED_OUTPUT_TOOL
            | RESERVED_SCHEMA_TOOL
            | RESERVED_PACKAGES_INSTALL_TOOL
            | RESERVED_SECRET_FILL_TOOL
    )
}

impl ReservedDispatchError {
    pub fn code(&self) -> Option<&'static str> {
        match self {
            Self::Agent(AgentBridgeError::Tool(error))
            | Self::Output(OutputBridgeError::Tool(error)) => {
                Some(execute_tool_error_code(&error.code))
            }
            Self::Agent(error) => error.code(),
            Self::PackagesInstall(error) => Some(error.code()),
            _ => None,
        }
    }
}

pub fn execute_tool_error_code(code: &maho_ext_api::ExecuteToolErrorCode) -> &'static str {
    match code {
        maho_ext_api::ExecuteToolErrorCode::UnknownTool => "unknown_tool",
        maho_ext_api::ExecuteToolErrorCode::InactiveTool => "inactive_tool",
        maho_ext_api::ExecuteToolErrorCode::InvalidParams => "invalid_params",
        maho_ext_api::ExecuteToolErrorCode::Blocked => "blocked",
    }
}

pub async fn run_reserved_tool(
    name: &str,
    context: ReservedDispatchContext<'_>,
) -> Result<Value, ReservedDispatchError> {
    match name {
        RESERVED_AGENT_TOOL => Ok(context
            .agent_bridge
            .run(
                context.args,
                AgentBridgeOptions {
                    call_id: context.call_id,
                    task_tool_name: context.task_tool_name,
                    executor: context.executor,
                    tools: context.tools,
                    execute_options: context.execute_options,
                    emit_status: context.emit_status,
                },
            )
            .await?),
        RESERVED_OUTPUT_TOOL => Ok(serde_json::to_value(
            run_eval_output(
                context.args.clone(),
                context.task_output_tool_name,
                context.executor,
                context.execute_options,
            )
            .await?,
        )?),
        RESERVED_SCHEMA_TOOL => Ok(serde_json::to_value(run_eval_schema(
            context.args,
            context
                .tools
                .ok_or(ReservedDispatchError::SchemaUnavailable)?,
        )?)?),
        RESERVED_PACKAGES_INSTALL_TOOL => {
            Ok(crate::bridges::packages_install::run_packages_install(
                context.args,
                context.environments,
                context.execute_options.signal.as_ref().map(|signal| {
                    let bridged = maho_ext_api::AbortSignal::default();
                    if signal.aborted() {
                        bridged.abort();
                    } else {
                        let target = bridged.clone();
                        signal.add_abort_listener(move |_| target.abort());
                    }
                    bridged
                }),
            )
            .await?)
        }
        RESERVED_SECRET_FILL_TOOL => Ok(serde_json::to_value(
            run_secret_fill(
                context.args,
                context.resolve_secret_for_fill.as_ref(),
                context.execute_options.signal.clone(),
            )
            .await,
        )?),
        _ => Err(ReservedDispatchError::NotReserved(name.into())),
    }
}

fn secret_fill_field(args: &Value, key: &str) -> Result<String, ReservedDispatchError> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| {
            ReservedDispatchError::SecretFill(format!(
                "{RESERVED_SECRET_FILL_TOOL} needs a string {key}"
            ))
        })
}

fn secret_fill_unavailable() -> maho_ext_api::SecretFillResolution {
    maho_ext_api::SecretFillResolution::Refused(maho_ext_api::SecretResolutionCode::Resolver(
        maho_ext_api::SecretResolverCode::Unavailable,
    ))
}

/// `runSecretFill` (senpi#7945): resolve a reference for the origin the browser reports. A caller without
/// the session's hook is answered `unavailable`, never a value.
async fn run_secret_fill(
    args: &Value,
    resolve: Option<&SecretFillResolver>,
    signal: Option<maho_ext_api::SecretFillSignal>,
) -> maho_ext_api::SecretFillResolution {
    let (Ok(reference), Ok(origin)) = (
        secret_fill_field(args, "ref"),
        secret_fill_field(args, "origin"),
    ) else {
        return secret_fill_unavailable();
    };
    let Some(resolve) = resolve else {
        return secret_fill_unavailable();
    };
    resolve(
        maho_ext_api::SecretFillRequest { reference, origin },
        signal,
    )
    .await
    .unwrap_or_else(|_| secret_fill_unavailable())
}
