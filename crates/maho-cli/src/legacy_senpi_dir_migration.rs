use crate::legacy_dir_copy::{
    copy_missing_entries, is_regenerable_entry, is_within_or_same_path,
    paths_point_to_same_location,
};
use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
};
/// senpi `copyLegacyDir`: an official `.pi` dir belongs to a pi install that keeps running, so its
/// non-regenerable entries are only ever copied; the source stays untouched.
pub fn migrate_path_preserving_existing(old: &Path, new: &Path, label: &str) -> io::Result<()> {
    copy_legacy_dir(old, new, label, false)
}

fn copy_legacy_dir(old: &Path, new: &Path, label: &str, agent_config: bool) -> io::Result<()> {
    if !old.exists() || paths_point_to_same_location(old, new)? {
        return Ok(());
    }
    let copied = copy_missing_entries(old, new, |name| !is_regenerable_entry(name))?;
    if !copied.is_empty() {
        crate::cli::stdout_guard::write_line(&format!(
            "Copied {label} {} → {}\n",
            old.display(),
            new.display()
        ));
        if agent_config {
            crate::migrations_state::record_legacy_pi_agent_dir_copy(new)?;
            let app = maho_core::config::app_name();
            crate::cli::stdout_guard::write_line(&format!(
                "{app} reads its config from {} now; edits to {} no longer reach {app}.\n",
                new.display(),
                old.display()
            ));
        } else {
            crate::cli::stdout_guard::write_line(
                "The original directory is untouched; the two installs keep separate state from now on.\n",
            );
        }
    }
    Ok(())
}
/// senpi `moveLegacyDir`: a `.pi` leftover nested in our own config dir is moved.
fn move_legacy_dir(old: &Path, new: &Path, label: &str) -> io::Result<()> {
    if !old.exists() || paths_point_to_same_location(old, new)? {
        return Ok(());
    }
    if !new.exists() {
        if let Some(parent) = new.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(old, new)?;
        crate::cli::stdout_guard::write_line(&format!(
            "Migrated {label} {} → {}\n",
            old.display(),
            new.display()
        ));
        return Ok(());
    }
    let mut moved = false;
    for entry in fs::read_dir(old)? {
        let entry = entry?;
        let target = new.join(entry.file_name());
        if target.exists() {
            continue;
        }
        fs::rename(entry.path(), target)?;
        moved = true;
    }
    if moved {
        crate::cli::stdout_guard::write_line(&format!(
            "Migrated missing {label} entries {} → {}\n",
            old.display(),
            new.display()
        ));
    }
    Ok(())
}
pub fn migrate_legacy_senpi_dirs(cwd: &Path, home: &Path, agent: &Path) -> io::Result<()> {
    migrate_legacy_senpi_dirs_with(cwd, home, agent, &maho_core::config::current_env())
}

/// `migrateLegacySenpiDirs` with the environment the caller already holds: the brand home and the
/// relocation guard come from `env`, never from the process environment.
pub fn migrate_legacy_senpi_dirs_with(
    cwd: &Path,
    home: &Path,
    agent: &Path,
    env: &HashMap<String, String>,
) -> io::Result<()> {
    let config_dir = maho_core::config::config_dir_name();
    if config_dir == ".pi" {
        return Ok(());
    }
    let config = PathBuf::from(maho_core::config::brand_home_dir_with(
        &home.to_string_lossy(),
        env,
    ));
    let project = cwd.join(&config_dir);
    // (from, to, label, move): official `.pi` dirs are copied, `.pi` leftovers nested in our config dir are moved.
    let mut dirs = vec![
        (
            cwd.join(".pi"),
            project.clone(),
            "project config directory",
            false,
        ),
        (
            project.join(".pi"),
            project,
            "nested project config directory",
            true,
        ),
    ];
    if !maho_core::config::has_relocated_brand_home_with(env)
        && is_within_or_same_path(agent, &config)?
    {
        let mut globals = vec![
            (
                home.join(".pi/agent"),
                agent.to_owned(),
                "global agent directory",
                false,
            ),
            (
                config.join(".pi/agent"),
                agent.to_owned(),
                "nested global agent directory",
                true,
            ),
            (
                home.join(".pi/mom"),
                config.join("mom"),
                "global mom directory",
                false,
            ),
            (
                config.join(".pi/mom"),
                config.join("mom"),
                "nested global mom directory",
                true,
            ),
        ];
        globals.append(&mut dirs);
        dirs = globals;
    }
    for (old, new, label, moves) in dirs {
        let result = if moves {
            move_legacy_dir(&old, &new, label)
        } else {
            copy_legacy_dir(&old, &new, label, old == home.join(".pi/agent"))
        };
        if let Err(error) = result {
            eprintln!("Skipped the {label} {}: {error}", old.display());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy_home() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let root = tempfile::tempdir().expect("tempdir");
        let home = root.path().join("home");
        let cwd = root.path().join("project");
        let agent = home
            .join(maho_core::config::config_dir_name())
            .join("agent");
        fs::create_dir_all(&agent).expect("agent");
        fs::create_dir_all(&cwd).expect("cwd");
        (root, home, cwd)
    }

    #[test]
    fn a_relocated_brand_home_skips_the_home_legacy_dirs() {
        let (root, home, cwd) = legacy_home();
        let brand = root.path().join("app-home");
        let agent = brand.join("agent");
        fs::create_dir_all(&agent).expect("brand agent");
        let legacy_agent = home.join(".pi/agent");
        fs::create_dir_all(&legacy_agent).expect("legacy agent");
        fs::write(legacy_agent.join("settings.json"), "legacy").expect("write");
        let legacy_mom = home.join(".pi/mom");
        fs::create_dir_all(&legacy_mom).expect("legacy mom");
        fs::write(legacy_mom.join("state.json"), "legacy").expect("write");
        let env = HashMap::from([(
            maho_core::config::env_home_var(),
            brand.to_string_lossy().into_owned(),
        )]);
        // When
        migrate_legacy_senpi_dirs_with(&cwd, &home, &agent, &env).expect("migrate");
        // Then the user's home `.pi` dirs are not copied into the relocated brand home.
        assert!(!agent.join("settings.json").exists());
        assert!(!brand.join("mom").exists());
    }

    #[test]
    fn an_unrelocated_home_still_migrates_the_home_legacy_dirs() {
        let (_root, home, cwd) = legacy_home();
        let agent = home
            .join(maho_core::config::config_dir_name())
            .join("agent");
        let legacy_agent = home.join(".pi/agent");
        fs::create_dir_all(&legacy_agent).expect("legacy agent");
        fs::write(legacy_agent.join("settings.json"), "legacy").expect("write");
        // When the injected env has no `_HOME`, the home part of the migration still runs.
        migrate_legacy_senpi_dirs_with(&cwd, &home, &agent, &HashMap::new()).expect("migrate");
        // Then
        assert_eq!(
            fs::read(agent.join("settings.json")).expect("copied"),
            b"legacy"
        );
    }
}
