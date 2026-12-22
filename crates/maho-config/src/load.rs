//! Loading: read every layer, merge, resolve the view (spec §4–§7).

use crate::allowed_providers::{ALLOWED_PROVIDERS_KEY, collect_allowed_providers};
use crate::catalog::resolve_catalog_references;
use crate::diagnostics::{Diagnostic, DiagnosticKind, DiagnosticTarget, display_path};
use crate::env::{Env, account_home, home_dir_with, process_env, resolve_profile_name};
use crate::fs::{ConfigFs, RealFs};
use crate::merge::{deep_merge, native_overlay, without_control_keys};
use crate::paths::{Scope, resolve_paths};
use crate::schema::{Mode, base_defaults};
use crate::skills::collect_exclude_models;
use crate::validate::{prune_until_valid, validate_layer};
use maho_support::parse_jsonc_lenient;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::fs::Permissions;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

/// One candidate file and what happened to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceRecord {
    pub path: PathBuf,
    pub scope: Scope,
    pub exists: bool,
    pub loaded: bool,
}

/// A raw canonicalised layer (control keys intact) with its source.
#[derive(Clone, Debug, PartialEq)]
pub struct Layer {
    pub source: SourceRecord,
    pub value: Value,
}

/// The result of a load. Loading never fails.
#[derive(Clone, Debug)]
pub struct LoadResult {
    pub view: Value,
    pub diagnostics: Vec<Diagnostic>,
    pub layers: Vec<Layer>,
    pub sources: Vec<SourceRecord>,
    pub profile: Option<String>,
    /// The home directory used for every path.
    pub home: PathBuf,
}

/// Which product reads the file. `senpi` is a legacy spelling of `native`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Harness {
    Native,
    Other(String),
}

impl Harness {
    pub fn parse(name: &str) -> Self {
        match name.trim() {
            "native" | "senpi" | "" => Harness::Native,
            other => Harness::Other(other.to_owned()),
        }
    }

    fn overlay(&self, container: &Value) -> Value {
        match self {
            Harness::Native => native_overlay(container),
            Harness::Other(name) => container
                .get(format!("[{name}]").as_str())
                .filter(|v| v.is_object())
                .map(without_control_keys)
                .unwrap_or_else(|| Value::Object(Map::new())),
        }
    }
}

/// Loader inputs.
#[derive(Clone)]
pub struct LoadOptions {
    pub cwd: PathBuf,
    pub env: Env,
    pub harness: Harness,
    pub profile: Option<String>,
    pub fs: Arc<dyn ConfigFs>,
    /// The operating-system account home (`None` to compute it).
    pub account_home: Option<PathBuf>,
    /// Resolve model catalog references in the view (§6.5).
    pub resolve_catalog: bool,
}

impl LoadOptions {
    /// Options for `cwd` with the process environment, harness `native`, the real filesystem.
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            env: process_env(),
            harness: Harness::Native,
            profile: None,
            fs: Arc::new(RealFs),
            account_home: account_home(),
            resolve_catalog: false,
        }
    }

    pub fn with_env(mut self, env: Env) -> Self {
        self.env = env;
        self
    }
    pub fn with_profile(mut self, profile: Option<String>) -> Self {
        self.profile = profile;
        self
    }
    pub fn with_fs(mut self, fs: Arc<dyn ConfigFs>) -> Self {
        self.fs = fs;
        self
    }
    pub fn with_account_home(mut self, account_home: Option<PathBuf>) -> Self {
        self.account_home = account_home;
        self
    }
    pub fn with_harness(mut self, harness: Harness) -> Self {
        self.harness = harness;
        self
    }
    pub fn with_catalog(mut self, resolve: bool) -> Self {
        self.resolve_catalog = resolve;
        self
    }
}

/// `load` with harness `native` and catalog resolution (§6.5).
pub fn load_native(cwd: &Path, env: &Env) -> LoadResult {
    load(
        &LoadOptions::new(cwd)
            .with_env(env.clone())
            .with_catalog(true),
    )
}

