//! Extension policy contracts and canonical paths for existing and new targets.
use crate::definition::{ToolError, ToolFuture};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    future::Future,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FilesystemOperation {
    Read,
    Enumerate,
    Write,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FilesystemPolicyRequest {
    pub operation: FilesystemOperation,
    pub canonical_path: PathBuf,
    pub tool_name: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FilesystemPolicyDecision {
    Allow,
    Deny { reason: String },
}
pub type FilesystemPolicyChecker = Arc<
    dyn Fn(FilesystemPolicyRequest) -> ToolFuture<'static, FilesystemPolicyDecision> + Send + Sync,
>;
/// senpi `FilesystemPolicy.prunesBelow(root, toolName)`: whether a walk `toolName` roots at `root` has to judge
/// each entry it reaches with `excludes_entry`; `false` lets the walk skip the per-entry check.
pub type WalkPruneCheck = Arc<dyn Fn(&Path, &str) -> bool + Send + Sync>;
/// senpi `FilesystemPolicy.excludesEntry(walked, toolName)`: whether an entry a search or listing walks, spelled
/// as walked, is left out. A left-out directory is pruned with everything below it.
pub type WalkEntryCheck = Arc<dyn Fn(&Path, &str) -> bool + Send + Sync>;
#[derive(Clone)]
pub struct FilesystemPolicy {
    pub check: FilesystemPolicyChecker,
    pub denied_roots: Option<Vec<PathBuf>>,
    /// `None` judges every walk when `excludes_entry` is set.
    pub prunes_below: Option<WalkPruneCheck>,
    /// `None` leaves every walked entry in (the policy only checks the paths tools are called with).
    pub excludes_entry: Option<WalkEntryCheck>,
}

/// The walk-entry judgement of every registered policy for one walk (senpi#7687): an entry is left out when
/// any policy that prunes below the walk's roots excludes it. Answers are remembered for the walk, so a
/// directory shared by many entries is judged once.
#[derive(Clone)]
pub struct WalkEntryFilter {
    tool: String,
    checks: Arc<Vec<WalkEntryCheck>>,
    judged: Arc<Mutex<HashMap<PathBuf, bool>>>,
}
impl WalkEntryFilter {
    /// Whether this one walked entry is left out.
    pub fn excludes(&self, entry: &Path) -> bool {
        if let Some(known) = self
            .judged
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(entry)
        {
            return *known;
        }
        let excluded = self.checks.iter().any(|check| check(entry, &self.tool));
        self.judged
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(entry.to_path_buf(), excluded);
        excluded
    }
    /// Whether an entry a walk from `root` reached is left out: it, or any directory the walk passed
    /// through below `root` to reach it, is excluded. The root itself was judged by the direct check.
    pub fn excludes_below(&self, root: &Path, entry: &Path) -> bool {
        let Ok(relative) = entry.strip_prefix(root) else {
            return self.excludes(entry);
        };
        let mut walked = root.to_path_buf();
        for component in relative.components() {
            walked.push(component);
            if self.excludes(&walked) {
                return true;
            }
        }
        false
    }
    /// [`Self::excludes_below`] from the deepest of `roots` that contains `entry`.
    pub fn excludes_below_any(&self, roots: &[PathBuf], entry: &Path) -> bool {
        match roots
            .iter()
            .filter(|root| entry.starts_with(root))
            .max_by_key(|root| root.components().count())
        {
            Some(root) => self.excludes_below(root, entry),
            None => self.excludes(entry),
        }
    }
}

/// Compose the walk-entry judgement for one walk `tool` roots at `roots`; `None` when no registered
/// policy prunes below any of them, so the walk runs unfiltered.
pub fn compose_walk_entry_filter(
    policies: &[FilesystemPolicy],
    roots: &[PathBuf],
    tool: &str,
) -> Option<WalkEntryFilter> {
    let checks: Vec<WalkEntryCheck> = policies
        .iter()
        .filter_map(|policy| {
            let excludes = policy.excludes_entry.as_ref()?;
            let prunes = policy
                .prunes_below
                .as_ref()
                .is_none_or(|prunes| roots.iter().any(|root| prunes(root.as_path(), tool)));
            prunes.then(|| Arc::clone(excludes))
        })
        .collect();
    if checks.is_empty() {
        return None;
    }
    Some(WalkEntryFilter {
        tool: tool.to_owned(),
        checks: Arc::new(checks),
        judged: Arc::default(),
    })
}

/// Resolves, per walk, the registered policies' walk-entry judgement for the walk's roots and tool name
/// (re-read per call, like [`FilesystemPolicyChecker`]); `Ok(None)` walks unfiltered.
pub type FilesystemWalkPolicy =
    Arc<dyn Fn(Vec<PathBuf>, String) -> ToolFuture<'static, Option<WalkEntryFilter>> + Send + Sync>;

pub async fn resolve_walk_entry_filter(
    source: Option<&FilesystemWalkPolicy>,
    roots: &[PathBuf],
    tool: &str,
) -> Result<Option<WalkEntryFilter>, ToolError> {
    match source {
        Some(source) => source(roots.to_vec(), tool.to_owned()).await,
        None => Ok(None),
    }
}

/// `path` with `.` dropped and `..` applied lexically, the spelling a walk reports for an entry it
/// reached by descending from an absolute root.
pub fn lexical_walk_path(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            component => result.push(component.as_os_str()),
        }
    }
    result
}
pub fn compose_filesystem_policies(
    policies: Vec<FilesystemPolicy>,
) -> Option<FilesystemPolicyChecker> {
    if policies.is_empty() {
        return None;
    }
    let policies = Arc::new(policies);
    Some(Arc::new(move |request| {
        let policies = Arc::clone(&policies);
        Box::pin(async move {
            for policy in policies.iter() {
                let decision = (policy.check)(request.clone()).await?;
                if matches!(decision, FilesystemPolicyDecision::Deny { .. }) {
                    return Ok(decision);
                }
            }
            Ok(FilesystemPolicyDecision::Allow)
        })
    }))
}

