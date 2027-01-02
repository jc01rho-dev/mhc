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
    // Replaced atomically: an interrupted write would leave the user without their key bindings.
    maho_support::replace_file(path, text.as_bytes(), None)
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
/// Legacy credentials that lost against the one in `auth.json`. Nothing reads them back.
const DISPLACED: &str = "legacy-credentials.json";
/// Credentials that left their source and may not have reached `auth.json` yet.
const MOVING: &str = ".legacy-credentials-moving.json";

fn remove_if_present(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// A credential read from `oauth.json` or `apiKeys` in `settings.json`.
#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Legacy {
    provider: String,
    credential: Value,
}

/// The credentials of `oauth.json` and of `apiKeys` in `settings.json`.
struct LegacyCredentials {
    /// What `auth.json` is published with: OAuth wins over an API key of the same provider.
    migrated: Map<String, Value>,
    /// Every credential read, in precedence order, for moving into an `auth.json` that already exists.
    all: Vec<Legacy>,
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
    let moving = agent.join(MOVING);
    let persisted = auth.try_exists()?;
    if persisted
        && !pending.try_exists()?
        && let Some(Value::Object(moved)) = read_json(&agent.join(AUTH_SETTINGS_CLEANUP))
    {
        clean_settings(agent, &moved)?;
    }
    // Finish a move an interrupted start noted down before reading the sources again.
    let mut recovered = Vec::new();
    if moving.try_exists()? {
        let outcome = move_credentials(agent, Vec::new(), &|| Ok(()))?;
        recovered = outcome.added;
        if !outcome.displaced.is_empty() {
            maho_core::output_guard::maho_write_stderr(&format!(
                "Warning: {} already has a credential for {}. The older one is kept in {} and is not used.\n",
                auth.display(),
                outcome.displaced.join(", "),
                agent.join(DISPLACED).display()
            ));
        }
    }
    let mut legacy = read_legacy_credentials(agent)?;
    let persisted = persisted || auth.try_exists()?;
    // A pending marker over an empty auth.json is a half-finished start that never wrote a credential:
    // leave it to the persisted path below so the credentials are actually written instead of retired.
    let auth_is_empty = read_source(&auth)?
        .as_ref()
        .and_then(Value::as_object)
        .is_some_and(|data| data.is_empty());
    let half_finished = persisted && pending.try_exists()? && !auth_is_empty;
    if half_finished {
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
        // Back up credentials that lost the conflict (e.g. an API key for a provider that also has OAuth),
        // mirroring move_credentials, so they are not silently deleted.
        let mut displaced = Vec::new();
        for l in &legacy.all {
            if let Some(winner) = legacy.migrated.get(&l.provider) {
                if *winner != l.credential
                    && !displaced
                        .iter()
                        .any(|d: &Legacy| d.provider == l.provider && d.credential == l.credential)
                {
                    displaced.push(l.clone());
                }
            }
        }
        if !displaced.is_empty() {
            let displaced_path = agent.join(DISPLACED);
            let mut kept = read_legacy(&displaced_path).unwrap_or_default();
            for d in &displaced {
                if !kept.contains(d) {
                    kept.push(d.clone());
                }
            }
            let _ = write_legacy(&displaced_path, &kept);
            maho_core::output_guard::maho_write_stderr(&format!(
                "Warning: {} already has a credential for {}. The older one is kept in {} and is not used.\n",
                auth.display(),
                displaced
                    .iter()
                    .map(|d| d.provider.clone())
                    .collect::<Vec<_>>()
                    .join(", "),
                displaced_path.display()
            ));
        }
        recovered.extend(std::mem::take(&mut legacy.providers));
        retire_legacy_credentials(agent, legacy)?;
        fs::remove_file(pending)?;
        remove_if_present(&skipped)?;
        return Ok(recovered);
    }
    if persisted {
        let found = std::mem::take(&mut legacy.all);
        if found.is_empty() && !legacy.archive_oauth && legacy.settings_keys.is_none() {
            remove_if_present(&skipped)?;
            return Ok(recovered);
        }
        let settings_keys = legacy.settings_keys.clone();
        let archive_oauth = legacy.archive_oauth;
        let outcome = move_credentials(agent, found, &|| {
            clean_sources(agent, settings_keys.as_ref(), archive_oauth)
        })?;
        if !outcome.displaced.is_empty() {
            maho_core::output_guard::maho_write_stderr(&format!(
                "Warning: {} already has a credential for {}. The older one is kept in {} and is not used.\n",
                auth.display(),
                outcome.displaced.join(", "),
                agent.join(DISPLACED).display()
            ));
        }
        remove_if_present(&skipped)?;
        recovered.extend(outcome.added);
        return Ok(recovered);
    }
    if legacy.migrated.is_empty() && !legacy.archive_oauth {
        remove_if_present(&pending)?;
        remove_if_present(&skipped)?;
        return Ok(recovered);
    }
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
    recovered.extend(std::mem::take(&mut legacy.providers));
    retire_legacy_credentials(agent, legacy)?;
    fs::remove_file(pending)?;
    remove_if_present(&skipped)?;
    Ok(recovered)
}

