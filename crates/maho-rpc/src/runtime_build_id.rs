//! `runtimeBuildId`: which runtime a process actually loaded, as one content digest (senpi
//! `rpc/runtime-build-id.ts`). The id is `sha256:<64 hex>` over a canonical manifest built from contents
//! only: flavour, platform and architecture, the engine build text, the digests of the runtime files sorted
//! by relative path, one digest per launch-profile extension, and the launch-profile flags that change what a
//! host loads. No absolute path and no mutable state enters the manifest.
//!
//! A host computes its id ONCE, at startup; a binary replaced later at the same path leaves the running
//! host's id unchanged while a client started from the new binary computes a different one.
pub use crate::host_handover_request::RUNTIME_IDENTITY_HANDOVER_CAPABILITY;
use crate::host_protocol_info::{RpcLaunchProfileCore, SessionRuntimeKind};
use crate::runtime_digest_cache::RuntimeDigestCache;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

const BUILTIN_PATH_PREFIX: &str = "builtin:";
const EXCLUDED_NAMES: [&str; 3] = [
    "node_modules",
    "runtime-manifest.json",
    "runtime-snapshot.json",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RuntimeFlavour {
    Compiled,
    Packaged,
    Dev,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeSource {
    pub flavour: RuntimeFlavour,
    pub root: PathBuf,
}

#[derive(Clone, Debug, Default)]
pub struct RuntimeBuildIdInput {
    pub extensions: Vec<String>,
    pub multi_session: bool,
    pub session_runtime: Option<SessionRuntimeKind>,
    /// senpi#8586: whether the host runs `--no-extensions`; enters the manifest only when set (see [`ManifestProfile`]).
    pub no_extensions: bool,
    /// Defaults to the runtime this process was loaded from.
    pub source: Option<RuntimeSource>,
    pub platform: Option<String>,
    pub arch: Option<String>,
    pub engine: Option<String>,
    /// Where file digests are remembered across starts; defaults to the agent dir's
    /// `rpc-host-daemon/runtime-digests.json` (senpi#7810).
    pub digest_cache_path: Option<PathBuf>,
}

impl RuntimeBuildIdInput {
    pub fn from_profile(profile: &RpcLaunchProfileCore) -> Self {
        Self {
            extensions: profile.extensions.clone(),
            multi_session: profile.multi_session,
            session_runtime: Some(profile.session_runtime),
            no_extensions: profile.no_extensions,
            ..Self::default()
        }
    }
}

/// This process's runtime build id over its own launch profile, or `None` when unreadable
/// (omo b9a4f146d5): a `host ensure` that reused a stale host asks for the idle handover to it.
pub fn client_runtime_build_id() -> Option<String> {
    let argv: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let cwd = std::env::current_dir()
        .map(|cwd| cwd.to_string_lossy().into_owned())
        .unwrap_or_default();
    client_runtime_build_id_for(&argv, &cwd)
}

/// Pure form of [`client_runtime_build_id`]: the build id for launch argv `argv` run in `cwd`.
pub fn client_runtime_build_id_for(argv: &[String], cwd: &str) -> Option<String> {
    let profile = crate::protocol_identity::host_launch_profile(argv, cwd).ok()?;
    compute_runtime_build_id(&RuntimeBuildIdInput::from_profile(&profile.core)).ok()
}

/// A well-formed id, or `None`: anything else proves nothing.
pub fn parse_runtime_build_id(value: &serde_json::Value) -> Option<&str> {
    let text = value.as_str()?;
    let hex = text.strip_prefix("sha256:")?;
    (hex.len() == 64
        && hex
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')))
    .then_some(text)
}

/// Node's `process.platform` / `process.arch` names, which the manifest carries.
fn node_platform() -> &'static str {
    match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    }
}
fn node_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        other => other,
    }
}

