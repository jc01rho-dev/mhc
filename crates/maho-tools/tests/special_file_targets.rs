//! senpi#2888 / senpi#3244: read, edit and write refuse a target whose file type is neither a
//! regular file nor a directory, before they open it.

#![cfg(unix)]

use maho_tools::{
    definition::{
        AbortSignal, ToolCall, ToolContent, ToolDefinition, ToolError, ToolFuture, ToolResult,
    },
    edit::{EditToolOptions, create_edit_tool_definition},
    read::{ReadOperations, ReadToolOptions, create_read_tool_definition},
    write::{WriteToolOptions, create_write_tool_definition},
};
use serde_json::{Value, json};
use std::{
    os::unix::fs::FileTypeExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

const BOUNDED: Duration = Duration::from_secs(5);

async fn execute(tool: &ToolDefinition, params: Value) -> Result<ToolResult, ToolError> {
    (tool.execute)(ToolCall {
        id: "special-file",
        params,
        signal: AbortSignal::default(),
        on_update: None,
        context: None,
    })
    .await
}

fn text(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|content| match content {
            ToolContent::Text { text, .. } => Some(text.as_str()),
            ToolContent::Image { .. } | ToolContent::Audio { .. } | ToolContent::Video { .. } => {
                None
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn fifo(dir: &Path) -> PathBuf {
    let pipe = dir.join("pipe");
    let made = std::process::Command::new("mkfifo")
        .arg(&pipe)
        .status()
        .expect("mkfifo");
    assert!(
        made.success(),
        "mkfifo must succeed for this test to mean anything"
    );
    pipe
}

#[tokio::test]
async fn read_refuses_a_fifo_before_opening_it() {
    let dir = tempfile::tempdir().unwrap();
    let pipe = fifo(dir.path());
    let tool = create_read_tool_definition(dir.path().into(), ReadToolOptions::default());

    let error = tokio::time::timeout(BOUNDED, execute(&tool, json!({"path": "pipe"})))
        .await
        .expect("a special file is refused without opening it")
        .expect_err("the read is refused");

    assert_eq!(
        error.to_string(),
        "Could not read file: pipe. It is a special file, not a regular file."
    );
    assert!(
        std::fs::symlink_metadata(&pipe)
            .unwrap()
            .file_type()
            .is_fifo()
    );
}

#[tokio::test]
async fn write_refuses_a_fifo_before_reading_the_baseline_or_writing() {
    let dir = tempfile::tempdir().unwrap();
    let pipe = fifo(dir.path());
    let tool = create_write_tool_definition(dir.path().into(), WriteToolOptions::default());

    let error = tokio::time::timeout(
        BOUNDED,
        execute(&tool, json!({"path": "pipe", "content": "x"})),
    )
    .await
    .expect("a special file is refused without opening it")
    .expect_err("the write is refused");

    assert_eq!(
        error.to_string(),
        "Could not write file: pipe. It is a special file, not a regular file."
    );
    assert!(
        std::fs::symlink_metadata(&pipe)
            .unwrap()
            .file_type()
            .is_fifo()
    );
}

#[tokio::test]
async fn edit_refuses_a_fifo_before_reading_it() {
    let dir = tempfile::tempdir().unwrap();
    let pipe = fifo(dir.path());
    let tool = create_edit_tool_definition(dir.path().into(), EditToolOptions::default());

    let error = tokio::time::timeout(
        BOUNDED,
        execute(
            &tool,
            json!({"path": "pipe", "edits": [{"oldText": "a", "newText": "b"}]}),
        ),
    )
    .await
    .expect("a special file is refused without opening it")
    .expect_err("the edit is refused");

    assert_eq!(
        error.to_string(),
        "Could not edit file: pipe. It is a special file, not a regular file."
    );
    assert!(
        std::fs::symlink_metadata(&pipe)
            .unwrap()
            .file_type()
            .is_fifo()
    );
}

#[tokio::test]
async fn compute_edits_diff_refuses_a_fifo_before_opening_it() {
    let dir = tempfile::tempdir().unwrap();
    let pipe = fifo(dir.path());
    let edits = [maho_tools::edit_diff::Edit {
        old_text: "a".into(),
        new_text: "b".into(),
    }];

    let error = tokio::time::timeout(
        BOUNDED,
        maho_tools::edit_diff::compute_edits_diff("pipe", &edits, dir.path()),
    )
    .await
    .expect("a special file is refused without opening it")
    .expect_err("the diff is refused");

    assert!(matches!(error, ToolError::Message(_)));
    assert!(
        std::fs::symlink_metadata(&pipe)
            .unwrap()
            .file_type()
            .is_fifo()
    );
}

#[tokio::test]
async fn write_refuses_a_character_device() {
    let dir = tempfile::tempdir().unwrap();
    let tool = create_write_tool_definition(dir.path().into(), WriteToolOptions::default());

    let error = execute(&tool, json!({"path": "/dev/null", "content": "x"}))
        .await
        .expect_err("a device is refused");

    assert_eq!(
        error.to_string(),
        "Could not write file: /dev/null. It is a special file, not a regular file."
    );
}

#[tokio::test]
async fn read_refuses_a_socket() {
    let dir = tempfile::tempdir().unwrap();
    let _listener = std::os::unix::net::UnixListener::bind(dir.path().join("sock")).unwrap();
    let tool = create_read_tool_definition(dir.path().into(), ReadToolOptions::default());

    let error = execute(&tool, json!({"path": "sock"}))
        .await
        .expect_err("a socket is refused");

    assert_eq!(
        error.to_string(),
        "Could not read file: sock. It is a special file, not a regular file."
    );
}

#[tokio::test]
async fn regular_files_and_directories_keep_their_own_paths() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("note.txt"), "hello\n").unwrap();
    std::fs::create_dir(dir.path().join("folder")).unwrap();
    let tool = create_read_tool_definition(dir.path().into(), ReadToolOptions::default());

    let read = execute(&tool, json!({"path": "note.txt"})).await.unwrap();
    assert_eq!(text(&read), "hello\n");

    let directory = execute(&tool, json!({"path": "folder"}))
        .await
        .expect_err("a directory is not readable");
    assert!(directory.to_string().contains("EISDIR"), "{directory}");

    let missing = execute(&tool, json!({"path": "missing.txt"}))
        .await
        .expect_err("a missing file is not readable");
    assert!(missing.to_string().contains("ENOENT"), "{missing}");
}

#[tokio::test]
async fn a_symlink_to_a_regular_file_is_not_a_special_file() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("real.txt"), "linked\n").unwrap();
    std::os::unix::fs::symlink(dir.path().join("real.txt"), dir.path().join("alias.txt")).unwrap();
    let tool = create_read_tool_definition(dir.path().into(), ReadToolOptions::default());

    let read = execute(&tool, json!({"path": "alias.txt"})).await.unwrap();
    assert_eq!(text(&read), "linked\n");
}

