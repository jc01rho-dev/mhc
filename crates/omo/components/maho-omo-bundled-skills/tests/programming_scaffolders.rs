//! Regression coverage for the programming skill scaffolders' updated stack defaults
//! (omo commits b7a8a0d6e4 / 6ccbddb33e / a44cff28bb):
//! - Go scaffolders write `go 1.26`.
//! - TypeScript scaffolders emit the Hono 5 / TypeScript 7 stack and a `src/index.test.ts`.
//! - Python scaffolders stop disabling missing parameter types and replace ANN101/ANN102 with CPY001.
//!
//! The Go, TypeScript and Python scaffolders run offline; Python uses a fake `uv` on PATH.

use crate::support::find_bun;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::tempdir;

fn scripts_root() -> PathBuf {
    crate::support::skills_root().join("programming/scripts")
}

fn run_scaffolder(bun: &Path, script: &str, args: &[&str], dir: &Path, path_env: &str) -> Output {
    Command::new(bun)
        .arg(scripts_root().join(script))
        .args(args)
        .current_dir(dir)
        .env("PATH", path_env)
        .output()
        .expect("run scaffold script")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn go_scaffolder_writes_go_1_26_when_go_is_unavailable() {
    let Some(bun) = find_bun() else {
        return;
    };
    let dir = tempdir().expect("create tempdir");
    let empty_bin = dir.path().join("empty-bin");
    fs::create_dir_all(&empty_bin).expect("create empty bin");

    let output = run_scaffolder(
        &bun,
        "go/new-project.ts",
        &[
            "svc",
            "--path",
            dir.path().to_str().expect("tempdir path"),
            "--module",
            "example.com/acme/svc",
            "--purpose",
            "billing",
        ],
        dir.path(),
        empty_bin.to_str().expect("empty bin path"),
    );
    assert!(
        output.status.success(),
        "go scaffold failed:\n{}",
        stderr(&output)
    );
    let go_mod = fs::read_to_string(dir.path().join("svc/go.mod")).expect("read go.mod");
    assert_eq!(go_mod, "module example.com/acme/svc\n\ngo 1.26\n");
    let lint = fs::read_to_string(dir.path().join("svc/.golangci.yml")).expect("read lint config");
    assert!(
        lint.contains("- example.com/acme/svc\n"),
        "local imports are grouped by the project's own module:\n{lint}"
    );
}

#[test]
fn typescript_scaffolder_writes_hono_5_stack_and_index_test() {
    let Some(bun) = find_bun() else {
        return;
    };
    let dir = tempdir().expect("create tempdir");
    let empty_bin = dir.path().join("empty-bin");
    fs::create_dir_all(&empty_bin).expect("create empty bin");

    let output = run_scaffolder(
        &bun,
        "typescript/new-project.ts",
        &["api", "--path", dir.path().to_str().expect("tempdir path")],
        dir.path(),
        empty_bin.to_str().expect("empty bin path"),
    );
    assert!(
        output.status.success(),
        "TypeScript scaffold failed:\n{}",
        stderr(&output)
    );

    let pkg: Value = serde_json::from_str(
        &fs::read_to_string(dir.path().join("api/package.json")).expect("read package.json"),
    )
    .expect("parse package.json");
    assert_eq!(pkg["dependencies"]["hono"], "^5.0.3");
    assert_eq!(pkg["devDependencies"]["typescript"], "^7.1.2");

    let test_file = dir.path().join("api/src/index.test.ts");
    let test_source = fs::read_to_string(&test_file).expect("read src/index.test.ts");
    assert!(
        test_source.contains("./index") && test_source.contains("app.request(\"/\")"),
        "index.test.ts should exercise the Hono app:\n{test_source}"
    );
}

#[cfg(unix)]
#[test]
fn python_scaffolder_config_keeps_parameter_type_checks_and_ignores_cpy001() {
    use std::os::unix::fs::PermissionsExt;

    let Some(bun) = find_bun() else {
        return;
    };
    let dir = tempdir().expect("create tempdir");
    let fake_bin = dir.path().join("fake-bin");
    fs::create_dir_all(&fake_bin).expect("create fake bin");
    let uv = fake_bin.join("uv");
    fs::write(
        &uv,
        r#"#!/bin/sh
if [ "$1" = "init" ]; then
  project="$3"
  mkdir -p "$project"
  printf '[project]\nname = "demo"\nversion = "0.1.0"\n' > "$project/pyproject.toml"
  exit 0
fi
exit 0
"#,
    )
    .expect("write fake uv");
    let mut perms = fs::metadata(&uv).expect("stat fake uv").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&uv, perms).expect("chmod fake uv");

    let path_env = format!(
        "{}:/usr/bin:/bin",
        fake_bin.to_str().expect("fake bin path")
    );
    let output = run_scaffolder(
        &bun,
        "python/new-project.ts",
        &[
            "pyapp",
            "--path",
            dir.path().to_str().expect("tempdir path"),
        ],
        dir.path(),
        &path_env,
    );
    assert!(
        output.status.success(),
        "Python scaffold failed:\n{}",
        stderr(&output)
    );

    let pyproject =
        fs::read_to_string(dir.path().join("pyapp/pyproject.toml")).expect("read pyproject.toml");
    assert!(
        !pyproject.contains("reportMissingParameterType"),
        "untyped parameters must stay checked:\n{pyproject}"
    );
    assert!(
        !pyproject.contains("ANN101") && !pyproject.contains("ANN102"),
        "removed ruff rules must not be ignored:\n{pyproject}"
    );
    assert!(
        pyproject.contains("\"CPY001\""),
        "missing copyright notices should be ignored:\n{pyproject}"
    );
}
