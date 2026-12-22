use super::{
    paths::{path_order, relative_path},
    process::{check, run},
};
use crate::{definition::AbortSignal, grep::engine::*};
use maho_machine_ops::identity_walk;
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Instant,
};

#[derive(Debug)]
pub struct Root {
    pub path: PathBuf,
    pub alias: PathBuf,
    pub cwd: PathBuf,
    /// rg searches an explicitly named file as-is: no walk, ignore, glob, type or size filter applies.
    pub file: bool,
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub absolute: PathBuf,
    pub canonical: PathBuf,
    pub display: String,
    pub root: Arc<Root>,
    pub size: u64,
    /// One-based position in the complete filtered candidate order, including binary files.
    pub ordinal: u32,
    pub binary: bool,
}

/// Node's `realpath`: on Windows a drive path (`C:\...`), never the verbatim `\\?\C:\...` form that
/// `std::fs::canonicalize` returns, which rg's anchored globs and relative paths cannot match.
async fn realpath(path: impl AsRef<Path>) -> std::io::Result<PathBuf> {
    tokio::fs::canonicalize(path)
        .await
        .map(|canonical| dunce::simplified(&canonical).to_path_buf())
}

fn io_error(error: std::io::Error) -> GrepEngineError {
    GrepEngineError::EngineUnavailable(error.to_string())
}

/// Lexical `path.resolve` over an already absolute base.
pub(crate) fn resolve(base: &Path, relative: &str) -> PathBuf {
    let mut result = PathBuf::new();
    for component in base.join(relative).components() {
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

pub async fn resolve_roots(
    request: &GrepEngineRequest,
    result: &mut GrepEngineResult,
) -> Result<Vec<Arc<Root>>, GrepEngineError> {
    let mut roots = Vec::new();
    let mut seen = HashSet::new();
    for path in &request.paths {
        if !seen.insert(path) {
            continue;
        }
        let (info, canonical) = tokio::join!(tokio::fs::metadata(path), realpath(path));
        match (info, canonical) {
            (Ok(info), Ok(canonical)) => {
                // Anchored rg globs use the OS cwd (canonical even for /var aliases on macOS).
                let cwd = if info.is_dir() {
                    canonical.clone()
                } else {
                    canonical
                        .parent()
                        .map_or_else(|| canonical.clone(), Path::to_path_buf)
                };
                roots.push(Arc::new(Root {
                    path: canonical,
                    alias: PathBuf::from(path),
                    cwd,
                    file: info.is_file(),
                }));
            }
            (Err(error), _) | (_, Err(error)) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    return Err(io_error(error));
                }
                result.missing_paths.push(path.clone());
            }
        }
    }
    if roots.is_empty() {
        return Err(GrepEngineError::PathNotFound(format!(
            "No search paths exist: {}",
            request.paths.join(", ")
        )));
    }
    Ok(roots)
}

fn split_nul(output: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(output)
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn escape_rg_glob(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '[' | ']' | '*' | '?' | '{' | '}' | '!' => {
                escaped.push('[');
                escaped.push(ch);
                escaped.push(']');
            }
            '\\' => escaped.push('/'),
            other => escaped.push(other),
        }
    }
    escaped
}