struct MoveOutcome {
    added: Vec<String>,
    displaced: Vec<String>,
}

fn read_legacy(path: &Path) -> std::io::Result<Vec<Legacy>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| invalid(path, error)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// Readable by the owner only, like `auth.json`.
fn write_legacy(path: &Path, legacy: &[Legacy]) -> std::io::Result<()> {
    let text = serde_json::to_string_pretty(legacy)?;
    maho_core::auth_storage::write_auth_file(&path.to_string_lossy(), &text)
        .map_err(std::io::Error::other)
}

/// Moves the credentials `found` in one source, and those an interrupted start left in [`MOVING`]. `clean` takes
/// them out of the source. Everything happens under the lock of `auth.json` and each credential is written to its
/// next place before it leaves the last one. Returns the providers added and the conflicting ones kept aside.
fn move_credentials(
    agent: &Path,
    found: Vec<Legacy>,
    clean: &dyn Fn() -> std::io::Result<()>,
) -> std::io::Result<MoveOutcome> {
    let auth = agent.join("auth.json");
    let moving = agent.join(MOVING);
    let displaced_path = agent.join(DISPLACED);
    let storage = maho_core::auth_storage::FileAuthStorageBackend::new(&auth.to_string_lossy());
    let mut displaced = Vec::new();
    let added: Vec<String> = storage
        .with_lock(|current| {
            let mut stored: Map<String, Value> = match current.map(str::trim) {
                None | Some("") => Map::new(),
                Some(text) => serde_json::from_str(text).map_err(|error| error.to_string())?,
            };
            let left = read_legacy(&moving).map_err(|error| error.to_string())?;
            let mut kept = read_legacy(&displaced_path).map_err(|error| error.to_string())?;
            let kept_before = kept.len();
            let mut added = Vec::new();
            let mut names = Vec::new();
            for legacy in left.iter().cloned().chain(found) {
                match stored.get(&legacy.provider) {
                    None => {
                        stored.insert(legacy.provider.clone(), legacy.credential.clone());
                        added.push(legacy);
                    }
                    Some(winner) if *winner == legacy.credential => {}
                    Some(_) => {
                        names.push(legacy.provider.clone());
                        if !kept.contains(&legacy) {
                            kept.push(legacy);
                        }
                    }
                }
            }
            if kept.len() > kept_before {
                write_legacy(&displaced_path, &kept).map_err(|error| error.to_string())?;
            }
            if added != left {
                write_legacy(&moving, &added).map_err(|error| error.to_string())?;
            }
            if let Err(error) = clean() {
                // Still in the source, so it must not become active: signing out could not remove it.
                return Err(error.to_string());
            }
            displaced = names;
            let next = if added.is_empty() {
                None
            } else {
                Some(serde_json::to_string_pretty(&stored).map_err(|error| error.to_string())?)
            };
            let added = added.into_iter().map(|legacy| legacy.provider).collect();
            Ok((added, next))
        })
        .map_err(std::io::Error::other)?;
    remove_if_present(&moving)?;
    Ok(MoveOutcome { added, displaced })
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
    let mut all = Vec::new();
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
            let credential = Value::Object(entry);
            providers.push(provider.clone());
            all.push(Legacy {
                provider: provider.clone(),
                credential: credential.clone(),
            });
            migrated.insert(provider, credential);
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
            let credential = serde_json::json!({"type":"api_key", "key":key});
            all.push(Legacy {
                provider: provider.clone(),
                credential: credential.clone(),
            });
            if !migrated.contains_key(provider) {
                providers.push(provider.clone());
                migrated.insert(provider.clone(), credential);
            }
            moved.insert(provider.clone(), Value::String(key_digest(text)));
        }
        if keys.is_empty() || !moved.is_empty() {
            settings_keys = Some(moved);
        }
    }
    Ok(LegacyCredentials {
        migrated,
        all,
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
    clean_sources(agent, legacy.settings_keys.as_ref(), legacy.archive_oauth)
}

/// Takes the moved credentials out of the legacy files.
fn clean_sources(
    agent: &Path,
    settings_keys: Option<&Map<String, Value>>,
    archive_oauth: bool,
) -> std::io::Result<()> {
    if let Some(moved) = settings_keys {
        clean_settings(agent, moved)?;
    }
    if archive_oauth {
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
        let directory = std::path::PathBuf::from(
            maho_core::session_manager::get_default_session_dir_path(cwd, &agent.to_string_lossy()),
        );
        let target = directory.join(entry.file_name());
        if target.try_exists()? {
            continue;
        }
        fs::create_dir_all(directory)?;
        maho_support::rename_over(&entry.path(), &target)?;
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
