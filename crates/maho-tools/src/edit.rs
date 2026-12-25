use crate::{
    definition::*,
    edit_diff::*,
    filesystem_policy::{FilesystemOperation, FilesystemPolicyChecker, check_filesystem_policy},
    syntax_check::{SyntaxChecker, parse_break_warning, with_parse_break_warning},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

pub trait EditOperations: Send + Sync {
    fn read_file<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, Vec<u8>>;
    fn write_file<'a>(&'a self, path: &'a Path, content: &'a str) -> ToolFuture<'a, ()>;
    /// Writes a file in its own encoding. Operations that do not override this store only UTF-8 text.
    fn write_file_bytes<'a>(&'a self, path: &'a Path, content: &'a [u8]) -> ToolFuture<'a, ()> {
        Box::pin(async move {
            let text = std::str::from_utf8(content).map_err(|_| {
                ToolError::Message(format!(
                    "Could not edit file: {}. It is not stored as UTF-8, and these file operations write only UTF-8 text.",
                    path.display()
                ))
            })?;
            self.write_file(path, text).await
        })
    }
    fn access<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, ()>;
}
pub struct LocalEditOperations;
impl EditOperations for LocalEditOperations {
    fn read_file<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, Vec<u8>> {
        Box::pin(async move {
            let mut file = maho_machine_ops::files::identity_access::open_tool_file(
                path,
                maho_machine_ops::files::identity_access::ToolFileOpen::read(),
            )
            .await
            .map_err(crate::path_utils::machine_op_error_to_tool_error)?;
            let mut buffer = Vec::new();
            use tokio::io::AsyncReadExt;
            file.read_to_end(&mut buffer)
                .await
                .map_err(|e| crate::definition::node_fs_error(e, "read", path))?;
            Ok(buffer)
        })
    }
    fn write_file<'a>(&'a self, path: &'a Path, content: &'a str) -> ToolFuture<'a, ()> {
        self.write_file_bytes(path, content.as_bytes())
    }
    fn write_file_bytes<'a>(&'a self, path: &'a Path, content: &'a [u8]) -> ToolFuture<'a, ()> {
        Box::pin(async move {
            maho_machine_ops::files::identity_access::write_whole(path, content)
                .await
                .map_err(crate::path_utils::machine_op_error_to_tool_error)?;
            Ok(())
        })
    }
    fn access<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, ()> {
        Box::pin(async move {
            let _file = maho_machine_ops::files::identity_access::open_tool_file(
                path,
                maho_machine_ops::files::identity_access::ToolFileOpen {
                    read: true,
                    write: true,
                    create: false,
                },
            )
            .await
            .map_err(crate::path_utils::machine_op_error_to_tool_error)?;
            Ok(())
        })
    }
}
#[derive(Clone, Default)]
pub struct EditToolOptions {
    pub operations: Option<Arc<dyn EditOperations>>,
    pub filesystem_policy: Option<FilesystemPolicyChecker>,
    /// Parse check behind the parse-break warning (senpi#7234). Default: [`SyntaxChecker::local`].
    pub syntax_checker: Option<SyntaxChecker>,
}
#[derive(Deserialize)]
pub struct EditToolInput {
    pub path: String,
    pub edits: Vec<Edit>,
}
pub fn prepare_edit_arguments(mut input: Value) -> Result<Value, ToolError> {
    let Some(args) = input.as_object_mut() else {
        return Ok(input);
    };
    let single = |v: &Value| {
        v.get("oldText").is_some_and(Value::is_string)
            && v.get("newText").is_some_and(Value::is_string)
    };
    if let Some(value) = args.get("edits").cloned() {
        let parsed = if let Some(text) = value.as_str() {
            serde_json::from_str(text).unwrap_or(value)
        } else {
            value
        };
        if parsed.is_array() {
            args.insert("edits".into(), parsed);
        } else if single(&parsed) {
            args.insert("edits".into(), json!([parsed]));
        }
    }
    if args.get("oldText").is_some_and(Value::is_string)
        && args.get("newText").is_some_and(Value::is_string)
    {
        let old = args.remove("oldText");
        let new = args.remove("newText");
        let mut edits = args
            .remove("edits")
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        edits.push(json!({"oldText":old,"newText":new}));
        args.insert("edits".into(), json!(edits));
    }
    Ok(input)
}
pub fn create_edit_tool_definition(cwd: PathBuf, options: EditToolOptions) -> ToolDefinition {
    let server_pinned = options.operations.is_some() || options.filesystem_policy.is_some();
    let local = options.operations.is_none();
    let ops = options
        .operations
        .unwrap_or_else(|| Arc::new(LocalEditOperations));
    let policy = options.filesystem_policy;
    let checker = options.syntax_checker.unwrap_or_else(SyntaxChecker::local);
    let execute: ToolExecutor = Arc::new(move |call| {
        let cwd = cwd.clone();
        let ops = Arc::clone(&ops);
        let policy = policy.clone();
        let checker = checker.clone();
        Box::pin(async move {
            let input: EditToolInput = serde_json::from_value(call.params)?;
            if input.edits.is_empty() {
                return Err(ToolError::Message(
                    "Edit tool input is invalid. edits must contain at least one replacement."
                        .into(),
                ));
            }
            let path = crate::path_utils::resolve_to_cwd(
                &input.path,
                call.context.map_or(cwd.as_path(), ToolContext::cwd),
            );
            let _guard = crate::file_mutation_queue::lock_file_mutation(&path).await?;
            call.signal.check()?;
            check_filesystem_policy(policy.as_ref(), &path, FilesystemOperation::Write, "edit")
                .await?;
            call.signal.check()?;
            if local {
                crate::path_utils::refuse_identity_file(&path).await?;
                crate::path_utils::refuse_special_file(&path, &input.path, "edit").await?;
            }
            if let Err(error) = ops.access(&path).await {
                call.signal.check()?;
                let message = match &error {
                    ToolError::Io(error) => format!(
                        "Error code: {}",
                        match error.kind() {
                            std::io::ErrorKind::NotFound => "ENOENT",
                            std::io::ErrorKind::PermissionDenied => "EACCES",
                            std::io::ErrorKind::IsADirectory => "EISDIR",
                            _ => "UNKNOWN",
                        }
                    ),
                    _ => error.to_string(),
                };
                return Err(ToolError::Message(format!(
                    "Could not edit file: {}. {message}.",
                    input.path
                )));
            }
            call.signal.check()?;
            let buffer = ops.read_file(&path).await?;
            call.signal.check()?;
            let (applied, edited) = edit_file_bytes(&input.path, &buffer, &input.edits)?;
            call.signal.check()?;
            ops.write_file_bytes(&path, &edited).await?;
            call.signal.check()?;
            let rows = diff_lines(&applied.base_content, &applied.new_content);
            let diff = generate_diff_string_from_rows(
                &rows,
                &applied.base_content,
                &applied.new_content,
                4,
            );
            let patch = crate::unified_diff::create_unified_patch_from_rows(
                &input.path,
                &input.path,
                &rows,
                4,
            );
            let warning = parse_break_warning(
                &checker,
                &input.path,
                Some(applied.base_content.as_str()),
                &applied.new_content,
            )
            .await;
            Ok(ToolResult {
                content: vec![ToolContent::text(with_parse_break_warning(
                    format!(
                        "Successfully replaced {} block(s) in {}.",
                        input.edits.len(),
                        input.path
                    ),
                    warning,
                ))],
                details: Some(
                    json!({"diff":diff.diff,"patch":patch,"firstChangedLine":diff.first_changed_line}),
                ),
                structured_content: None,
                is_error: None,
            })
        })
    });
    let mut tool = ToolDefinition::new(
        "edit",
        "Edit a single file using exact text replacement. Every edits[].oldText must match a unique, non-overlapping region of the original file. If two changes affect the same block or nearby lines, merge them into one edit instead of emitting overlapping edits. Do not include large unchanged regions just to connect distant changes.",
        json!({"type":"object","properties":{"path":{"type":"string","description":"Path to the file to edit (relative or absolute)"},"edits":{"type":"array","description":"One or more targeted replacements. Each edit is matched against the original file, not incrementally. Do not include overlapping or nested edits. If two changes touch the same block or nearby lines, merge them into one edit instead.","items":{"type":"object","properties":{"oldText":{"type":"string","description":"Exact text for one targeted replacement. It must be unique in the original file and must not overlap with any other edits[].oldText in the same call."},"newText":{"type":"string","description":"Replacement text for this targeted edit."}},"required":["oldText","newText"]}}},"required":["path","edits"]}),
        execute,
    );
    if server_pinned {
        tool.server_pinned = Some(true);
    }
    tool.prepare_arguments = Some(Arc::new(prepare_edit_arguments));
    tool.render_shell = Some(RenderShell::Own);
    tool.prompt_snippet = Some("Make precise file edits with exact text replacement, including multiple disjoint edits in one call".into());
    tool.prompt_guidelines = Some(vec![
        "Use edit for precise changes (edits[].oldText must match exactly)".into(),
        "When changing multiple separate locations in one file, use one edit call with multiple entries in edits[] instead of multiple edit calls".into(),
        "Each edits[].oldText is matched against the original file, not after earlier edits are applied. Do not emit overlapping or nested edits. Merge nearby changes into one edit.".into(),
        "Keep edits[].oldText as small as possible while still being unique in the file. Do not pad with large unchanged regions.".into(),
    ]);
    tool.constrained_sampling = Some(maho_ai::types::ConstrainedSampling::Config(
        maho_ai::types::ConstrainedSamplingConfig::JsonSchema {
            strict: maho_ai::types::JsonSchemaStrictness::Prefer,
        },
    ));
    tool
}
