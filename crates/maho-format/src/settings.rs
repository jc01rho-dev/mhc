//! Spec §4: the `formatOnMutation` keys.
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

pub const DEFAULT_MAX_FILE_BYTES: u64 = 1_048_576;
pub const DEFAULT_TIMEOUT_MS: u64 = 3000;
pub const SECTION: &str = "formatOnMutation";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    Off,
    #[default]
    BestEffort,
    Required,
}

impl Mode {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "off" => Some(Self::Off),
            "best-effort" => Some(Self::BestEffort),
            "required" => Some(Self::Required),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub mode: Mode,
    /// Language name -> enabled; `false` turns formatting off for that language.
    pub languages: BTreeMap<String, bool>,
    pub max_file_bytes: u64,
    pub timeout: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            mode: Mode::BestEffort,
            languages: BTreeMap::new(),
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            timeout: Duration::from_millis(DEFAULT_TIMEOUT_MS),
        }
    }
}

fn positive(object: &Map<String, Value>, keys: [&str; 2]) -> Result<Option<u64>, ()> {
    match keys.iter().find_map(|key| object.get(*key)) {
        None => Ok(None),
        Some(value) => value
            .as_u64()
            .filter(|number| *number > 0)
            .map(Some)
            .ok_or(()),
    }
}

fn parse_section(value: &Value) -> Result<Settings, ()> {
    let object = value.as_object().ok_or(())?;
    let mut settings = Settings::default();
    if let Some(mode) = object.get("mode") {
        settings.mode = mode.as_str().and_then(Mode::parse).ok_or(())?;
    }
    if let Some(languages) = object.get("languages") {
        for (name, enabled) in languages.as_object().ok_or(())? {
            settings
                .languages
                .insert(name.clone(), enabled.as_bool().ok_or(())?);
        }
    }
    if let Some(bytes) = positive(object, ["maxFileBytes", "max_file_bytes"])? {
        settings.max_file_bytes = bytes;
    }
    if let Some(ms) = positive(object, ["timeoutMs", "timeout_ms"])? {
        settings.timeout = Duration::from_millis(ms);
    }
    Ok(settings)
}

/// Identity of the file a config path resolves to: a relink or an atomic rename shows here even
/// when the new file carries the same modification time and length (Nix store files all have a
/// fixed time). Unix uses the file's device and inode; elsewhere the link target is used.
#[cfg(unix)]
#[derive(PartialEq, Eq)]
struct FileId {
    dev: u64,
    ino: u64,
}

#[cfg(unix)]
fn file_id(_path: &Path, meta: &std::fs::Metadata) -> FileId {
    use std::os::unix::fs::MetadataExt;
    FileId {
        dev: meta.dev(),
        ino: meta.ino(),
    }
}

#[cfg(not(unix))]
#[derive(PartialEq, Eq)]
struct FileId {
    link: Option<PathBuf>,
}

#[cfg(not(unix))]
fn file_id(path: &Path, _meta: &std::fs::Metadata) -> FileId {
    FileId {
        link: std::fs::read_link(path).ok(),
    }
}

/// What a candidate config path currently is.
#[derive(PartialEq, Eq)]
enum FileStamp {
    /// Nothing exists at the path.
    Absent,
    /// Something exists but its modification time cannot be read, so it is never cached.
    Unstampable,
    Stamped {
        modified: SystemTime,
        len: u64,
        id: FileId,
    },
}

fn stamp_of(path: &Path) -> FileStamp {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return FileStamp::Absent,
        Err(_) => return FileStamp::Unstampable,
    };
    match meta.modified() {
        Ok(modified) => FileStamp::Stamped {
            modified,
            len: meta.len(),
            id: file_id(path, &meta),
        },
        Err(_) => FileStamp::Unstampable,
    }
}

/// A config file younger than this can change again without its stamp changing (coarse file times).
const RACY_WINDOW: Duration = Duration::from_secs(2);

/// How many `cwd` entries the process-wide cache keeps before it is emptied.
const MAX_LOADED: usize = 64;

/// What [`Settings::load`] reads for one `cwd`: the config files the loader considers, in its
/// order, with their stamps, and the profile that picks the overlay.
#[derive(PartialEq, Eq)]
struct ConfigStamp {
    files: Vec<(PathBuf, FileStamp)>,
    profile: Option<String>,
}

impl ConfigStamp {
    fn of(cwd: &Path, env: &maho_config::Env, account_home: Option<&Path>) -> Self {
        let files = maho_config::resolve_paths(cwd, env, &maho_config::RealFs, account_home)
            .into_iter()
            .map(|candidate| {
                let stamp = stamp_of(&candidate.path);
                (candidate.path, stamp)
            })
            .collect();
        Self {
            files,
            profile: maho_config::resolve_profile_name(env, None),
        }
    }

