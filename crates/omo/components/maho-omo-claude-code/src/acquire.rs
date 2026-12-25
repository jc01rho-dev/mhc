//! Pinned npm native executable acquisition, matching upstream `claude-code/acquire.ts`.
use std::io::Write;
use std::path::{Path, PathBuf};

use base64::Engine;
use serde::Deserialize;
use sha2::{Digest, Sha512};

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeCodePin {
    pub name: String,
    pub version: String,
    pub integrity: String,
    pub claude_code_version: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClaudeCodeDownloadProgress {
    pub received_bytes: u64,
    pub total_bytes: Option<u64>,
}

pub type DownloadProgress = std::sync::Arc<dyn Fn(ClaudeCodeDownloadProgress) + Send + Sync>;
pub type DownloadStartNotice = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

pub type FetchFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<u8>, String>> + Send>>;
pub type Fetch = std::sync::Arc<dyn Fn(String, DownloadProgress) -> FetchFuture + Send + Sync>;

/// One download attempt's hooks: the notice before the request, each body chunk's progress, and an
/// optional fetch seam (default: the public npm registry over HTTP).
#[derive(Clone, Default)]
pub struct AcquireHooks {
    pub on_download_start: Option<DownloadStartNotice>,
    pub on_progress: Option<DownloadProgress>,
    pub fetch: Option<Fetch>,
}

fn megabytes(bytes: u64) -> u64 {
    (bytes as f64 / 1_048_576.0).round() as u64
}

/// Upstream `claudeCodeProgressLine`: the one status-line wording shared by the download notice
/// and each progress update.
pub fn claude_code_progress_line(
    pin: &ClaudeCodePin,
    progress: ClaudeCodeDownloadProgress,
) -> String {
    let version = pin.claude_code_version.as_deref().unwrap_or(&pin.version);
    let amount = match progress.total_bytes {
        None => format!("{} MB", megabytes(progress.received_bytes)),
        Some(total) if total > 0 => format!(
            "{}% of {} MB",
            (progress.received_bytes as u128 * 100 / total as u128),
            megabytes(total)
        ),
        Some(_) => format!("{} MB", megabytes(progress.received_bytes)),
    };
    format!("Downloading Claude Code {version}: {amount}")
}

pub fn executable_name() -> &'static str {
    if cfg!(windows) {
        "claude.exe"
    } else {
        "claude"
    }
}

pub fn cached_executable_path(root: &Path, pin: &ClaudeCodePin) -> PathBuf {
    root.join(pin.name.replace('/', "+"))
        .join(&pin.version)
        .join(executable_name())
}

pub fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    if !metadata.is_file() || metadata.len() == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub const REGISTRY_URL: &str = "https://registry.npmjs.org";

/// Upstream `tarballUrl`: the pin is an installation boundary, so the name and version are only
/// ever interpolated into this one registry path.
pub fn tarball_url(pin: &ClaudeCodePin, registry: &str) -> String {
    let bare = pin.name.split('/').next_back().unwrap_or(&pin.name);
    format!("{registry}/{}/-/{bare}-{}.tgz", pin.name, pin.version)
}

/// Upstream `offlineMessage`.
pub fn offline_message(pin: &ClaudeCodePin, cause: &str) -> String {
    format!(
        "Claude Code {} could not be downloaded ({cause}). Connect to the internet once, install Claude Code so `claude` is on PATH, or set CLAUDE_CODE_EXECUTABLE to the binary.",
        pin.claude_code_version.as_deref().unwrap_or(&pin.version)
    )
}

pub async fn acquire_claude_code(root: &Path, pin: &ClaudeCodePin) -> Result<PathBuf, String> {
    acquire_claude_code_with(root, pin, &AcquireHooks::default(), REGISTRY_URL).await
}

/// [`acquire_claude_code`] with the download's progress hooks and registry URL explicit, so a test
/// can point at a local HTTP surface and observe the progress lines.
pub async fn acquire_claude_code_with(
    root: &Path,
    pin: &ClaudeCodePin,
    hooks: &AcquireHooks,
    registry: &str,
) -> Result<PathBuf, String> {
    // The pin is an installation boundary: do not let it escape the cache or registry URL.
    if !pin.name.starts_with('@')
        || pin.name.matches('/').count() != 1
        || !pin
            .name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@/._-".contains(&b))
        || pin.version.is_empty()
        || pin.version == "."
        || pin.version == ".."
        || !pin
            .version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
    {
        return Err("Invalid Claude Code package pin".into());
    }
    let target = cached_executable_path(root, pin);
    if is_executable(&target) {
        return Ok(target);
    }
    if let Some(notice) = &hooks.on_download_start {
        notice(&format!(
            "Downloading Claude Code {} ({}), needed once for the anthropic-subscription lane...",
            pin.claude_code_version.as_deref().unwrap_or(&pin.version),
            pin.name
        ));
    }
    let url = tarball_url(pin, registry);
    let progress: DownloadProgress = hooks
        .on_progress
        .clone()
        .unwrap_or_else(|| std::sync::Arc::new(|_| {}));
    let fetch = hooks
        .fetch
        .clone()
        .unwrap_or_else(|| std::sync::Arc::new(default_fetch));
    let bytes = fetch(url, progress)
        .await
        .map_err(|error| offline_message(pin, &error))?;
    let actual = base64::engine::general_purpose::STANDARD.encode(Sha512::digest(&bytes));
    if pin.integrity.strip_prefix("sha512-") != Some(actual.as_str()) {
        return Err("Claude Code package failed its integrity check; nothing was installed".into());
    }
    let install = || -> Result<PathBuf, Box<dyn std::error::Error>> {
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes.as_slice()));
        let entry_name = PathBuf::from("package").join(executable_name());
        for entry in archive.entries()? {
            let mut entry = entry?;
            if entry.path()?.as_ref() != entry_name || !entry.header().entry_type().is_file() {
                continue;
            }
            let directory = target.parent().ok_or("cache executable has no parent")?;
            std::fs::create_dir_all(directory)?;
            let mut staged = tempfile::NamedTempFile::new_in(directory)?;
            std::io::copy(&mut entry, &mut staged)?;
            staged.flush()?;
            if staged.as_file().metadata()?.len() == 0 {
                return Err("empty Claude Code executable".into());
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                staged
                    .as_file()
                    .set_permissions(std::fs::Permissions::from_mode(0o755))?;
            }
            staged.persist(&target)?;
            return Ok(target.clone());
        }
        Err(format!("Claude Code package has no {}", executable_name()).into())
    };
    install().map_err(|error| error.to_string())
}

/// The public npm registry fetch: streams the tarball so `progress` sees each chunk.
pub fn default_fetch(url: String, progress: DownloadProgress) -> FetchFuture {
    Box::pin(async move {
        let mut response = maho_support::http::client_builder()
            .timeout(std::time::Duration::from_secs(300))
            .build()
            .map_err(|error| error.to_string())?
            .get(url)
            .send()
            .await
            .map_err(|error| error.to_string())?;
        if !response.status().is_success() {
            return Err(format!("HTTP {}", response.status().as_u16()));
        }
        let total_bytes = response.content_length().filter(|total| *total > 0);
        let mut bytes = Vec::new();
        let mut received_bytes = 0u64;
        while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
            received_bytes += chunk.len() as u64;
            bytes.extend_from_slice(&chunk);
            progress(ClaudeCodeDownloadProgress {
                received_bytes,
                total_bytes,
            });
        }
        Ok(bytes)
    })
}
