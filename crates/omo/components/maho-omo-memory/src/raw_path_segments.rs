//! Raw path segment helpers for `guard` (`raw-path-segments.ts`, omo #11925 / fef7391908).

use std::path::{Path, PathBuf};

/// Drops empty and `.` segments on POSIX while preserving leading `/` and `..` so link-then-`..`
/// climbs stay faithful when passed to nearest-existing canonicalization.
pub fn without_noop_segments(target: &str) -> String {
    if target == "/" {
        return "/".to_owned();
    }
    let kept: Vec<&str> = target
        .split('/')
        .enumerate()
        .filter(|&(index, segment)| index == 0 || (!segment.is_empty() && segment != "."))
        .map(|(_, segment)| segment)
        .collect();
    let joined = kept.join("/");
    if target.starts_with('/') && joined.is_empty() {
        "/".to_owned()
    } else {
        joined
    }
}

/// The canonical form of the longest parent prefix of `target` that `canonicalize` resolves,
/// for a raw path that cannot be canonicalized whole (e.g. a `..` after a missing segment).
pub fn deepest_canonical_prefix(
    target: &Path,
    mut canonicalize: impl FnMut(&Path) -> Option<PathBuf>,
) -> Option<PathBuf> {
    let mut current = target;
    while let Some(prefix) = current.parent() {
        if prefix.as_os_str().is_empty() {
            break;
        }
        if let Some(canonical) = canonicalize(prefix) {
            return Some(canonical);
        }
        current = prefix;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_noop_segments_preserves_parent_traversal_and_root() {
        assert_eq!(without_noop_segments("/"), "/");
        assert_eq!(without_noop_segments("///"), "/");
        assert_eq!(
            without_noop_segments("/own/link//missing/./../system/persona.md"),
            "/own/link/missing/../system/persona.md"
        );
    }

    #[test]
    fn deepest_canonical_prefix_walks_parents_until_resolved() {
        let target = Path::new("/ws/foreign-link/missing/../persona.md");
        let mut seen = Vec::new();
        let resolved = deepest_canonical_prefix(target, |prefix| {
            seen.push(prefix.to_path_buf());
            (prefix == Path::new("/ws/foreign-link/missing"))
                .then(|| PathBuf::from("/agents/foreign/repo/system/missing"))
        });
        assert_eq!(
            resolved,
            Some(PathBuf::from("/agents/foreign/repo/system/missing"))
        );
        assert_eq!(
            seen,
            vec![
                PathBuf::from("/ws/foreign-link/missing/.."),
                PathBuf::from("/ws/foreign-link/missing"),
            ]
        );
    }
}
