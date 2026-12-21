//! omo packages/account-core/src/keychain-helper/location.ts: which helper copies exist, and
//! which of them pass the signature check.

use std::path::{Path, PathBuf};

use super::signature::SignatureVerdict;

/// The answer of a location search: one verified copy, none at all, or the copies it refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelperLocation {
    Found { path: PathBuf },
    Missing,
    Invalid { rejected: Vec<PathBuf> },
}

/// The two candidates every store-inlining bundle tries first, relative to its own file (design 1,
/// shape A): "<two levels up>/bin/darwin/omo-keychain" (the omo-ai package, the compiled payload),
/// then "<two levels up>/omo-keychain" (the desktop runtime directory).
#[must_use]
pub fn bundle_candidates(module_file: &Path) -> Vec<PathBuf> {
    // dirname(dirname(dirname(fileURLToPath(moduleUrl)))): the file, its directory, then two up.
    let Some(root) = module_file
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
    else {
        return Vec::new();
    };
    vec![
        root.join("bin").join("darwin").join("omo-keychain"),
        root.join("omo-keychain"),
    ]
}

/// The helper that sits beside the running executable: `<dir of exec_path>/omo-keychain` (upstream
/// `executableCandidates`). Under Bun or Node that copy may simply be missing and is skipped; a
/// compiled binary ships its helper next to it.
///
/// Rejects an absent path (`current_exe` failed, so the CWD is never searched), a nonabsolute path,
/// an empty path, and a path with no nonempty parent: each names no `<dir>/omo-keychain` copy.
#[must_use]
pub fn executable_candidates(exec_path: Option<&Path>) -> Vec<PathBuf> {
    let Some(exec_path) = exec_path else {
        return Vec::new();
    };
    if !exec_path.is_absolute() {
        return Vec::new();
    }
    let Some(dir) = exec_path.parent() else {
        return Vec::new();
    };
    if dir.as_os_str().is_empty() {
        return Vec::new();
    }
    vec![dir.join("omo-keychain")]
}

/// The ordered helper copies one store search tries (upstream `storeCandidates`): what entry points
/// registered first, then the bundle's own copies, then the helper beside the running executable, then
/// machine-wide copies. The registered slice order is preserved and the fork's standalone runtime
/// versions stay inside `machine_candidates`; no extra sort or dedupe happens here.
#[must_use]
pub fn store_candidates(
    registered: &[PathBuf],
    module_file: &Path,
    exec_path: Option<&Path>,
    home: &str,
    arch: &str,
) -> Vec<PathBuf> {
    let mut candidates = registered.to_vec();
    candidates.extend(bundle_candidates(module_file));
    candidates.extend(executable_candidates(exec_path));
    candidates.extend(
        machine_candidates(home, arch)
            .into_iter()
            .map(PathBuf::from),
    );
    candidates
}

/// The architecture directory the desktop app's copies live under. Upstream reads `process.arch`, which
/// spells Apple Silicon `arm64`; a Rust caller passing `std::env::consts::ARCH` spells it `aarch64` and
/// Intel `x86_64`, so both spellings answer the same directory.
pub(crate) fn runtime_arch(arch: &str) -> &'static str {
    match arch {
        "arm64" | "aarch64" => "arm64",
        _ => "x64",
    }
}

fn release_parts(version: &str) -> Option<([u64; 3], Option<&str>)> {
    let (core, pre) = match version.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (version, None),
    };
    let mut parts = [0u64; 3];
    for (index, part) in core.split('.').enumerate() {
        if index >= 3 || part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        parts[index] = part.parse().ok()?;
    }
    if core.split('.').count() != 3 {
        return None;
    }
    if let Some(pre) = pre
        && (pre.is_empty()
            || !pre.split('.').all(|piece| {
                !piece.is_empty() && piece.bytes().all(|byte| byte.is_ascii_alphanumeric())
            }))
    {
        return None;
    }
    Some((parts, pre))
}