#[allow(clippy::too_many_arguments)]
pub async fn enumerate_candidates(
    roots: &[Arc<Root>],
    cwd: &Path,
    walk: &[String],
    result: &mut GrepEngineResult,
    deadline: Instant,
    signal: &AbortSignal,
    excluded_directories: &[PathBuf],
    hides: impl Fn(&Path, &std::fs::Metadata) -> std::io::Result<bool>,
) -> Result<Vec<Candidate>, GrepEngineError> {
    let mut candidates: BTreeMap<PathBuf, Candidate> = BTreeMap::new();
    for root in roots {
        let policy = identity_walk(&root.path)
            .await
            .map_err(|error| GrepEngineError::EngineUnavailable(error.message))?;
        let mut prune: Vec<String> = policy
            .globs()
            .iter()
            .flat_map(|glob| {
                [
                    "-g".to_owned(),
                    format!("!{glob}"),
                    "-g".to_owned(),
                    format!("!{glob}/**"),
                ]
            })
            .collect();
        // Keep rg from walking into any protected identity directory beneath this root (senpi#7528).
        // Anchor with a leading `/` so a same-named directory deeper in the tree stays searchable.
        for dir in excluded_directories {
            if let Ok(rel) = dir.strip_prefix(&root.path)
                && !rel.as_os_str().is_empty()
            {
                let escaped = escape_rg_glob(&rel.to_string_lossy());
                prune.extend(["-g".into(), format!("!/{escaped}")]);
                prune.extend(["-g".into(), format!("!/{escaped}/**")]);
            }
        }
        // rg --sort uses the serial ignore walker, which still opens rule files in skipped
        // directories; the parallel walker prunes before add_child(). Order is sorted below.
        let order: Vec<String> = if prune.is_empty() {
            ["--sort", "path"].map(str::to_owned).to_vec()
        } else {
            ["--threads", "2"].map(str::to_owned).to_vec()
        };
        let listed = if root.file {
            vec![root.path.to_string_lossy().into_owned()]
        } else {
            let mut args: Vec<String> = ["--files", "--null"].map(str::to_owned).to_vec();
            args.extend(order);
            args.extend(walk.iter().cloned());
            args.extend(prune);
            args.extend(["--".into(), root.path.to_string_lossy().into_owned()]);
            split_nul(&run(&args, &root.cwd, None, deadline, signal).await?)
        };
        for path in listed {
            check(deadline, signal)?;
            let absolute = resolve(&root.cwd, &path);
            // PERF-DIVERGENCE(senpi grep): upstream uses sync fs per file; this port runs canonicalize and metadata concurrently instead of two serial blocking-pool hops. Error precedence and abort checks keep the same order, so results are identical.
            let (canonical, metadata) =
                tokio::join!(realpath(&absolute), tokio::fs::metadata(&absolute));
            let (canonical, metadata) = match (canonical, metadata) {
                (Ok(canonical), Ok(metadata)) => (canonical, metadata),
                (Err(error), _) | (_, Err(error)) => {
                    // A named file that vanished after root resolution fails like rg's own listing did.
                    if root.file && error.kind() == std::io::ErrorKind::NotFound {
                        return Err(GrepEngineError::EngineUnavailable(format!(
                            "{}: No such file or directory",
                            root.path.display()
                        )));
                    }
                    return Err(io_error(error));
                }
            };
            // Drop protected identity files and their hard-link aliases before rg ever reads them (senpi#7528).
            if hides(&canonical, &metadata).map_err(io_error)? {
                continue;
            }
            let inner = relative_path(&absolute, &root.path);
            let alias = if inner.is_empty() {
                root.alias.clone()
            } else {
                resolve(&root.alias, &inner)
            };
            let mut display = relative_path(&alias, cwd);
            if display.is_empty() {
                display = alias
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
            }
            if candidates
                .get(&canonical)
                .is_none_or(|old| path_order(&display, &old.display).is_lt())
            {
                candidates.insert(
                    canonical.clone(),
                    Candidate {
                        absolute,
                        canonical,
                        display,
                        root: Arc::clone(root),
                        size: metadata.len(),
                        ordinal: 0,
                        binary: false,
                    },
                );
            }
        }
    }
    let mut binary_paths = BTreeSet::new();
    let mut skipped_paths = BTreeSet::new();
    // Every candidate is classified over its whole content through an identity-authorized descriptor.
    for candidate in candidates.values() {
        check(deadline, signal)?;
        match super::pinned_files::contains_nul(&candidate.absolute, deadline, signal).await {
            Ok(true) => {
                binary_paths.insert(candidate.canonical.clone());
            }
            Ok(false) => {}
            Err(super::pinned_files::PinnedFileError::Refused(message)) => {
                return Err(GrepEngineError::EngineUnavailable(message));
            }
            Err(super::pinned_files::PinnedFileError::Interrupted(error)) => return Err(error),
            Err(super::pinned_files::PinnedFileError::Io(message)) => {
                result.warnings.push(maho_grep::GrepWarning {
                    path: Some(candidate.display.clone()),
                    code: "IO_ERROR".into(),
                    message,
                });
                skipped_paths.insert(candidate.canonical.clone());
            }
        }
    }
    candidates.retain(|canonical, _| !skipped_paths.contains(canonical));
    result.skipped_binary = u32::try_from(
        binary_paths
            .iter()
            .filter(|path| candidates.contains_key(*path))
            .count(),
    )
    .unwrap_or(u32::MAX);
    let mut ordered: Vec<_> = candidates.into_values().collect();
    ordered.sort_by(|a, b| path_order(&a.display, &b.display));
    for (index, candidate) in ordered.iter_mut().enumerate() {
        candidate.ordinal = u32::try_from(index + 1).unwrap_or(u32::MAX);
        candidate.binary = binary_paths.contains(&candidate.canonical);
    }
    Ok(ordered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn explicit_files_are_classified_in_process() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut paths = Vec::new();
        for index in 0..60 {
            let dir = temp.path().join(format!("dir {index}"));
            std::fs::create_dir_all(&dir).expect("dir");
            let file = dir.join(format!("file_{index}.ts"));
            if index == 7 {
                std::fs::write(&file, b"needle\0binary\n").expect("binary");
            } else {
                std::fs::write(&file, "needle\n").expect("text");
            }
            paths.push(file.to_string_lossy().into_owned());
        }
        let cwd = temp.path().to_string_lossy().into_owned();
        let request = GrepEngineRequest {
            pattern: "needle".into(),
            cwd: cwd.clone(),
            paths,
            ..Default::default()
        };
        let mut result = GrepEngineResult {
            matches: Vec::new(),
            file_counts: Vec::new(),
            counts: maho_grep::GrepCounts {
                matches: Some(0),
                files: 0,
                exact: true,
            },
            files_searched: 0,
            files_total: None,
            resume_after: None,
            limit_reached: false,
            per_file_limit_reached: false,
            skipped_binary: 0,
            missing_paths: Vec::new(),
            warnings: Vec::new(),
            timed_out: false,
            elapsed_ms: 0.0,
            effective_pattern: "needle".into(),
            pattern_kind: "regex".into(),
            regex_engine: "rust".into(),
        };
        let roots = resolve_roots(&request, &mut result)
            .await
            .expect("resolve roots");
        let guard = crate::grep::roots::IdentityGuard::load()
            .await
            .expect("load identity guard");
        let ordered = enumerate_candidates(
            &roots,
            Path::new(&cwd),
            &[],
            &mut result,
            Instant::now() + Duration::from_secs(30),
            &AbortSignal::default(),
            &guard.dirs,
            |canonical, metadata| guard.hides(canonical, metadata),
        )
        .await
        .expect("enumerate");
        assert_eq!(ordered.len(), 60);
        assert_eq!(result.skipped_binary, 1);
        assert_eq!(ordered.iter().filter(|c| c.binary).count(), 1);
    }
    #[tokio::test]
    async fn hidden_candidates_stay_contiguously_numbered_for_resume_cursor() {
        let directory = tempfile::tempdir().expect("tempdir");
        for name in ["f0.txt", "f1.txt", "f2.txt", "f3.txt", "f4.txt"] {
            std::fs::write(directory.path().join(name), "needle\n").expect("write fixture");
        }
        let root_path = realpath(directory.path()).await.expect("realpath root");
        let hidden = realpath(directory.path().join("f1.txt"))
            .await
            .expect("realpath hidden");
        let roots = vec![Arc::new(Root {
            path: root_path.clone(),
            alias: root_path.clone(),
            cwd: root_path.clone(),
            file: false,
        })];
        let mut result = GrepEngineResult {
            matches: Vec::new(),
            file_counts: Vec::new(),
            counts: maho_grep::GrepCounts {
                matches: Some(0),
                files: 0,
                exact: true,
            },
            files_searched: 0,
            files_total: None,
            resume_after: None,
            limit_reached: false,
            per_file_limit_reached: false,
            skipped_binary: 0,
            missing_paths: Vec::new(),
            warnings: Vec::new(),
            timed_out: false,
            elapsed_ms: 0.0,
            effective_pattern: "needle".into(),
            pattern_kind: "regex".into(),
            regex_engine: "rust".into(),
        };
        let ordered = enumerate_candidates(
            &roots,
            &root_path,
            &[],
            &mut result,
            Instant::now() + Duration::from_secs(30),
            &AbortSignal::default(),
            &[],
            |canonical, _| Ok(canonical == hidden),
        )
        .await
        .expect("enumerate candidates");
        let names: Vec<&str> = ordered.iter().map(|c| c.display.as_str()).collect();
        assert_eq!(names, ["f0.txt", "f2.txt", "f3.txt", "f4.txt"]);
        for candidate in &ordered {
            assert_eq!(
                ordered[candidate.ordinal as usize - 1].display,
                candidate.display
            );
        }
        assert_eq!(
            ordered.last().expect("last candidate").ordinal as usize,
            ordered.len()
        );
    }
}
