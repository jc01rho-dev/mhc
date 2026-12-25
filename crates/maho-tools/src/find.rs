use crate::grep::roots::IdentityGuard;
use crate::{definition::*, filesystem_policy::*, model_only_text::model_only_text, truncate::*};
use serde::Deserialize;
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

const NO_FILES: &str = "No files found matching pattern";
pub trait FindOperations: Send + Sync {
    fn exists<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, bool>;
    fn glob<'a>(
        &'a self,
        pattern: &'a str,
        cwd: &'a Path,
        ignore: &'a [&'a str],
        limit: usize,
    ) -> ToolFuture<'a, Vec<String>>;
}
#[derive(Clone, Default)]
pub struct FindToolOptions {
    pub operations: Option<Arc<dyn FindOperations>>,
    pub filesystem_policy: Option<FilesystemPolicyChecker>,
    /// The registered policies' walk-entry judgement (senpi#7687): entries below the root that it
    /// excludes, and everything under an excluded directory, are never listed.
    pub walk_policy: Option<FilesystemWalkPolicy>,
}
#[derive(Deserialize)]
pub struct FindToolInput {
    pub pattern: String,
    pub path: Option<String>,
    #[serde(default, deserialize_with = "crate::json_usize::option_usize")]
    pub limit: Option<usize>,
}
pub fn relativize_find_result_path(result: &str, root: &Path) -> String {
    let path = Path::new(result);
    let relative = if path.is_absolute() {
        path.strip_prefix(root).unwrap_or(path)
    } else {
        path
    };
    let mut text = relative
        .to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "/");
    if result.ends_with(std::path::MAIN_SEPARATOR) && !text.ends_with('/') {
        text.push('/');
    }
    text
}
/// One entry per line of fd's output, kept verbatim: a real file name may begin or end with
/// whitespace, and `str::lines` already drops a `\r\n` ending and the final empty line.
pub(crate) fn fd_result_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines().filter(|line| !line.is_empty())
}

/// The fd arguments matching `pattern`: a pattern without a separator uses fd's basename `--glob`; one with a
/// separator matches the whole path (and on Windows uses `maho_machine_ops::windows_path_args`).
pub(crate) fn fd_pattern_args(
    pattern: &str,
) -> Result<Vec<String>, maho_machine_ops::MachineOpError> {
    if !pattern.contains('/') {
        return Ok(vec![
            "--glob".to_owned(),
            "--".to_owned(),
            pattern.to_owned(),
        ]);
    }
    if cfg!(windows) {
        return maho_machine_ops::windows_path_args(pattern);
    }
    let effective = if pattern.starts_with('/') || pattern.starts_with("**/") || pattern == "**" {
        pattern.to_owned()
    } else {
        format!("**/{pattern}")
    };
    Ok(vec![
        "--glob".to_owned(),
        "--full-path".to_owned(),
        "--".to_owned(),
        effective,
    ])
}

