//! Release downloader and extractor (port of `src/downloader.ts`).

use std::borrow::Cow;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use sha2::{Digest, Sha256};

use comment_checker_core::{
    COMMENT_CHECKER_RELEASE_VERSION, CommentCheckerArchiveExtension, comment_checker_binary_name,
    is_cached_comment_checker_current, record_cached_comment_checker_release,
    resolve_comment_checker_release_asset,
};
use utils::archive_entry_validator::{ArchiveEntry, ArchiveEntryType, validate_archive_entries};

use crate::resolver::default_comment_checker_cache_dir;
use crate::types::SenpiCommentCheckerDownloadOptions;

/// One release asset and the lowercase hex SHA-256 it must have. The fields borrow the static
/// table entries and accept owned digests from callers that pin another release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinnedAsset {
    pub asset: Cow<'static, str>,
    pub sha256: Cow<'static, str>,
}

/// Digests of the v0.8.0 assets published with the release (`checksums.txt`).
pub const PINNED_ASSETS: [PinnedAsset; 5] = [
    PinnedAsset {
        asset: Cow::Borrowed("comment-checker_v0.8.0_darwin_amd64.tar.gz"),
        sha256: Cow::Borrowed("7408f026ece59fcc90fb7e598364e3c947e1cab277e59c639bf59096822ee4dc"),
    },
    PinnedAsset {
        asset: Cow::Borrowed("comment-checker_v0.8.0_darwin_arm64.tar.gz"),
        sha256: Cow::Borrowed("ac73b76f1ecf9615e859a0a7a00e76f25305563f87a7ee168cdd2e76c8e3855a"),
    },
    PinnedAsset {
        asset: Cow::Borrowed("comment-checker_v0.8.0_linux_amd64.tar.gz"),
        sha256: Cow::Borrowed("0ff026fe244aa0af9567d53b0461c97abf5a50f86ce1ceb5531fd5419497dd4f"),
    },
    PinnedAsset {
        asset: Cow::Borrowed("comment-checker_v0.8.0_linux_arm64.tar.gz"),
        sha256: Cow::Borrowed("213e6d06c3d93c0614cc81ff52d542ad0fb59bc66af9d93c532981e098f18ae6"),
    },
    PinnedAsset {
        asset: Cow::Borrowed("comment-checker_v0.8.0_windows_amd64.zip"),
        sha256: Cow::Borrowed("6f69120be60b64bc25f8e36666b23bc4c2c62769b4da0a19b3b533f6c824ce95"),
    },
];

/// Time allowed to open the connection.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Longest pause between two reads of the response before the download is abandoned.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Upper bound for the whole download (the archive is about 50 MB).
pub const TOTAL_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Clone, Copy, Debug)]
pub struct DownloadTimeouts {
    pub connect: Duration,
    pub idle: Duration,
    pub total: Duration,
    pub max_bytes: u64,
}
impl Default for DownloadTimeouts {
    fn default() -> Self {
        Self {
            connect: CONNECT_TIMEOUT,
            idle: IDLE_TIMEOUT,
            total: TOTAL_TIMEOUT,
            max_bytes: 256 * 1024 * 1024,
        }
    }
}
static TEMP_FILE_INDEX: AtomicU64 = AtomicU64::new(0);

