// senpi#7528 (ledger row 22): the same protected device-identity file is refused on every tool edge that
// touches the filesystem, not only on the machine-level local file ops.

#![cfg(unix)]

use maho_machine_ops::with_device_identity_directory;
use maho_tools::definition::{AbortSignal, ToolCall, ToolDefinition, ToolError, ToolResult};
use maho_tools::edit::{EditToolOptions, create_edit_tool_definition};
use maho_tools::edit_diff::{self, Edit};
use maho_tools::read::{ReadToolOptions, create_read_tool_definition};
use maho_tools::write::{WriteToolOptions, create_write_tool_definition};
use serde_json::json;
use std::fs;
use tempfile::tempdir;

async fn execute(
    tool: &ToolDefinition,
    params: serde_json::Value,
) -> Result<ToolResult, ToolError> {
    (tool.execute)(ToolCall {
        id: "identity-file",
        params,
        signal: AbortSignal::default(),
        on_update: None,
        context: None,
    })
    .await
}

#[tokio::test]
async fn edit_refuses_a_protected_identity_file() {
    let directory = tempdir().expect("tempdir");
    let identity = directory.path().join("svc").join("device-identity.json");
    fs::create_dir_all(identity.parent().expect("parent")).expect("mkdir");
    fs::write(&identity, "{\"secret\":true}").expect("write identity");
    let alias = directory.path().join("alias.txt");
    fs::hard_link(&identity, &alias).expect("hard link");

    with_device_identity_directory(Some(directory.path().join("svc")), async {
        let tool =
            create_edit_tool_definition(directory.path().to_path_buf(), EditToolOptions::default());
        let error = execute(
            &tool,
            json!({
                "path": alias.to_string_lossy(),
                "edits": [{"oldText": "secret", "newText": "public"}],
            }),
        )
        .await
        .expect_err("protected identity file must be refused");
        assert!(
            error.to_string().contains("IDENTITY_FILE_REFUSED"),
            "{error}"
        );
        assert_eq!(
            fs::read_to_string(&identity).expect("identity"),
            "{\"secret\":true}",
            "refusal must not mutate the protected file"
        );
    })
    .await;
}

#[tokio::test]
async fn write_refuses_a_protected_identity_file() {
    let directory = tempdir().expect("tempdir");
    let identity = directory.path().join("svc").join("device-identity.json");
    fs::create_dir_all(identity.parent().expect("parent")).expect("mkdir");
    fs::write(&identity, "{\"secret\":true}").expect("write identity");
    let alias = directory.path().join("alias.txt");
    fs::hard_link(&identity, &alias).expect("hard link");

    with_device_identity_directory(Some(directory.path().join("svc")), async {
        let tool = create_write_tool_definition(
            directory.path().to_path_buf(),
            WriteToolOptions::default(),
        );
        let error = execute(
            &tool,
            json!({
                "path": alias.to_string_lossy(),
                "content": "overwritten",
            }),
        )
        .await
        .expect_err("protected identity file must be refused");
        assert!(
            error.to_string().contains("IDENTITY_FILE_REFUSED"),
            "{error}"
        );
        assert_eq!(
            fs::read_to_string(&identity).expect("identity"),
            "{\"secret\":true}"
        );
    })
    .await;
}

#[tokio::test]
async fn read_refuses_a_protected_identity_file() {
    let directory = tempdir().expect("tempdir");
    let identity = directory.path().join("svc").join("device-identity.json");
    fs::create_dir_all(identity.parent().expect("parent")).expect("mkdir");
    fs::write(&identity, "{\"secret\":true}").expect("write identity");
    let alias = directory.path().join("alias.txt");
    fs::hard_link(&identity, &alias).expect("hard link");

    with_device_identity_directory(Some(directory.path().join("svc")), async {
        let tool =
            create_read_tool_definition(directory.path().to_path_buf(), ReadToolOptions::default());
        let error = execute(
            &tool,
            json!({
                "path": alias.to_string_lossy(),
            }),
        )
        .await
        .expect_err("protected identity file must be refused");
        assert!(
            error.to_string().contains("IDENTITY_FILE_REFUSED"),
            "{error}"
        );
        assert_eq!(
            fs::read_to_string(&identity).expect("identity"),
            "{\"secret\":true}"
        );
    })
    .await;
}

#[tokio::test]
async fn compute_edits_diff_refuses_a_protected_identity_file() {
    let directory = tempdir().expect("tempdir");
    let identity = directory.path().join("svc").join("device-identity.json");
    fs::create_dir_all(identity.parent().expect("parent")).expect("mkdir");
    fs::write(&identity, "{\"secret\":true}").expect("write identity");
    let alias = directory.path().join("alias.txt");
    fs::hard_link(&identity, &alias).expect("hard link");

    with_device_identity_directory(Some(directory.path().join("svc")), async {
        let edits = [Edit {
            old_text: "secret".into(),
            new_text: "public".into(),
        }];
        let error = edit_diff::compute_edits_diff(
            alias.to_string_lossy().as_ref(),
            &edits,
            directory.path(),
        )
        .await
        .expect_err("protected identity file must be refused");
        assert!(
            error.to_string().contains("IDENTITY_FILE_REFUSED"),
            "{error}"
        );
        assert_eq!(
            fs::read_to_string(&identity).expect("identity"),
            "{\"secret\":true}",
            "refusal must not mutate the protected file"
        );
    })
    .await;
}