struct InMemoryReadOperations;

impl ReadOperations for InMemoryReadOperations {
    fn read_file<'a>(&'a self, _path: &'a Path) -> ToolFuture<'a, Vec<u8>> {
        Box::pin(async { Ok(b"custom".to_vec()) })
    }

    fn access<'a>(&'a self, _path: &'a Path) -> ToolFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn custom_read_operations_own_their_filesystem() {
    let dir = tempfile::tempdir().unwrap();
    fifo(dir.path());
    let tool = create_read_tool_definition(
        dir.path().into(),
        ReadToolOptions {
            operations: Some(Arc::new(InMemoryReadOperations)),
            folder: None,
            ..Default::default()
        },
    );

    let result = execute(&tool, json!({"path": "pipe"})).await.unwrap();
    assert_eq!(text(&result), "custom");
}

#[tokio::test]
async fn write_to_directory_fails_with_eisdir() {
    let dir = tempfile::tempdir().unwrap();
    let subdir = dir.path().join("subdir");
    std::fs::create_dir(&subdir).unwrap();
    let subdir_path = subdir.to_string_lossy().to_string();
    let tool = create_write_tool_definition(dir.path().into(), WriteToolOptions::default());
    let error = execute(&tool, json!({"path": subdir_path, "content": "test"}))
        .await
        .expect_err("write to directory should fail");
    let msg = error.to_string();
    assert!(msg.contains("EISDIR"), "{msg}");
    assert!(msg.contains(subdir.to_string_lossy().as_ref()), "{msg}");
}
