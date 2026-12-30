use serde_json::{Map, Value};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
pub struct MigrationResult {
    pub migrated_auth_providers: Vec<String>,
    pub deprecation_warnings: Vec<String>,
}
pub fn run_migrations(cwd: &Path, home: &Path, agent: &Path) -> std::io::Result<MigrationResult> {
    run_migrations_with_lock(cwd, home, agent, true)
}
pub fn run_migrations_with_lock(
    cwd: &Path,
    home: &Path,
    agent: &Path,
    acquire_lock: bool,
) -> std::io::Result<MigrationResult> {
    if !acquire_lock {
        return Ok(MigrationResult {
            migrated_auth_providers: Vec::new(),
            deprecation_warnings: Vec::new(),
        });
    }
    // The omo launcher carries flat-layout state forward before the engine reads any of it.
    #[cfg(feature = "omo")]
    crate::legacy_flat_adoption::report_legacy_flat_adoption(
        &maho_core::config::current_env(),
        home,
        agent,
    );
    // A relocated brand home belongs to the app that set it: nothing of the user's is copied into it.
    migrate_brand_dir_state(
        home,
        maho_core::config::config_flat_layout(),
        &maho_core::config::current_env(),
    )?;
    let migrated_auth_providers = match migrate_auth_to_auth_json(agent) {
        // Nothing was published and the sources are untouched: the next start tries again.
        Err(error)
            if error.kind() == std::io::ErrorKind::InvalidData
                && !(agent.join("auth.json").try_exists()?
                    && agent.join(AUTH_MIGRATION_PENDING).try_exists()?) =>
        {
            // A mark left by an interrupted start would make the `auth.json` of a later login look like a
            // half-finished migration.
            remove_if_present(&agent.join(AUTH_MIGRATION_PENDING))?;
            fs::write(agent.join(AUTH_MIGRATION_SKIPPED), "")?;
            maho_core::output_guard::maho_write_stderr(&format!(
                "Warning: {error}. Fix the file, then restart {}.\n",
                maho_core::config::app_command()
            ));
            Vec::new()
        }
        migrated => migrated?,
    };
    let completed = crate::migrations_state::read_completed_scan_migrations(agent);
    if !completed.contains("restoreDrainedPiDirs") {
        crate::pi_dir_restore::restore_drained_pi_dirs(&completed, home, agent)?;
    }
    if !completed.contains("migrateLegacySenpiDirs") {
        crate::legacy_senpi_dir_migration::migrate_legacy_senpi_dirs(cwd, home, agent)?;
    }
    if !completed.contains("migrateSessionsFromAgentRoot") {
        migrate_sessions_from_agent_root(agent)?;
    }
    migrate_tools_to_bin(agent)?;
    migrate_keybindings_config_file(agent)?;
    let deprecation_warnings =
        crate::extension_system_migration::migrate_extension_system(cwd, agent);
    if completed.len() != crate::migrations_state::SCAN_MIGRATIONS.len() {
        crate::migrations_state::write_completed_scan_migrations(
            &crate::migrations_state::SCAN_MIGRATIONS,
            agent,
        )?;
    }
    Ok(MigrationResult {
        migrated_auth_providers,
        deprecation_warnings,
    })
}

/// senpi `migrateEngineStateForBrand`: the first-run copy-forward from `.senpi/agent` into the
/// brand dir. A relocated brand home belongs to the app that set it, so nothing of the user's is
/// copied into it; the decision reads `flat_layout` and `env`, never the process environment.
pub fn migrate_brand_dir_state(
    home: &Path,
    flat_layout: bool,
    env: &HashMap<String, String>,
) -> std::io::Result<()> {
    if !flat_layout || maho_core::config::has_relocated_brand_home_with(env) {
        return Ok(());
    }
    let migration = crate::brand_dir_migration::migrate_engine_state_to_brand_dir(
        &home.join(".senpi/agent"),
        &home.join(maho_core::config::config_dir_name()),
    )?;
    if migration.migrated && !migration.copied.is_empty() {
        crate::cli::stdout_guard::write_line(&format!(
            "\x1b[32mCopied existing settings from {} to {}\x1b[39m\n",
            migration.from.display(),
            migration.to.display()
        ));
        crate::cli::stdout_guard::write_line(
            "\x1b[2mThe original directory is untouched; the two installs keep separate state from now on.\x1b[22m\n",
        );
    }
    Ok(())
}

