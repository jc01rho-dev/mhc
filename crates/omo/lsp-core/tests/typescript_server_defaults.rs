//! Translation of `typescript-server-defaults.test.ts`.

use lsp_core::lsp::config_loader::ServerSource;
use lsp_core::lsp::config_loader::ServerWithSource;
use lsp_core::lsp::config_loader::get_merged_servers;
use lsp_core::lsp::server_definitions::builtin_server;
use lsp_core::request_context::LspRequestCapabilities;
use lsp_core::request_context::LspRequestContext;
use lsp_core::request_context::run_with_request_context;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;

fn lean_typescript_initialization() -> Value {
    json!({
        "tsserver": { "useSyntaxServer": "never" },
        "disableAutomaticTypingAcquisition": true,
    })
}

fn merged_typescript(project: Option<Value>, user: Option<Value>) -> ServerWithSource {
    let directory = tempfile::tempdir().expect("temp dir");
    let project_path = directory.path().join("project-lsp.json");
    let user_path = directory.path().join("user-lsp.json");
    if let Some(project) = project {
        std::fs::write(&project_path, project.to_string()).expect("write project config");
    }
    if let Some(user) = user {
        std::fs::write(&user_path, user.to_string()).expect("write user config");
    }
    let context = LspRequestContext {
        cwd: directory.path().to_string_lossy().into_owned(),
        project_config_paths: vec![project_path.to_string_lossy().into_owned()],
        user_config_path: user_path.to_string_lossy().into_owned(),
        install_decisions_path: directory
            .path()
            .join("install-decisions.json")
            .to_string_lossy()
            .into_owned(),
        capabilities: LspRequestCapabilities {
            install_decision_tool: false,
        },
    };
    let servers = run_with_request_context(context, get_merged_servers).expect("request context");
    servers
        .into_iter()
        .find(|server| server.server.id == "typescript")
        .expect("typescript server")
}

fn initialization(server: &ServerWithSource) -> Option<Value> {
    server.server.initialization.clone().map(Value::Object)
}

#[test]
fn given_the_builtin_definition_then_its_default_config_turns_off_the_syntax_server_and_automatic_typings()
 {
    let builtin = builtin_server("typescript").expect("typescript builtin");
    assert_eq!(
        builtin.initialization_map().map(Value::Object),
        Some(lean_typescript_initialization())
    );
}

#[test]
fn given_no_config_when_merging_servers_then_the_builtin_typescript_server_carries_the_defaults() {
    let server = merged_typescript(None, None);
    assert_eq!(server.source, ServerSource::Builtin);
    assert_eq!(
        initialization(&server),
        Some(lean_typescript_initialization())
    );
}

#[test]
fn given_a_user_entry_that_only_changes_priority_then_the_defaults_survive() {
    let server = merged_typescript(
        None,
        Some(json!({ "lsp": { "typescript": { "priority": 5 } } })),
    );
    assert_eq!(server.source, ServerSource::User);
    assert_eq!(
        initialization(&server),
        Some(lean_typescript_initialization())
    );
}

#[test]
fn given_a_project_entry_with_its_own_initialization_then_its_keys_win_over_the_defaults() {
    let server = merged_typescript(
        Some(
            json!({ "lsp": { "typescript": { "initialization": { "tsserver": { "useSyntaxServer": "auto" }, "hostInfo": "x" } } } }),
        ),
        None,
    );
    assert_eq!(server.source, ServerSource::Project);
    assert_eq!(
        initialization(&server),
        Some(json!({
            "tsserver": { "useSyntaxServer": "auto" },
            "disableAutomaticTypingAcquisition": true,
            "hostInfo": "x",
        }))
    );
}

