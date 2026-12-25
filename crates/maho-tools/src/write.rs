use crate::{
    definition::*,
    filesystem_policy::{FilesystemOperation, FilesystemPolicyChecker, check_filesystem_policy},
    syntax_check::{SyntaxChecker, parse_break_warning, with_parse_break_warning},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WriteToolDetails {
    pub operation: &'static str,
    pub patch: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteBaseline {
    Missing,
    Present {
        content: String,
        /// `None` when the old bytes are no text the tools can decode.
        encoding: Option<crate::text_encoding::TextEncoding>,
    },
    Unavailable,
}

impl WriteBaseline {
    pub(crate) fn present(bytes: &[u8]) -> Self {
        match crate::text_encoding::decode_text(bytes) {
            Ok(decoded) => Self::Present {
                content: decoded.text.into_owned(),
                encoding: Some(decoded.encoding),
            },
            Err(_) => Self::Present {
                content: String::from_utf8_lossy(bytes).into_owned(),
                encoding: None,
            },
        }
    }
}
pub async fn read_local_write_baseline(path: &Path) -> WriteBaseline {
    match read_local_write_baseline_checked(path).await {
        Ok(baseline) => baseline,
        // The best-effort baseline cannot fail the public infallible contract (re-exported by
        // maho-interactive); a stall is reported authoritatively by the bounded write that follows.
        Err(_) => WriteBaseline::Unavailable,
    }
}

pub async fn read_local_write_baseline_checked(path: &Path) -> Result<WriteBaseline, ToolError> {
    let mut file = match maho_machine_ops::files::identity_access::open_tool_file(
        path,
        maho_machine_ops::files::identity_access::ToolFileOpen::read(),
    )
    .await
    {
        Ok(file) => file,
        Err(error) => {
            if error.io_kind == Some(std::io::ErrorKind::NotFound) {
                return Ok(WriteBaseline::Missing);
            }
            if error.is_filesystem_not_answering()
                || error.code == maho_machine_ops::OpErrorCode::PolicyDenied
            {
                return Err(crate::path_utils::machine_op_error_to_tool_error(error));
            }
            return Ok(WriteBaseline::Unavailable);
        }
    };
    use tokio::io::AsyncReadExt;
    let mut buffer = Vec::new();
    match file.read_to_end(&mut buffer).await {
        Ok(_) => Ok(WriteBaseline::present(&buffer)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(WriteBaseline::Missing),
        Err(_) => Ok(WriteBaseline::Unavailable),
    }
}
pub fn create_write_details(
    path: &str,
    content: &str,
    baseline: WriteBaseline,
) -> Option<WriteToolDetails> {
    match baseline {
        WriteBaseline::Missing => Some(WriteToolDetails {
            operation: "add",
            patch: crate::unified_diff::create_unified_patch("/dev/null", path, "", content, 4),
        }),
        WriteBaseline::Present { content: old, .. } => {
            if old == content {
                None
            } else {
                Some(WriteToolDetails {
                    operation: "update",
                    patch: crate::unified_diff::create_unified_patch(path, path, &old, content, 4),
                })
            }
        }
        WriteBaseline::Unavailable => None,
    }
}
/// The parse-break warning for a write over `baseline`; none when the content before the write is unknown.
pub async fn write_parse_break_warning(
    checker: &SyntaxChecker,
    path: &str,
    baseline: &WriteBaseline,
    content: &str,
) -> Option<String> {
    match baseline {
        WriteBaseline::Missing => parse_break_warning(checker, path, None, content).await,
        WriteBaseline::Present {
            content: before, ..
        } => parse_break_warning(checker, path, Some(before.as_str()), content).await,
        WriteBaseline::Unavailable => None,
    }
}
pub trait WriteOperations: Send + Sync {
    fn write_file<'a>(&'a self, path: &'a Path, content: &'a str) -> ToolFuture<'a, ()>;
    fn mkdir<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, ()>;
}
pub struct LocalWriteOperations;
impl WriteOperations for LocalWriteOperations {
    fn write_file<'a>(&'a self, path: &'a Path, content: &'a str) -> ToolFuture<'a, ()> {
        Box::pin(async move {
            maho_machine_ops::files::identity_access::write_whole(path, content.as_bytes())
                .await
                .map_err(|error| {
                    crate::path_utils::machine_op_error_to_node_tool_error(error, "open", path)
                })?;
            Ok(())
        })
    }
    fn mkdir<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, ()> {
        Box::pin(async move {
            crate::path_utils::bounded_lookup("mkdir", path, tokio::fs::create_dir_all(path)).await
        })
    }
}
#[derive(Clone, Default)]
pub struct WriteToolOptions {
    pub operations: Option<Arc<dyn WriteOperations>>,
    pub filesystem_policy: Option<FilesystemPolicyChecker>,
    /// Parse check behind the parse-break warning (senpi#7234). Default: [`SyntaxChecker::local`].
    pub syntax_checker: Option<SyntaxChecker>,
}
#[derive(Deserialize)]
pub struct WriteToolInput {
    pub path: String,
    pub content: String,
}
pub fn create_write_tool_definition(cwd: PathBuf, options: WriteToolOptions) -> ToolDefinition {
    let server_pinned = options.operations.is_some() || options.filesystem_policy.is_some();
    let local = options.operations.is_none();
    let ops = options
        .operations
        .unwrap_or_else(|| Arc::new(LocalWriteOperations));
    let policy = options.filesystem_policy;
    let checker = options.syntax_checker.unwrap_or_else(SyntaxChecker::local);
    let execute: ToolExecutor = Arc::new(move |call| {
        let cwd = cwd.clone();
        let ops = Arc::clone(&ops);
        let policy = policy.clone();
        let checker = checker.clone();
        Box::pin(async move {
            let input: WriteToolInput = serde_json::from_value(call.params)?;
            let path = crate::path_utils::resolve_to_cwd(
                &input.path,
                call.context.map_or(cwd.as_path(), ToolContext::cwd),
            );
            let _guard = crate::file_mutation_queue::lock_file_mutation(&path).await?;
            call.signal.check()?;
            check_filesystem_policy(policy.as_ref(), &path, FilesystemOperation::Write, "write")
                .await?;
            call.signal.check()?;
            if local {
                crate::path_utils::refuse_special_file(&path, &input.path, "write").await?;
                crate::path_utils::refuse_identity_file(&path).await?;
            }
            let may_read = local
                && check_filesystem_policy(
                    policy.as_ref(),
                    &path,
                    FilesystemOperation::Read,
                    "write",
                )
                .await
                .is_ok();
            call.signal.check()?;
            let baseline = if may_read {
                read_local_write_baseline_checked(&path).await?
            } else {
                WriteBaseline::Unavailable
            };
            call.signal.check()?;
            if let Some(parent) = path.parent() {
                ops.mkdir(parent).await?;
            }
            call.signal.check()?;
            ops.write_file(&path, &input.content).await?;
            call.signal.check()?;
            let mut message = format!("Successfully wrote to {}", input.path);
            if let WriteBaseline::Present {
                encoding: Some(encoding),
                ..
            } = &baseline
                && *encoding != crate::text_encoding::TextEncoding::Utf8
            {
                message.push_str(&format!(
                    ". The replaced file was {}; the new one is UTF-8.",
                    encoding.detected_name()
                ));
            }
            let warning =
                write_parse_break_warning(&checker, &input.path, &baseline, &input.content).await;
            Ok(ToolResult {
                content: vec![ToolContent::text(with_parse_break_warning(
                    message, warning,
                ))],
                details: create_write_details(&input.path, &input.content, baseline)
                    .map(serde_json::to_value)
                    .transpose()?,
                structured_content: None,
                is_error: None,
            })
        })
    });
    let mut tool = ToolDefinition::new(
        "write",
        "Write content to a file. Creates the file if it doesn't exist, overwrites if it does. Automatically creates parent directories.",
        json!({"type":"object","properties":{"path":{"type":"string","description":"Path to the file to write (relative or absolute)"},"content":{"type":"string","description":"Content to write to the file"}},"required":["path","content"]}),
        execute,
    );
    tool.prompt_snippet = Some("Create or overwrite files".into());
    tool.prompt_guidelines = Some(vec![
        "Use write only for new files or complete rewrites.".into(),
    ]);
    tool.constrained_sampling = Some(maho_ai::types::ConstrainedSampling::Config(
        maho_ai::types::ConstrainedSamplingConfig::JsonSchema {
            strict: maho_ai::types::JsonSchemaStrictness::Prefer,
        },
    ));
    if server_pinned {
        tool.server_pinned = Some(true);
    }
    tool
}