pub fn show_deprecation_warnings(warnings: &[String]) -> std::io::Result<()> {
    use std::io::Write;
    if warnings.is_empty() {
        return Ok(());
    }
    for warning in warnings {
        println!("\x1b[33mWarning: {warning}\x1b[39m");
    }
    println!("\x1b[33m\nMove your extensions to the extensions/ directory.\x1b[39m");
    println!(
        "\x1b[33mMigration guide: https://github.com/earendil-works/pi/blob/main/packages/coding-agent/CHANGELOG.md#extensions-migration\x1b[39m"
    );
    println!(
        "\x1b[33mDocumentation: https://github.com/earendil-works/pi/blob/main/packages/coding-agent/docs/extensions.md\x1b[39m"
    );
    println!("\x1b[2m\nPress any key to continue...\x1b[22m");
    std::io::stdout().flush()?;
    crossterm::terminal::enable_raw_mode()?;
    let result = loop {
        match crossterm::event::read() {
            Ok(crossterm::event::Event::Key(key))
                if key.kind != crossterm::event::KeyEventKind::Release =>
            {
                break Ok(());
            }
            Ok(_) => {}
            Err(error) => break Err(error),
        }
    };
    let restored = crossterm::terminal::disable_raw_mode();
    result?;
    restored?;
    println!();
    Ok(())
}

fn read_json(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(maho_core::text::strip_bom(&text)).ok()
}
fn write_json(path: &Path, value: &Value, newline: bool) -> std::io::Result<()> {
    let mut text = serde_json::to_string_pretty(value)?;
    if newline {
        text.push('\n');
    }
    fs::write(path, text)
}
fn invalid(path: &Path, error: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!(
            "cannot migrate credentials from {}: {error}",
            path.display()
        ),
    )
}
/// `auth.json` is being published from the legacy files.
const AUTH_MIGRATION_PENDING: &str = ".auth-migration-in-progress";
/// A legacy file could not be read. Every start opens the store, which creates an empty `auth.json`, so its presence
/// does not say that the credentials were moved.
const AUTH_MIGRATION_SKIPPED: &str = ".auth-migration-skipped";
/// The API keys are in `auth.json` but could not be taken out of the settings: the digest of each one by provider, so
/// that a key changed since is told from the moved one.
const AUTH_SETTINGS_CLEANUP: &str = ".auth-migration-settings-cleanup";