pub fn create_find_tool_definition(cwd: PathBuf, options: FindToolOptions) -> ToolDefinition {
    let server_pinned = options.operations.is_some()
        || options.filesystem_policy.is_some()
        || options.walk_policy.is_some();
    let execute: ToolExecutor = Arc::new(move |call| {
        let cwd = cwd.clone();
        let options = options.clone();
        Box::pin(async move {
            call.signal.check()?;
            let input: FindToolInput = serde_json::from_value(call.params)?;
            #[cfg(windows)]
            let input = {
                let mut input = input;
                input.pattern = input.pattern.replace('\\', "/");
                input
            };
            let root = crate::path_utils::resolve_to_cwd(
                input
                    .path
                    .as_deref()
                    .filter(|p| !p.is_empty())
                    .unwrap_or("."),
                call.context.map_or(cwd.as_path(), ToolContext::cwd),
            );
            let limit = input.limit.unwrap_or(1000);
            check_filesystem_policy(
                options.filesystem_policy.as_ref(),
                &root,
                FilesystemOperation::Enumerate,
                "find",
            )
            .await?;
            call.signal.check()?;
            let walk = resolve_walk_entry_filter(
                options.walk_policy.as_ref(),
                std::slice::from_ref(&root),
                "find",
            )
            .await?;
            call.signal.check()?;
            let identity_walk = maho_machine_ops::identity_walk(&root)
                .await
                .map_err(|error| ToolError::Message(error.message))?;
            maho_machine_ops::check_identity_access(&root)
                .await
                .map_err(|error| ToolError::Message(error.message))?;
            let identity = IdentityGuard::load()
                .await
                .map_err(|error| ToolError::Message(error.to_string()))?;
            if let Some(refused) = identity.refused_path(&root).await? {
                return Err(ToolError::Message(format!(
                    "IDENTITY_FILE_REFUSED {}",
                    refused.display()
                )));
            }
            let custom = options.operations.is_some();
            let results = if let Some(ops) = &options.operations {
                if !ops.exists(&root).await? {
                    return Err(ToolError::Message(format!(
                        "Path not found: {}",
                        root.display()
                    )));
                }
                call.signal.check()?;
                let results = ops
                    .glob(
                        &input.pattern,
                        &root,
                        &["**/node_modules/**", "**/.git/**"],
                        limit,
                    )
                    .await?;
                call.signal.check()?;
                results
            } else {
                let fd_path =
                    crate::managed_tools::ensure_tool(crate::managed_tools::ManagedTool::Fd).await;
                call.signal.check()?;
                let fd_path = fd_path.ok_or_else(|| {
                    ToolError::Message("fd is not available and could not be downloaded".into())
                })?;
                let mut command = tokio::process::Command::new(fd_path);
                command
                    .kill_on_drop(true)
                    .args(["--color=never", "--hidden"]);
                for glob in identity_walk.globs() {
                    command.arg("--exclude").arg(glob);
                }
                let mut inside_git = false;
                for parent in root.ancestors() {
                    if crate::path_utils::path_exists(&parent.join(".git")).await? {
                        inside_git = true;
                        break;
                    }
                }
                if !inside_git {
                    command.arg("--no-require-git");
                }
                // Excluded entries would take result slots, so a filtered walk is capped after filtering.
                if walk.is_none() {
                    command.args(["--max-results", &limit.to_string()]);
                }
                let pattern = input.pattern;
                let args =
                    fd_pattern_args(&pattern).map_err(|error| ToolError::Message(error.message))?;
                command.args(args);
                command.arg(&root);
                let output = tokio::select! {
                    result = command.output() => result.map_err(|e| ToolError::Message(format!("Failed to run fd: {e}")))?,
                    () = call.signal.cancelled() => return Err(ToolError::Aborted),
                };
                let text = String::from_utf8_lossy(&output.stdout);
                if !output.status.success() && text.is_empty() {
                    let error = String::from_utf8_lossy(&output.stderr).trim().to_string();
                    return Err(ToolError::Message(if error.is_empty() {
                        format!(
                            "fd exited with code {}",
                            output
                                .status
                                .code()
                                .map_or("null".into(), |n| n.to_string())
                        )
                    } else {
                        error
                    }));
                }
                // `lines` already folds a `\r\n` ending, so trimming here would only corrupt a real
                // file name that begins or ends with whitespace.
                fd_result_lines(&text).map(str::to_owned).collect()
            };
            let listed = results.len();
            let mut visible = Vec::with_capacity(listed);
            for result in results {
                let path = Path::new(&result);
                let candidate = if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    root.join(path)
                };
                // SAFETY-DIVERGENCE(packages/tools/src/tools/find.ts): a hard link, alias or identity file met by the
                // search is left out instead of failing the whole search. Named as the root it is refused above.
                if identity.refused_path(&candidate).await?.is_some() {
                    continue;
                }
                visible.push(result);
            }
            let results: Vec<String> = match &walk {
                None => visible,
                Some(walk) => visible
                    .into_iter()
                    .filter(|result| {
                        let entry = lexical_walk_path(&root.join(result));
                        !walk.excludes_below(&root, &entry)
                    })
                    .take(limit)
                    .collect(),
            };
            // Entries left out by the identity guard still used the search's result slots, so a walk capped before
            // filtering reports the limit even when it left nothing visible. With a filtered walk the cap applies
            // after filtering instead.
            let limited = if walk.is_some() {
                results.len() >= limit
            } else {
                listed > 0 && listed >= limit
            };
            if results.is_empty() && !limited {
                return Ok(ToolResult::text(NO_FILES));
            }
            let results: Vec<_> = results
                .iter()
                .map(|r| relativize_find_result_path(r, &root))
                .collect();
            // The search can stop at its limit with every match left out: say both.
            let listing = if results.is_empty() {
                NO_FILES.to_owned()
            } else {
                results.join("\n")
            };
            let truncated = truncate_head(
                &listing,
                TruncationOptions {
                    max_lines: usize::MAX,
                    ..Default::default()
                },
            );
            let mut details = serde_json::Map::new();
            let mut notices = Vec::new();
            if limited {
                details.insert("resultLimitReached".into(), json!(limit));
                notices.push(if custom {
                    format!("{limit} results limit reached")
                } else {
                    format!(
                        "{limit} results limit reached. Use limit={} for more, or refine pattern",
                        limit.saturating_mul(2)
                    )
                });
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
        })
    });
    let mut tool = ToolDefinition::new(
        "find",
        "Search for files by glob pattern. Returns matching file paths relative to the search directory. Respects .gitignore. Output is truncated to 1000 results or 50KB (whichever is hit first).",
        json!({"type":"object","properties":{"pattern":{"type":"string","description":"Glob pattern to match files, e.g. '*.ts', '**/*.json', or 'src/**/*.spec.ts'"},"path":{"type":"string","description":"Directory to search in (default: current directory)"},"limit":{"type":"number","description":"Maximum number of results (default: 1000)"}},"required":["pattern"]}),
        execute,
    );
    tool.workspace_effect = Some(crate::definition::ToolWorkspaceEffect::Read);
    tool.prompt_snippet = Some("Find files by glob pattern (respects .gitignore)".into());
    if server_pinned {
        tool.server_pinned = Some(true);
    }
    tool
}

