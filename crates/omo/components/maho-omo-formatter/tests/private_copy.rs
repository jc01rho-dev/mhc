//! The formatter runs on a private copy: a formatter that corrupts it while failing must not
//! touch the user's file, and an edit made while the formatter runs wins over the format.
use maho_omo_formatter::*;
use serde_json::json;
use std::path::Path;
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

#[cfg(unix)]
fn script(dir: &Path, body: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("fake-formatter.sh");
    std::fs::write(&path, body).expect("script");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("mode");
    path.to_string_lossy().into_owned()
}

#[cfg(unix)]
#[tokio::test]
async fn a_formatter_that_corrupts_its_input_while_failing_leaves_the_file_alone() {
    let dir = tempdir().unwrap();
    let file_path = dir.path().join("source.ts");
    std::fs::write(&file_path, "const a = 1;\n").unwrap();
    let binary = script(
        dir.path(),
        "#!/bin/sh\nprintf 'corrupted' > \"$1\"\nexit 1\n",
    );
    let resolve: ResolveBinaryFn = Box::new(move |_, _| Some(binary.clone()));
    let daemon = daemon_unavailable();
    let result = format_one(
        &file_path,
        &formatter(),
        dir.path(),
        5_000,
        Some(&daemon),
        Some(&resolve),
    )
    .await;
    assert_eq!(result.status, FormatStatus::Unchanged);
    assert_eq!(
        std::fs::read_to_string(&file_path).unwrap(),
        "const a = 1;\n"
    );
    let leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".omo-formatter-"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "work copies left behind: {leftovers:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn an_edit_made_while_the_formatter_runs_wins() {
    let dir = tempdir().unwrap();
    let file_path = dir.path().join("source.ts");
    std::fs::write(&file_path, "const a = 1;\n").unwrap();
    let binary = script(
        dir.path(),
        "#!/bin/sh\nsleep 0.4\nprintf 'formatted\\n' > \"$1\"\n",
    );
    let resolve: ResolveBinaryFn = Box::new(move |_, _| Some(binary.clone()));
    let daemon = daemon_unavailable();
    let edited = file_path.clone();
    let edit = async move {
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        std::fs::write(&edited, "const a = 2;\n").unwrap();
    };
    let (result, ()) = tokio::join!(
        format_one(
            &file_path,
            &formatter(),
            dir.path(),
            5_000,
            Some(&daemon),
            Some(&resolve),
        ),
        edit
    );
    assert_eq!(result.status, FormatStatus::Unchanged);
    assert_eq!(
        std::fs::read_to_string(&file_path).unwrap(),
        "const a = 2;\n"
    );
}
