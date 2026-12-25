//! The breadcrumb the OmO desktop leaves at a data root it moved, and the ownership marker of the home it
//! moved to (senpi `breadcrumb.ts`, `home-marker.ts`, `path-match.ts`).

use std::path::{Component, Path, PathBuf};

use serde_json::Value;

pub(crate) const BREADCRUMB_FILE: &str = "omo-desktop-moved.json";
pub(crate) const HOME_MARKER_FILE: &str = "omo-desktop-home.json";
/// The data roots the desktop moved from, directly under the user's home.
pub(crate) const LEGACY_ROOT_NAMES: [&str; 2] = [".t3", ".omo-app"];

pub(crate) struct Breadcrumb {
    pub(crate) moved_to: PathBuf,
    home_id: String,
    moved: Vec<PathBuf>,
}

pub(crate) fn parse_breadcrumb(raw: &Value) -> Option<Breadcrumb> {
    if raw["kind"] != "omo-desktop-moved" || raw["schemaVersion"] != 1 {
        return None;
    }
    let moved_to = PathBuf::from(raw["movedTo"].as_str()?);
    let normalized = moved_to.components().collect::<PathBuf>();
    if !moved_to.is_absolute()
        || normalized.as_os_str() != moved_to.as_os_str()
        || moved_to
            .components()
            .any(|part| matches!(part, Component::CurDir | Component::ParentDir))
    {
        return None;
    }
    let home_id = raw["homeId"].as_str().filter(|id| !id.is_empty())?;
    let moved = raw["moved"]
        .as_array()?
        .iter()
        .map(|prefix| {
            let prefix = prefix.as_str()?;
            let segments = prefix
                .split(['/', '\\'])
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>();
            let invalid = prefix.starts_with(['/', '\\'])
                || segments.is_empty()
                || segments
                    .iter()
                    .any(|part| matches!(*part, "." | "..") || part.contains(':'));
            (!invalid).then(|| segments.iter().collect())
        })
        .collect::<Option<Vec<PathBuf>>>()?;
    // A breadcrumb that lists nothing moved nothing, so it must not switch the network path checks on.
    if moved.is_empty() {
        return None;
    }
    Some(Breadcrumb {
        moved_to,
        home_id: home_id.to_owned(),
        moved,
    })
}

impl Breadcrumb {
    /// Whether `marker` is the ownership marker of the home this breadcrumb names.
    pub(crate) fn is_marked_by(&self, marker: &Value) -> bool {
        marker["kind"] == "omo-desktop-data-home"
            && marker["appId"] == "com.omo.desktop"
            && marker["schemaVersion"] == 1
            && marker["homeId"] == self.home_id.as_str()
    }

    /// The listed prefix `path` lies under relative to `root`, with `path`'s remainder below `root`.
    pub(crate) fn moved_match(&self, path: &Path, root: &Path) -> Option<(&Path, PathBuf)> {
        let remainder = below(path, root)?;
        let prefix = self
            .moved
            .iter()
            .find(|prefix| below(&remainder, prefix).is_some())?;
        Some((prefix, remainder))
    }
}

/// Darwin and Windows compare names without case.
fn same_component(left: Component<'_>, right: Component<'_>) -> bool {
    if cfg!(any(windows, target_os = "macos")) {
        left.as_os_str().to_string_lossy().to_lowercase()
            == right.as_os_str().to_string_lossy().to_lowercase()
    } else {
        left == right
    }
}

/// `path` below `root` on a segment boundary; empty when they name the same place.
pub(crate) fn below(path: &Path, root: &Path) -> Option<PathBuf> {
    let mut components = path.components();
    for part in root.components() {
        if !same_component(components.next()?, part) {
            return None;
        }
    }
    Some(components.collect())
}

/// Whether `path` is, by text, a legacy data root under one of the user's home spellings.
pub(crate) fn is_legacy_root(path: &Path, homes: &[PathBuf]) -> bool {
    homes.iter().any(|home| {
        LEGACY_ROOT_NAMES.iter().any(|name| {
            below(path, &home.join(name)).is_some_and(|tail| tail.as_os_str().is_empty())
        })
    })
}
