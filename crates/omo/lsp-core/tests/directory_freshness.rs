//! Translation of `tools/directory-freshness.integration.test.ts` plus single-file unconfirmed
//! diagnostics regression coverage (#9271 / a01f0dad7e).

use crate::support::controlled_clock::within;
use crate::support::typescript_projects::TypescriptProjects;
use crate::support::typescript_projects::context_for;
use crate::support::typescript_projects::install_typescript;
use crate::support::typescript_projects::path_string;
use lsp_core::abort::AbortSignal;
use lsp_core::lsp::client::LspClient;
use lsp_core::lsp::client::LspClientOptions;
use lsp_core::lsp::client::LspDiagnosticsResult;
use lsp_core::lsp::errors::LspError;
use lsp_core::lsp::manager::ClientFactory;
use lsp_core::lsp::manager::ClientFuture;
use lsp_core::lsp::manager::LspManager;
use lsp_core::lsp::manager::LspManagerOptions;
use lsp_core::lsp::manager::ManagedLspClient;
use lsp_core::lsp::manager::SharedClient;
use lsp_core::lsp::types::ResolvedServer;
use lsp_core::request_context::scope_request_context;
use lsp_core::tools::execute_lsp_diagnostics_with_manager;
use pretty_assertions::assert_eq;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;

const FRESHNESS_TIMEOUT_MS: u64 = 300;

/// Routes the diagnostics tool back to the same warm client the fixture started, without touching
/// the process-wide default manager.
struct WarmClient {
    client: Arc<LspClient>,
}

impl ManagedLspClient for WarmClient {
    fn start(&self) -> ClientFuture<'_, Result<(), LspError>> {
        Box::pin(async { Ok(()) })
    }

    fn initialize(&self) -> ClientFuture<'_, Result<(), LspError>> {
        Box::pin(async { Ok(()) })
    }

    fn stop(&self) -> ClientFuture<'_, ()> {
        Box::pin(async {})
    }

    fn is_alive(&self) -> bool {
        true
    }

    fn command(&self) -> Vec<String> {
        self.client.command()
    }

    fn diagnostics<'a>(
        &'a self,
        file_path: &'a str,
        signal: Option<&'a AbortSignal>,
    ) -> ClientFuture<'a, Result<LspDiagnosticsResult, LspError>> {
        Box::pin(async move { self.client.diagnostics(file_path, signal).await })
    }
}

fn fixture_options() -> LspClientOptions {
    LspClientOptions {
        diagnostics_freshness_timeout_ms: Some(FRESHNESS_TIMEOUT_MS),
        ..LspClientOptions::default()
    }
}

fn manager_for(client: &Arc<LspClient>) -> Arc<LspManager> {
    let warm = Arc::new(WarmClient {
        client: Arc::clone(client),
    });
    let factory: ClientFactory =
        Arc::new(
            move |_root: &str, _server: &ResolvedServer| Ok(Arc::clone(&warm) as SharedClient),
        );
    LspManager::new(LspManagerOptions {
        client_factory: Some(factory),
        reaper_interval_ms: Some(3_600_000),
        ..LspManagerOptions::default()
    })
}

fn diagnostics_args(target_path: &str) -> Map<String, Value> {
    Map::from_iter([
        ("filePath".to_string(), json!(target_path)),
        ("severity".to_string(), json!("all")),
    ])
}

struct WarmFixture {
    _projects: TypescriptProjects,
    workspace: PathBuf,
    directory: PathBuf,
    file: PathBuf,
    file_path: String,
    client: Arc<LspClient>,
    manager: Arc<LspManager>,
}

async fn setup_warm_push_only_fixture(previous_messages: &[&str]) -> WarmFixture {
    let mut projects = TypescriptProjects::new("lsp-directory-freshness-");
    let workspace = projects.make_project();
    let directory = workspace.join("src");
    std::fs::create_dir(&directory).expect("create src");
    let file = directory.join("edited.ts");
    std::fs::write(&file, "const before = 1\n").expect("write edited.ts");
    let scenario = json!({
        "publishDiagnostics": [{
            "trigger": "didOpen", "version": 1,
            "diagnostics": previous_messages.iter().map(|message| json!({
                "range": {
                    "start": { "line": 0, "character": 0 },
                    "end": { "line": 0, "character": 1 },
                },
                "message": message,
            })).collect::<Vec<_>>(),
        }],
    });
    let scenario_path = workspace.join("scenario.json");
    std::fs::write(&scenario_path, scenario.to_string()).expect("write scenario");
    let events = workspace.join("events.jsonl");
    std::fs::write(&events, "").expect("write events");
    let server = ResolvedServer {
        id: "directory-freshness-fixture".to_string(),
        command: vec![
            env!("CARGO_BIN_EXE_lsp_core_workspace_edit_fixture").to_string(),
            path_string(&scenario_path),
            path_string(&events),
        ],
        extensions: vec![".ts".to_string()],
        priority: 0.0,
        env: None,
        initialization: None,
    };
    let client = Arc::new(LspClient::new(
        path_string(&workspace),
        server,
        fixture_options(),
    ));
    client.start().expect("start fixture");
    client.initialize().await.expect("initialize fixture");
    let file_path = path_string(&file);
    let first = within(
        client.diagnostics(&file_path, None),
        "the initial didOpen publish never resolved",
    )
    .await
    .expect("initial diagnostics");
    assert_eq!(first.items.len(), previous_messages.len());
    assert_eq!(first.unconfirmed, None);
    assert_eq!(first.transient_error, None);

    install_typescript(&workspace.join("node_modules"), 7);
    let manager = manager_for(&client);
    WarmFixture {
        _projects: projects,
        workspace,
        directory,
        file,
        file_path,
        client,
        manager,
    }
}