fn canonicalize_missing(path: &Path, depth: usize) -> std::io::Result<PathBuf> {
    if depth > 40 {
        return Err(crate::bounded_realpath::symlink_loop_error());
    }
    match std::fs::canonicalize(path) {
        Ok(path) => return Ok(path),
        Err(error) if crate::bounded_realpath::is_missing_path_error(&error) => {}
        Err(error) => return Err(error),
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_symlink() => {
            let target = std::fs::read_link(path)?;
            return canonicalize_missing(
                &path.parent().unwrap_or(Path::new("/")).join(target),
                depth + 1,
            );
        }
        Ok(_) => {}
        Err(error) if crate::bounded_realpath::is_missing_path_error(&error) => {}
        Err(error) => return Err(error),
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => Ok(canonicalize_missing(parent, depth)?.join(name)),
        _ => Ok(path.to_path_buf()),
    }
}
pub async fn canonicalize_filesystem_path(path: &Path) -> Result<PathBuf, ToolError> {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let target = path.clone();
    let opening = tokio::task::spawn_blocking(move || canonicalize_missing(&target, 0));
    let target = path.clone();
    // Spawned only when the first resolution misses its deadline: the future is polled lazily.
    let walking = async move {
        tokio::task::spawn_blocking(move || {
            crate::path_utils::realpath_without_open_strict(&target)
        })
        .await
    };
    resolve_in_time(
        &path,
        opening,
        walking,
        crate::bounded_realpath::RESOLUTION_DEADLINE_MS,
    )
    .await
}
/// The answer of `opening`, else of the open-free `walking`, each under `deadline_ms`. The walk still lstats
/// each component, which a wedged mount can hold just as long, so a path neither answers is refused
/// (senpi#9428).
async fn resolve_in_time(
    path: &Path,
    opening: impl Future<Output = Result<std::io::Result<PathBuf>, tokio::task::JoinError>>,
    walking: impl Future<Output = Result<std::io::Result<PathBuf>, tokio::task::JoinError>>,
    deadline_ms: u64,
) -> Result<PathBuf, ToolError> {
    use crate::bounded_realpath::with_resolution_deadline_ms;
    let answer = match with_resolution_deadline_ms(opening, deadline_ms).await {
        Some(answer) => Some(answer),
        None => with_resolution_deadline_ms(walking, deadline_ms).await,
    };
    match answer {
        Some(result) => Ok(result.map_err(|e| ToolError::Message(e.to_string()))??),
        None => Err(ToolError::Message(format!(
            "{} did not resolve before its deadline, so where it leads is unknown; refused",
            path.display()
        ))),
    }
}
pub async fn check_filesystem_policy(
    checker: Option<&FilesystemPolicyChecker>,
    path: &Path,
    operation: FilesystemOperation,
    tool: &str,
) -> Result<(), ToolError> {
    if let Some(check) = checker {
        let request = FilesystemPolicyRequest {
            operation,
            canonical_path: canonicalize_filesystem_path(path).await?,
            tool_name: tool.into(),
        };
        match check(request).await? {
            FilesystemPolicyDecision::Allow => {}
            FilesystemPolicyDecision::Deny { reason } => return Err(ToolError::Message(reason)),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_path_neither_resolution_answers_is_refused() {
        let refused = resolve_in_time(
            Path::new("/wedged/file"),
            std::future::pending(),
            std::future::pending(),
            10,
        )
        .await;
        let error = refused.expect_err("refused").to_string();
        assert!(error.contains("/wedged/file") && error.contains("refused"));
    }
}
