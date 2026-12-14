use maho_core::generated_shim_banner::is_generated_shim;
use std::path::{Component, Path, PathBuf};

/// The global builtin defaults (`maho-cli`'s `extension_registry::GLOBAL_DEFAULT_EXTENSION_IDS`, which this
/// crate cannot depend on). senpi keeps them in their own module for the same reason.
const GLOBAL_DEFAULT_EXTENSION_IDS: [&str; 4] = ["diff", "files", "prompt-url-widget", "tps"];

fn resolve(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut resolved = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            Component::Normal(_) | Component::RootDir | Component::Prefix(_) => {
                resolved.push(component.as_os_str())
            }
        }
    }
    resolved
}

/// A default shim that is gone is the same sibling churn as a rewritten one: the seed step writes it
/// back on the next start, so another session's removal would otherwise turn into a reload loop
/// (senpi#7830, fixed in v2026.11.30-2 by senpi#7836). An engine from before senpi#7782 deletes the
/// shim as dead because the bundle-only package has no builtin module for it.
fn is_removed_global_default_shim(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".js"))
        .is_some_and(|id| GLOBAL_DEFAULT_EXTENSION_IDS.contains(&id))
        && !path.exists()
}

pub fn exclude_generated_extension_shims(paths: &[PathBuf], agent_dir: &Path) -> Vec<PathBuf> {
    let extensions = resolve(&agent_dir.join("extensions"));
    paths
        .iter()
        .filter(|path| {
            let inside = path
                .parent()
                .is_some_and(|parent| resolve(parent) == extensions);
            !(inside
                && (is_removed_global_default_shim(path)
                    || std::fs::read_to_string(path)
                        .is_ok_and(|content| is_generated_shim(&content))))
        })
        .cloned()
        .collect()
}
