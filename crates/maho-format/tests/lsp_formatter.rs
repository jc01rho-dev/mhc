//! The language-server formatting path against maho-lsp's `tests/fixtures/fake_lsp.py` (requires
//! Python 3 on `PATH`; fails without it): a formatter edit outside the document is not applied, one
//! inside it is, with and without the project trust the format call now carries; a project's own
//! `lsp-client.json` routes a file to a server only when the project is trusted.
use maho_format::lsp::{LspAnswer, LspFormat, LspPoolFormatter};
use maho_lsp::client::ClientTimings;
use maho_lsp::config::{ConfigPaths, ResolvedServer, ServerLookup, find_server_for_extension};
use maho_lsp::tools::{LspTools, find_workspace_root};
use maho_lsp::{LspManager, LspManagerOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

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
/// dir. Formatting only uses a server that is already running: start it first, in the pool slot of
/// `project_trusted`.
async fn workspace(
    cwd: &Path,
    python: &Path,
    project_trusted: bool,
) -> (LspTools, LspPoolFormatter) {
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
    let ServerLookup::Found(server) =
        find_server_for_extension(&tools.config, ".zig", cwd, project_trusted.then_some(cwd))
    else {
        panic!("fake server must be configured");
    };
    let root = find_workspace_root(&probe);
    tools
        .manager
        .get_client(&root, &server)
        .await
        .expect("server starts");
    tools.manager.release_client(&root, &server);
    let formatter = LspPoolFormatter {
        manager: Arc::clone(&tools.manager),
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
    // The user's own entry applies under either trust; each trust has its own pool slot.
    for project_trusted in [true, false] {
        let (tools, formatter) = workspace(&cwd, &python, project_trusted).await;
        let good = cwd.join("good.zig");
        let bad = cwd.join("bad.zig");
        std::fs::write(&good, "abc\n").expect("good");
        std::fs::write(&bad, "BADFMT\n").expect("bad");

        // The running server was resolved for the other trust: the request neither uses it nor
        // cold-starts a server of its own.
        assert_eq!(
            formatter.format(&cwd, &good, !project_trusted).await,
            LspAnswer::Unavailable,
            "a server started for another trust must not be used (trusted: {project_trusted})"
        );
        assert_eq!(std::fs::read_to_string(&good).expect("good"), "abc\n");
        assert_eq!(tools.manager.client_count(), 1);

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

/// With no user config at all, a project `.omo/lsp-client.json` that maps an extension no builtin
/// claims to the builtin `zls` (whose program the checkout ships in `node_modules/.bin`) is the
/// only thing routing the file to a running server: an untrusted project must not reach it.
#[tokio::test]
async fn only_a_trusted_projects_lsp_config_routes_a_file_to_a_server() {
    let python = python();
    let dir = tempfile::tempdir().expect("workspace");
    let cwd = dir.path().canonicalize().expect("canonical cwd");
    std::fs::write(cwd.join(".git"), "").expect("marker");
    std::fs::create_dir_all(cwd.join(".omo")).expect("config dir");
    let entry = serde_json::json!({"lsp": {"zls": {"extensions": [".fmtprobe"]}}});
    std::fs::write(cwd.join(".omo/lsp-client.json"), entry.to_string()).expect("project config");
    std::fs::create_dir_all(cwd.join("node_modules/.bin")).expect("bin dir");
    let planted = cwd.join(if cfg!(windows) {
        "node_modules/.bin/zls.cmd"
    } else {
        "node_modules/.bin/zls"
    });
    std::fs::write(&planted, "").expect("planted zls");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&planted, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    let file = cwd.join("a.fmtprobe");
    std::fs::write(&file, "abc\n").expect("file");

    // The pool already runs the fake server under the id the project config routes to.
    let manager = LspManager::new(LspManagerOptions {
        timings: ClientTimings::immediate(),
        ..LspManagerOptions::default()
    });
    let mut server = ResolvedServer::new(
        "zls",
        &[python.display().to_string().as_str(), fixture().as_str()],
        &[".fmtprobe"],
    );
    server.init_timeout = Some(Duration::from_secs(20));
    // Started in the trusted project's pool slot, the one a trusted request resolves.
    server.trusted_project = Some(cwd.clone());
    let root = find_workspace_root(&file);
    manager
        .get_client(&root, &server)
        .await
        .expect("server starts");
    manager.release_client(&root, &server);
    let formatter = LspPoolFormatter {
        manager: Arc::clone(&manager),
        agent_dir: None,
        home: None,
    };

    assert_eq!(
        formatter.format(&cwd, &file, false).await,
        LspAnswer::Unavailable,
        "an untrusted project's lsp-client.json must not route the file"
    );
    assert_eq!(std::fs::read_to_string(&file).expect("file"), "abc\n");

    assert_eq!(
        formatter.format(&cwd, &file, true).await,
        LspAnswer::Formatted {
            added: 1,
            removed: 0
        }
    );
    assert_eq!(
        std::fs::read_to_string(&file).expect("file"),
        "ABC\n// formatted\n"
    );
    manager.stop_all().await;
}
