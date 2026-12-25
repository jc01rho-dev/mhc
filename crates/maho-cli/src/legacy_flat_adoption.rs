//! `adoptLegacyFlatState` (omo `omo-native/bin/lib/agent-dir.js`): engine state written directly under the
//! omo home (the pre-unification flat layout) is carried forward once into `<omo home>/agent`.

use serde_json::{Map, Value};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;

pub const ADOPTION_MARKER: &str = ".adopted-from-omo-flat";

/// An allowlist of small configuration files: sessions, caches and logs stay where they are.
const ADOPTED_STATE_FILES: [&str; 6] = [
    "settings.json",
    "auth.json",
    "models.json",
    "models-store.json",
    "mcp.json",
    "trust.json",
];

#[derive(Debug, Default, PartialEq, Eq)]
pub struct AdoptionResult {
    pub copied: Vec<String>,
    pub backfilled: Vec<String>,
}

impl AdoptionResult {
    pub fn adopted(&self) -> bool {
        !self.copied.is_empty() || !self.backfilled.is_empty()
    }
}

/// Never overwrites a canonical file, and does nothing when `agent` is a directory the user pinned.
/// A settings file that does not parse to an object is left for a later launch: no marker is written,
/// so the repaired file is still adopted.
pub fn adopt_legacy_flat_state(
    env: &HashMap<String, String>,
    home: &Path,
    agent: &Path,
) -> io::Result<AdoptionResult> {
    let mut result = AdoptionResult::default();
    let flat = maho_core::config::omo_home_dir_in(&home.to_string_lossy(), env);
    let flat = Path::new(&flat);
    if agent != flat.join("agent") || !flat.exists() || agent.join(ADOPTION_MARKER).exists() {
        return Ok(result);
    }
    let mut parse_failed = false;
    for file in ADOPTED_STATE_FILES {
        let source = flat.join(file);
        if !source.is_file() {
            continue;
        }
        let target = agent.join(file);
        // A dangling symlink is still the user's entry: `exists` misses it and a copy would write through it.
        if fs::symlink_metadata(&target).is_err() {
            if file == "settings.json" && read_object(&source).is_none() {
                parse_failed = true;
                continue;
            }
            ensure_agent_dir(agent)?;
            fs::copy(&source, &target)?;
            result.copied.push(file.to_owned());
            continue;
        }
        if file != "settings.json" {
            continue;
        }
        match backfill_settings(&source, &target)? {
            Some(keys) => result.backfilled.extend(keys),
            None => parse_failed = true,
        }
    }
    if !parse_failed && (result.adopted() || agent.exists()) {
        ensure_agent_dir(agent)?;
        fs::write(agent.join(ADOPTION_MARKER), format!("{}\n", flat.display()))?;
    }
    Ok(result)
}

/// `reportLegacyFlatAdoption` (omo `launcher.js`): a failed adoption is reported and never stops the start.
pub fn report_legacy_flat_adoption(env: &HashMap<String, String>, home: &Path, agent: &Path) {
    match adopt_legacy_flat_state(env, home, agent) {
        Ok(result) if result.adopted() => {
            let flat = maho_core::config::omo_home_dir_in(&home.to_string_lossy(), env);
            eprintln!("{}", adoption_notice(&flat, &result));
        }
        Ok(_) => {}
        Err(error) => eprintln!("omo: could not adopt legacy state: {error}"),
    }
}

/// Copied files and the keys added to `settings.json` are named apart.
fn adoption_notice(flat: &str, result: &AdoptionResult) -> String {
    let mut changes = result.copied.clone();
    if !result.backfilled.is_empty() {
        let keys = result.backfilled.join(", ");
        changes.push(format!("settings.json keys: {keys}"));
    }
    let changes = changes.join("; ");
    format!("omo: carried forward settings from the legacy layout in {flat} ({changes})")
}

fn read_object(path: &Path) -> Option<Map<String, Value>> {
    // A hand-edited settings file must never stop the start; unreadable and malformed read the same.
    let text = fs::read_to_string(path).ok()?;
    match serde_json::from_str(&text) {
        Ok(Value::Object(object)) => Some(object),
        _ => None,
    }
}

/// Fills top-level keys the canonical settings file lacks; present keys are never overwritten. `None`
/// means one of the two files does not parse.
fn backfill_settings(source: &Path, target: &Path) -> io::Result<Option<Vec<String>>> {
    let (Some(legacy), Some(mut current)) = (read_object(source), read_object(target)) else {
        return Ok(None);
    };
    let missing: Vec<(String, Value)> = legacy
        .into_iter()
        .filter(|(key, _)| !current.contains_key(key))
        .collect();
    if missing.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let mut keys = Vec::with_capacity(missing.len());
    for (key, value) in missing {
        keys.push(key.clone());
        current.insert(key, value);
    }
    let text = serde_json::to_string_pretty(&Value::Object(current))?;
    let mut backup = target.as_os_str().to_owned();
    backup.push(format!(
        ".bak-{}",
        chrono::Utc::now().format("%Y%m%dT%H%M%S%.3fZ")
    ));
    fs::copy(target, backup)?;
    replace_settings(target, &format!("{text}\n"))?;
    Ok(Some(keys))
}