#[derive(Serialize)]
struct ManifestProfile {
    multi_session: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_runtime: Option<SessionRuntimeKind>,
    /// senpi#8586: serialized only when set, so a discovering runtime's manifest and build id are unchanged.
    #[serde(skip_serializing_if = "is_false")]
    no_extensions: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Serialize)]
struct Manifest {
    schema: u32,
    flavour: RuntimeFlavour,
    platform: String,
    arch: String,
    engine: String,
    runtime: String,
    plugins: Vec<String>,
    profile: ManifestProfile,
}

pub fn compute_runtime_build_id(input: &RuntimeBuildIdInput) -> std::io::Result<String> {
    compute_runtime_build_id_with_clock(input, std::time::SystemTime::now)
}

/// [`compute_runtime_build_id`] with the clock its digest cache judges a settled file by (senpi#7961).
fn compute_runtime_build_id_with_clock(
    input: &RuntimeBuildIdInput,
    now: fn() -> std::time::SystemTime,
) -> std::io::Result<String> {
    let source = match &input.source {
        Some(source) => source.clone(),
        None => loaded_runtime_source()?,
    };
    let cache_path = input.digest_cache_path.clone().unwrap_or_else(|| {
        PathBuf::from(maho_core::config::get_agent_dir())
            .join("rpc-host-daemon")
            .join("runtime-digests.json")
    });
    let mut cache = RuntimeDigestCache::open_with_clock(&cache_path, now);
    let mut plugins = input
        .extensions
        .iter()
        .map(|path| extension_digest(path, &mut cache))
        .collect::<std::io::Result<Vec<_>>>()?;
    plugins.sort();
    let manifest = Manifest {
        schema: 1,
        flavour: source.flavour,
        platform: input
            .platform
            .clone()
            .unwrap_or_else(|| node_platform().into()),
        arch: input.arch.clone().unwrap_or_else(|| node_arch().into()),
        engine: input.engine.clone().unwrap_or_else(|| {
            maho_core::engine_build_identity::engine_build_identity()
                .text
                .clone()
        }),
        runtime: tree_digest(&source.root, &mut cache)?,
        plugins,
        profile: ManifestProfile {
            multi_session: input.multi_session,
            session_runtime: input.session_runtime,
            no_extensions: input.no_extensions,
        },
    };
    // Only the next start's speed depends on the cache file, so a write that fails changes nothing here.
    cache.save();
    let text = serde_json::to_string(&manifest).map_err(std::io::Error::other)?;
    Ok(format!("sha256:{}", sha256(text.as_bytes())))
}

/// Where the code of THIS process lives: a compiled binary is its own executable.
pub fn loaded_runtime_source() -> std::io::Result<RuntimeSource> {
    Ok(RuntimeSource {
        flavour: RuntimeFlavour::Compiled,
        root: std::env::current_exe()?,
    })
}

/// A `builtin:<name>` extension is code inside the runtime, already in its digest; only its name counts.
fn extension_digest(path: &str, cache: &mut RuntimeDigestCache) -> std::io::Result<String> {
    let name = Path::new(path).file_name().map_or_else(
        || path.to_owned(),
        |name| name.to_string_lossy().into_owned(),
    );
    if name.starts_with(BUILTIN_PATH_PREFIX) {
        return Ok(sha256(name.as_bytes()));
    }
    tree_digest(Path::new(path), cache)
}

fn tree_digest(root: &Path, cache: &mut RuntimeDigestCache) -> std::io::Result<String> {
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    if std::fs::metadata(root)?.is_file() {
        files.push((String::new(), root.to_path_buf()));
    } else {
        collect(
            &std::fs::canonicalize(root)?,
            "",
            &mut files,
            &mut HashSet::new(),
        )?;
    }
    let mut digests = files
        .into_iter()
        .map(|(path, file)| Ok((path, cache.digest(&file)?)))
        .collect::<std::io::Result<Vec<(String, String)>>>()?;
    digests.sort_by(|(left, _), (right, _)| left.cmp(right));
    let text = serde_json::to_string(&digests).map_err(std::io::Error::other)?;
    Ok(sha256(text.as_bytes()))
}