    /// Whether every file is old enough that a later change shows in its stamp, judged against
    /// `now` taken before the files were stamped.
    fn settled(&self, now: SystemTime) -> bool {
        self.files.iter().all(|(_, stamp)| match stamp {
            FileStamp::Absent => true,
            FileStamp::Unstampable => false,
            FileStamp::Stamped { modified, .. } => now
                .duration_since(*modified)
                .is_ok_and(|age| age >= RACY_WINDOW),
        })
    }
}

/// The settings last loaded for each `cwd`, with the stamp of the config they came from.
type Loaded = Mutex<LoadedMap>;

type LoadedMap = HashMap<PathBuf, (ConfigStamp, Settings)>;

/// Remembers `settings` for `cwd`, keeping the map bounded.
fn remember(loaded: &mut LoadedMap, cwd: &Path, stamp: ConfigStamp, settings: &Settings) {
    if loaded.len() >= MAX_LOADED && !loaded.contains_key(cwd) {
        loaded.clear();
    }
    loaded.insert(cwd.to_path_buf(), (stamp, settings.clone()));
}

static LOADED: LazyLock<Loaded> = LazyLock::new(Default::default);

impl Settings {
    /// From a `formatOnMutation` value; absent or invalid values give the defaults.
    pub fn from_section(value: Option<&Value>) -> Self {
        value
            .and_then(|value| parse_section(value).ok())
            .unwrap_or_default()
    }

    /// From a merged config view (the object holding `formatOnMutation`).
    pub fn from_view(view: &Value) -> Self {
        Self::from_section(view.get(SECTION))
    }

    /// The merged native-harness config of `cwd` (top level, `[native]` block, active profile).
    /// The previous load of `cwd` is reused while no config file, profile or file identity differs.
    // PERF-DIVERGENCE(docs/cleanroom/specs/post-edit-format.md §4): the spec reads the merged
    // config of the session cwd for every tool result; this port reuses the previous read of a cwd
    // until the stamps of its config files change (never for a file written in the last 2 s).
    pub fn load(cwd: &Path) -> Self {
        let env = maho_config::process_env();
        let account = maho_config::account_home();
        // The reference time is taken before the files are stamped, so a file that changes
        // during the load is never judged settled afterwards.
        Self::load_with(cwd, &env, account.as_deref(), SystemTime::now())
    }

    /// [`Settings::load`] with its environment, account home and reference time injected.
    fn load_with(
        cwd: &Path,
        env: &maho_config::Env,
        account_home: Option<&Path>,
        now: SystemTime,
    ) -> Self {
        Self::cached_load(&LOADED, cwd, env, account_home, now, Self::read)
    }

    /// The merged native-harness config of `cwd`, read through `load` with the injected inputs.
    fn read(cwd: &Path, env: &maho_config::Env, account_home: Option<&Path>) -> Self {
        let view = maho_config::load(
            &maho_config::LoadOptions::new(cwd)
                .with_env(env.clone())
                .with_account_home(account_home.map(Path::to_path_buf))
                .with_catalog(true),
        )
        .view;
        Self::from_view(&view)
    }

    /// The cached load against `loaded`, with the config read itself injected for the race test.
    fn cached_load(
        loaded: &Loaded,
        cwd: &Path,
        env: &maho_config::Env,
        account_home: Option<&Path>,
        now: SystemTime,
        read: impl FnOnce(&Path, &maho_config::Env, Option<&Path>) -> Settings,
    ) -> Self {
        let stamp = ConfigStamp::of(cwd, env, account_home);
        {
            let mut map = loaded.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((seen, settings)) = map.get(cwd)
                && *seen == stamp
            {
                return settings.clone();
            }
            // A stale entry is dropped rather than kept: an unsettled or changed config must not
            // leave an old load behind that a later matching stamp could revive.
            map.remove(cwd);
        }
        let settings = read(cwd, env, account_home);
        // Stamped again after the read: a file that appeared, changed or vanished meanwhile must
        // not be filed under the stamp taken before it, or its old settings would return later.
        let after = ConfigStamp::of(cwd, env, account_home);
        if after == stamp && stamp.settled(now) {
            remember(
                &mut loaded.lock().unwrap_or_else(PoisonError::into_inner),
                cwd,
                stamp,
                &settings,
            );
        }
        settings
    }

    /// The effective mode for `language`.
    pub fn mode_for(&self, language: &str) -> Mode {
        if self.mode == Mode::Off || self.languages.get(language) == Some(&false) {
            Mode::Off
        } else {
            self.mode
        }
    }
}

