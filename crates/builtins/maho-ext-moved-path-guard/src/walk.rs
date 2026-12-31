//! Where a path leads and whether the desktop moved it (senpi `walk.ts`, `resolve-async.ts`,
//! `impossible-name.ts`). A question without an answer is an error, which refuses the call (senpi#9424).

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use maho_ext_permission_system::external_dir::network_root_on;
use maho_machine_ops::node_path::resolve;
use maho_machine_ops::{MachineOpError, automount_trigger_path_sync, canonicalize_filesystem_path};

use crate::breadcrumb::{
    BREADCRUMB_FILE, Breadcrumb, HOME_MARKER_FILE, LEGACY_ROOT_NAMES, below, is_legacy_root,
    parse_breadcrumb,
};
use crate::lookups::{
    Lookups, TrustedJson, is_absent, is_closed, is_too_long, read_trusted, trusted_folder,
};
use crate::network::{HostResolver, network_path_problem};

/// Moves followed for one path.
const MAX_HOPS: usize = 3;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct MovedPath {
    pub(crate) moved_to: PathBuf,
    pub(crate) mapped_path: PathBuf,
}

pub(crate) struct Walk<'a> {
    pub(crate) home: &'a Path,
    pub(crate) lookups: &'a Lookups,
    pub(crate) windows: bool,
    pub(crate) hosts: HostResolver,
}

/// Whether a `..` comes after a name; before one there is no link it could leave.
// SAFETY-DIVERGENCE(senpi moved-path-guard/resolve-async.ts): only the first `..` of a path counts, so one
// right below the root hides a later link and `..`; mhc looks at every `..` after the first name.
fn goes_up(path: &Path) -> bool {
    path.components()
        .skip_while(|part| !matches!(part, Component::Normal(_)))
        .any(|part| part == Component::ParentDir)
}