fn remove_if_present(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// The credentials of `oauth.json` and of `apiKeys` in `settings.json`.
struct LegacyCredentials {
    migrated: Map<String, Value>,
    providers: Vec<String>,
    /// The digests of the keys to take out of the settings, by provider. Empty when only an empty `apiKeys` is left to
    /// remove.
    settings_keys: Option<Map<String, Value>>,
    archive_oauth: bool,
}

pub fn migrate_auth_to_auth_json(agent: &Path) -> std::io::Result<Vec<String>> {
    let auth = agent.join("auth.json");
    let pending = agent.join(AUTH_MIGRATION_PENDING);
    let skipped = agent.join(AUTH_MIGRATION_SKIPPED);
    let persisted = auth.try_exists()?;
    if persisted && !pending.try_exists()? {
        if let Some(Value::Object(moved)) = read_json(&agent.join(AUTH_SETTINGS_CLEANUP)) {
            clean_settings(agent, &moved)?;
        }
        if !skipped.try_exists()? {
            return Ok(Vec::new());
        }
        let mut legacy = read_legacy_credentials(agent)?;
        let added = add_missing_credentials(&auth, std::mem::take(&mut legacy.migrated))?;
        retire_legacy_credentials(agent, legacy)?;
        remove_if_present(&skipped)?;
        return Ok(added);
    }
    let mut legacy = read_legacy_credentials(agent)?;
    if !persisted && legacy.migrated.is_empty() {
        remove_if_present(&pending)?;
        remove_if_present(&skipped)?;
        return Ok(legacy.providers);
    }
    if persisted {
        let existing = read_source(&auth)?;
        if !existing
            .as_ref()
            .and_then(Value::as_object)
            .is_some_and(|data| {
                legacy
                    .migrated
                    .iter()
                    .all(|(provider, value)| data.get(provider) == Some(value))
            })
        {
            return Err(std::io::Error::other(format!(
                "auth migration sources no longer match {}; resolve the credentials and remove {}",
                auth.display(),
                pending.display()
            )));
        }
    } else {
        if !pending.try_exists()? {
            fs::File::create_new(&pending)?;
        }
        let mut staged = tempfile::NamedTempFile::new_in(agent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            staged
                .as_file()
                .set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        serde_json::to_writer_pretty(&mut staged, &legacy.migrated)?;
        staged.as_file().sync_all()?;
        staged.persist_noclobber(&auth)?;
    }
    let providers = std::mem::take(&mut legacy.providers);
    retire_legacy_credentials(agent, legacy)?;
    fs::remove_file(pending)?;
    remove_if_present(&skipped)?;
    Ok(providers)
}

/// Adds the credentials of providers the store does not have: a sign-in since the skipped migration is newer.
fn add_missing_credentials(
    auth: &Path,
    credentials: Map<String, Value>,
) -> std::io::Result<Vec<String>> {
    if credentials.is_empty() {
        return Ok(Vec::new());
    }
    maho_core::auth_storage::FileAuthStorageBackend::new(&auth.to_string_lossy())
        .with_lock(|current| {
            let mut stored: Map<String, Value> =
                serde_json::from_str(current.unwrap_or("{}")).map_err(|error| error.to_string())?;
            let mut added = Vec::new();
            for (provider, credential) in credentials {
                if !stored.contains_key(&provider) {
                    stored.insert(provider.clone(), credential);
                    added.push(provider);
                }
            }
            let next = serde_json::to_string_pretty(&stored).map_err(|error| error.to_string())?;
            Ok((added, Some(next)))
        })
        .map_err(std::io::Error::other)
}

fn read_text(path: &Path) -> std::io::Result<Option<String>> {
    match maho_support::read_text(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => Err(invalid(path, error)),
        Err(error) => Err(error),
    }
}

fn read_source(path: &Path) -> std::io::Result<Option<Value>> {
    read_text(path)?
        .map(|text| {
            serde_json::from_str(maho_core::text::strip_bom(&text))
                .map_err(|error| invalid(path, error))
        })
        .transpose()
}

fn read_legacy_credentials(agent: &Path) -> std::io::Result<LegacyCredentials> {
    let mut migrated = Map::new();
    let mut providers = Vec::new();
    let oauth = agent.join("oauth.json");
    let settings = agent.join("settings.json");
    let oauth_data = read_source(&oauth)?;
    let settings_data = read_text(&settings)?
        .map(|text| {
            maho_core::settings_manager::parse_settings_json(&text)
                .map_err(|error| invalid(&settings, error))
        })
        .transpose()?;
    let archive_oauth = oauth_data.is_some();
    if let Some(data) = oauth_data {
        let Value::Object(data) = data else {
            return Err(invalid(&oauth, "expected a JSON object"));
        };
        for (provider, credential) in data {
            let Value::Object(credential) = credential else {
                return Err(invalid(&oauth, "each credential must be a JSON object"));
            };
            let mut entry = Map::new();
            entry.insert("type".to_owned(), Value::String("oauth".to_owned()));
            entry.extend(credential);
            providers.push(provider.clone());
            migrated.insert(provider, Value::Object(entry));
        }
    }
    let mut settings_keys = None;
    if let Some(keys) = settings_data
        .as_ref()
        .and_then(|settings| settings.get("apiKeys"))
        .and_then(Value::as_object)
    {
        let mut moved = Map::new();
        for (provider, key) in keys {
            let Some(text) = key.as_str() else {
                continue;
            };
            if !migrated.contains_key(provider) {
                providers.push(provider.clone());
                migrated.insert(
                    provider.clone(),
                    serde_json::json!({"type":"api_key", "key":key}),
                );
            }
            moved.insert(provider.clone(), Value::String(key_digest(text)));
        }
        if keys.is_empty() || !moved.is_empty() {
            settings_keys = Some(moved);
        }
    }
    Ok(LegacyCredentials {
        migrated,
        providers,
        settings_keys,
        archive_oauth,
    })
}

fn key_digest(key: &str) -> String {
    use sha2::Digest;
    format!("{:x}", sha2::Sha256::digest(key))
}

/// Takes the keys in `moved` (digests by provider) out of the `apiKeys` of the settings, under the lock of the file. A
/// key that was added or changed since they were read stays; its provider is returned.
fn remove_api_keys(settings: &Path, moved: &Map<String, Value>) -> Result<Vec<String>, String> {
    let mut kept = Ok(Vec::new());
    maho_core::settings_manager::with_path_lock(&settings.to_string_lossy(), &mut |current| {
        kept = Ok(Vec::new());
        let mut object = match maho_core::settings_manager::parse_settings_json(current?) {
            Ok(object) => object,
            Err(error) => {
                kept = Err(error);
                return None;
            }
        };
        let keys = object.get_mut("apiKeys")?.as_object_mut()?;
        let before = keys.len();
        keys.retain(|provider, key| {
            !key.as_str().is_some_and(|key| {
                moved.get(provider).and_then(Value::as_str) == Some(key_digest(key).as_str())
            })
        });
        kept = Ok(keys
            .iter()
            .filter(|(_, key)| key.is_string())
            .map(|(provider, _)| provider.clone())
            .collect());
        let empty = keys.is_empty();
        if !empty && keys.len() == before {
            return None;
        }
        if empty {
            object.remove("apiKeys");
        }
        Some(format!("{:#}", Value::Object(object)))
    })?;
    kept
}

/// Takes the moved keys out of the settings. Settings that cannot be changed now, for example because another process
/// holds their lock, do not stop the start: the next one tries again.
fn clean_settings(agent: &Path, moved: &Map<String, Value>) -> std::io::Result<()> {
    let settings = agent.join("settings.json");
    let cleanup = agent.join(AUTH_SETTINGS_CLEANUP);
    match remove_api_keys(&settings, moved) {
        Ok(kept) => {
            if !kept.is_empty() {
                maho_core::output_guard::maho_write_stderr(&format!(
                    "Warning: {} has API keys for {} that changed while the others were moved to auth.json. They are not used; sign in with /login instead.\n",
                    settings.display(),
                    kept.join(", ")
                ));
            }
            remove_if_present(&cleanup)
        }
        Err(error) => {
            fs::write(&cleanup, serde_json::to_vec(moved)?)?;
            maho_core::output_guard::maho_write_stderr(&format!(
                "Warning: the API keys in {} were copied to auth.json but not removed there: {error}. The next start of {} tries again.\n",
                settings.display(),
                maho_core::config::app_command()
            ));
            Ok(())
        }
    }
}

/// Takes the moved credentials out of the legacy files.
fn retire_legacy_credentials(agent: &Path, legacy: LegacyCredentials) -> std::io::Result<()> {
    if let Some(moved) = legacy.settings_keys {
        clean_settings(agent, &moved)?;
    }
    if legacy.archive_oauth {
        let mut archive = agent.join("oauth.json.migrated");
        let mut suffix = 1u32;
        while match fs::symlink_metadata(&archive) {
            Ok(_) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error),
        } {
            archive = agent.join(format!("oauth.json.migrated.{suffix}"));
            suffix += 1;
        }
        maho_support::rename_over(&agent.join("oauth.json"), &archive)?;
    }
    Ok(())
}
pub fn migrate_sessions_from_agent_root(agent: &Path) -> std::io::Result<()> {
    let entries = match fs::read_dir(agent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        if entry.path().extension().is_none_or(|ext| ext != "jsonl") {
            continue;
        }
        match fs::metadata(entry.path()) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
        let text = match fs::read_to_string(entry.path()) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => continue,
            Err(error) => return Err(error),
        };
        let Some(first) = text.lines().next() else {
            continue;
        };
        let Ok(header) = serde_json::from_str::<Value>(first) else {
            continue;
        };
        if header.get("type").and_then(Value::as_str) != Some("session") {
            continue;
        }
        let Some(cwd) = header
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
        else {
            continue;
        };
        let trimmed = cwd
            .strip_prefix('/')
            .or_else(|| cwd.strip_prefix('\\'))
            .unwrap_or(cwd);
        let safe: String = trimmed
            .chars()
            .map(|c| {
                if matches!(c, '/' | '\\' | ':') {
                    '-'
                } else {
                    c
                }
            })
            .collect();
        let directory = agent.join("sessions").join(format!("--{safe}--"));
        let target = directory.join(entry.file_name());
        if target.try_exists()? {
            continue;
        }
        fs::create_dir_all(directory)?;
        fs::rename(entry.path(), target)?;
    }
    Ok(())
}
pub fn migrate_tools_to_bin(agent: &Path) -> std::io::Result<()> {
    let mut moved = false;
    for binary in ["fd", "rg", "fd.exe", "rg.exe"] {
        let old = agent.join("tools").join(binary);
        if !old.exists() {
            continue;
        }
        let target = agent.join("bin").join(binary);
        fs::create_dir_all(agent.join("bin"))?;
        if target.exists() {
            let _ = fs::remove_file(old);
        } else if fs::rename(old, target).is_ok() {
            moved = true;
        }
    }
    if moved {
        crate::cli::stdout_guard::write_line("Migrated managed binaries tools/ → bin/\n");
    }
    Ok(())
}
pub fn migrate_keybindings_config_file(agent: &Path) -> std::io::Result<()> {
    let path = agent.join("keybindings.json");
    let Some(Value::Object(raw)) = read_json(&path) else {
        return Ok(());
    };
    let result = maho_core::keybindings::migrate_keybindings_config(&raw);
    if result.migrated {
        let _ = write_json(&path, &Value::Object(result.config), true);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_moved_keys_leave_the_settings() {
        let agent = tempfile::tempdir().expect("agent dir");
        let settings = agent.path().join("settings.json");
        // Changed since the keys were read: openai has a new key, xai is new.
        fs::write(
            &settings,
            r#"{"apiKeys":{"groq":"gsk","openai":"new","xai":"x"},"theme":"dark"}"#,
        )
        .expect("settings.json");
        let moved = serde_json::json!({"groq": key_digest("gsk"), "openai": key_digest("old")});
        let kept = remove_api_keys(&settings, moved.as_object().expect("keys")).expect("removed");
        assert_eq!(kept, ["openai", "xai"]);
        assert_eq!(
            read_source(&settings).expect("settings.json"),
            Some(serde_json::json!({"apiKeys": {"openai": "new", "xai": "x"}, "theme": "dark"}))
        );
    }
}