fn excluded_file(name: &str) -> bool {
    name.ends_with(".map")
        || [".d.ts", ".d.cts", ".d.mts"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
}

/// A real directory is digested once, under the first (sorted) name that reaches it, so a symlinked alias
/// never adds a second copy of the same files.
fn collect(
    dir: &Path,
    prefix: &str,
    files: &mut Vec<(String, PathBuf)>,
    seen: &mut HashSet<PathBuf>,
) -> std::io::Result<()> {
    if !seen.insert(dir.to_path_buf()) {
        return Ok(());
    }
    let mut entries = std::fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || EXCLUDED_NAMES.contains(&name.as_str()) {
            continue;
        }
        let path = entry.path();
        let relative = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        // `metadata` follows a symlink; a dangling one is skipped.
        let Ok(kind) = std::fs::metadata(&path) else {
            continue;
        };
        if kind.is_dir() {
            collect(&std::fs::canonicalize(&path)?, &relative, files, seen)?;
        } else if kind.is_file() && !excluded_file(&name) {
            files.push((relative, path));
        }
    }
    Ok(())
}

fn sha256(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(root: &Path, extensions: Vec<String>) -> RuntimeBuildIdInput {
        RuntimeBuildIdInput {
            extensions,
            multi_session: true,
            session_runtime: Some(SessionRuntimeKind::Worker),
            no_extensions: false,
            source: Some(RuntimeSource {
                flavour: RuntimeFlavour::Packaged,
                root: root.to_path_buf(),
            }),
            platform: Some("linux".into()),
            arch: Some("x64".into()),
            engine: Some("2026.10.1".into()),
            // Dot-named, so the digested tree skips it; never the real agent dir's cache.
            digest_cache_path: Some(root.join(".runtime-digests.json")),
        }
    }

    /// A host start an hour after the files were written: the digest cache serves and remembers only settled files
    /// (senpi#7961), and these tests are about what it does with them.
    fn an_hour_later() -> std::time::SystemTime {
        std::time::SystemTime::now() + std::time::Duration::from_secs(3_600)
    }

    #[test]
    fn the_id_depends_on_contents_not_location_or_mutable_state() {
        let one = tempfile::tempdir().expect("tempdir");
        let two = tempfile::tempdir().expect("tempdir");
        for dir in [one.path(), two.path()] {
            std::fs::create_dir_all(dir.join("lib")).expect("mkdir");
            std::fs::write(dir.join("lib/a.js"), "a").expect("write");
        }
        std::fs::write(two.path().join("lib/a.js.map"), "map").expect("write");
        std::fs::write(two.path().join("runtime-manifest.json"), "{}").expect("write");
        std::fs::write(two.path().join(".cache"), "x").expect("write");
        let first = compute_runtime_build_id(&input(one.path(), vec![])).expect("id");
        assert_eq!(
            first,
            compute_runtime_build_id(&input(two.path(), vec![])).expect("id")
        );
        assert!(parse_runtime_build_id(&serde_json::json!(first)).is_some());
        std::fs::write(two.path().join("lib/a.js"), "b").expect("write");
        // Same size, same cache path: a file rewritten inside the racy window is never served from the digest cache
        // (senpi#7961), however coarse the filesystem's clock, so the id moves.
        assert_ne!(
            first,
            compute_runtime_build_id(&input(two.path(), vec![])).expect("id")
        );
    }

    // A same-size rewrite that restores the old mtime (tar / cp -p) at the SAME cache path must still change the id:
    // the digest cache serves nothing inside the racy window (senpi#7961), and past it the moved ctime keys it.
    #[cfg(unix)]
    #[test]
    fn a_preserved_mtime_rewrite_changes_the_id_through_the_same_cache() {
        let root = tempfile::tempdir().expect("tempdir");
        let file = root.path().join("a.js");
        std::fs::write(&file, "a").expect("write");
        let original_mtime = std::fs::metadata(&file)
            .expect("stat")
            .modified()
            .expect("mtime");
        let first = compute_runtime_build_id(&input(root.path(), vec![])).expect("id");

        std::fs::write(&file, "b").expect("write");
        std::fs::File::options()
            .write(true)
            .open(&file)
            .expect("open")
            .set_modified(original_mtime)
            .expect("restore mtime");

        assert_ne!(
            first,
            compute_runtime_build_id(&input(root.path(), vec![])).expect("id")
        );
    }

    #[test]
    fn manifest_bytes_match_the_upstream_shape() {
        let root = tempfile::tempdir().expect("tempdir");
        std::fs::write(root.path().join("a.js"), "a").expect("write");
        let id = compute_runtime_build_id(&input(root.path(), vec!["/x/builtin:tools".into()]))
            .expect("id");
        let tree = sha256(format!(r#"[["a.js","{}"]]"#, sha256(b"a")).as_bytes());
        let manifest = format!(
            r#"{{"schema":1,"flavour":"packaged","platform":"linux","arch":"x64","engine":"2026.10.1","runtime":"{tree}","plugins":["{}"],"profile":{{"multi_session":true,"session_runtime":"worker"}}}}"#,
            sha256(b"builtin:tools")
        );
        assert_eq!(id, format!("sha256:{}", sha256(manifest.as_bytes())));
    }

    // senpi#8586: `no_extensions` enters the manifest (and so the id) only when set, so a discovering runtime keeps
    // the id it had before the flag existed.
    #[test]
    fn no_extensions_changes_the_id_only_when_set() {
        let root = tempfile::tempdir().expect("tempdir");
        std::fs::write(root.path().join("a.js"), "a").expect("write");
        let discovering = compute_runtime_build_id(&input(root.path(), vec![])).expect("id");
        let mut isolating = input(root.path(), vec![]);
        isolating.no_extensions = true;
        let isolated = compute_runtime_build_id(&isolating).expect("id");
        assert_ne!(discovering, isolated);
    }

    #[test]
    fn only_well_formed_ids_parse() {
        assert!(
            parse_runtime_build_id(&serde_json::json!(format!("sha256:{}", "a".repeat(64))))
                .is_some()
        );
        assert!(
            parse_runtime_build_id(&serde_json::json!(format!("sha256:{}", "A".repeat(64))))
                .is_none()
        );
        assert!(parse_runtime_build_id(&serde_json::json!("sha1:abc")).is_none());
        assert!(parse_runtime_build_id(&serde_json::json!(1)).is_none());
    }

    // senpi#7810: an id computed through the cache equals one computed without it, and the cache remembers the files.
    #[test]
    fn the_id_is_unchanged_by_the_digest_cache_and_the_cache_is_written() {
        let root = tempfile::tempdir().expect("tempdir");
        std::fs::write(root.path().join("a.js"), "a").expect("write");
        let first = compute_runtime_build_id_with_clock(&input(root.path(), vec![]), an_hour_later)
            .expect("id");
        let cache = root.path().join(".runtime-digests.json");
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&cache).expect("cache written")).expect("json");
        assert_eq!(saved["entries"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            compute_runtime_build_id_with_clock(&input(root.path(), vec![]), an_hour_later)
                .expect("id"),
            first
        );
    }
}

#[cfg(test)]
mod client_build_id_tests {
    use super::*;

    #[test]
    fn ensure_argv_yields_a_nonempty_build_id() {
        let argv: Vec<String> = vec![
            "__supervisor".into(),
            "--socket".into(),
            "/tmp/rpc.sock".into(),
            "--agent-dir".into(),
            "/tmp/agent".into(),
        ];
        let id = client_runtime_build_id_for(&argv, "/tmp").expect("ensure argv yields a build id");
        assert!(!id.is_empty(), "build id must be non-empty");
        assert!(
            parse_runtime_build_id(&serde_json::Value::String(id.clone())).is_some(),
            "build id must be well-formed: {id}"
        );
    }
}