#[tokio::test]
async fn marks_a_directory_result_unconfirmed_after_an_edit_with_either_an_empty_or_a_previous_diagnostic_publish()
 {
    for previous_messages in [Vec::<&str>::new(), vec!["earlier problem"]] {
        // given: a push-only server published for didOpen and goes silent after the edit
        let fixture = setup_warm_push_only_fixture(&previous_messages).await;
        let directory_string = path_string(&fixture.directory);
        let args = diagnostics_args(&directory_string);
        std::fs::write(&fixture.file, "const after = 2\n").expect("write edited.ts");

        // when
        let result = within(
            scope_request_context(
                context_for(&fixture.workspace),
                execute_lsp_diagnostics_with_manager(
                    &args,
                    None,
                    Some(Arc::clone(&fixture.manager)),
                ),
            ),
            "the directory diagnostics never settled",
        )
        .await
        .expect("directory diagnostics");

        // then
        let output = result.first_text();
        assert!(
            output.contains(&format!("Total diagnostics: {}", previous_messages.len())),
            "{output}"
        );
        assert!(output.contains(&fixture.file_path), "{output}");
        assert!(output.contains("may not reflect"), "{output}");
        assert!(output.contains("Unconfirmed diagnostics:"), "{output}");
        if !previous_messages.is_empty() {
            assert!(output.contains("earlier problem"), "{output}");
        }
        let details = Value::Object(result.details.clone());
        assert_eq!(
            details.get("mode").and_then(Value::as_str),
            Some("directory")
        );
        let no_failures = json!([]);
        assert_eq!(details.get("fileFailures"), Some(&no_failures));
        let unconfirmed = details
            .get("unconfirmedFiles")
            .and_then(Value::as_array)
            .expect("unconfirmedFiles");
        assert_eq!(unconfirmed.len(), 1);
        assert_eq!(
            unconfirmed[0].get("file").and_then(Value::as_str),
            Some(fixture.file_path.as_str())
        );
        assert_eq!(
            unconfirmed[0].get("kind").and_then(Value::as_str),
            Some("not_republished")
        );
        assert!(
            unconfirmed[0]
                .get("message")
                .and_then(Value::as_str)
                .is_some_and(|message| message.contains("may not reflect")),
            "{}",
            unconfirmed[0]
        );

        fixture.manager.stop_all().await;
        fixture.client.stop().await;
    }
}

#[tokio::test]
async fn marks_a_single_file_result_unconfirmed_after_an_edit_with_either_an_empty_or_a_previous_diagnostic_publish()
 {
    for previous_messages in [Vec::<&str>::new(), vec!["earlier problem"]] {
        // given: a push-only server published for didOpen and goes silent after the edit
        let fixture = setup_warm_push_only_fixture(&previous_messages).await;
        let args = diagnostics_args(&fixture.file_path);
        std::fs::write(&fixture.file, "const after = 2\n").expect("write edited.ts");

        // when
        let result = within(
            scope_request_context(
                context_for(&fixture.workspace),
                execute_lsp_diagnostics_with_manager(
                    &args,
                    None,
                    Some(Arc::clone(&fixture.manager)),
                ),
            ),
            "the single-file diagnostics never settled",
        )
        .await
        .expect("single-file diagnostics");

        // then: both output text and details flag the result as unconfirmed (#9271)
        let output = result.first_text();
        assert!(output.contains("may not reflect"), "{output}");
        if previous_messages.is_empty() {
            assert!(output.contains("No diagnostics found"), "{output}");
        } else {
            assert!(output.contains("earlier problem"), "{output}");
        }
        let details = Value::Object(result.details.clone());
        assert_eq!(details.get("mode").and_then(Value::as_str), Some("file"));
        assert_eq!(
            details.get("totalDiagnostics").and_then(Value::as_u64),
            Some(u64::try_from(previous_messages.len()).expect("count fits u64"))
        );
        assert!(
            details
                .get("unconfirmed")
                .and_then(Value::as_str)
                .is_some_and(|message| message.contains("may not reflect")),
            "{details}"
        );

        fixture.manager.stop_all().await;
        fixture.client.stop().await;
    }
}
