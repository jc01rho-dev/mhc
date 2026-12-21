// senpi#7528: grep refuses protected identity roots/directories and skips them under a broader parent.

use maho_machine_ops::with_device_identity_directory;
use maho_tools::definition::{AbortSignal, ToolCall, ToolDefinition, ToolError, ToolResult};
use maho_tools::grep::{GrepToolOptions, create_grep_tool_definition};
use serde_json::{Value, json};
use std::path::PathBuf;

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