// omo #11762: an entry that sets another tsserver option merges it into the builtin object, so the
// syntax server stays off.
#[test]
fn given_a_user_entry_that_sets_another_tsserver_option_then_the_syntax_server_stays_off() {
    let configured = json!({ "tsserver": { "path": "/opt/typescript/lib/tsserver.js" } });
    let server = merged_typescript(
        None,
        Some(json!({ "lsp": { "typescript": { "initialization": configured.clone() } } })),
    );
    assert_eq!(
        initialization(&server),
        Some(json!({
            "tsserver": {
                "useSyntaxServer": "never",
                "path": "/opt/typescript/lib/tsserver.js",
            },
            "disableAutomaticTypingAcquisition": true,
        }))
    );
    assert_eq!(
        server.configured_initialization.map(Value::Object),
        Some(configured)
    );
}

#[test]
fn given_a_project_entry_that_sets_another_tsserver_option_then_the_syntax_server_stays_off() {
    let server = merged_typescript(
        Some(
            json!({ "lsp": { "typescript": { "initialization": { "tsserver": { "logVerbosity": "verbose" } } } } }),
        ),
        None,
    );
    assert_eq!(
        initialization(&server),
        Some(json!({
            "tsserver": { "useSyntaxServer": "never", "logVerbosity": "verbose" },
            "disableAutomaticTypingAcquisition": true,
        }))
    );
}

#[test]
fn given_a_user_entry_that_sets_the_syntax_server_itself_then_its_value_wins_next_to_its_other_options()
 {
    let server = merged_typescript(
        None,
        Some(
            json!({ "lsp": { "typescript": { "initialization": { "tsserver": { "useSyntaxServer": "auto", "path": "/opt/ts.js" } } } } }),
        ),
    );
    assert_eq!(
        initialization(&server),
        Some(json!({
            "tsserver": { "useSyntaxServer": "auto", "path": "/opt/ts.js" },
            "disableAutomaticTypingAcquisition": true,
        }))
    );
}

#[test]
fn given_a_user_entry_whose_tsserver_is_null_or_an_array_then_it_replaces_the_builtin_object_whole()
{
    for tsserver in [Value::Null, json!(["custom"])] {
        let server = merged_typescript(
            None,
            Some(
                json!({ "lsp": { "typescript": { "initialization": { "tsserver": tsserver } } } }),
            ),
        );
        assert_eq!(
            initialization(&server),
            Some(json!({
                "tsserver": tsserver.clone(),
                "disableAutomaticTypingAcquisition": true,
            }))
        );
    }
}

/// The TS case also asserts no prototype is polluted; a `serde_json::Map` has no prototype, so the
/// key only has to stay data and the builtin `useSyntaxServer` survives the merge.
#[test]
fn given_a_project_entry_with_a_proto_option_then_the_key_stays_data_and_the_defaults_survive() {
    let server = merged_typescript(
        Some(
            json!({ "lsp": { "typescript": { "initialization": { "__proto__": { "polluted": true }, "tsserver": { "__proto__": { "polluted": true } } } } } }),
        ),
        None,
    );
    let merged = initialization(&server).expect("initialization");
    assert_eq!(merged.get("__proto__"), Some(&json!({ "polluted": true })));
    assert_eq!(
        merged["tsserver"].get("useSyntaxServer"),
        Some(&json!("never"))
    );
}

#[test]
fn given_a_user_entry_with_only_a_custom_command_then_no_builtin_defaults_are_injected() {
    let server = merged_typescript(
        None,
        Some(json!({ "lsp": { "typescript": { "command": ["vtsls", "--stdio"] } } })),
    );
    assert_eq!(
        server.server.command,
        vec!["vtsls".to_string(), "--stdio".to_string()]
    );
    assert_eq!(initialization(&server), None);
}

#[test]
fn given_a_user_entry_with_a_custom_command_then_no_builtin_defaults_are_injected() {
    let server = merged_typescript(
        None,
        Some(
            json!({ "lsp": { "typescript": { "command": ["custom-ts-ls", "--stdio"], "extensions": [".ts"] } } }),
        ),
    );
    assert_eq!(
        server.server.command,
        vec!["custom-ts-ls".to_string(), "--stdio".to_string()]
    );
    assert_eq!(initialization(&server), None);
}
