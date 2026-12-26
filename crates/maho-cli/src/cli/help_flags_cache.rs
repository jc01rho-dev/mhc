use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
// PERF-DIVERGENCE(packages/coding-agent/src/cli/help-flags-cache.ts): upstream keeps 8 scopes;
// concurrent sessions across more worktrees evicted each other and `--help` fell to a full load.
const MAX_CACHED_SCOPES: usize = 32;
pub struct HelpFlagsScope {
    pub cwd: PathBuf,
    pub agent_dir: PathBuf,
    pub cli_extension_paths: Vec<PathBuf>,
    pub no_extensions: bool,
    pub project_trusted: bool,
}
fn cache_path(scope: &HelpFlagsScope) -> PathBuf {
    scope.agent_dir.join("cache/help-flags.json")
}
fn scope_key(scope: &HelpFlagsScope) -> String {
    let mut material = vec![
        scope.cwd.to_string_lossy().into_owned(),
        if scope.no_extensions {
            "no-extensions"
        } else {
            "extensions"
        }
        .to_owned(),
        if scope.project_trusted {
            "trusted"
        } else {
            "untrusted"
        }
        .to_owned(),
    ];
    material.extend(
        scope
            .cli_extension_paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned()),
    );
    format!("{:x}", Sha256::digest(material.join("\0")))[..32].to_owned()
}
/// Coarse filesystem clocks (FAT's 2 s, HFS+'s 1 s) can hide a later write inside the stamped tick (senpi#4561).
const RACY_TIMESTAMP_MS: f64 = 2_000.0;

/// What the cache reads of an input: its kind, inode, timestamps and size.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InputStat {
    pub dir: bool,
    pub ino: u64,
    pub mtime_ms: f64,
    pub ctime_ms: f64,
    pub size: u64,
}

/// How the cache reads an input's timestamps and size. Production uses [`fs_stat`]; a test passes a stat that reports
/// the frozen timestamps of a coarse filesystem clock (senpi#4561).
pub type StatInput<'a> = &'a dyn Fn(&Path) -> Option<InputStat>;

/// The cache write's clock, in epoch milliseconds. Production uses the wall clock; a test pins it so the racy
/// window is decided against the same frozen instant the stat reports, never against a later real now (a >2 s
/// scheduling pause between capturing `frozen` and writing would otherwise silently drop the content digest).
pub type ClockInput<'a> = &'a dyn Fn() -> u64;

pub fn system_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn millis(time: Option<SystemTime>) -> f64 {
    time.and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

pub fn fs_stat(path: &Path) -> Option<InputStat> {
    let metadata = fs::metadata(path).ok()?;
    #[cfg(unix)]
    let (ino, ctime_ms) = {
        use std::os::unix::fs::MetadataExt;
        (
            metadata.ino(),
            metadata.ctime() as f64 * 1000.0 + metadata.ctime_nsec() as f64 / 1_000_000.0,
        )
    };
    #[cfg(not(unix))]
    let (ino, ctime_ms) = (0, millis(metadata.created().ok()));
    Some(InputStat {
        dir: metadata.is_dir(),
        ino,
        mtime_ms: millis(metadata.modified().ok()),
        ctime_ms,
        size: metadata.len(),
    })
}

/// A path's identity for cache validation. Directories carry their inode, mtime and ctime, which change when an
/// extension file is added or removed inside them; files also carry their size, so an in-place upgrade of a bundled
/// plugin invalidates the entry it produced. ctime moves on every write and cannot be set back from userland, so
/// restoring an old mtime does not hide an edit (senpi#4561).
fn stamp(path: &Path, stat: StatInput<'_>) -> String {
    let Some(stats) = stat(path) else {
        return "absent".to_owned();
    };
    let identity = format!("{}:{}:{}", stats.ino, stats.mtime_ms, stats.ctime_ms);
    if stats.dir {
        format!("d:{identity}")
    } else {
        format!("f:{identity}:{}", stats.size)
    }
}

/// The content of an input whose newest timestamp falls within the racy window of the cache write (git's "racy clean"
/// rule): a change in the same coarse tick leaves every timestamp unchanged, so such an entry is validated by content.
/// Settled inputs pay nothing on the cache-hit path.
fn racy_content(path: &Path, now_ms: f64, stat: StatInput<'_>) -> Option<String> {
    let stats = stat(path)?;
    if now_ms - stats.mtime_ms.max(stats.ctime_ms) > RACY_TIMESTAMP_MS {
        return None;
    }
    content_digest(path, stat)
}

fn content_digest(path: &Path, stat: StatInput<'_>) -> Option<String> {
    let mut hasher = Sha256::new();
    if stat(path)?.dir {
        let mut names: Vec<String> = fs::read_dir(path)
            .ok()?
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        for name in &names {
            hasher.update(name.as_bytes());
            hasher.update(b"\0");
        }
    } else {
        // Streamed, like the runtime digest cache: a help probe must never hold a whole extension file in memory.
        use std::io::Read as _;
        let mut file = fs::File::open(path).ok()?;
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let read = file.read(&mut chunk).ok()?;
            if read == 0 {
                break;
            }
            hasher.update(chunk.get(..read)?);
        }
    }
    Some(format!("{:x}", hasher.finalize()))
}
fn read_file(scope: &HelpFlagsScope) -> Option<Value> {
    let value: Value = serde_json::from_slice(&fs::read(cache_path(scope)).ok()?).ok()?;
    (value["version"] == 1 && value["scopes"].is_object()).then_some(value)
}
pub fn read_help_flags_cache(scope: &HelpFlagsScope, version: &str) -> Option<Vec<Value>> {
    read_help_flags_cache_with(scope, version, &fs_stat)
}