/// Modification time, length, permissions and [identity](file_identity) of a config file, `None`
/// when it is absent. A file whose time the platform cannot give counts as modified now, which
/// keeps it out of the cache.
type FileStamp = Option<(SystemTime, u64, Permissions, FileIdentity)>;

/// On unix the device, inode and status-change time of a config file: a replacement that keeps the
/// old length and modification time (`cp -p`, `rsync -a`, a restore, a re-pointed symlink) still
/// changes one of them.
#[cfg(unix)]
type FileIdentity = (u64, u64, i64, i64);
#[cfg(not(unix))]
type FileIdentity = ();

#[cfg(unix)]
fn file_identity(meta: &std::fs::Metadata) -> FileIdentity {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
}
#[cfg(not(unix))]
fn file_identity(_meta: &std::fs::Metadata) -> FileIdentity {}

/// The newest of the modification time and (on unix) the status-change time: a file is settled
/// only once both are older than [`RACY_WINDOW`], since either can stay put across a change made
/// within the file system's time granularity.
#[cfg(unix)]
fn last_change(modified: SystemTime, identity: &FileIdentity) -> SystemTime {
    let (_, _, secs, nanos) = *identity;
    let changed = u64::try_from(secs)
        .ok()
        .zip(u32::try_from(nanos).ok())
        .map_or(SystemTime::now(), |(secs, nanos)| {
            SystemTime::UNIX_EPOCH + Duration::new(secs, nanos)
        });
    modified.max(changed)
}
#[cfg(not(unix))]
fn last_change(modified: SystemTime, _identity: &FileIdentity) -> SystemTime {
    modified
}

/// A config file younger than this can change again without its stamp changing (coarse file times).
const RACY_WINDOW: Duration = Duration::from_secs(2);

/// Everything [`load_native`] reads for one `cwd` besides file contents: the whole environment
/// (home, profile), the account home (walk boundary) and, in the loader's order, the candidate
/// files found by the loader's own path walk with their stamps.
#[derive(PartialEq, Eq)]
struct LoadStamp {
    env: Env,
    account_home: Option<PathBuf>,
    files: Vec<(PathBuf, FileStamp)>,
}

impl LoadStamp {
    fn of(cwd: &Path, env: &Env) -> Self {
        let account_home = account_home();
        let files = resolve_paths(cwd, env, &RealFs, account_home.as_deref())
            .into_iter()
            .map(|candidate| {
                let stamp = std::fs::metadata(&candidate.path).ok().map(|meta| {
                    let modified = meta.modified().unwrap_or_else(|_| SystemTime::now());
                    (
                        modified,
                        meta.len(),
                        meta.permissions(),
                        file_identity(&meta),
                    )
                });
                (candidate.path, stamp)
            })
            .collect();
        Self {
            env: env.clone(),
            account_home,
            files,
        }
    }

    /// Whether every file is old enough that a later change shows in its stamp.
    fn settled(&self, now: SystemTime) -> bool {
        self.files.iter().all(|(_, stamp)| {
            stamp.as_ref().is_none_or(|(modified, _, _, identity)| {
                now.duration_since(last_change(*modified, identity))
                    .is_ok_and(|age| age >= RACY_WINDOW)
            })
        })
    }

    /// Whether `loaded` read exactly the stamped candidates, each present or absent as stamped (no
    /// file appeared or went away between the stamp and the load's own reads).
    fn describes(&self, loaded: &LoadResult) -> bool {
        loaded.sources.len() == self.files.len()
            && loaded
                .sources
                .iter()
                .zip(&self.files)
                .all(|(source, (path, stamp))| {
                    source.path == *path && source.exists == stamp.is_some()
                })
    }
}

/// The last [`load_native`] result of each `cwd`, with the stamp it was loaded under.
type Loaded = HashMap<PathBuf, (LoadStamp, Arc<LoadResult>)>;

static LOADED: LazyLock<Mutex<Loaded>> = LazyLock::new(Default::default);