/// Language name of `path`: `.ts`/`.tsx` -> `typescript`, `.py` -> `python`, else the bare
/// extension (empty when there is none).
pub fn language_of(path: &Path) -> String {
    let extension = path
        .extension()
        .map(|ext| ext.to_string_lossy().into_owned())
        .unwrap_or_default();
    match extension.as_str() {
        "ts" | "tsx" => "typescript".to_owned(),
        "py" => "python".to_owned(),
        _ => extension,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    /// A fixed reference time: far from the wall clock so nothing depends on how long the test
    /// takes, and far from the epoch so every filesystem can store it.
    fn base_now() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_000_000_000)
    }

    fn write_dated(path: &Path, text: &str, modified: SystemTime) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        std::fs::write(path, text).expect("write");
        std::fs::File::options()
            .write(true)
            .open(path)
            .expect("open")
            .set_modified(modified)
            .expect("set the modification time");
    }

    struct Fixture {
        dir: tempfile::TempDir,
        env: maho_config::Env,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let home = dir.path().join("home");
            std::fs::create_dir_all(home.join("proj")).expect("mkdir");
            let mut env = maho_config::Env::new();
            env.insert("HOME".into(), home.to_string_lossy().into_owned());
            Self { dir, env }
        }

        fn home(&self) -> PathBuf {
            self.dir.path().join("home")
        }

        fn cwd(&self) -> PathBuf {
            self.home().join("proj")
        }

        fn config(&self) -> PathBuf {
            self.cwd().join(".omo/omo.jsonc")
        }

        /// Writes the project config with `text` dated `age` before the reference time.
        fn write_config(&self, text: &str, age: Duration) {
            write_dated(&self.config(), text, base_now() - age);
        }

        fn load(&self, loaded: &Loaded) -> Settings {
            self.load_with_env(loaded, &self.env)
        }

        fn load_with_env(&self, loaded: &Loaded, env: &maho_config::Env) -> Settings {
            Settings::cached_load(loaded, &self.cwd(), env, None, base_now(), Settings::read)
        }
    }

    fn timeout(ms: u64) -> String {
        format!(r#"{{"formatOnMutation":{{"timeoutMs":{ms}}}}}"#)
    }

    #[test]
    fn an_unchanged_settled_config_is_served_from_the_cache() {
        let f = Fixture::new();
        let loaded = Loaded::default();
        f.write_config(&timeout(1111), Duration::from_secs(60));
        assert_eq!(f.load(&loaded).timeout, Duration::from_millis(1111));
        // Same path, same length, same time: only the cache can return the old value.
        f.write_config(&timeout(2222), Duration::from_secs(60));
        assert_eq!(
            f.load(&loaded).timeout,
            Duration::from_millis(1111),
            "an unchanged stamp serves the previous load"
        );
    }

    #[test]
    fn a_config_whose_modification_time_changes_is_read_again() {
        let f = Fixture::new();
        let loaded = Loaded::default();
        f.write_config(&timeout(1111), Duration::from_secs(60));
        assert_eq!(f.load(&loaded).timeout, Duration::from_millis(1111));
        f.write_config(&timeout(2222), Duration::from_secs(30));
        assert_eq!(f.load(&loaded).timeout, Duration::from_millis(2222));
    }

    #[test]
    fn a_config_whose_length_changes_at_the_same_time_is_read_again() {
        let f = Fixture::new();
        let loaded = Loaded::default();
        f.write_config(&timeout(1111), Duration::from_secs(60));
        assert_eq!(f.load(&loaded).timeout, Duration::from_millis(1111));
        f.write_config(&timeout(111111), Duration::from_secs(60));
        assert_eq!(f.load(&loaded).timeout, Duration::from_millis(111111));
    }

    #[test]
    fn a_created_config_is_read_again() {
        let f = Fixture::new();
        let loaded = Loaded::default();
        assert_eq!(
            f.load(&loaded).timeout,
            Duration::from_millis(DEFAULT_TIMEOUT_MS)
        );
        f.write_config(&timeout(2222), Duration::from_secs(60));
        assert_eq!(f.load(&loaded).timeout, Duration::from_millis(2222));
    }

    #[test]
    fn a_deleted_config_is_read_again() {
        let f = Fixture::new();
        let loaded = Loaded::default();
        f.write_config(&timeout(2222), Duration::from_secs(60));
        assert_eq!(f.load(&loaded).timeout, Duration::from_millis(2222));
        std::fs::remove_file(f.config()).expect("remove");
        assert_eq!(
            f.load(&loaded).timeout,
            Duration::from_millis(DEFAULT_TIMEOUT_MS)
        );
    }

    #[test]
    fn another_profile_is_read_again() {
        let f = Fixture::new();
        let loaded = Loaded::default();
        f.write_config(
            r#"{"profiles":{"work":{"formatOnMutation":{"timeoutMs":4444}}}}"#,
            Duration::from_secs(60),
        );
        assert_eq!(
            f.load(&loaded).timeout,
            Duration::from_millis(DEFAULT_TIMEOUT_MS)
        );
        let mut work = f.env.clone();
        work.insert("OMO_PROFILE".into(), "work".into());
        assert_eq!(
            f.load_with_env(&loaded, &work).timeout,
            Duration::from_millis(4444)
        );
        assert_eq!(
            f.load(&loaded).timeout,
            Duration::from_millis(DEFAULT_TIMEOUT_MS),
            "leaving the profile reads the base configuration again"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_config_replaced_by_another_file_of_the_same_stamp_is_read_again() {
        let f = Fixture::new();
        let loaded = Loaded::default();
        let old = f.home().join("old.jsonc");
        let new = f.home().join("new.jsonc");
        write_dated(&old, &timeout(1111), base_now() - Duration::from_secs(60));
        write_dated(&new, &timeout(2222), base_now() - Duration::from_secs(60));
        let link = f.home().join(".omo/omo.jsonc");
        std::fs::create_dir_all(f.home().join(".omo")).expect("mkdir");
        std::os::unix::fs::symlink(&old, &link).expect("symlink");
        assert_eq!(f.load(&loaded).timeout, Duration::from_millis(1111));
        std::fs::remove_file(&link).expect("remove");
        std::os::unix::fs::symlink(&new, &link).expect("symlink");
        assert_eq!(
            f.load(&loaded).timeout,
            Duration::from_millis(2222),
            "the same time and length under another inode is a different file"
        );
    }

    #[test]
    fn a_config_at_the_racy_window_is_served_from_the_cache() {
        let f = Fixture::new();
        let loaded = Loaded::default();
        f.write_config(&timeout(1111), RACY_WINDOW);
        assert_eq!(f.load(&loaded).timeout, Duration::from_millis(1111));
        f.write_config(&timeout(2222), RACY_WINDOW);
        assert_eq!(
            f.load(&loaded).timeout,
            Duration::from_millis(1111),
            "a file exactly at the racy window is old enough to be cached"
        );
    }

    #[test]
    fn a_config_written_within_the_racy_window_is_not_cached() {
        let f = Fixture::new();
        let loaded = Loaded::default();
        f.write_config(&timeout(1111), RACY_WINDOW - Duration::from_secs(1));
        assert_eq!(f.load(&loaded).timeout, Duration::from_millis(1111));
        f.write_config(&timeout(2222), RACY_WINDOW - Duration::from_secs(1));
        assert_eq!(
            f.load(&loaded).timeout,
            Duration::from_millis(2222),
            "a file younger than the racy window can change without its stamp changing"
        );
    }

    #[test]
    fn a_file_whose_time_cannot_be_read_is_never_settled() {
        let stamp = ConfigStamp {
            files: vec![
                (PathBuf::from("absent"), FileStamp::Absent),
                (PathBuf::from("unknown"), FileStamp::Unstampable),
            ],
            profile: None,
        };
        assert!(!stamp.settled(base_now()));
        assert!(!stamp.settled(base_now() + Duration::from_secs(3600)));
    }

    #[test]
    fn a_config_created_during_the_read_is_not_cached() {
        let f = Fixture::new();
        let loaded = Loaded::default();
        let first = Settings::cached_load(
            &loaded,
            &f.cwd(),
            &f.env,
            None,
            base_now(),
            |cwd, env, account_home| {
                f.write_config(&timeout(2222), Duration::from_secs(60));
                Settings::read(cwd, env, account_home)
            },
        );
        assert_eq!(first.timeout, Duration::from_millis(2222));
        assert!(
            loaded
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty(),
            "a file that appeared during the read must not be cached under the absent stamp"
        );
        f.write_config(&timeout(3333), Duration::from_secs(30));
        assert_eq!(f.load(&loaded).timeout, Duration::from_millis(3333));
    }

    #[test]
    fn the_cache_keeps_a_bounded_number_of_cwds() {
        let mut map: LoadedMap = LoadedMap::new();
        let stamp = || ConfigStamp {
            files: Vec::new(),
            profile: None,
        };
        for index in 0..MAX_LOADED {
            remember(
                &mut map,
                &PathBuf::from(format!("cwd-{index}")),
                stamp(),
                &Settings::default(),
            );
        }
        assert_eq!(map.len(), MAX_LOADED);
        remember(
            &mut map,
            Path::new("one-more"),
            stamp(),
            &Settings::default(),
        );
        assert_eq!(map.len(), 1);
        assert!(map.contains_key(Path::new("one-more")));
    }
}
