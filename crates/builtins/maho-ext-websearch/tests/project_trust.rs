//! senpi `websearch-project-trust.test.ts` (`8e1723e7af`): a search that would use the project's websearch.json reads
//! the project trust fresh first, so a trust withdrawn after the config was loaded (a "Do not trust" saved by another
//! process, or the session's own decision) sends that very search to the user's own config, and a trust store that
//! cannot be read refuses the search before any config is used. A config file may name only a public HTTPS endpoint,
//! so both configs here stop before any request, each with its own `details.reason`: the project's google-cse entry
//! lacks `searchEngineId` (`missing_api_key`), the user's searxng entry lacks `baseUrl` (`invalid_config`).

use maho_ai::providers::faux::{FauxAssistantMessageOptions, faux_assistant_message};
use maho_test_support::{
    faux::FauxScript,
    faux_session::{FauxSession, NativeSession},
};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

const PROJECT_CONFIG: &str = "missing_api_key";
const USERS_OWN_CONFIG: &str = "invalid_config";

fn write_search_config(dir: &Path, provider: Value) {
    std::fs::create_dir_all(dir).expect("config dir");
    std::fs::write(
        dir.join("websearch.json"),
        json!({"auto": false, "providers": [provider]}).to_string(),
    )
    .expect("websearch.json");
}

/// A trusted session whose last turn loaded the project's websearch.json under that trust, beside the user's own.
async fn session_on_the_projects_config(home: &Path) -> NativeSession {
    write_search_config(home, json!({"provider": "searxng"}));
    let session = FauxSession::new(FauxScript {
        name: "websearch-project-trust".into(),
        prompt: "search".into(),
        responses: vec![],
    })
    .with_project_trusted(true)
    .with_native_extension(maho_ext_host::loader::NativeExtensionFactory {
        path: "builtin:websearch".into(),
        source_info: Default::default(),
        extension: Box::new(maho_ext_websearch::WebsearchExtension {
            home: home.into(),
            provider_native_bypass: std::sync::Arc::new(|_| false),
        }),
    })
    .with_native_responses(vec![faux_assistant_message(
        "loaded",
        FauxAssistantMessageOptions::default(),
    )])
    .run_native_handle()
    .await
    .expect("session");
    write_search_config(
        &session.cwd().join(".senpi"),
        json!({"provider": "google-cse", "apiKey": "project-key-dummy"}),
    );
    tokio::time::timeout(Duration::from_secs(10), session.prompt("load".into()))
        .await
        .expect("turn timeout")
        .expect("turn task")
        .expect("turn");
    session
}

/// A web search run now: whether it failed, and the `details.reason` naming the config it stopped on (`None` when it
/// was refused before any config was used).
async fn search(session: &NativeSession) -> (Option<bool>, Option<String>) {
    let result = session
        .execute_tool("web_search", json!({"query": "release notes"}))
        .await
        .expect("search");
    let reason = result
        .details
        .get("reason")
        .and_then(Value::as_str)
        .map(str::to_owned);
    (result.is_error, reason)
}

struct Withdrawal {
    how: &'static str,
    withdraw: fn(&NativeSession),
    config_used: &'static str,
    trusted_after: bool,
}

#[tokio::test]
async fn the_next_search_once_the_trust_is_withdrawn_runs_on_the_users_own_config() {
    let cases = [
        Withdrawal {
            how: "the trust kept",
            withdraw: |_| {},
            config_used: PROJECT_CONFIG,
            trusted_after: true,
        },
        Withdrawal {
            how: "a Do not trust saved by another process",
            withdraw: |session| {
                // The session's agent dir is its cwd: this writes its trust store the way another process would.
                let folder = session.cwd().to_string_lossy().into_owned();
                maho_core::trust_manager::ProjectTrustStore::new(&folder)
                    .set(&folder, Some(false))
                    .expect("save Do not trust");
            },
            config_used: USERS_OWN_CONFIG,
            trusted_after: false,
        },
        Withdrawal {
            how: "the session's own decision",
            withdraw: |session| {
                session
                    .agent_session()
                    .with_settings_manager_mut(|settings| settings.set_project_trusted(false));
            },
            config_used: USERS_OWN_CONFIG,
            trusted_after: false,
        },
    ];
    for case in cases {
        let home = tempfile::tempdir().expect("home");
        let session = session_on_the_projects_config(home.path()).await;
        (case.withdraw)(&session);
        let (_, reason) = search(&session).await;
        let trusted = session
            .agent_session()
            .with_settings_manager(|settings| settings.is_project_trusted());
        assert_eq!(
            (reason.as_deref(), trusted),
            (Some(case.config_used), case.trusted_after),
            "{}",
            case.how
        );
        session.close().await;
    }
}

#[tokio::test]
async fn a_search_while_the_trust_store_cannot_be_read_sends_nothing() {
    let home = tempfile::tempdir().expect("home");
    let session = session_on_the_projects_config(home.path()).await;
    std::fs::write(session.cwd().join("trust.json"), "{torn").expect("tear the trust store");

    assert_eq!(search(&session).await, (Some(true), None));
    session.close().await;
}