/// How many `cwd` loads [`LOADED`] holds. A long-lived host that visits many short-lived
/// directories (one-off worktrees) starts the cache over past this instead of growing it.
const LOADED_CAP: usize = 64;

/// Keeps `loaded` for `cwd`, emptying a full cache first when `cwd` is not in it yet.
fn remember(cache: &mut Loaded, cwd: &Path, stamp: LoadStamp, loaded: Arc<LoadResult>) {
    if cache.len() >= LOADED_CAP && !cache.contains_key(cwd) {
        cache.clear();
    }
    cache.insert(cwd.to_path_buf(), (stamp, loaded));
}

/// [`load_native`], reusing the previous result for `cwd` while its stamp is unchanged.
// PERF-DIVERGENCE(docs/cleanroom/specs/config.md §4): every caller reads and parses each
// layer; this port re-runs the path walk and stats every candidate (an absent one included), and
// reuses the previous load of `cwd` while the environment, account home, candidate list and each
// file's time, length, permissions and (unix) inode and status-change time match (never for a
// file modified or changed in the last 2 s, nor for a load during which a file changed; at most
// `LOADED_CAP` cwds are kept).
pub fn load_native_cached(cwd: &Path, env: &Env) -> Arc<LoadResult> {
    load_native_cached_at(cwd, env, SystemTime::now())
}

/// [`load_native_cached`] judging whether the files are settled at `now` (tests pass a later
/// time so files they just wrote can be cached).
#[doc(hidden)]
pub fn load_native_cached_at(cwd: &Path, env: &Env, now: SystemTime) -> Arc<LoadResult> {
    // Stamped before the read: a file that changes meanwhile only costs one more load.
    let stamp = LoadStamp::of(cwd, env);
    let cached = LOADED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(cwd)
        .filter(|(seen, _)| *seen == stamp)
        .map(|(_, loaded)| Arc::clone(loaded));
    if let Some(loaded) = cached {
        return loaded;
    }
    load_and_keep(cwd, env, now, stamp)
}

/// Loads `cwd` and keeps the result under `stamp` only when every stamped file is settled at
/// `now`, the load read each of them in its stamped state, and a stamp taken after the load still
/// equals `stamp`: a file created, edited or removed while the load ran must not leave a result
/// that a later, matching stamp would return.
fn load_and_keep(cwd: &Path, env: &Env, now: SystemTime, stamp: LoadStamp) -> Arc<LoadResult> {
    let loaded = Arc::new(load_native(cwd, env));
    if stamp.settled(now) && stamp.describes(&loaded) && LoadStamp::of(cwd, env) == stamp {
        remember(
            &mut LOADED.lock().unwrap_or_else(PoisonError::into_inner),
            cwd,
            stamp,
            Arc::clone(&loaded),
        );
    }
    loaded
}

fn read_layer(
    path: &Path,
    scope: Scope,
    fs: &dyn ConfigFs,
    home: &Path,
    diagnostics: &mut Vec<Diagnostic>,
) -> (SourceRecord, Option<Value>) {
    let mut record = SourceRecord {
        path: path.to_path_buf(),
        scope,
        exists: fs.exists(path),
        loaded: false,
    };
    if !record.exists {
        return (record, None);
    }
    let shown = display_path(path, home);
    let target = DiagnosticTarget::File(path.to_path_buf());
    let text = match fs.read(path) {
        Ok(text) => text,
        Err(error) => {
            diagnostics.push(Diagnostic::new(
                DiagnosticKind::Read,
                target,
                format!("{shown}: not loaded: cannot read the file ({error})"),
                Vec::new(),
            ));
            return (record, None);
        }
    };
    let parsed = parse_jsonc_lenient(&text);
    if !parsed.errors.is_empty() {
        let errors: Vec<String> = parsed.errors.iter().map(ToString::to_string).collect();
        diagnostics.push(Diagnostic::new(
            DiagnosticKind::Parse,
            target,
            format!(
                "{shown}: not loaded: JSONC syntax error(s): {}",
                errors.join("; ")
            ),
            Vec::new(),
        ));
        return (record, None);
    }
    let outcome = validate_layer(parsed.value, target, &shown, scope);
    diagnostics.extend(outcome.diagnostics);
    record.loaded = outcome.value.is_some();
    (record, outcome.value)
}

