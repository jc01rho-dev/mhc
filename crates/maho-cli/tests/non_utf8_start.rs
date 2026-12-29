//! A variable or an argument that is not UTF-8 must not end the start with a panic.
#![cfg(unix)]

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::process::{Command, Output};

fn mhc(argument: &OsStr) -> Output {
    let home = tempfile::tempdir().expect("home");
    Command::new(env!("CARGO_BIN_EXE_mhc"))
        .arg(argument)
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("MHC_TEST_NOT_TEXT", OsStr::from_bytes(b"\xff\xfe"))
        .output()
        .expect("run mhc")
}

#[test]
fn starts_beside_a_variable_that_is_not_utf8() {
    let output = mhc(OsStr::new("--version"));
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn refuses_an_argument_that_is_not_utf8_by_name() {
    let output = mhc(OsStr::from_bytes(b"\xff"));
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let message = String::from_utf8_lossy(&output.stderr);
    assert!(
        message.contains("Argument 1 is not valid UTF-8"),
        "{message}"
    );
}