/// Lowercase hex SHA-256 of `bytes`.
pub fn hex_digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub async fn download_senpi_comment_checker_binary(
    options: &SenpiCommentCheckerDownloadOptions,
) -> Option<PathBuf> {
    let platform = options.platform.as_deref().unwrap_or(if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    });
    let arch = options
        .arch
        .as_deref()
        .unwrap_or(if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "x64"
        });

    let asset = resolve_comment_checker_release_asset(platform, arch, None);
    let Some(asset) = asset else {
        if let Some(logger) = &options.logger {
            let details = serde_json::json!({ "platform": platform, "arch": arch });
            logger.warn(
                "omo-senpi comment-checker has no pinned release for this platform",
                Some(&details),
            );
        }
        return None;
    };

    let cache_dir = options
        .cache_dir
        .clone()
        .unwrap_or_else(|| default_comment_checker_cache_dir(platform, None, None));
    let binary_path = cache_dir.join(comment_checker_binary_name(platform));

    if binary_path.exists() && is_cached_comment_checker_current(&cache_dir, None) {
        return Some(binary_path);
    }

    let url = options
        .resolve_asset_url
        .as_ref()
        .map_or_else(|| asset.url.clone(), |resolve| resolve(&asset));
    let archive_path = cache_dir.join(&asset.asset_name);

    if let Some(logger) = &options.logger {
        let details = serde_json::json!({
            "url": &url,
            "cacheDir": cache_dir.display().to_string(),
        });
        logger.info(
            &format!(
                "omo-senpi comment-checker: downloading release v{COMMENT_CHECKER_RELEASE_VERSION}"
            ),
            Some(&details),
        );
    }

    let download_and_extract = async {
        fs::create_dir_all(&cache_dir)?;
        let pins = options
            .pins
            .clone()
            .unwrap_or_else(|| PINNED_ASSETS.to_vec());
        let Some(expected) = pins
            .iter()
            .find(|pin| pin.asset.as_ref() == asset.asset_name.as_str())
            .map(|pin| pin.sha256.as_ref())
        else {
            return Err(io::Error::other(format!(
                "no pinned checksum for {}; install comment-checker yourself",
                asset.asset_name
            )));
        };
        download_archive_with_timeouts(&url, &archive_path, expected, DownloadTimeouts::default())
            .await?;
        let extension = asset.ext;
        let extract_archive = archive_path.clone();
        let extract_dir = cache_dir.clone();
        let extract_binary = binary_path.clone();
        tokio::task::spawn_blocking(move || {
            match extension {
                CommentCheckerArchiveExtension::TarGz => {
                    extract_tar_gz(&extract_archive, &extract_dir)?;
                }
                CommentCheckerArchiveExtension::Zip => {
                    extract_zip_archive(&extract_archive, &extract_dir)?;
                }
            }
            ensure_executable(&extract_binary)?;
            if !extract_binary.exists() {
                return Err(io::Error::other(
                    "omo-senpi comment-checker archive did not contain the expected binary",
                ));
            }
            record_cached_comment_checker_release(&extract_dir)?;
            Ok(())
        })
        .await
        .map_err(io::Error::other)??;
        Ok::<(), io::Error>(())
    };

    let result = download_and_extract.await;
    cleanup_archive(&archive_path);

    match result {
        Ok(()) => Some(binary_path),
        Err(err) => {
            if let Some(logger) = &options.logger {
                let details = serde_json::json!({
                    "url": &url,
                    "error": err.to_string(),
                });
                logger.warn("omo-senpi comment-checker download failed", Some(&details));
            }
            None
        }
    }
}

