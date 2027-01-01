//! Port of `cold-wake/unit-owner.ts` (omo#12978): which omo home an installed session host unit
//! belongs to, so one home never replaces or removes another home's unit.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use super::host::{ColdWakeHost, ColdWakeOutcome, ServicePlatform};
use super::installed_unit::read_installed_session_host_unit;
use super::session_host_unit::{AGENT_DIR_ENV, OMO_HOME_ENV, SessionHostLaunch};
use super::{ManagedUnit, unit_path};

/// The omo home `env` names, when it is not the default one: an absolute, normalized path, so a
/// unit written from it passes the absolute-path check.
pub fn own_omo_home(env_get: &dyn Fn(&str) -> Option<String>, home: &Path) -> Option<String> {
    let configured = env_get(OMO_HOME_ENV)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let omo_home = crate::state_dir::omo_home_from_env(home, configured.as_deref());
    (real(&omo_home) != real(&home.join(".omo")))
        .then(|| resolve(&omo_home).to_string_lossy().into_owned())
}

/// The launch's own omo home, unless its agent dir lies elsewhere: a unit for the default agent
/// dir must never name it.
pub fn served_omo_home(
    agent_dir: &Path,
    env_get: &dyn Fn(&str) -> Option<String>,
    home: &Path,
) -> Option<String> {
    let omo_home = own_omo_home(env_get, home)?;
    let agent_in_home = Path::new(&omo_home).join("agent");
    (real(&agent_in_home) == real(agent_dir)).then_some(omo_home)
}

/// The refusal when the session host unit is another omo home's, which still has the same unit
/// name (#18037); `None` when there is no unit or it is the launch's own. A unit written before
/// #12978 names no omo home: it is the launch's when its agent dir lies in the launch's home,
/// else the default home's, and so is one that cannot be read.
pub(crate) fn other_omo_home(
    host: &ColdWakeHost,
    launch: &SessionHostLaunch,
) -> Option<ColdWakeOutcome> {
    let unit = unit_path(host, ManagedUnit::SessionHost);
    let darwin = host.platform == ServicePlatform::Darwin;
    let installed: BTreeMap<String, String> = match std::fs::read_to_string(&unit) {
        Ok(text) => read_installed_session_host_unit(&text, darwin)
            .map(|unit| unit.env)
            .unwrap_or_default(),
        // Gone before this read: there is no unit to keep.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        // Unreadable: the default home's, like one that names no omo home.
        Err(_) => BTreeMap::new(),
    };
    let default_home = host.home.join(".omo");
    let own = launch
        .env()
        .iter()
        .find(|(key, _)| key.as_str() == OMO_HOME_ENV)
        .map(|(_, value)| PathBuf::from(value))
        .unwrap_or_else(|| default_home.clone());
    let installed_value = |key: &str| {
        installed
            .get(key)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let agent_dir = installed_value(AGENT_DIR_ENV);
    let unnamed = match agent_dir {
        Some(agent_dir)
            if agent_dir
                .parent()
                .is_some_and(|parent| real(parent) == real(&own)) =>
        {
            own.clone()
        }
        _ => default_home.clone(),
    };
    let omo_home = installed_value(OMO_HOME_ENV).unwrap_or(unnamed);
    (real(&omo_home) != real(&own)).then(|| ColdWakeOutcome::OtherHome {
        unit: unit.to_string_lossy().into_owned(),
        omo_home: omo_home.to_string_lossy().into_owned(),
    })
}

/// The path with the symbolic links of its existing part resolved: the deepest existing ancestor is
/// canonicalized and the components below it re-appended, so `/tmp/x` and `/private/tmp/x` name one
/// place even before the tail exists (macOS `/tmp` -> `/private/tmp`).
fn real(path: &Path) -> PathBuf {
    let resolved = resolve(path);
    let mut tail = Vec::new();
    let mut ancestor = resolved.as_path();
    loop {
        if let Ok(canonical) = std::fs::canonicalize(ancestor) {
            let mut full = canonical;
            for component in tail.iter().rev() {
                full.push(component);
            }
            return full;
        }
        match (ancestor.file_name(), ancestor.parent()) {
            (Some(name), Some(parent)) => {
                tail.push(name.to_os_string());
                ancestor = parent;
            }
            _ => return resolved,
        }
    }
}

fn resolve(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}