pub fn read_help_flags_cache_with(
    scope: &HelpFlagsScope,
    version: &str,
    stat: StatInput<'_>,
) -> Option<Vec<Value>> {
    let file = read_file(scope)?;
    let cached = &file["scopes"][scope_key(scope)];
    if cached["appVersion"].as_str()? != version {
        return None;
    }
    for input in cached["inputs"].as_array()? {
        let path = Path::new(input["path"].as_str()?);
        if stamp(path, stat) != input["state"].as_str()? {
            return None;
        }
        if let Some(content) = input["content"].as_str()
            && content_digest(path, stat).as_deref() != Some(content)
        {
            return None;
        }
    }
    cached["flags"].as_array().cloned()
}
pub fn write_help_flags_cache(
    scope: &HelpFlagsScope,
    flags: &[Value],
    extension_paths: &[PathBuf],
    version: &str,
) {
    write_help_flags_cache_with(scope, flags, extension_paths, version, &fs_stat);
}

pub fn write_help_flags_cache_with(
    scope: &HelpFlagsScope,
    flags: &[Value],
    extension_paths: &[PathBuf],
    version: &str,
    stat: StatInput<'_>,
) {
    write_help_flags_cache_at(scope, flags, extension_paths, version, stat, &system_now_ms);
}

pub fn write_help_flags_cache_at(
    scope: &HelpFlagsScope,
    flags: &[Value],
    extension_paths: &[PathBuf],
    version: &str,
    stat: StatInput<'_>,
    now_ms: ClockInput<'_>,
) {
    let write = || -> std::io::Result<()> {
        let mut paths = BTreeSet::from([
            scope.agent_dir.join("settings.json"),
            scope.agent_dir.join("extensions"),
            scope.agent_dir.join("trust.json"),
            scope.cwd.join(".omo/settings.json"),
            scope.cwd.join(".omo/extensions"),
        ]);
        for path in extension_paths.iter().filter(|path| path.is_absolute()) {
            paths.insert(path.clone());
            if let Some(parent) = path.parent() {
                paths.insert(parent.to_owned());
            }
        }
        paths.extend(
            scope
                .cli_extension_paths
                .iter()
                .filter(|p| p.is_absolute())
                .cloned(),
        );
        // DIVERGENCE(packages/coding-agent/src/cli/help-flags-cache.ts): upstream builtins are dist
        // files whose stamps invalidate the entry; natively they are compiled into the binary, and
        // every dev build shares one app version, so the running binary is an input too. Without
        // it a rebuilt mhc kept printing the flags of the build that wrote the cache.
        if let Ok(executable) = std::env::current_exe() {
            paths.insert(executable);
        }
        let mut scopes: BTreeMap<String, Value> = read_file(scope)
            .and_then(|value| serde_json::from_value(value["scopes"].clone()).ok())
            .unwrap_or_default();
        let written_at = now_ms();
        let inputs: Vec<Value> = paths
            .iter()
            .map(|path| {
                let content = racy_content(path, written_at as f64, stat);
                let state = stamp(path, stat);
                match content {
                    Some(content) => json!({"path": path, "state": state, "content": content}),
                    None => json!({"path": path, "state": state}),
                }
            })
            .collect();
        let key = scope_key(scope);
        // PERF-DIVERGENCE(packages/coding-agent/src/cli/help-flags-cache.ts): upstream rewrites the
        // file on every launch; an entry whose version, input stamps and flags are unchanged is kept.
        if scopes.get(&key).is_some_and(|cached| {
            cached["appVersion"].as_str() == Some(version)
                && cached["inputs"].as_array() == Some(&inputs)
                && cached["flags"].as_array().map(Vec::as_slice) == Some(flags)
        }) {
            return Ok(());
        }
        scopes.insert(
            key,
            json!({"writtenAt": written_at, "appVersion": version, "inputs": inputs, "flags": flags}),
        );
        let mut sorted: Vec<_> = scopes.into_iter().collect();
        sorted
            .sort_by_key(|(_, value)| std::cmp::Reverse(value["writtenAt"].as_u64().unwrap_or(0)));
        let scopes: BTreeMap<_, _> = sorted.into_iter().take(MAX_CACHED_SCOPES).collect();
        let path = cache_path(scope);
        fs::create_dir_all(path.parent().expect("cache parent"))?;
        let temporary = path.with_file_name(format!("help-flags.json.{}.tmp", std::process::id()));
        use std::io::Write;
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options
            .open(&temporary)?
            .write_all(serde_json::to_string(&json!({"version":1,"scopes":scopes}))?.as_bytes())?;
        if let Err(error) = maho_support::rename_over(&temporary, &path) {
            let _ = fs::remove_file(temporary);
            return Err(error);
        }
        Ok(())
    };
    let _ = write();
}
