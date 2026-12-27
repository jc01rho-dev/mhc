mod archive;
mod download;
pub mod install;
mod layout;
mod lease;
mod manifest;
mod pointer;
pub mod release;
mod retention;
pub mod signature;

pub enum AutoUpdate {
    Installed(install::Installed),
    /// This build cannot update itself unattended (not a versioned release install, or no release key
    /// to verify with), so the user is pointed at `mhc update` instead.
    Unsupported,
    /// Another updater holds the install root.
    Busy,
}

/// Auto-update to `release` in the background.
pub async fn auto_update(release: &release::Release) -> Result<AutoUpdate, String> {
    if signature::RELEASE_PUBKEY.is_none() {
        return Ok(AutoUpdate::Unsupported);
    }
    let Ok(layout) = layout::Layout::current() else {
        return Ok(AutoUpdate::Unsupported);
    };
    Ok(install::install_unattended(&layout.root, release)
        .await?
        .map_or(AutoUpdate::Busy, AutoUpdate::Installed))
}

pub async fn update(allow_unsigned: bool) -> Result<(), String> {
    let current = release::installed_version()?;
    let found = release::latest().await?;
    let version = match &found {
        release::LatestRelease::Available(latest) => &latest.version,
        release::LatestRelease::NotBuilt { version, .. } => version,
    };
    if release::compare_versions(version, &current)? != std::cmp::Ordering::Greater {
        maho_core::output_guard::maho_write_stdout(&format!("mhc {current} is up to date.\n"));
        return Ok(());
    }
    let latest = match found {
        release::LatestRelease::Available(latest) => latest,
        release::LatestRelease::NotBuilt { version, target } => {
            maho_core::output_guard::maho_write_stdout(&format!(
                "No update yet: mhc {version} has no {target} package so far. Keeping mhc {current}.\n"
            ));
            return Ok(());
        }
    };
    let installed = install::install(&latest, allow_unsigned).await?;
    for warning in &installed.warnings {
        maho_core::output_guard::maho_write_stderr(&format!("warning: {warning}\n"));
    }
    maho_core::output_guard::maho_write_stdout(&format!(
        "Installed mhc {}. New sessions will use it; running sessions keep their current version.\n",
        installed.version
    ));
    Ok(())
}
