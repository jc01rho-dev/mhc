//! Variables that are not UTF-8, for the tests of the crates that start children.
//!
//! A test must not change its own environment, so it runs again, alone, in a child that has them.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::process::{Command, Stdio};

const MARK: &str = "MAHO_TEST_NOT_UTF8_ENV";

/// Whether this process has the variables, so the test `path` goes on. The first call runs `path` in a
/// child that has them, checks that it passed and answers `false`. `path` starts with the crate:
/// `concat!(module_path!(), "::name")`.
///
/// `DATA` and `FORCE_COLOR` hold `/d/caf\xe9`, `DB_PASSWORD` and `ANTHROPIC_API_KEY` hold `p\xff`, `LC_X` holds `p\xff`
/// (an allowed name), and one more variable has a name that is not UTF-8.
pub fn has_not_utf8_variables(path: &str) -> bool {
    has_not_utf8_variables_with(path, &[])
}

/// [`has_not_utf8_variables`] with `extra` variables added (or replaced) in the child, for a test that
/// needs a name of its own to hold a value that is not UTF-8.
pub fn has_not_utf8_variables_with(path: &str, extra: &[(&str, &OsStr)]) -> bool {
    if std::env::var_os(MARK).is_some() {
        return true;
    }
    let (_, test) = path.split_once("::").expect("a test path with its crate");
    let data = OsStr::from_bytes(b"/d/caf\xe9");
    let secret = OsStr::from_bytes(b"p\xff");
    let mut command = Command::new(std::env::current_exe().expect("test binary"));
    command
        .args(["--exact", test, "--nocapture"])
        .env(MARK, "1")
        .env("DATA", data)
        .env("FORCE_COLOR", data)
        .env("DB_PASSWORD", secret)
        .env("ANTHROPIC_API_KEY", secret)
        .env("LC_X", secret)
        .env(OsStr::from_bytes(b"NAME_\xff"), "x");
    for (name, value) in extra {
        command.env(*name, *value);
    }
    let output = command
        .stdin(Stdio::null())
        .output()
        .expect("run the test again");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{test}:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

/// A shell command that prints `data|` when `data` arrived byte for byte and `none|` otherwise, then the
/// value of `secret` or `none`.
pub fn report_command(data: &str, secret: &str) -> String {
    format!(
        "if [ \"${data}\" = \"$(printf '/d/caf\\351')\" ]; then printf 'data|'; else printf 'none|'; fi; printf %s \"${{{secret}-none}}\""
    )
}
