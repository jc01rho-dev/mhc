#![cfg(unix)]
//! The formatter runs on a private copy: a formatter that corrupts it while failing must not
//! touch the user's file, and an edit made while the formatter runs wins over the format.
use maho_omo_formatter::*;
use serde_json::json;
use std::path::{Path, PathBuf};
use tempfile::tempdir;

fn daemon_unavailable() -> DaemonFormatFn {
    Box::new(|_| {
        Box::pin(async {
            Ok(DaemonFormatResult {
                content: None,
                details: Some(json!({"status": "unavailable"})),
                is_error: false,
            })
        })
    })
}

fn formatter() -> Formatter {
    Formatter {
        tool: FormatterTool::Prettier,
        command: "fake-formatter".to_string(),
        args: Vec::new(),
    }
}

/// A formatter that marks that it started, waits for `release`, then runs `finish` on its input.
#[cfg(unix)]
fn script(dir: &Path, finish: &str, wait: bool) -> String {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("fake-formatter.sh");
    let gate = if wait {
        format!(
            "printf '%s' \"$1\" > {}
touch {}
while [ ! -f {} ]; do sleep 0.02; done
",
            dir.join("received").display(),
            dir.join("started").display(),
            dir.join("release").display(),
        )
    } else {
        String::new()
    };
    std::fs::write(&path, format!("#!/bin/sh\n{gate}{finish}\n")).expect("script");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("mode");
    path.to_string_lossy().into_owned()
}

#[cfg(unix)]
async fn wait_for_started(dir: &Path) {
    let marker = dir.join("started");
    for _ in 0..500 {
        if marker.exists() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the formatter never started");
}

#[cfg(unix)]
fn leftovers(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .expect("work folder listing")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(".omo-formatter-"))
        })
        .collect()
}

#[cfg(unix)]
#[tokio::test]
async fn a_failing_formatter_cannot_undo_an_edit_made_while_it_runs() {
    let dir = tempdir().unwrap();
    let file_path = dir.path().join("source.ts");
    std::fs::write(&file_path, "const a = 1;\n").unwrap();
    let binary = script(dir.path(), "printf 'corrupted' > \"$1\"\nexit 1", true);
    let resolve: ResolveBinaryFn = Box::new(move |_, _| Some(binary.clone()));
    let daemon = daemon_unavailable();
    let edited = file_path.clone();
    let markers = dir.path().to_path_buf();
    let edit = async move {
        wait_for_started(&markers).await;
        std::fs::write(&edited, "const a = 2;\n").unwrap();
        std::fs::write(markers.join("release"), "").unwrap();
    };
    let fmt = formatter();
    let (result, ()) = tokio::join!(
        format_one(
            &file_path,
            &fmt,
            dir.path(),
            10_000,
            Some(&daemon),
            Some(&resolve),
            None,
        ),
        edit
    );
    assert_eq!(result.status, FormatStatus::Unchanged);
    assert_eq!(
        std::fs::read_to_string(&file_path).unwrap(),
        "const a = 2;\n",
        "the edit made while the formatter ran survives the failure"
    );
    let received = std::fs::read_to_string(dir.path().join("received")).unwrap();
    assert_ne!(
        Path::new(&received),
        file_path.as_path(),
        "the formatter runs on a copy, not on the user's file"
    );
    assert!(leftovers(dir.path()).is_empty(), "work copies left behind");
}

#[cfg(unix)]
#[tokio::test]
async fn a_formatter_that_times_out_leaves_the_file_and_no_work_copy() {
    let dir = tempdir().unwrap();
    let file_path = dir.path().join("source.ts");
    std::fs::write(&file_path, "const a = 1;\n").unwrap();
    // The gate never releases: the formatter is still waiting when the timeout fires.
    let binary = script(dir.path(), "exit 0", true);
    let resolve: ResolveBinaryFn = Box::new(move |_, _| Some(binary.clone()));
    let daemon = daemon_unavailable();
    let edited = file_path.clone();
    let markers = dir.path().to_path_buf();
    let edit = async move {
        wait_for_started(&markers).await;
        std::fs::write(&edited, "const a = 2;\n").unwrap();
    };
    let fmt = formatter();
    let (result, ()) = tokio::join!(
        format_one(
            &file_path,
            &fmt,
            dir.path(),
            2_000,
            Some(&daemon),
            Some(&resolve),
            None,
        ),
        edit
    );
    assert_eq!(result.status, FormatStatus::Unchanged);
    assert_eq!(
        std::fs::read_to_string(&file_path).unwrap(),
        "const a = 2;\n",
        "the edit made while the formatter hung survives the timeout"
    );
    assert!(leftovers(dir.path()).is_empty(), "work copies left behind");
}

