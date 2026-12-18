//! The language-server formatting path against maho-lsp's `tests/fixtures/fake_lsp.py` (requires
//! Python 3 on `PATH`; fails without it): a formatter edit outside the document is not applied.
use maho_format::lsp::{LspAnswer, LspFormat, LspPoolFormatter};
use maho_lsp::client::ClientTimings;
use maho_lsp::config::{ConfigPaths, ServerLookup, find_server_for_extension};
use maho_lsp::tools::{LspTools, find_workspace_root};
use maho_lsp::{LspManager, LspManagerOptions};
use std::path::{Path, PathBuf};

// Windows names the interpreter `python.exe`, or `python3.exe` via the launcher.
#[cfg(windows)]
const PYTHON_NAMES: &[&str] = &["python3.exe", "python.exe"];
#[cfg(not(windows))]
const PYTHON_NAMES: &[&str] = &["python3"];

fn python() -> PathBuf {
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .flat_map(|dir| PYTHON_NAMES.iter().map(move |name| dir.join(name)))
        .find(|candidate| candidate.is_file())
        .expect("a Python 3 interpreter must be on PATH to run the fake language server")
}

fn fixture() -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../maho-lsp/tests/fixtures/fake_lsp.py")
        .display()
        .to_string()
}

#[tokio::test]
async fn out_of_range_formatter_edits_leave_the_file_unchanged() {
    let python = python();
    let dir = tempfile::tempdir().expect("workspace");
    let cwd = dir.path().canonicalize().expect("canonical cwd");
    std::fs::write(cwd.join(".git"), "").expect("marker");
    let config = cwd.join("lsp-client.json");
    let entry = serde_json::json!({"lsp": {"fake": {"command": [python.display().to_string(), fixture()], "extensions": [".zig"], "initTimeoutMs": 20000}}});
    std::fs::write(&config, entry.to_string()).expect("config");
    let tools = LspTools::new(
        LspManager::new(LspManagerOptions {
            timings: ClientTimings::immediate(),
            ..LspManagerOptions::default()
        }),
        // A project file cannot name a server command, so the fake server is a user-level entry.
        ConfigPaths {
            project: vec![],
            user: vec![config],
        },
    );
    let good = cwd.join("good.zig");
    let bad = cwd.join("bad.zig");
    std::fs::write(&good, "abc\n").expect("good");
    std::fs::write(&bad, "BADFMT\n").expect("bad");

    // Formatting only uses a server that is already running: start it first.
    let ServerLookup::Found(server) =
        find_server_for_extension(&tools.config, ".zig", &cwd, Some(&cwd))
    else {
        panic!("fake server must be configured");
    };
    let root = find_workspace_root(&good);
    tools
        .manager
        .get_client(&root, &server)
        .await
        .expect("server starts");
    tools.manager.release_client(&root, &server);

    let formatter = LspPoolFormatter {
        tools: tools.clone(),
    };
    assert_eq!(
        formatter.format(&cwd, &bad, true).await,
        LspAnswer::Other,
        "an edit outside the document must not be applied"
    );
    assert_eq!(std::fs::read_to_string(&bad).expect("bad"), "BADFMT\n");

    // The running server was resolved for the trusted project: an untrusted request neither uses
    // it nor cold-starts a server of its own.
    assert_eq!(
        formatter.format(&cwd, &good, false).await,
        LspAnswer::Unavailable
    );
    assert_eq!(std::fs::read_to_string(&good).expect("good"), "abc\n");
    assert_eq!(tools.manager.client_count(), 1);

    assert_eq!(
        formatter.format(&cwd, &good, true).await,
        LspAnswer::Formatted {
            added: 1,
            removed: 0
        }
    );
    assert_eq!(
        std::fs::read_to_string(&good).expect("good"),
        "ABC\n// formatted\n"
    );
    tools.manager.stop_all().await;
}
