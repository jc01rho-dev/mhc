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
    cleaned_settings: Option<Value>,
    archive_oauth: bool,
}

pub fn migrate_auth_to_auth_json(agent: &Path) -> std::io::Result<Vec<String>> {
    let auth = agent.join("auth.json");
    let pending = agent.join(AUTH_MIGRATION_PENDING);
    let skipped = agent.join(AUTH_MIGRATION_SKIPPED);
    let persisted = auth.try_exists()?;
    if persisted && !pending.try_exists()? {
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
    let mut cleaned_settings = None;
    if let Some(mut settings_object) = settings_data
        && let Some(keys) = settings_object
            .get_mut("apiKeys")
            .and_then(Value::as_object_mut)
    {
        let before = keys.len();
        keys.retain(|provider, key| {
            if !key.is_string() {
                return true;
            }
            if !migrated.contains_key(provider) {
                providers.push(provider.clone());
                migrated.insert(
                    provider.clone(),
                    serde_json::json!({"type":"api_key", "key":key}),
                );
            }
            false
        });
        let empty = keys.is_empty();
        let changed = keys.len() != before;
        if empty {
            settings_object.remove("apiKeys");
        }
        if empty || changed {
            cleaned_settings = Some(Value::Object(settings_object));
        }
    }
    Ok(LegacyCredentials {
        migrated,
        providers,
        cleaned_settings,
        archive_oauth,
    })
}

/// Takes the moved credentials out of the legacy files.
fn retire_legacy_credentials(agent: &Path, legacy: LegacyCredentials) -> std::io::Result<()> {
    if let Some(value) = legacy.cleaned_settings {
        maho_support::replace_file(
            &agent.join("settings.json"),
            &serde_json::to_vec_pretty(&value)?,
            None,
        )?;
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