/// Replaces the settings file in one rename, so an interrupted write leaves the old one. A symlinked
/// file is replaced where it points and keeps its permissions.
fn replace_settings(target: &Path, text: &str) -> io::Result<()> {
    let real = fs::canonicalize(target)?;
    let permissions = fs::metadata(&real)?.permissions();
    let temp = maho_support::unique_temp_path(&real);
    let replaced = maho_support::write_exclusive(&temp, text.as_bytes())
        .and_then(|()| fs::set_permissions(&temp, permissions))
        .and_then(|()| fs::rename(&temp, &real));
    if replaced.is_err() {
        // The write or rename error is the one to report; a temp file that stays is only litter.
        let _ = fs::remove_file(&temp);
    }
    replaced
}

/// Creates a missing agent dir owner-only, so a group-writable umask cannot leave it open (#13958). An
/// existing dir is never changed.
fn ensure_agent_dir(agent: &Path) -> io::Result<()> {
    if agent.exists() {
        return Ok(());
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(agent)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FLAT_SETTINGS: &str =
        r#"{"favoriteModels":["anthropic/claude"],"retry":{"enabled":true}}"#;

    fn write(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        fs::write(path, content).expect("write");
    }

    fn json(path: &Path) -> Value {
        serde_json::from_slice(&fs::read(path).expect("read")).expect("json")
    }

    #[test]
    fn allowlisted_state_is_copied_once_and_never_resurrected() {
        let home = tempfile::tempdir().expect("temp");
        let flat = home.path().join(".omo");
        let agent = flat.join("agent");
        write(&flat.join("settings.json"), FLAT_SETTINGS);
        write(&flat.join("auth.json"), "{}");
        write(&flat.join("logs/session.log"), "noise\n");

        let env = HashMap::new();
        let first = adopt_legacy_flat_state(&env, home.path(), &agent).expect("adopt");

        assert_eq!(first.copied, ["settings.json", "auth.json"]);
        assert_eq!(
            fs::read_to_string(flat.join("settings.json")).expect("original"),
            FLAT_SETTINGS
        );
        assert!(!agent.join("logs").exists());
        assert!(agent.join(ADOPTION_MARKER).exists());

        write(&agent.join("settings.json"), r#"{"favoriteModels":[]}"#);
        let second = adopt_legacy_flat_state(&env, home.path(), &agent).expect("again");
        assert!(!second.adopted());
        assert_eq!(
            json(&agent.join("settings.json")),
            serde_json::json!({"favoriteModels": []})
        );
    }

    #[test]
    fn invalid_settings_wait_for_repair_without_blocking_other_files() {
        for invalid in ["{ not json", "null", "[]"] {
            let home = tempfile::tempdir().expect("temp");
            let profile = home.path().join("profile");
            let agent = profile.join("agent");
            let env = HashMap::from([(
                "OMO_HOME".to_owned(),
                profile.to_string_lossy().into_owned(),
            )]);
            write(&profile.join("settings.json"), invalid);
            write(&profile.join("models.json"), "{}");

            let first = adopt_legacy_flat_state(&env, home.path(), &agent).expect("adopt");
            assert_eq!(first.copied, ["models.json"], "{invalid}");
            assert!(!agent.join("settings.json").exists(), "{invalid}");
            assert!(!agent.join(ADOPTION_MARKER).exists(), "{invalid}");

            write(&profile.join("settings.json"), FLAT_SETTINGS);
            let repaired = adopt_legacy_flat_state(&env, home.path(), &agent).expect("retry");
            assert_eq!(repaired.copied, ["settings.json"], "{invalid}");
            assert_eq!(
                fs::read_to_string(agent.join("settings.json")).expect("copied"),
                FLAT_SETTINGS
            );
            assert!(agent.join(ADOPTION_MARKER).exists(), "{invalid}");
        }
    }

    #[test]
    fn missing_keys_are_backfilled_behind_a_backup() {
        let home = tempfile::tempdir().expect("temp");
        let flat = home.path().join(".omo");
        let agent = flat.join("agent");
        write(&flat.join("settings.json"), FLAT_SETTINGS);
        write(
            &agent.join("settings.json"),
            r#"{"favoriteModels":["openai/gpt"]}"#,
        );

        let result = adopt_legacy_flat_state(&HashMap::new(), home.path(), &agent).expect("adopt");

        assert_eq!(result.backfilled, ["retry"]);
        assert_eq!(
            json(&agent.join("settings.json")),
            serde_json::json!({"favoriteModels": ["openai/gpt"], "retry": {"enabled": true}})
        );
        assert!(fs::read_dir(&agent).expect("list").flatten().any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("settings.json.bak-")
        }));
    }

    #[test]
    fn a_backfill_waits_until_both_settings_files_parse() {
        const CANONICAL: &str = r#"{"favoriteModels":[]}"#;
        for (broken, repaired) in [
            ("settings.json", FLAT_SETTINGS),
            ("agent/settings.json", CANONICAL),
        ] {
            let home = tempfile::tempdir().expect("temp");
            let flat = home.path().join(".omo");
            let agent = flat.join("agent");
            write(&flat.join("settings.json"), FLAT_SETTINGS);
            write(&agent.join("settings.json"), CANONICAL);
            write(&flat.join(broken), "{ not json");

            let env = HashMap::new();
            let first = adopt_legacy_flat_state(&env, home.path(), &agent).expect("adopt");
            assert!(!first.adopted(), "{broken}");
            assert!(!agent.join(ADOPTION_MARKER).exists(), "{broken}");
            let kept = fs::read_to_string(flat.join(broken)).expect("kept");
            assert_eq!(kept, "{ not json", "{broken}");

            write(&flat.join(broken), repaired);
            let retried = adopt_legacy_flat_state(&env, home.path(), &agent).expect("retry");
            assert_eq!(retried.backfilled, ["retry"], "{broken}");
            assert!(agent.join(ADOPTION_MARKER).exists(), "{broken}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_backfill_renames_over_the_settings_file_and_keeps_its_link_and_mode() {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().expect("temp");
        let flat = home.path().join(".omo");
        let agent = flat.join("agent");
        write(&flat.join("settings.json"), FLAT_SETTINGS);
        let real = home.path().join("dotfiles/settings.json");
        write(&real, "{}");
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).expect("mode");
        let before = home.path().join("before.json");
        fs::hard_link(&real, &before).expect("hard link");
        fs::create_dir_all(&agent).expect("agent");
        let link = agent.join("settings.json");
        std::os::unix::fs::symlink(&real, &link).expect("link");

        adopt_legacy_flat_state(&HashMap::new(), home.path(), &agent).expect("adopt");

        // The old content survives under its other name: it was replaced, not rewritten in place.
        assert_eq!(fs::read_to_string(&before).expect("before"), "{}");
        assert!(fs::symlink_metadata(&link).expect("metadata").is_symlink());
        assert_eq!(
            json(&real),
            serde_json::from_str::<Value>(FLAT_SETTINGS).expect("flat")
        );
        let mode = fs::metadata(&real).expect("real").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let dotfiles = fs::read_dir(home.path().join("dotfiles")).expect("list");
        assert_eq!(dotfiles.count(), 1, "no temp file is left");
    }

    #[test]
    fn a_directory_in_place_of_a_state_file_is_skipped() {
        let home = tempfile::tempdir().expect("temp");
        let flat = home.path().join(".omo");
        let agent = flat.join("agent");
        fs::create_dir_all(flat.join("settings.json")).expect("dir");
        fs::create_dir_all(flat.join("auth.json")).expect("dir");
        write(&flat.join("models.json"), "{}");

        let result = adopt_legacy_flat_state(&HashMap::new(), home.path(), &agent).expect("adopt");

        assert_eq!(result.copied, ["models.json"]);
        assert!(agent.join(ADOPTION_MARKER).exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_canonical_symlink_is_not_written_through() {
        let home = tempfile::tempdir().expect("temp");
        let flat = home.path().join(".omo");
        let agent = flat.join("agent");
        write(&flat.join("auth.json"), "{}");
        fs::create_dir_all(&agent).expect("agent");
        let elsewhere = home.path().join("dotfiles-auth.json");
        std::os::unix::fs::symlink(&elsewhere, agent.join("auth.json")).expect("link");

        let result = adopt_legacy_flat_state(&HashMap::new(), home.path(), &agent).expect("adopt");

        assert!(result.copied.is_empty());
        assert!(!elsewhere.exists());
    }

    #[test]
    fn the_notice_names_the_adopted_home_and_sets_settings_keys_apart() {
        let result = AdoptionResult {
            copied: vec!["auth.json".to_owned()],
            backfilled: vec!["retry".to_owned(), "theme".to_owned()],
        };

        let notice = adoption_notice("/srv/profile", &result);

        assert!(notice.contains("/srv/profile"), "{notice}");
        assert!(
            notice.contains("(auth.json; settings.json keys: retry, theme)"),
            "{notice}"
        );
    }

    #[test]
    fn a_pinned_agent_dir_and_an_empty_home_are_left_alone() {
        let home = tempfile::tempdir().expect("temp");
        let env = HashMap::new();
        let canonical = home.path().join(".omo/agent");
        let empty = adopt_legacy_flat_state(&env, home.path(), &canonical).expect("empty");
        assert!(!empty.adopted());
        assert!(!canonical.exists());

        write(&home.path().join(".omo/settings.json"), FLAT_SETTINGS);
        let pinned = home.path().join("elsewhere");
        let skipped = adopt_legacy_flat_state(&env, home.path(), &pinned).expect("pinned");
        assert!(!skipped.adopted());
        assert!(!pinned.exists());
    }
}
