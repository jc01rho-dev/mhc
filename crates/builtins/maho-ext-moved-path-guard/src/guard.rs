//! Why a call must not run (senpi `index.ts`). The one rule (senpi#9424): it may only when every path it names
//! was checked to the end and none has moved. There is no limit on the number of paths nor on the time all of
//! them take (senpi#9549); one whose lookup fails or does not answer refuses the whole call.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use maho_ext_gpt_apply_patch::text::extract_patched_paths;
use serde_json::Value;

use crate::command_paths::{absolute_as_written, command_paths, is_own_stream};
use crate::lookups::Lookups;
use crate::network::{HostResolver, network_path_problem, resolve_host};
use crate::tool_classes::{MovedPathToolClass, moved_path_tool_class};
use crate::walk::{MovedPath, Walk};

/// Strings an unclassified tool's arguments may hold; a call with more is refused as a whole, never scanned in
/// part.
const MAX_ARGUMENT_STRINGS: usize = 4096;

struct Target {
    path: PathBuf,
    /// A read-only target counts only when it is missing (the hint case).
    only_if_missing: bool,
    /// The path may be plain text, see `CommandPath`.
    guess: bool,
}

/// The guard for one user's home.
pub struct MovedPathGuard {
    pub(crate) home: PathBuf,
    pub(crate) windows: bool,
    pub(crate) lookups: Lookups,
    pub(crate) hosts: HostResolver,
}

fn all_strings<'a>(value: &'a Value, found: &mut Vec<&'a str>) {
    if found.len() > MAX_ARGUMENT_STRINGS {
        return;
    }
    match value {
        Value::String(text) => found.push(text),
        Value::Array(items) => items.iter().for_each(|item| all_strings(item, found)),
        Value::Object(items) => items.values().for_each(|item| all_strings(item, found)),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn strings_of(value: &Value) -> Vec<&str> {
    match value {
        Value::String(text) => vec![text],
        Value::Array(items) => items.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

fn moved_reason(moved: &MovedPath) -> String {
    format!(
        "This folder moved to {}. Use {}.",
        moved.moved_to.display(),
        moved.mapped_path.display()
    )
}

fn unchecked_reason(path: &str, why: &str) -> String {
    format!("Could not check whether {path} is in a folder that moved: {why}. Nothing was run.")
}

impl MovedPathGuard {
    pub fn new(home: PathBuf) -> Self {
        Self {
            home,
            windows: cfg!(windows),
            lookups: Lookups::default(),
            hosts: resolve_host,
        }
    }

    /// The paths a call names, or `None` when it holds more text than is scanned.
    fn targets(&self, tool_name: &str, input: &Value, cwd: &Path) -> Option<Vec<Target>> {
        let written = |path: &str, only_if_missing: bool| Target {
            path: absolute_as_written(cwd, path),
            only_if_missing,
            guess: false,
        };
        let named = |text: &str, is_command: bool| {
            command_paths(text, cwd, &self.home, self.windows)
                .into_iter()
                .filter(|named| !is_own_stream(&named.path))
                .map(move |named| Target {
                    path: named.path,
                    only_if_missing: false,
                    guess: named.guess || !is_command,
                })
        };
        Some(match moved_path_tool_class(tool_name) {
            Some(MovedPathToolClass::Patch) => {
                extract_patched_paths(&strings_of(&input["input"]).join("\n"))
                    .iter()
                    .map(|path| written(path, false))
                    .collect()
            }
            Some(MovedPathToolClass::Command { field }) => {
                std::iter::once(written(&cwd.to_string_lossy(), false))
                    .chain(named(&strings_of(&input[field]).join("\n"), true))
                    .collect()
            }
            Some(MovedPathToolClass::Paths { write, read }) => write
                .iter()
                .map(|field| (field, false))
                .chain(read.iter().map(|field| (field, true)))
                .flat_map(|(field, only_if_missing)| {
                    strings_of(&input[*field])
                        .into_iter()
                        .map(move |path| written(path, only_if_missing))
                })
                .collect(),
            None => {
                let mut strings = Vec::new();
                all_strings(input, &mut strings);
                if strings.len() > MAX_ARGUMENT_STRINGS {
                    return None;
                }
                // SAFETY-DIVERGENCE(senpi moved-path-guard/index.ts): reads all strings as one text, where
                // quotes in two of them pair up and hide what lies between; mhc also reads each on its own.
                let mut seen = HashSet::new();
                named(&strings.join("\n"), false)
                    .chain(strings.iter().flat_map(|text| named(text, false)))
                    .filter(|target| seen.insert(target.path.clone()))
                    .collect()
            }
            Some(MovedPathToolClass::FilesystemPolicy | MovedPathToolClass::None) => Vec::new(),
        })
    }

    async fn refusal(&self, targets: &[Target]) -> Option<String> {
        let walk = Walk {
            home: &self.home,
            lookups: &self.lookups,
            windows: self.windows,
            hosts: self.hosts,
        };
        let paths = targets
            .iter()
            .map(|target| target.path.as_path())
            .collect::<Vec<_>>();
        if let Some(problem) = network_path_problem(&walk, &paths).await {
            return Some(unchecked_reason(&problem.path, &problem.why));
        }
        for target in targets {
            // A failure here leaves the question to the walk.
            if target.only_if_missing && walk.exists(&target.path).await.unwrap_or(false) {
                continue;
            }
            match walk.moved_path(&target.path, target.guess).await {
                Ok(None) => {}
                Ok(Some(moved)) => return Some(moved_reason(&moved)),
                Err(error) => {
                    return Some(unchecked_reason(
                        &target.path.to_string_lossy(),
                        &error.message,
                    ));
                }
            }
        }
        None
    }

    /// Why a file tool may not touch `canonical_path`: a write into a moved prefix, or a read of a moved path
    /// that is gone, which would otherwise end in `ENOENT`.
    pub async fn check_path(&self, canonical_path: &Path, writes: bool) -> Option<String> {
        self.refusal(&[Target {
            path: canonical_path.to_path_buf(),
            only_if_missing: !writes,
            guess: false,
        }])
        .await
    }

    /// Why a tool call naming paths outside the filesystem policy must not run.
    pub async fn check_call(&self, tool_name: &str, input: &Value, cwd: &Path) -> Option<String> {
        match self.targets(tool_name, input, cwd) {
            Some(targets) => self.refusal(&targets).await,
            None => Some(format!(
                "Could not check whether this call names a folder that moved: it holds more than {MAX_ARGUMENT_STRINGS} text values. Nothing was run. Split it into smaller calls."
            )),
        }
    }
}