impl Walk<'_> {
    async fn off_machine(&self, path: &Path) -> Result<bool, MachineOpError> {
        if network_root_on(&path.to_string_lossy(), self.windows) {
            return Ok(true);
        }
        self.lookups
            .ask(path, |path| Ok(automount_trigger_path_sync(path).is_some()))
            .await
    }

    /// The real location of `path`, links followed, under the lookup deadline.
    async fn canonicalize(&self, path: &Path) -> Result<PathBuf, MachineOpError> {
        // The resolver's deadline abandons a traversal that hangs, so the path is touched first by a lookup
        // that is counted until it ends: a wedged mount then costs one thread, not one for each call.
        self.lookups
            .ask(path, |path| {
                drop(std::fs::canonicalize(path));
                Ok(())
            })
            .await?;
        tokio::time::timeout(self.lookups.deadline, canonicalize_filesystem_path(path))
            .await
            .unwrap_or_else(|_| Err(self.lookups.timed_out(path)))
    }

    /// The folder that keeps this user from `path`, when it belongs to another user (senpi#9424).
    async fn closed_by_other(&self, path: &Path) -> Result<Option<PathBuf>, MachineOpError> {
        for folder in path.ancestors().skip(1) {
            let owner = self
                .lookups
                .ask(folder, |folder| {
                    let metadata = std::fs::metadata(folder)?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        Ok(metadata.uid() != nix::unistd::Uid::current().as_raw())
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = metadata;
                        Ok(false)
                    }
                })
                .await;
            match owner {
                Ok(other) => return Ok(other.then(|| folder.to_path_buf())),
                Err(error) if is_closed(&error) && folder.parent().is_some() => {}
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }

    async fn location(&self, path: &Path) -> Result<PathBuf, MachineOpError> {
        let error = match self.canonicalize(path).await {
            Ok(location) => return Ok(location),
            Err(error) => error,
        };
        if is_closed(&error)
            && let Some(closed) = self.closed_by_other(path).await?
            && let Some(rest) = below(path, &closed)
        {
            return Ok(self.canonicalize(&closed).await?.join(rest));
        }
        if is_too_long(&error)
            && let Some(impossible) = self.impossible_name(path).await?
        {
            return Ok(impossible);
        }
        Err(error)
    }

    /// Whether `path` is too long to look up; a probe without an answer is an error.
    // SAFETY-DIVERGENCE(senpi moved-path-guard/impossible-name.ts): every failed probe but a too long one
    // reads as "not too long", a timeout too; mhc refuses the call then.
    async fn too_long(&self, path: &Path) -> Result<bool, MachineOpError> {
        match self
            .lookups
            .ask(path, |path| std::fs::symlink_metadata(path).map(drop))
            .await
        {
            Ok(()) => Ok(false),
            Err(error) if is_too_long(&error) => Ok(true),
            Err(error) if is_absent(&error) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// The location of a path one of whose names no file system there can hold, such as base64 text with a
    /// slash in it: the resolved folder before that name, plus the name. `None` when the path is too long for
    /// another reason.
    async fn impossible_name(&self, path: &Path) -> Result<Option<PathBuf>, MachineOpError> {
        let mut parts = path
            .ancestors()
            .filter(|part| part.parent().is_some())
            .collect::<Vec<_>>();
        parts.reverse();
        // Once a path is too long everything below it is, so the first one is found by halves.
        let (mut low, mut high) = (0, parts.len().saturating_sub(1));
        while low < high {
            let middle = (low + high) / 2;
            if self.too_long(parts[middle]).await? {
                high = middle;
            } else {
                low = middle + 1;
            }
        }
        let Some(first) = parts.get(low) else {
            return Ok(None);
        };
        let (Some(parent), Some(name)) = (first.parent(), first.file_name()) else {
            return Ok(None);
        };
        if !self.too_long(first).await? {
            return Ok(None);
        }
        let parent = self.canonicalize(parent).await?;
        let Some(top) = self.top_of_file_system(&parent).await? else {
            return Ok(None);
        };
        // A start of a name is no longer than the name, so a start that is too long proves the name is. The
        // longest start whose path still fits the top folder decides.
        let letters = name.to_string_lossy().chars().collect::<Vec<_>>();
        let start = |length: usize| letters[..length].iter().collect::<String>();
        let (mut low, mut high) = (0, letters.len());
        while low < high {
            let middle = (low + high).div_ceil(2);
            // A path as long as `top/start` that stays in `top` tells a long name from a long path.
            let bytes = start(middle).len();
            let mut padded = OsString::from(&top);
            padded.push("/");
            padded.push("./".repeat(bytes / 2));
            if bytes % 2 == 1 {
                padded.push(".");
            }
            if self.too_long(Path::new(&padded)).await? {
                high = middle - 1;
            } else {
                low = middle;
            }
        }
        Ok(self
            .too_long(&top.join(start(low)))
            .await?
            .then(|| parent.join(name)))
    }

    /// The highest folder above `folder` on the same file system, or `None` when `folder` does not exist.
    async fn top_of_file_system(&self, folder: &Path) -> Result<Option<PathBuf>, MachineOpError> {
        fn device(path: &Path) -> std::io::Result<u64> {
            let metadata = std::fs::metadata(path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                Ok(metadata.dev())
            }
            #[cfg(not(unix))]
            {
                let _ = metadata;
                Ok(0)
            }
        }
        let own = match self.lookups.ask(folder, device).await {
            Ok(own) => own,
            Err(error) if is_absent(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut top = folder;
        while let Some(parent) = top.parent() {
            if self.lookups.ask(parent, device).await? != own {
                break;
            }
            top = parent;
        }
        Ok(Some(top.to_path_buf()))
    }

    /// Where `path` leads; a network root or automount names nothing on this machine and keeps its text.
    async fn canonical(&self, path: &Path) -> Result<PathBuf, MachineOpError> {
        if self.off_machine(path).await? {
            return Ok(resolve(Path::new(""), path));
        }
        let location = self.location(path).await?;
        // A local link can lead onto the network too (senpi#9445).
        let problem = network_path_problem(self, &[location.as_path()]).await;
        match problem {
            Some(problem) => Err(MachineOpError::policy_denied(problem.why)),
            None => Ok(location),
        }
    }

    /// `path` as the kernel takes it: a `..` leaves the folder the names before it lead to, links followed
    /// (senpi#9448).
    async fn followed(&self, path: &Path) -> Result<PathBuf, MachineOpError> {
        let mut at = PathBuf::new();
        for part in path.components() {
            match part {
                Component::ParentDir => {
                    at = self.canonical(&at).await?;
                    at.pop();
                }
                Component::CurDir => {}
                part => at.push(part),
            }
        }
        Ok(at)
    }

    /// Where a guess leads that can be too long to look up as a whole, and the first folder on the way there
    /// that does not exist (senpi#9517). Up to that one links are followed; the names after it stay as written
    /// and count all the same: after a move the old folders are gone and only their names tell that they moved.
    async fn location_of_guess(
        &self,
        path: &Path,
    ) -> Result<(PathBuf, Option<PathBuf>), MachineOpError> {
        let mut at = PathBuf::new();
        let mut missing: Option<PathBuf> = None;
        for part in path.components() {
            match part {
                Component::CurDir => {}
                Component::ParentDir if missing.is_none() => {
                    at = self.followed(&at.join("..")).await?;
                }
                Component::ParentDir => {
                    if missing.as_ref() == Some(&at) {
                        missing = None;
                    }
                    at.pop();
                }
                Component::Prefix(_) | Component::RootDir => at.push(part),
                Component::Normal(name) => {
                    at.push(name);
                    if missing.is_some() {
                        continue;
                    }
                    let exists = match self.exists(&at).await {
                        Ok(exists) => exists,
                        // The canonical step below answers these two or fails.
                        Err(error) if is_closed(&error) || is_too_long(&error) => false,
                        Err(error) => return Err(error),
                    };
                    if !exists {
                        at = self.canonical(&at).await?;
                        missing = Some(at.clone());
                    }
                }
            }
        }
        if missing.is_none() {
            at = self.canonical(&at).await?;
        }
        Ok((at, missing))
    }

    /// Whether `path` exists. Any failure other than "nothing there" leaves the question open.
    pub(crate) async fn exists(&self, path: &Path) -> Result<bool, MachineOpError> {
        if self.off_machine(path).await? {
            return Ok(false);
        }
        match self.lookups.ask(path, Path::try_exists).await {
            Err(error) if is_absent(&error) => Ok(false),
            answer => answer,
        }
    }

    /// The breadcrumb or marker at `file`; one behind another user's closed folder is none of this user's.
    async fn json(&self, file: &Path) -> Result<Option<TrustedJson>, MachineOpError> {
        if network_root_on(&file.to_string_lossy(), self.windows) {
            return Ok(None);
        }
        match self.lookups.ask(file, read_trusted).await {
            Err(error) if is_closed(&error) && self.closed_by_other(file).await?.is_some() => {
                Ok(None)
            }
            answer => answer,
        }
    }

    /// The user's home as spelled, plus its realpath when that differs.
    async fn homes(&self) -> Result<Vec<PathBuf>, MachineOpError> {
        let mut homes = vec![self.home.to_path_buf()];
        let real = self
            .lookups
            .ask(self.home, |home| std::fs::canonicalize(home))
            .await?;
        if real != self.home {
            homes.push(real);
        }
        Ok(homes)
    }

    /// Whether the breadcrumb read from `root` is bound to a real desktop home under the user's home. Every
    /// data home lives there, so a planted breadcrumb can never make the guard open any other folder.
    async fn trusted(
        &self,
        root: &Path,
        breadcrumb: &Breadcrumb,
        read: &TrustedJson,
        homes: &[PathBuf],
        follow: bool,
    ) -> Result<bool, MachineOpError> {
        let moved_to = &breadcrumb.moved_to;
        if !homes.iter().any(|home| below(moved_to, home).is_some())
            || below(moved_to, root).is_some()
            || self.off_machine(root).await?
        {
            return Ok(false);
        }
        let identity = read.identity();
        if !self
            .lookups
            .ask(root, move |root| trusted_folder(root, follow, identity))
            .await?
        {
            return Ok(false);
        }
        let marker = self.json(&moved_to.join(HOME_MARKER_FILE)).await?;
        Ok(marker.is_some_and(|marker| breadcrumb.is_marked_by(&marker.value)))
    }

    /// One move of `path`. A `guess` that is too long to look up as a whole is looked up as far as it exists.
    async fn moved_once(
        &self,
        path: &Path,
        guess: bool,
        first_missing: Option<&Path>,
    ) -> Result<Option<MovedPath>, MachineOpError> {
        let (canonical, missing) = match self.canonical(path).await {
            Err(error) if guess && is_too_long(&error) => self.location_of_guess(path).await?,
            answer => (answer?, None),
        };
        let missing = missing.or_else(|| {
            first_missing
                .filter(|gone| canonical.starts_with(gone))
                .map(Path::to_path_buf)
        });
        let stop = self.home.parent();
        // No breadcrumb lies in or below a folder known not to exist, so the walk starts above it: a long text
        // can have thousands of names there (senpi#9517). The home's parent is where the walk has to stop, so
        // it goes through every name when that lies there.
        let start = match &missing {
            Some(gone) if !stop.is_some_and(|stop| stop.starts_with(gone)) => gone.as_path(),
            _ => canonical.as_path(),
        };
        for root in start.ancestors().skip(1) {
            let file = root.join(BREADCRUMB_FILE);
            let below_missing = missing.as_ref().is_some_and(|gone| file.starts_with(gone));
            let read = if below_missing {
                None
            } else {
                match self.json(&file).await {
                    Err(error) if guess && is_too_long(&error) => {
                        let (_, gone) = self.location_of_guess(&file).await?;
                        if !gone.is_some_and(|gone| file.starts_with(gone)) {
                            return Err(error);
                        }
                        None
                    }
                    answer => answer?,
                }
            };
            // The listed-prefix match comes first: a breadcrumb that lists nothing this path is under never
            // makes the walk touch the folder it names.
            if let Some(read) = read
                && let Some(breadcrumb) = parse_breadcrumb(&read.value)
                && let Some((prefix, remainder)) = breadcrumb.moved_match(&canonical, root)
            {
                let homes = self.homes().await?;
                let follow = is_legacy_root(root, &homes);
                if self
                    .trusted(root, &breadcrumb, &read, &homes, follow)
                    .await?
                {
                    // A worktree prefix that holds its own `.git` again was re-created by its owner.
                    let reused = prefix
                        .components()
                        .any(|part| part.as_os_str() == "worktrees")
                        && self.exists(&root.join(prefix).join(".git")).await?;
                    if !reused {
                        return Ok(Some(MovedPath {
                            mapped_path: breadcrumb.moved_to.join(remainder),
                            moved_to: breadcrumb.moved_to,
                        }));
                    }
                }
            }
            if Some(root) == stop {
                break;
            }
        }
        Ok(None)
    }

    async fn hops(
        &self,
        path: &Path,
        guess: bool,
        first_missing: Option<&Path>,
    ) -> Result<Option<MovedPath>, MachineOpError> {
        let mut found: Option<MovedPath> = None;
        for _ in 0..MAX_HOPS {
            let from = found
                .as_ref()
                .map_or(path, |moved| moved.mapped_path.as_path());
            let Some(next) = self.moved_once(from, guess, first_missing).await? else {
                break;
            };
            found = Some(next);
        }
        Ok(found)
    }

    /// The move of `path`, or `None` when it did not move. Programs that tidy a path first see the folded
    /// text, the kernel sees the other: neither may have moved.
    pub(crate) async fn moved_path(
        &self,
        path: &Path,
        guess: bool,
    ) -> Result<Option<MovedPath>, MachineOpError> {
        let folded = resolve(Path::new(""), path);
        if let Some(moved) = self.hops(&folded, guess, None).await? {
            return Ok(Some(moved));
        }
        if !goes_up(path) {
            return Ok(None);
        }
        let (as_kernel, missing) = if guess {
            let (location, missing) = self.location_of_guess(path).await?;
            (location, missing)
        } else {
            (self.followed(path).await?, None)
        };
        self.hops(&as_kernel, guess, missing.as_deref()).await
    }

    /// Whether this computer has a folder the desktop moved: a trusted breadcrumb at a legacy data root.
    pub(crate) async fn has_moved_folder(&self) -> Result<bool, MachineOpError> {
        for name in LEGACY_ROOT_NAMES {
            let root = self.home.join(name);
            let Some(read) = self.json(&root.join(BREADCRUMB_FILE)).await? else {
                continue;
            };
            let Some(breadcrumb) = parse_breadcrumb(&read.value) else {
                continue;
            };
            let homes = self.homes().await?;
            if self
                .trusted(&root, &breadcrumb, &read, &homes, true)
                .await?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