fn newest_first(left: &str, right: &str) -> std::cmp::Ordering {
    let (Some((a_core, a_pre)), Some((b_core, b_pre))) =
        (release_parts(left), release_parts(right))
    else {
        return std::cmp::Ordering::Equal;
    };
    let core = b_core.cmp(&a_core);
    if core != std::cmp::Ordering::Equal {
        return core;
    }
    match (a_pre, b_pre) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Less,
        (Some(_), None) => std::cmp::Ordering::Greater,
        (Some(a_pre), Some(b_pre)) => {
            let a_parts: Vec<&str> = a_pre.split('.').collect();
            let b_parts: Vec<&str> = b_pre.split('.').collect();
            for (a_part, b_part) in a_parts.iter().zip(b_parts.iter()) {
                let a_num = a_part.parse::<u64>();
                let b_num = b_part.parse::<u64>();
                // Semver precedence: numeric identifiers always have LOWER precedence than
                // non-numeric ones, so newest-first the alphanumeric side wins.
                let order = match (a_num, b_num) {
                    (Ok(a_num), Ok(b_num)) => b_num.cmp(&a_num),
                    (Ok(_), Err(_)) => std::cmp::Ordering::Greater,
                    (Err(_), Ok(_)) => std::cmp::Ordering::Less,
                    (Err(_), Err(_)) => b_part.cmp(a_part),
                };
                if order != std::cmp::Ordering::Equal {
                    return order;
                }
            }
            b_parts.len().cmp(&a_parts.len())
        }
    }
}

/// The release versions a standalone omo provisioned under `~/.omo/binary-runtime/`; none when it has none.
fn standalone_runtime_versions(home: &str) -> Vec<String> {
    let omo_home = crate::account_home::omo_home_in(home);
    let omo_home_str = omo_home.to_string_lossy();
    std::fs::read_dir(posix_join(&[&omo_home_str, "binary-runtime"]))
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| entry.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Other signature-valid copies on this machine, tried after the bundle's own (addendum rows 9 and
/// 10): the desktop app's copies, a bun-global omo-ai install, and each runtime a standalone omo
/// provisioned, whose signed helper sits beside its binary (`binary-runtime/<version>/omo-keychain`,
/// newest release first). A dev build's own helper is unsigned, so these are the copies it can use
/// (omo#13749). These are macOS paths, so they are joined with POSIX separators on every host.
#[must_use]
pub fn machine_candidates(home: &str, arch: &str) -> Vec<String> {
    machine_candidates_with_versions(home, arch, standalone_runtime_versions(home))
}

fn machine_candidates_with_versions(
    home: &str,
    arch: &str,
    runtime_versions: Vec<String>,
) -> Vec<String> {
    let arch = runtime_arch(arch);
    let mut candidates = vec![
        format!("/Applications/OmO.app/Contents/Resources/omo-runtime/darwin-{arch}/omo-keychain"),
        posix_join(&[
            home,
            "Applications",
            "OmO.app",
            "Contents",
            "Resources",
            "omo-runtime",
            &format!("darwin-{arch}"),
            "omo-keychain",
        ]),
        posix_join(&[
            home,
            ".bun",
            "install",
            "global",
            "node_modules",
            "omo-ai",
            "bin",
            "darwin",
            "omo-keychain",
        ]),
    ];
    let mut standalone: Vec<String> = runtime_versions
        .into_iter()
        .filter(|version| release_parts(version).is_some())
        .collect();
    standalone.sort_by(|a, b| newest_first(a, b));
    let omo_home = crate::account_home::omo_home_in(home);
    let omo_home_str = omo_home.to_string_lossy().into_owned();
    candidates.extend(
        standalone
            .iter()
            .map(|version| posix_join(&[&omo_home_str, "binary-runtime", version, "omo-keychain"])),
    );
    candidates
}

/// posix.join: every component after the first is joined with "/" and empty components fall away,
/// whatever the host separator is.
fn posix_join(parts: &[&str]) -> String {
    let mut out = String::new();
    for part in parts {
        if part.is_empty() {
            continue;
        }
        if out.is_empty() {
            out.push_str(part);
        } else if out.ends_with('/') {
            out.push_str(part.trim_start_matches('/'));
        } else {
            out.push('/');
            out.push_str(part.trim_start_matches('/'));
        }
    }
    out
}

/// The first candidate that exists AND passes the signature check. A missing candidate is skipped.
/// A present candidate that fails the check is never used and is reported; the search continues
/// only to other verified copies (addendum row 10). Never PATH, never an environment variable.
#[must_use]
pub fn locate_helper<P, F>(candidates: &[P], verify: F) -> HelperLocation
where
    P: AsRef<Path>,
    F: Fn(&Path) -> SignatureVerdict,
{
    let mut rejected = Vec::new();
    for path in candidates {
        let path = path.as_ref();
        match verify(path) {
            SignatureVerdict::Valid => {
                return HelperLocation::Found {
                    path: path.to_path_buf(),
                };
            }
            SignatureVerdict::Invalid => rejected.push(path.to_path_buf()),
            SignatureVerdict::Missing => {}
        }
    }
    if rejected.is_empty() {
        HelperLocation::Missing
    } else {
        HelperLocation::Invalid { rejected }
    }
}
