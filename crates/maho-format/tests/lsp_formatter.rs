//! The language-server formatting path against maho-lsp's `tests/fixtures/fake_lsp.py` (requires
//! Python 3 on `PATH`; fails without it): a formatter edit outside the document is not applied, one
//! inside it is, with and without the project trust the format call now carries.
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

/// A workspace whose user-level `lsp-client.json` (in the formatter's agent dir) declares the fake
/// server, the fake server already running in the pool, and the formatter that resolves that agent
/// dir. Formatting only uses a server that is already running: start it first.
async fn workspace(cwd: &Path, python: &Path) -> (LspTools, LspPoolFormatter) {
    let entry = serde_json::json!({"lsp": {"fake": {"command": [python.display().to_string(), fixture()], "extensions": [".zig"], "initTimeoutMs": 20000}}});
    let agent_dir = cwd.join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    let config = agent_dir.join("lsp-client.json");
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
    let probe = cwd.join("probe.zig");
    std::fs::write(&probe, "abc\n").expect("probe");
    let ServerLookup::Found(server) = find_server_for_extension(&tools.config, ".zig", cwd) else {
        panic!("fake server must be configured");
    };
    let root = find_workspace_root(&probe);
    tools
        .manager
        .get_client(&root, &server)
        .await
        .expect("server starts");
    tools.manager.release_client(&root, &server.id);
    let formatter = LspPoolFormatter {
        tools: tools.clone(),
        agent_dir: Some(agent_dir),
        home: None,
    };
    (tools, formatter)
}

#[tokio::test]
async fn formatter_edits_apply_only_inside_the_document() {
    let python = python();
    let dir = tempfile::tempdir().expect("workspace");
    let cwd = dir.path().canonicalize().expect("canonical cwd");
    std::fs::write(cwd.join(".git"), "").expect("marker");
    // The project trust only decides which config files are read; the user's own entry always
    // applies, so both values must reach the same server.
    for project_trusted in [true, false] {
        let (tools, formatter) = workspace(&cwd, &python).await;
        let good = cwd.join("good.zig");
        let bad = cwd.join("bad.zig");
        std::fs::write(&good, "abc\n").expect("good");
        std::fs::write(&bad, "BADFMT\n").expect("bad");

        assert_eq!(
            formatter.format(&cwd, &bad, project_trusted).await,
            LspAnswer::Other,
            "an edit outside the document must not be applied (trusted: {project_trusted})"
        );
        assert_eq!(std::fs::read_to_string(&bad).expect("bad"), "BADFMT\n");

        assert_eq!(
            formatter.format(&cwd, &good, project_trusted).await,
            LspAnswer::Formatted {
                added: 1,
                removed: 0
            },
            "an edit inside the document is applied (trusted: {project_trusted})"
        );
        assert_eq!(
            std::fs::read_to_string(&good).expect("good"),
            "ABC\n// formatted\n"
        );
        tools.manager.stop_all().await;
    }
}
