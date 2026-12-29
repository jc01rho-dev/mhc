//! Process-environment writes made by extensions.
//!
//! Upstream extensions assign `process.env.X = value` or `delete process.env.X`, and every child the
//! agent spawns afterwards inherits that environment. Edition 2024 makes `std::env::set_var` unsafe
//! and the workspace forbids unsafe code, so the writes are recorded here and applied wherever a
//! child environment is built from the process environment.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

/// `Some(value)` sets the key, `None` deletes it.
static OVERLAY: Mutex<BTreeMap<String, Option<String>>> = Mutex::new(BTreeMap::new());

/// `process.env[key] = value`.
pub fn set(key: &str, value: &str) {
    OVERLAY
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(key.to_owned(), Some(value.to_owned()));
}

/// `delete process.env[key]`.
pub fn delete(key: &str) {
    OVERLAY
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(key.to_owned(), None);
}

/// `process.env[key]` after the recorded writes.
pub fn var(key: &str) -> Option<String> {
    match OVERLAY
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(key)
    {
        Some(value) => value.clone(),
        None => std::env::var(key).ok(),
    }
}

/// Apply the recorded writes to a child environment built from the process environment.
pub fn apply(env: &mut BTreeMap<String, String>) {
    for (key, value) in OVERLAY
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
    {
        match value {
            Some(value) => {
                env.insert(key.clone(), value.clone());
            }
            None => {
                env.remove(key);
            }
        }
    }
}

/// The whole `process.env` after the recorded writes.
///
/// Non-Unicode entries are converted lossily: `std::env::vars` panics on a key or value that is not
/// valid Unicode, and a Unix environment may legitimately contain one, so a single such variable
/// would break every bash call that inherits this map.
pub fn vars() -> BTreeMap<String, String> {
    let mut env = lossy_env(std::env::vars_os());
    apply(&mut env);
    env
}

/// Converts an environment iterator into a map, replacing non-Unicode bytes instead of panicking.
fn lossy_env<I>(env: I) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
{
    env.into_iter()
        .map(|(key, value)| {
            (
                key.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn non_unicode_entries_become_lossy_instead_of_panicking() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        // `std::env::vars` would panic on this value, and any byte but NUL is legal here.
        let invalid = OsString::from_vec(vec![b'x', 0xff]);
        let env = lossy_env(std::iter::once((invalid.clone(), invalid)));
        assert_eq!(env.len(), 1);
        assert_eq!(env.get("x\u{fffd}"), Some(&"x\u{fffd}".to_string()));
    }

    #[test]
    fn writes_and_deletes_reach_child_environments() {
        let inherited = maho_support::env_vars()
            .map(|(key, _)| key)
            .next()
            .expect("an inherited variable");
        set("MAHO_PROCESS_ENV_OVERLAY_TEST", "1");
        delete(&inherited);
        let env = vars();
        assert_eq!(
            env.get("MAHO_PROCESS_ENV_OVERLAY_TEST").map(String::as_str),
            Some("1")
        );
        assert!(!env.contains_key(&inherited));
        assert_eq!(var(&inherited), None);
        assert_eq!(var("MAHO_PROCESS_ENV_OVERLAY_TEST").as_deref(), Some("1"));
    }
}