/// Streams into a temporary file, checks byte cap and digest, then renames to `destination`.
pub async fn download_archive_with_timeouts(
    url: &str,
    destination: &Path,
    expected_sha256: &str,
    timeouts: DownloadTimeouts,
) -> io::Result<()> {
    let client = maho_support::http::client_builder()
        .connect_timeout(timeouts.connect)
        .read_timeout(timeouts.idle)
        .timeout(timeouts.total)
        .build()
        .map_err(|e| io::Error::other(format!("download client failed: {e}")))?;
    let mut response = client
        .get(url)
        .send()
        .await
        .map_err(|e| io::Error::other(format!("download request failed: {e}")))?;

    if !response.status().is_success() {
        return Err(io::Error::other(format!(
            "HTTP {}: {}",
            response.status().as_u16(),
            response.status().canonical_reason().unwrap_or_default()
        )));
    }

    let parent = destination.parent().unwrap_or_else(|| Path::new("."));
    let name = destination
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "archive".into());
    let temporary = parent.join(format!(
        ".{name}.{}.{}.part",
        std::process::id(),
        TEMP_FILE_INDEX.fetch_add(1, Ordering::Relaxed)
    ));
    let result = async {
        use tokio::io::AsyncWriteExt;
        let mut file = tokio::fs::File::create(&temporary).await?;
        let mut hasher = Sha256::new();
        let mut total: u64 = 0;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| io::Error::other(format!("failed to read response body: {e}")))?
        {
            total += chunk.len() as u64;
            if total > timeouts.max_bytes {
                return Err(io::Error::other(
                    "archive exceeds the download byte limit".to_owned(),
                ));
            }
            hasher.update(&chunk);
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        let actual: String = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        if actual != expected_sha256 {
            return Err(io::Error::other(format!(
                "checksum mismatch: expected {expected_sha256}, got {actual}"
            )));
        }
        Ok(())
    }
    .await;
    if let Err(error) = result {
        let _ = tokio::fs::remove_file(&temporary).await;
        return Err(error);
    }
    #[cfg(windows)]
    if destination.exists() {
        tokio::fs::remove_file(destination).await?;
    }
    if let Err(error) = tokio::fs::rename(&temporary, destination).await {
        let _ = tokio::fs::remove_file(&temporary).await;
        return Err(error);
    }
    Ok(())
}

fn extract_tar_gz(archive_path: &Path, destination_dir: &Path) -> io::Result<()> {
    let status = Command::new("tar")
        .arg("-xzf")
        .arg(archive_path)
        .arg("-C")
        .arg(destination_dir)
        .status()
        .map_err(|e| io::Error::other(format!("failed to execute tar: {e}")))?;

    if !status.success() {
        return Err(io::Error::other(format!(
            "tar extraction failed with exit code {:?}",
            status.code()
        )));
    }
    Ok(())
}

fn extract_zip_archive(archive: &Path, destination: &Path) -> io::Result<()> {
    fs::create_dir_all(destination)?;
    let mut zip_file = zip::ZipArchive::new(fs::File::open(archive)?)
        .map_err(|e| io::Error::other(format!("failed to open zip: {e}")))?;

    let mut entries = Vec::new();
    for index in 0..zip_file.len() {
        let entry = zip_file
            .by_index(index)
            .map_err(|e| io::Error::other(format!("failed to read zip entry: {e}")))?;
        let name = entry
            .name()
            .map_err(|e| io::Error::other(format!("failed to read zip entry name: {e}")))?
            .replace('\\', "/");
        let is_dir = entry.is_dir();
        entries.push(ArchiveEntry {
            path: name,
            entry_type: if is_dir {
                ArchiveEntryType::Directory
            } else {
                ArchiveEntryType::File
            },
            link_path: None,
        });
    }

    validate_archive_entries(&entries, destination)
        .map_err(|e| io::Error::other(format!("unsafe archive: {e}")))?;

    for index in 0..zip_file.len() {
        let mut entry = zip_file
            .by_index(index)
            .map_err(|e| io::Error::other(format!("failed to read zip entry: {e}")))?;
        let name = entry
            .name()
            .map_err(|e| io::Error::other(format!("failed to read zip entry name: {e}")))?
            .replace('\\', "/");
        if name.starts_with("__MACOSX/") {
            continue;
        }
        let outpath = destination.join(&name);
        if entry.is_dir() {
            fs::create_dir_all(&outpath)?;
        } else {
            if let Some(p) = outpath.parent() {
                fs::create_dir_all(p)?;
            }
            let mut outfile = fs::File::create(&outpath)?;
            io::copy(&mut entry, &mut outfile)?;
        }
    }
    Ok(())
}

fn ensure_executable(path: &Path) -> io::Result<()> {
    #[cfg(not(unix))]
    let _ = path;
    #[cfg(unix)]
    if path.exists() {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

fn cleanup_archive(path: &Path) {
    if path.exists() {
        let _ = fs::remove_file(path);
    }
}
