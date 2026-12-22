// senpi#7528 (ledger row 22): the same protected device-identity file is refused on every tool edge that
// touches the filesystem, not only on the machine-level local file ops.
// senpi#7528: grep refuses protected identity roots/directories and skips them under a broader parent.

use maho_machine_ops::with_device_identity_directory;
use maho_tools::definition::{AbortSignal, ToolCall, ToolDefinition, ToolError, ToolResult};
use maho_tools::edit::{EditToolOptions, create_edit_tool_definition};
use maho_tools::edit_diff::{self, Edit};
use maho_tools::grep::{GrepToolOptions, create_grep_tool_definition};
use maho_tools::read::{ReadToolOptions, create_read_tool_definition};
use maho_tools::write::{WriteToolOptions, create_write_tool_definition};
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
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

async fn run(tool: &ToolDefinition, params: Value) -> Result<ToolResult, ToolError> {
    (tool.execute)(ToolCall {
        id: "call-1",
        params,
        signal: AbortSignal::default(),
        on_update: None,
        context: None,
    })
    .await
}

const IDENTITY_TEXT: &str = "{\"privateKey\":\"device-secret-key-material\"}\n";

fn identity_root() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    let directory = tempfile::tempdir().expect("tempdir");
    let root = directory.path().canonicalize().expect("canonical root");
    let service = root.join("svc");
    std::fs::create_dir_all(&service).expect("create service dir");
    let identity = service.join("device-identity.json");
    std::fs::write(&identity, IDENTITY_TEXT).expect("write identity");
    std::fs::hard_link(&identity, root.join("alias.txt")).expect("hard link alias");
    (directory, root, service, identity)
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

#[tokio::test]
async fn grep_refuses_an_identity_root_and_its_directory() {
    let (_directory, root, service, identity) = identity_root();
    let grep = create_grep_tool_definition(root, GrepToolOptions::default());

    let (file, dir) = with_device_identity_directory(Some(service.clone()), async {
        (
            run(&grep, json!({"pattern": "device", "path": "alias.txt"})).await,
            run(&grep, json!({"pattern": "device", "path": "svc"})).await,
        )
    })
    .await;

    assert_eq!(
        file.expect_err("an identity alias is refused").to_string(),
        format!("IDENTITY_FILE_REFUSED {}", identity.display())
    );
    assert_eq!(
        dir.expect_err("an identity directory is refused")
            .to_string(),
        format!("IDENTITY_FILE_REFUSED {}", service.display())
    );
}

#[tokio::test]
async fn grep_over_a_parent_skips_the_identity_directory_and_its_aliases() {
    // Given: the identity (inside svc/) and its hard link alias.txt both hold the word, as does a normal file
    let (_directory, root, service, _identity) = identity_root();
    std::fs::write(root.join("plain.txt"), "device in a normal file\n").expect("write plain");
    let grep = create_grep_tool_definition(root.clone(), GrepToolOptions::default());

    // When (native engine)
    let outcome = with_device_identity_directory(
        Some(service.clone()),
        run(&grep, json!({"pattern": "device", "path": "."})),
    )
    .await;

    // Then: the normal file matches and nothing comes from the identity or its alias
    let text = serde_json::to_string(&outcome.expect("grep over the parent succeeds").content)
        .expect("json");
    assert!(text.contains("plain.txt"), "{text}");
    assert!(!text.contains("device-identity"), "{text}");
    assert!(!text.contains("svc"), "{text}");
    assert!(!text.contains("alias.txt"), "{text}");

    // Also verify the rg engine path directly when ripgrep is available on this runner.
    let rg_outcome = with_device_identity_directory(
        Some(service),
        maho_tools::grep::rg_engine::search(
            maho_tools::grep::engine::GrepEngineRequest {
                pattern: "device".to_owned(),
                paths: vec![root.to_string_lossy().into_owned()],
                cwd: root.to_string_lossy().into_owned(),
                ..Default::default()
            },
            &AbortSignal::default(),
        ),
    )
    .await;
    if let Ok(rg_outcome) = rg_outcome {
        let matched_paths: Vec<&str> = rg_outcome
            .matches
            .iter()
            .map(|row| row.path.as_str())
            .collect();
        assert_eq!(matched_paths, vec!["plain.txt"]);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn native_grep_skips_a_hard_link_to_a_non_utf8_identity_rotation() {
    use std::os::unix::ffi::OsStringExt;

    let (_directory, root, service, _identity) = identity_root();
    let rotation = service.join(std::ffi::OsString::from_vec(
        b"device-identity.json.tmp.\xff".to_vec(),
    ));
    std::fs::write(&rotation, "device secret\n").expect("write rotation");
    std::fs::hard_link(&rotation, root.join("rotation-alias.txt")).expect("link rotation");
    std::fs::write(root.join("plain.txt"), "device visible\n").expect("write plain");
    let grep = create_grep_tool_definition(root, GrepToolOptions::default());
    let outcome = with_device_identity_directory(
        Some(service),
        run(&grep, json!({"pattern": "device", "path": "."})),
    )
    .await
    .expect("search visible files");
    let text = serde_json::to_string(&outcome.content).expect("json");
    assert!(text.contains("plain.txt"), "{text}");
    assert!(!text.contains("rotation-alias.txt"), "{text}");
    assert!(!text.contains("device secret"), "{text}");
}