/// Loads and resolves the configuration. Never fails; every problem becomes a diagnostic.
pub fn load(options: &LoadOptions) -> LoadResult {
    let fs = options.fs.as_ref();
    let home = home_dir_with(&options.env, &options.cwd);
    let mut diagnostics = Vec::new();
    let mut sources = Vec::new();
    let mut layers = Vec::new();
    for candidate in resolve_paths(
        &options.cwd,
        &options.env,
        fs,
        options.account_home.as_deref(),
    ) {
        let (record, value) = read_layer(
            &candidate.path,
            candidate.scope,
            fs,
            &home,
            &mut diagnostics,
        );
        sources.push(record.clone());
        if let Some(value) = value {
            layers.push(Layer {
                source: record,
                value,
            });
        }
    }
    let mut merged = Value::Object(Map::new());
    for layer in &layers {
        deep_merge(&mut merged, &layer.value);
    }

    let requested = resolve_profile_name(&options.env, options.profile.as_deref());
    let mut profile_body = None;
    let mut profile = None;
    if let Some(name) = requested {
        match merged.get("profiles").and_then(|p| p.get(&name)).filter(|v| v.is_object()) {
            Some(body) => {
                profile_body = Some(body.clone());
                profile = Some(name);
            }
            None => diagnostics.push(Diagnostic::new(
                DiagnosticKind::Profile,
                DiagnosticTarget::Config(format!("profiles.{name}")),
                format!("profile \"{name}\" is not defined (profiles.{name}); using the base configuration"),
                vec![format!("profiles.{name}")],
            )),
        }
    }

    let mut view = without_control_keys(&merged);
    deep_merge(&mut view, &options.harness.overlay(&merged));
    if let Some(body) = &profile_body {
        deep_merge(&mut view, &without_control_keys(body));
        deep_merge(&mut view, &options.harness.overlay(body));
    }
    let mut view = without_control_keys(&view);
    if let Value::Object(map) = &mut view {
        map.shift_remove("$schema");
    }
    // `exclude_models` is a union across layers (spec §9, docs/divergences.md CFG-EXCLUDE-UNION):
    // a project file can add patterns, never remove the user's.
    // A layer that sets only blank entries leaves `[]`; a key no layer sets stays absent.
    let excluded = collect_exclude_models(&layers, &options.harness, profile.as_deref());
    if let Value::Object(map) = &mut view
        && (!excluded.is_empty() || map.contains_key("exclude_models"))
    {
        map.insert(
            "exclude_models".into(),
            Value::Array(excluded.into_iter().map(Value::String).collect()),
        );
    }

    // `task.allowedProviders` is the intersection across layers (omo #16403): a project file can
    // narrow the user's list, never widen it.
    if let Some(allowed) = collect_allowed_providers(&layers, &options.harness, profile.as_deref())
        && let Value::Object(map) = &mut view
    {
        let task = map
            .entry("task")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Value::Object(task) = task {
            task.insert(
                ALLOWED_PROVIDERS_KEY.into(),
                Value::Array(allowed.into_iter().map(Value::String).collect()),
            );
        }
    }

    let mut resolved = base_defaults();
    deep_merge(&mut resolved, &view);
    match prune_until_valid(&mut resolved, Mode::Full) {
        Ok(pruned) => {
            for item in pruned {
                diagnostics.push(Diagnostic::new(
                    DiagnosticKind::InvalidValue,
                    DiagnosticTarget::Merged,
                    format!(
                        "merged config: ignored invalid value at {} ({})",
                        item.key, item.message
                    ),
                    vec![item.key],
                ));
            }
        }
        Err(rejected) => {
            diagnostics.push(Diagnostic::new(
                DiagnosticKind::Validation,
                DiagnosticTarget::Merged,
                format!(
                    "merged config: reset to defaults: invalid value(s) at {}",
                    rejected.issues.join(", ")
                ),
                rejected.issues,
            ));
            resolved = base_defaults();
        }
    }
    let mut view = without_control_keys(&resolved);
    if options.resolve_catalog {
        let (catalog_view, catalog_diagnostics) = resolve_catalog_references(&view);
        view = catalog_view;
        diagnostics.extend(catalog_diagnostics);
    }
    LoadResult {
        view,
        diagnostics,
        layers,
        sources,
        profile,
        home,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A project directory under a temporary home, with that home as `HOME`.
    fn project() -> (tempfile::TempDir, PathBuf, PathBuf, Env) {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().canonicalize().expect("canonical").join("home");
        let cwd = home.join("p");
        std::fs::create_dir_all(&cwd).expect("mkdir");
        let env = Env::from([("HOME".to_owned(), home.to_string_lossy().into_owned())]);
        let user = home.join(".omo/omo.jsonc");
        (dir, cwd, user, env)
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    }

    /// A minute from now: every file a test just wrote counts as settled.
    fn later() -> SystemTime {
        SystemTime::now() + Duration::from_secs(60)
    }

    fn kept(cwd: &Path) -> bool {
        LOADED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(cwd)
    }

    #[test]
    fn a_user_file_created_while_loading_is_not_kept_under_its_absent_stamp() {
        let (_dir, cwd, user, env) = project();
        let stamp = LoadStamp::of(&cwd, &env);
        assert!(
            stamp
                .files
                .iter()
                .any(|(path, file)| *path == user && file.is_none())
        );
        write(&user, r#"{"disabled_skills": ["u"]}"#);
        let raced = load_and_keep(&cwd, &env, later(), stamp);
        assert_eq!(raced.view["disabled_skills"], json!(["u"]));
        assert!(!kept(&cwd));
        std::fs::remove_file(&user).expect("remove");
        let gone = load_native_cached_at(&cwd, &env, later());
        assert_ne!(gone.view.get("disabled_skills"), Some(&json!(["u"])));
    }

    #[test]
    fn a_user_file_removed_while_loading_is_not_kept_under_its_present_stamp() {
        let (_dir, cwd, user, env) = project();
        write(&user, r#"{"disabled_skills": ["u"]}"#);
        let stamp = LoadStamp::of(&cwd, &env);
        std::fs::remove_file(&user).expect("remove");
        let raced = load_and_keep(&cwd, &env, later(), stamp);
        assert_ne!(raced.view.get("disabled_skills"), Some(&json!(["u"])));
        assert!(!kept(&cwd));
    }

    #[test]
    fn the_cache_starts_over_past_its_cap_for_a_new_cwd_only() {
        let entry = || {
            let stamp = LoadStamp {
                env: Env::new(),
                account_home: None,
                files: Vec::new(),
            };
            let loaded = Arc::new(LoadResult {
                view: Value::Null,
                diagnostics: Vec::new(),
                layers: Vec::new(),
                sources: Vec::new(),
                profile: None,
                home: PathBuf::new(),
            });
            (stamp, loaded)
        };
        let mut cache = Loaded::new();
        for index in 0..LOADED_CAP {
            let (stamp, loaded) = entry();
            remember(&mut cache, Path::new(&format!("/w/{index}")), stamp, loaded);
        }
        assert_eq!(cache.len(), LOADED_CAP);
        let (stamp, loaded) = entry();
        remember(&mut cache, Path::new("/w/0"), stamp, loaded);
        assert_eq!(cache.len(), LOADED_CAP);
        let (stamp, loaded) = entry();
        remember(&mut cache, Path::new("/w/new"), stamp, loaded);
        assert_eq!(cache.len(), 1);
        assert!(cache.contains_key(Path::new("/w/new")));
    }
}
