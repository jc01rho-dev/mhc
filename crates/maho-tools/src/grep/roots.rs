//! Protected identity guard shared by native and ripgrep grep engines (senpi#7528).
//!
//! `IdentityGuard` loads the protected identity directories (including canonical and Linux bind-mount aliases)
//! and protected identity files (with rotation siblings) once per search. File-object comparison (device/inode
//! on Unix, `same_file::Handle` on Windows) delegates to `maho_grep::Identities` so native grep and the rg
//! engine apply the same platform rules without duplicating FFI or handle logic.

use std::path::{Path, PathBuf};

/// The protected identities a recursive grep must neither walk into nor read (senpi#7528): the identity directories,
/// with their canonical and bind-mount aliases, and the identity files with their rotation siblings.
pub(crate) struct IdentityGuard {
    pub dirs: Vec<PathBuf>,
    files: maho_grep::Identities,
}

impl IdentityGuard {
    pub async fn load() -> Result<Self, super::engine::GrepEngineError> {
        let unavailable = |error: maho_machine_ops::MachineOpError| {
            super::engine::GrepEngineError::EngineUnavailable(error.message)
        };
        let dirs = maho_machine_ops::protected_directories()
            .await
            .map_err(unavailable)?;
        let file_paths = maho_machine_ops::identity_files_for_native_search()
            .await
            .map_err(unavailable)?;
        let files = tokio::task::spawn_blocking(move || maho_grep::Identities::new(&file_paths))
            .await
            .map_err(|error| {
                super::engine::GrepEngineError::EngineUnavailable(error.to_string())
            })?;
        Ok(Self { dirs, files })
    }

    pub fn file_paths(&self) -> Vec<PathBuf> {
        self.files.paths().map(Path::to_path_buf).collect()
    }

    /// Whether a canonical candidate, whose metadata is `info`, lies in an identity directory or is an identity file, by
    /// name or by the object it names (a hard link need not resemble the identity): its device and inode on Unix, the
    /// handle it opens to on Windows. Unix does no I/O; Windows opens only a candidate of an identity's size, and any
    /// open failure other than a missing path fails the search instead of being dropped.
    pub fn hides(&self, canonical: &Path, info: &std::fs::Metadata) -> std::io::Result<bool> {
        if self.dirs.iter().any(|dir| canonical.starts_with(dir)) {
            return Ok(true);
        }
        match self.files.hides(canonical, info) {
            Ok(hidden) => Ok(hidden),
            Err(error) if maho_machine_ops::is_missing_path_error(&error) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// The canonical spelling of `path` when it is hidden; `None` for a visible or missing entry.
    pub async fn refused_path(&self, path: &Path) -> Result<Option<PathBuf>, crate::ToolError> {
        if self.path_is_protected(path) {
            return Ok(Some(path.to_path_buf()));
        }
        let canonical = match maho_machine_ops::canonicalize_filesystem_path(path).await {
            Ok(canonical) => canonical,
            Err(error)
                if error.is_filesystem_not_answering()
                    || error.code == maho_machine_ops::OpErrorCode::Aborted =>
            {
                return Err(crate::ToolError::Message(format!(
                    "identity guard failed: {error}"
                )));
            }
            // A path that cannot be resolved (PermissionDenied, symlink loop, ...) is hidden rather than
            // exposed: the identity check cannot prove it is safe.
            Err(_) => return Ok(Some(path.to_path_buf())),
        };
        if self.path_is_protected(&canonical) {
            return Ok(Some(canonical));
        }
        let metadata = match tokio::fs::metadata(&canonical).await {
            Ok(metadata) => metadata,
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    || error.kind() == std::io::ErrorKind::NotADirectory =>
            {
                return Ok(None);
            }
            Err(_) => return Ok(Some(canonical)),
        };
        match self.hides(&canonical, &metadata) {
            Ok(true) => Ok(Some(canonical)),
            Ok(false) => Ok(None),
            Err(error) => Err(crate::ToolError::Message(format!(
                "identity guard failed: {error}"
            ))),
        }
    }

    fn path_is_protected(&self, path: &Path) -> bool {
        self.dirs.iter().any(|dir| path.starts_with(dir))
            || self.files.paths().any(|identity| identity == path)
    }
}
