use crate::grep::roots::IdentityGuard;
use crate::{definition::*, filesystem_policy::*, model_only_text::model_only_text, truncate::*};
use serde::Deserialize;
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

async fn hidden_identity_path(
    guard: &IdentityGuard,
    path: &Path,
) -> Result<Option<PathBuf>, ToolError> {
    let Ok(canonical) = tokio::fs::canonicalize(path).await else {
        return Ok(None);
    };
    let Ok(metadata) = tokio::fs::metadata(&canonical).await else {
        return Ok(None);
    };
    match guard.hides(&canonical, &metadata) {
        Ok(true) => Ok(Some(canonical)),
        Ok(false) => Ok(None),
        Err(error) => Err(ToolError::Message(format!(
            "identity guard failed: {error}"
        ))),
    }
}
pub trait LsOperations: Send + Sync {
    fn exists<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, bool>;
    fn is_directory<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, bool>;
    fn readdir<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, Vec<String>>;
    /// Per-entry type from the directory scan itself, avoiding one `stat` per name.
    fn readdir_typed<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, Vec<(String, Option<bool>)>> {
        Box::pin(async move {
            let names = self.readdir(path).await?;
            let mut entries = Vec::with_capacity(names.len());
            for name in names {
                let directory = self.is_directory(&path.join(&name)).await.ok();
                entries.push((name, directory));
            }
            Ok(entries)
        })
    }
}
pub struct LocalLsOperations;
impl LsOperations for LocalLsOperations {
    fn exists<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, bool> {
        Box::pin(async move {
            match maho_machine_ops::lookup_answered(
                tokio::fs::metadata(path),
                path,
                None,
                maho_machine_ops::FILESYSTEM_ANSWER_DEADLINE_MS,
            )
            .await
            {
                Ok(Ok(_)) => Ok(true),
                Ok(Err(_)) => Ok(false),
                Err(machine) => Err(ToolError::Message(machine.message)),
            }
        })
    }
    fn is_directory<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, bool> {
        Box::pin(async move {
            Ok(
                crate::path_utils::bounded_lookup("stat", path, tokio::fs::metadata(path))
                    .await?
                    .is_dir(),
            )
        })
    }
    fn readdir<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, Vec<String>> {
        Box::pin(async move {
            let mut entries =
                crate::path_utils::bounded_lookup("scandir", path, tokio::fs::read_dir(path))
                    .await?;
            let mut names = Vec::new();
            while let Some(entry) =
                crate::path_utils::bounded_lookup("scandir", path, entries.next_entry()).await?
            {
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
            Ok(names)
        })
    }
    fn readdir_typed<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, Vec<(String, Option<bool>)>> {
        Box::pin(async move {
            let mut entries =
                crate::path_utils::bounded_lookup("scandir", path, tokio::fs::read_dir(path))
                    .await?;
            let mut typed = Vec::new();
            while let Some(entry) =
                crate::path_utils::bounded_lookup("scandir", path, entries.next_entry()).await?
            {
                let directory = match maho_machine_ops::lookup_answered(
                    entry.file_type(),
                    &entry.path(),
                    None,
                    maho_machine_ops::FILESYSTEM_ANSWER_DEADLINE_MS,
                )
                .await
                {
                    Ok(result) => result.ok().map(|kind| kind.is_dir()),
                    Err(error) => {
                        return Err(crate::path_utils::machine_op_error_to_tool_error(error));
                    }
                };
                typed.push((entry.file_name().to_string_lossy().into_owned(), directory));
            }
            Ok(typed)
        })
    }
}
const ASCII_PUNCTUATION_ORDER: &str = " _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";
fn collation_elements(text: &str) -> (Vec<(u8, u32)>, Vec<u32>) {
    use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
    let (mut primary, mut secondary) = (Vec::new(), Vec::new());
    for c in text.nfd() {
        if is_combining_mark(c) {
            if let Some(last) = secondary.last_mut() {
                *last = u32::from(c);
            }
            continue;
        }
        let weight = if let Some(index) = ASCII_PUNCTUATION_ORDER.find(c) {
            (0, u32::try_from(index).unwrap_or(u32::MAX))
        } else if c.is_alphabetic() {
            (3, u32::from(c))
        } else if let Some(digit) = c.to_digit(10) {
            (2, digit)
        } else {
            (1, u32::from(c))
        };
        primary.push(weight);
        secondary.push(0);
    }
    (primary, secondary)
}
/// Approximates JS `String.prototype.localeCompare` (ICU root collation): punctuation and symbols
/// sort before digits, digits before letters, and accents only break ties between equal base letters.
pub fn locale_compare(a: &str, b: &str) -> std::cmp::Ordering {
    let (left, right) = (collation_elements(a), collation_elements(b));
    left.0
        .cmp(&right.0)
        .then_with(|| left.1.cmp(&right.1))
        .then_with(|| a.cmp(b))
}
#[derive(Default, Clone)]
pub struct LsToolOptions {
    pub operations: Option<Arc<dyn LsOperations>>,
    pub filesystem_policy: Option<FilesystemPolicyChecker>,
    /// The registered policies' walk-entry judgement (senpi#7687): entries it excludes are not listed.
    pub walk_policy: Option<FilesystemWalkPolicy>,
}
#[derive(Deserialize)]
pub struct LsToolInput {
    pub path: Option<String>,
    #[serde(default, deserialize_with = "crate::json_usize::option_usize")]
    pub limit: Option<usize>,
}
pub fn create_ls_tool_definition(cwd: PathBuf, options: LsToolOptions) -> ToolDefinition {
    let server_pinned = options.operations.is_some()
        || options.filesystem_policy.is_some()
        || options.walk_policy.is_some();
    let ops = options
        .operations
        .unwrap_or_else(|| Arc::new(LocalLsOperations));
    let policy = options.filesystem_policy;
    let walk_policy = options.walk_policy;
    let execute: ToolExecutor = Arc::new(move |call| {
        let cwd = cwd.clone();
        let ops = Arc::clone(&ops);
        let policy = policy.clone();
        let walk_policy = walk_policy.clone();
        Box::pin(async move {
            call.signal.check()?;
            let input: LsToolInput = serde_json::from_value(call.params)?;
            let path = crate::path_utils::resolve_to_cwd(
                input
                    .path
                    .as_deref()
                    .filter(|p| !p.is_empty())
                    .unwrap_or("."),
                call.context.map_or(cwd.as_path(), ToolContext::cwd),
            );
            let limit = input.limit.unwrap_or(500);
            let work = async {
                check_filesystem_policy(
                    policy.as_ref(),
                    &path,
                    FilesystemOperation::Enumerate,
                    "ls",
                )
                .await?;
                maho_machine_ops::check_identity_access(&path)
                    .await
                    .map_err(|error| ToolError::Message(error.message))?;
                let identity = IdentityGuard::load()
                    .await
                    .map_err(|error| ToolError::Message(error.to_string()))?;
                if let Some(refused) = hidden_identity_path(&identity, &path).await? {
                    return Err(ToolError::Message(format!(
                        "IDENTITY_FILE_REFUSED {}",
                        refused.display()
                    )));
                }
                if !ops.exists(&path).await? {
                    return Err(ToolError::Message(format!(
                        "Path not found: {}",
                        path.display()
                    )));
                }
                if !ops.is_directory(&path).await? {
                    return Err(ToolError::Message(format!(
                        "Not a directory: {}",
                        path.display()
                    )));
                }
                let mut entries = ops
                    .readdir_typed(&path)
                    .await
                    .map_err(|e| ToolError::Message(format!("Cannot read directory: {e}")))?;
                if let Some(walk) = resolve_walk_entry_filter(
                    walk_policy.as_ref(),
                    std::slice::from_ref(&path),
                    "ls",
                )
                .await?
                {
                    entries.retain(|(entry, _)| !walk.excludes(&path.join(entry)));
                }
                // SAFETY-DIVERGENCE(packages/tools/src/tools/ls.ts): identity files, links and protected
                // directories below the listed root are left out instead of refusing the listing.
                let mut visible = Vec::with_capacity(entries.len());
                for (entry, directory) in entries {
                    if hidden_identity_path(&identity, &path.join(&entry))
                        .await?
                        .is_some()
                    {
                        continue;
                    }
                    visible.push((entry, directory));
                }
                let entries = visible;
                // Keyed once per entry: (collation elements, lowercase) orders exactly like `locale_compare`.
                let mut keyed: Vec<(_, String, Option<bool>)> = entries
                    .into_iter()
                    .map(|(entry, directory)| {
                        let lower = entry.to_lowercase();
                        ((collation_elements(&lower), lower), entry, directory)
                    })
                    .collect();
                keyed.sort_by(|a, b| a.0.cmp(&b.0));
                let mut results = Vec::new();
                let mut limited = false;
                for (_, entry, directory) in keyed {
                    if results.len() >= limit {
                        limited = true;
                        break;
                    }
                    if let Some(directory) = directory {
                        results.push(format!("{entry}{}", if directory { "/" } else { "" }));
                    }
                }
                if results.is_empty() {
                    return Ok(ToolResult::text("(empty directory)"));
                }
                let truncated = truncate_head(
                    &results.join("\n"),
                    TruncationOptions {
                        max_lines: usize::MAX,
                        ..Default::default()
                    },
                );
                let mut details = serde_json::Map::new();
                let mut notices = Vec::new();
                if limited {
                    details.insert("entryLimitReached".into(), json!(limit));
                    notices.push(format!(
                        "{limit} entries limit reached. Use limit={} for more",
                        limit.saturating_mul(2)
                    ));
                }
                if truncated.truncated {
                    details.insert("truncation".into(), json!(truncated));
                    notices.push(format!("{} limit reached", format_size(DEFAULT_MAX_BYTES)));
                }
                let mut content = vec![ToolContent::text(format!(
                    "{}{}",
                    truncated.content,
                    if notices.is_empty() { "" } else { "\n" }
                ))];
                if !notices.is_empty() {
                    content.push(model_only_text(format!("[{}]", notices.join(". "))));
                }
                Ok(ToolResult {
                    content,
                    details: if details.is_empty() {
                        None
                    } else {
                        Some(details.into())
                    },
                    structured_content: None,
                    is_error: None,
                })
            };
            tokio::select! { result = work => result, () = call.signal.cancelled() => Err(ToolError::Aborted) }
        })
    });
    let mut tool = ToolDefinition::new(
        "ls",
        "List directory contents. Returns entries sorted alphabetically, with '/' suffix for directories. Includes dotfiles. Output is truncated to 500 entries or 50KB (whichever is hit first).",
        json!({"type":"object","properties":{"path":{"type":"string","description":"Directory to list (default: current directory)"},"limit":{"type":"number","description":"Maximum number of entries to return (default: 500)"}}}),
        execute,
    );
    tool.workspace_effect = Some(crate::definition::ToolWorkspaceEffect::Read);
    tool.prompt_snippet = Some("List directory contents".into());
    if server_pinned {
        tool.server_pinned = Some(true);
    }
    tool
}

#[cfg(test)]
mod ls_input_tests {
    use super::*;
    fn parse(extra: serde_json::Value) -> Result<LsToolInput, serde_json::Error> {
        let mut params = serde_json::json!({});
        if let (Some(target), Some(source)) = (params.as_object_mut(), extra.as_object()) {
            target.extend(source.clone());
        }
        serde_json::from_value(params)
    }
    #[test]
    fn limit_accepts_integral_numbers_and_rejects_others() {
        assert_eq!(
            parse(serde_json::json!({"limit": 100.0}))
                .expect("100.0")
                .limit,
            Some(100)
        );
        assert_eq!(
            parse(serde_json::json!({"limit": 7})).expect("7").limit,
            Some(7)
        );
        assert!(parse(serde_json::json!({"limit": 1.5})).is_err());
        assert!(parse(serde_json::json!({"limit": -1})).is_err());
    }
}