#[cfg(unix)]
#[tokio::test]
async fn a_format_keeps_the_file_mode() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempdir().unwrap();
    let file_path = dir.path().join("secret.ts");
    std::fs::write(&file_path, "const a = 1;\n").unwrap();
    std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let binary = script(dir.path(), "printf 'formatted\\n' > \"$1\"\nexit 0", false);
    let resolve: ResolveBinaryFn = Box::new(move |_, _| Some(binary.clone()));
    let daemon = daemon_unavailable();
    let result = format_one(
        &file_path,
        &formatter(),
        dir.path(),
        10_000,
        Some(&daemon),
        Some(&resolve),
        None,
    )
    .await;
    assert_eq!(result.status, FormatStatus::Formatted);
    let mode = std::fs::metadata(&file_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "the mode the user set is kept");
}

#[cfg(unix)]
#[tokio::test]
async fn a_format_follows_a_symlink_and_keeps_the_link() {
    let dir = tempdir().unwrap();
    let real = dir.path().join("real.ts");
    std::fs::write(&real, "const a = 1;\n").unwrap();
    let link = dir.path().join("link.ts");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let binary = script(dir.path(), "printf 'formatted\\n' > \"$1\"\nexit 0", false);
    let resolve: ResolveBinaryFn = Box::new(move |_, _| Some(binary.clone()));
    let daemon = daemon_unavailable();
    let result = format_one(
        &link,
        &formatter(),
        dir.path(),
        10_000,
        Some(&daemon),
        Some(&resolve),
        None,
    )
    .await;
    assert_eq!(result.status, FormatStatus::Formatted);
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the link stays a link"
    );
    assert_eq!(std::fs::read_to_string(&real).unwrap(), "formatted\n");
}

#[cfg(unix)]
#[tokio::test]
async fn a_successful_format_does_not_overwrite_an_edit_made_while_it_ran() {
    let dir = tempdir().unwrap();
    let file_path = dir.path().join("source.ts");
    std::fs::write(&file_path, "const a = 1;\n").unwrap();
    let binary = script(dir.path(), "printf 'formatted\\n' > \"$1\"\nexit 0", true);
    let resolve: ResolveBinaryFn = Box::new(move |_, _| Some(binary.clone()));
    let daemon = daemon_unavailable();
    let edited = file_path.clone();
    let markers = dir.path().to_path_buf();
    let edit = async move {
        wait_for_started(&markers).await;
        std::fs::write(&edited, "const a = 2;\n").unwrap();
        std::fs::write(markers.join("release"), "").unwrap();
    };
    let fmt = formatter();
    let (result, ()) = tokio::join!(
        format_one(
            &file_path,
            &fmt,
            dir.path(),
            10_000,
            Some(&daemon),
            Some(&resolve),
            None,
        ),
        edit
    );
    assert_eq!(result.status, FormatStatus::Unchanged);
    assert_eq!(
        std::fs::read_to_string(&file_path).unwrap(),
        "const a = 2;\n"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_successful_format_writes_the_formatted_copy_back() {
    let dir = tempdir().unwrap();
    let file_path = dir.path().join("source.ts");
    std::fs::write(&file_path, "const a = 1;\n").unwrap();
    let binary = script(dir.path(), "printf 'formatted\\n' > \"$1\"\nexit 0", false);
    let resolve: ResolveBinaryFn = Box::new(move |_, _| Some(binary.clone()));
    let daemon = daemon_unavailable();
    let result = format_one(
        &file_path,
        &formatter(),
        dir.path(),
        10_000,
        Some(&daemon),
        Some(&resolve),
        None,
    )
    .await;
    assert_eq!(result.status, FormatStatus::Formatted);
    assert_eq!(std::fs::read_to_string(&file_path).unwrap(), "formatted\n");
    assert!(leftovers(dir.path()).is_empty(), "work copies left behind");
}

#[tokio::test]
async fn an_unresolvable_file_is_reported_rather_than_silently_skipped() {
    let dir = tempdir().unwrap();
    let missing = dir.path().join("missing.ts");
    let warnings = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink = warnings.clone();
    let logger = move |message: &str| {
        sink.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(message.to_owned());
    };
    let daemon = daemon_unavailable();
    let resolve: ResolveBinaryFn = Box::new(|_, _| Some("/bin/sh".to_string()));
    let result = format_one(
        &missing,
        &formatter(),
        dir.path(),
        1_000,
        Some(&daemon),
        Some(&resolve),
        Some(&logger),
    )
    .await;
    assert_eq!(result.status, FormatStatus::Unchanged);
    assert!(
        warnings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|message| message.contains("cannot be resolved")),
        "the reason is reported: {:?}",
        warnings.lock().unwrap()
    );
}
