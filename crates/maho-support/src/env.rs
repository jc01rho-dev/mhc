//! The process environment and command line as text. `std::env::vars` and `std::env::args` panic on
//! what is not UTF-8, so clippy.toml forbids them and everything reads through this module.

use std::ffi::{OsStr, OsString};

/// The process environment in its own order, without the pairs that are not UTF-8, as [`utf8_vars`]
/// keeps them.
pub fn env_vars() -> impl Iterator<Item = (String, String)> {
    utf8_vars(std::env::vars_os())
}

/// The pairs of `vars` whose name and value are both UTF-8. Of a `PATH` that is not, the folders that
/// are UTF-8 stay: without them no program would be found, and children would get no `PATH` at all.
pub fn utf8_vars(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
) -> impl Iterator<Item = (String, String)> {
    vars.into_iter().filter_map(|(key, value)| {
        let key = key.into_string().ok()?;
        let value = match value.into_string() {
            Ok(value) => value,
            Err(value) if key.eq_ignore_ascii_case("PATH") => utf8_folders(&value)?,
            Err(_) => return None,
        };
        Some((key, value))
    })
}

/// The UTF-8 folders of a search path. `None` when there are none: an empty `PATH` would mean the
/// current folder.
fn utf8_folders(path: &OsStr) -> Option<String> {
    let folders = std::env::split_paths(path).filter(|folder| folder.to_str().is_some());
    let kept = std::env::join_paths(folders).ok()?.into_string().ok()?;
    (!kept.is_empty()).then_some(kept)
}

/// The variables of this process whose value is not UTF-8, which a map from [`utf8_vars`] cannot hold.
/// A child that starts from an empty environment and gets such a map needs them as well; add them
/// before the map, which wins where both name a variable (`PATH`).
///
/// `keep` is the rule the map was filtered with. It judges names, so a variable whose name is not
/// UTF-8 cannot be judged and is left out. So is one that [`crate::process_env::delete`] removed.
pub fn non_utf8_env(keep: impl Fn(&str) -> bool) -> Vec<(String, OsString)> {
    std::env::vars_os()
        .filter(|(_, value)| value.to_str().is_none())
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value)))
        .filter(|(name, _)| !crate::process_env::is_deleted(name) && keep(name))
        .collect()
}

/// Whether two names are the same variable: Windows ignores their case.
pub fn same_name(left: &str, right: &str) -> bool {
    same_name_on(left, right, cfg!(windows))
}

/// [`same_name`] with the platform comparison made explicit, so a test can exercise the Windows rule on
/// any host.
pub fn same_name_on(left: &str, right: &str, windows: bool) -> bool {
    if windows {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}

/// The arguments after the program name, or a message that names the first one that is not UTF-8.
pub fn utf8_args() -> Result<Vec<String>, String> {
    utf8_args_from(std::env::args_os().skip(1))
}

/// [`utf8_args`] of the given arguments, counted from 1.
pub fn utf8_args_from(args: impl IntoIterator<Item = OsString>) -> Result<Vec<String>, String> {
    (1..)
        .zip(args)
        .map(|(position, arg): (usize, OsString)| {
            arg.into_string().map_err(|arg| {
                format!(
                    "Argument {position} is not valid UTF-8: {}",
                    arg.to_string_lossy()
                )
            })
        })
        .collect()
}

/// The whole command line, program name first. What is not UTF-8 is replaced, so a path given that way
/// is not found; use [`utf8_args`] to refuse it instead.
pub fn args_lossy() -> impl Iterator<Item = String> {
    std::env::args_os().map(|arg| arg.to_string_lossy().into_owned())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    fn os(bytes: &[u8]) -> OsString {
        OsString::from_vec(bytes.to_vec())
    }

    #[test]
    fn keeps_what_is_utf8_in_order_and_the_readable_folders_of_a_path() {
        let vars = utf8_vars([
            (os(b"B"), os(b"1")),
            (os(b"BROKEN"), os(b"\xff")),
            (os(b"\xffNAME"), os(b"2")),
            (os(b"PATH"), os(b"/bin:/\xff:/usr/bin")),
            (os(b"A"), os("\u{d55c}".as_bytes())),
        ]);
        let pair = |key: &str, value: &str| (key.to_owned(), value.to_owned());
        assert_eq!(
            vars.collect::<Vec<_>>(),
            [
                pair("B", "1"),
                pair("PATH", "/bin:/usr/bin"),
                pair("A", "\u{d55c}")
            ]
        );
        assert_eq!(utf8_vars([(os(b"PATH"), os(b"/\xff"))]).count(), 0);
    }

    #[test]
    fn names_the_argument_that_is_not_utf8() {
        assert_eq!(
            utf8_args_from([os(b"-p"), os(b"hi")]),
            Ok(vec!["-p".to_owned(), "hi".to_owned()])
        );
        let error = utf8_args_from([os(b"-p"), os(b"\xff")]).expect_err("not UTF-8");
        assert!(
            error.starts_with("Argument 2 is not valid UTF-8"),
            "{error}"
        );
    }
}
