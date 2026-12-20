//! The protected identities a recursive grep must neither walk into nor read (senpi#7528): the identity directories,
//! with their canonical and bind-mount aliases, and the identity files with their rotation siblings.
use super::engine::GrepEngineError;
#[cfg(unix)]
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub(crate) struct IdentityGuard {
    pub dirs: Vec<PathBuf>,
    pub files: Vec<PathBuf>,
    /// Device and inode of every identity file that exists, read once: a candidate is compared with these instead of
    /// stat-ing each identity per candidate. Where std reports no such pair the guard compares names only.
    #[cfg(unix)]
    objects: HashSet<(u64, u64)>,
}

impl IdentityGuard {
    pub async fn load() -> Result<Self, GrepEngineError> {
        let unavailable = |error: maho_machine_ops::MachineOpError| {
            GrepEngineError::EngineUnavailable(error.message)
        };
        let dirs = maho_machine_ops::protected_directories()
            .await
            .map_err(unavailable)?;
        let files = maho_machine_ops::identity_files_for_native_search()
            .await
            .map_err(unavailable)?;
        #[cfg(unix)]
        let objects = {
            use std::os::unix::fs::MetadataExt;
            let mut objects = HashSet::new();
            for file in &files {
                if let Ok(info) = tokio::fs::metadata(file).await {
                    objects.insert((info.dev(), info.ino()));
                }
            }
            objects
        };
        Ok(Self {
            dirs,
            files,
            #[cfg(unix)]
            objects,
        })
    }

    fn strings(paths: &[PathBuf]) -> Vec<String> {
        paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect()
    }

    pub fn dir_strings(&self) -> Vec<String> {
        Self::strings(&self.dirs)
    }

    pub fn file_strings(&self) -> Vec<String> {
        Self::strings(&self.files)
    }

    /// Whether a canonical candidate, whose metadata is `info`, lies in an identity directory or is an identity file, by
    /// name or, on Unix, by device and inode (a hard link need not resemble the identity). It does no I/O.
    pub fn hides(&self, canonical: &Path, info: &std::fs::Metadata) -> bool {
        if self.dirs.iter().any(|dir| canonical.starts_with(dir))
            || self.files.iter().any(|f| f == canonical)
        {
            return true;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            self.objects.contains(&(info.dev(), info.ino()))
        }
        #[cfg(not(unix))]
        {
            let _ = info;
            false
        }
    }
}