#[cfg(test)]
mod find_input_tests {
    use super::*;
    fn parse(extra: serde_json::Value) -> Result<FindToolInput, serde_json::Error> {
        let mut params = serde_json::json!({"pattern": "*"});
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

    #[test]
    fn result_lines_keep_names_that_start_or_end_with_whitespace() {
        // A tool would trim these into paths that do not exist.
        let text = " a.txt \nplain.txt\n\n";
        let lines: Vec<&str> = super::fd_result_lines(text).collect();
        assert_eq!(lines, vec![" a.txt ", "plain.txt"]);
    }

    #[test]
    fn windows_separator_patterns_match_backslash_paths() {
        let args = maho_machine_ops::windows_path_args("src/*.rs").expect("windows fd args");
        assert_eq!(args[0], "--regex");
        assert_eq!(args[2], "--full-path");
        let regex = regex::Regex::new(&args[4]).expect("compiled regex");
        assert!(regex.is_match(r"C:\work\src\a.rs"));
        assert!(!regex.is_match(r"C:\work\src\deep\a.rs"));
    }

    #[test]
    fn fd_pattern_args_use_glob_for_names_and_full_path_for_separators() {
        let by_name = super::fd_pattern_args("*.rs").expect("args");
        assert_eq!(
            by_name,
            vec!["--glob".to_owned(), "--".to_owned(), "*.rs".to_owned()]
        );
        #[cfg(not(windows))]
        {
            let by_path = super::fd_pattern_args("src/*.rs").expect("args");
            assert_eq!(
                by_path,
                vec![
                    "--glob".to_owned(),
                    "--full-path".to_owned(),
                    "--".to_owned(),
                    "**/src/*.rs".to_owned()
                ]
            );
        }
        #[cfg(windows)]
        {
            let by_path = super::fd_pattern_args("src/*.rs").expect("args");
            assert_eq!(by_path[0], "--regex");
            assert_eq!(by_path[2], "--full-path");
        }
    }
}
