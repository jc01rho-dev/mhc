use maho_core::{
    model_runtime::{CreateModelRuntimeOptions, ModelRuntime},
    sdk::{CreateAgentSessionOptions, NoToolsMode, create_agent_session},
    session_manager::SessionManager,
    settings_manager::{InMemorySettingsStorage, SettingsManager},
};
use maho_rpc::connection_handler::RpcConnectionHandler;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct PromptOAuth {
    started: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl maho_ai::auth::types::OAuthAuth for PromptOAuth {
    fn name(&self) -> &str {
        "RPC Prompt Fixture"
    }
    async fn login(
        &self,
        interaction: &maho_ai::auth::types::ProviderAuthInteraction,
    ) -> anyhow::Result<maho_ai::auth::types::OAuthCredential> {
        interaction.notify(maho_ai::auth::types::AuthEvent::AuthUrl {
            url: "https://auth.fixture.test/start".into(),
            instructions: None,
        });
        self.started.store(true, Ordering::SeqCst);
        let answer = interaction
            .prompt(maho_ai::auth::types::AuthPrompt {
                kind: maho_ai::auth::types::AuthPromptKind::Text {
                    message: "Fixture code".into(),
                    placeholder: Some("code".into()),
                },
                signal: None,
            })
            .await?;
        interaction.signal.throw_if_aborted()?;
        Ok(maho_ai::auth::types::OAuthCredential::new(
            answer,
            "fixture-refresh",
            10_000.0,
        ))
    }
    async fn refresh(
        &self,
        credential: &maho_ai::auth::types::OAuthCredential,
        _signal: &maho_ai::utils::abort::AbortSignal,
    ) -> anyhow::Result<maho_ai::auth::types::OAuthCredential> {
        Ok(credential.clone())
    }
    async fn to_auth(
        &self,
        credential: &maho_ai::auth::types::OAuthCredential,
    ) -> anyhow::Result<maho_ai::auth::types::ModelAuth> {
        Ok(maho_ai::auth::types::ModelAuth {
            api_key: Some(credential.access.clone()),
            ..Default::default()
        })
    }
}

async fn make_session(root: &std::path::Path) -> maho_core::agent_session::AgentSession {
    let cwd = root.to_string_lossy().into_owned();
    let manager = SessionManager::create(
        &cwd,
        Some(root.join("sessions").to_str().expect("directory")),
        None,
    );
    let provider =
        maho_ai::providers::faux::faux_provider(Default::default()).expect("valid faux provider");
    let model = provider.get_model(Some("faux-1")).expect("model");
    let runtime = ModelRuntime::create_sync(CreateModelRuntimeOptions {
        providers: Some(vec![provider.provider]),
        ..Default::default()
    })
    .expect("valid model runtime");
    create_agent_session(CreateAgentSessionOptions {
        cwd: Some(cwd.clone()),
        agent_dir: Some(cwd),
        model_runtime: Some(runtime),
        model: Some(model),
        session_manager: Some(manager),
        settings_manager: Some(SettingsManager::from_storage(
            Box::new(InMemorySettingsStorage::default()),
            false,
        )),
        no_tools: Some(NoToolsMode::All),
        auto_title_sessions: Some(false),
        ..Default::default()
    })
    .await
    .expect("session")
    .session
}

async fn send(handler: &RpcConnectionHandler, command: Value) -> Value {
    let response = handler
        .handle_input_line(&command.to_string())
        .await
        .expect("dispatch")
        .expect("response");
    serde_json::from_str(&response).expect("JSON response")
}

#[tokio::test]
async fn api_key_login_logout_and_unmatched_cancel_follow_rpc_contract() {
    let temp = tempfile::tempdir().expect("root");
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let session = make_session(temp.path()).await;
    let handler = RpcConnectionHandler::create(
        session,
        Arc::new(move |event| {
            let _ = event_tx.send(event);
        }),
        Vec::new(),
    )
    .await;
    let response = send(
        &handler,
        json!({"id":"providers","type":"get_auth_providers"}),
    )
    .await;
    assert_eq!(response["success"], true);
    assert!(response["data"]["providers"].is_array());
    let response = send(
        &handler,
        json!({"id":"key","type":"login_api_key","provider":"faux","key":"fixture-secret"}),
    )
    .await;
    assert_eq!(response["success"], true);
    let providers = send(
        &handler,
        json!({"id":"providers-after-login","type":"get_auth_providers"}),
    )
    .await;
    assert!(
        providers["data"]["providers"]
            .as_array()
            .expect("providers")
            .iter()
            .any(|provider| provider["id"] == "faux" && provider["status"]["configured"] == true)
    );
    let response = send(
        &handler,
        json!({"id":"cancel","type":"login_cancel","provider":"faux"}),
    )
    .await;
    assert_eq!(response["success"], true);
    let response = send(
        &handler,
        json!({"id":"logout","type":"logout","provider":"faux"}),
    )
    .await;
    assert_eq!(response["success"], true);
    let event = event_rx
        .try_recv()
        .expect("logout emits auth_accounts_changed");
    assert_eq!(event["type"], "auth_accounts_changed");
    assert_eq!(event["provider"], "faux");
    handler.dispose().await;
}

#[tokio::test]
async fn login_cancel_closes_prompt_and_emits_one_terminal_event() {
    let temp = tempfile::tempdir().expect("root");
    let session = make_session(temp.path()).await;
    let started = Arc::new(AtomicBool::new(false));
    session
        .model_registry()
        .auth_storage
        .register_oauth_provider(
            "rpc-prompt-fixture",
            Arc::new(PromptOAuth {
                started: started.clone(),
            }),
        );
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let handler = RpcConnectionHandler::create(
        session,
        Arc::new(move |event| {
            let _ = event_tx.send(event);
        }),
        Vec::new(),
    )
    .await;
    let response = send(
        &handler,
        json!({"id":"start","type":"login_start","provider":"rpc-prompt-fixture"}),
    )
    .await;
    assert_eq!(response["success"], true);
    let mut auth_url = false;
    let prompt_event = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let event = event_rx.recv().await.expect("RPC event stream");
            if event["type"] == "auth_login_url" {
                auth_url = event["url"] == "https://auth.fixture.test/start";
            }
            if event["method"] == "input" {
                break event;
            }
        }
    })
    .await
    .expect("auth URL and prompt events");
    assert!(
        started.load(Ordering::SeqCst),
        "provider login reached prompt"
    );
    assert!(auth_url);
    let prompt_id = prompt_event["id"]
        .as_str()
        .expect("prompt request id")
        .to_owned();
    let cancel = send(
        &handler,
        json!({"id":"cancel","type":"login_cancel","provider":"rpc-prompt-fixture"}),
    )
    .await;
    assert_eq!(cancel["success"], true);
    let mut terminal_count = 0;
    let end = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let event = event_rx.recv().await.expect("RPC event stream");
            if event["type"] == "auth_login_end" {
                terminal_count += 1;
                break event;
            }
        }
    })
    .await
    .expect("terminal auth event");
    assert_eq!(end["success"], false);
    assert_eq!(end["provider"], "rpc-prompt-fixture");
    assert_eq!(terminal_count, 1);
    let response = handler
        .handle_input_line(
            &json!({"type":"extension_ui_response","id":prompt_id,"cancelled":true}).to_string(),
        )
        .await
        .expect("prompt cancellation");
    assert!(response.is_none());
    handler.dispose().await;
}

#[tokio::test]
async fn login_start_prompt_response_emits_exact_url_and_success_events() {
    let temp = tempfile::tempdir().expect("root");
    let session = make_session(temp.path()).await;
    let started = Arc::new(AtomicBool::new(false));
    session
        .model_registry()
        .auth_storage
        .register_oauth_provider(
            "rpc-prompt-fixture",
            Arc::new(PromptOAuth {
                started: started.clone(),
            }),
        );
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let handler = RpcConnectionHandler::create(
        session,
        Arc::new(move |event| {
            let _ = event_tx.send(event);
        }),
        Vec::new(),
    )
    .await;
    let response = send(
        &handler,
        json!({"id":"start-success","type":"login_start","provider":"rpc-prompt-fixture"}),
    )
    .await;
    assert_eq!(response["success"], true);
    let mut saw_auth_url = false;
    let prompt = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let event = event_rx.recv().await.expect("RPC event stream");
            if event == json!({"type":"auth_login_url","provider":"rpc-prompt-fixture","url":"https://auth.fixture.test/start"}) { saw_auth_url = true; }
            if event["method"] == "input" { break event; }
        }
    }).await.expect("login URL and prompt events");
    assert!(saw_auth_url);
    assert!(started.load(Ordering::SeqCst));
    let prompt_id = prompt["id"].as_str().expect("prompt request id");
    assert!(
        handler
            .handle_input_line(
                &json!({"type":"extension_ui_response","id":prompt_id,"value":"fixture-code"})
                    .to_string()
            )
            .await
            .expect("answer prompt")
            .is_none()
    );
    let end = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let event = event_rx.recv().await.expect("RPC event stream");
            if event["type"] == "auth_login_end" {
                break event;
            }
        }
    })
    .await
    .expect("terminal auth event");
    assert_eq!(
        end,
        json!({"type":"auth_login_end","provider":"rpc-prompt-fixture","success":true})
    );
    handler.dispose().await;
}

/// senpi#7900 (host-session-accounts.test.ts): an `account_remove` refused before anything changed carries its
/// `errorCode`.
#[tokio::test]
async fn account_remove_refusals_carry_their_error_code() {
    let temp = tempfile::tempdir().expect("root");
    let session = make_session(temp.path()).await;
    let handler = RpcConnectionHandler::create(session, Arc::new(|_| {}), Vec::new()).await;
    let response = send(
        &handler,
        json!({"id":"remove","type":"account_remove","provider":"faux","name":"ghost"}),
    )
    .await;
    assert_eq!(response["success"], false);
    assert_eq!(response["errorCode"], "account_not_found");
    assert_eq!(response["error"], "Provider account not found: ghost");
    handler.dispose().await;
}

/// senpi#7912 (host-session-accounts.test.ts, account-remove-next.test.ts): `account_remove` names the account that
/// takes over the session's next turn - the pin while several remain, the one account left once the stream no
/// longer rotates - and `null` after the last one is gone.
#[tokio::test]
async fn account_remove_names_the_account_that_takes_over() {
    let temp = tempfile::tempdir().expect("root");
    let session = make_session(temp.path()).await;
    session
        .model_registry()
        .auth_storage
        .set(
            "faux",
            Some(json!({
                "type":"api_key","key":"sk-pool-a","pinned":"a",
                "accounts":[
                    {"name":"a","key":"sk-pool-a","source":"login"},
                    {"name":"b","key":"sk-pool-b","source":"login"},
                    {"name":"c","key":"sk-pool-c","source":"login"}
                ]
            })),
        )
        .expect("seed the pool");
    let handler = RpcConnectionHandler::create(session, Arc::new(|_| {}), Vec::new()).await;
    let remove = |name: &str| json!({"id":format!("remove-{name}"),"type":"account_remove","provider":"faux","name":name});
    let removed_b = send(&handler, remove("b")).await;
    assert_eq!(removed_b["success"], true);
    assert_eq!(removed_b["data"]["next"], json!({"name":"a"}));
    let removed_a = send(&handler, remove("a")).await;
    assert_eq!(removed_a["success"], true);
    assert_eq!(removed_a["data"]["next"], json!({"name":"c"}));
    let removed_c = send(&handler, remove("c")).await;
    assert_eq!(removed_c["success"], true);
    assert_eq!(removed_c["data"], json!({"next":null}));
    handler.dispose().await;
}

/// senpi#7407 (rpc-auth-and-connection-handler.test.ts): a client signs out the sign-in it showed
/// (`get_auth_providers` `loginId`); a newer one is kept and the stale request is refused as `stale_login`.
#[tokio::test]
async fn logout_signs_out_only_the_sign_in_named_by_expected_login_id() {
    let temp = tempfile::tempdir().expect("root");
    let session = make_session(temp.path()).await;
    let storage = session.model_registry().auth_storage.clone();
    let handler = RpcConnectionHandler::create(session, Arc::new(|_| {}), Vec::new()).await;
    async fn shown_login_id(handler: &RpcConnectionHandler) -> Option<String> {
        let reply = send(
            handler,
            json!({"id":"providers","type":"get_auth_providers"}),
        )
        .await;
        reply["data"]["providers"]
            .as_array()
            .expect("providers")
            .iter()
            .filter(|row| row["id"] == "faux")
            .find_map(|row| row["loginId"].as_str())
            .map(str::to_owned)
    }
    let first = send(
        &handler,
        json!({"id":"first","type":"login_api_key","provider":"faux","key":"sk-FAKEKEY-first"}),
    )
    .await;
    assert_eq!(first["success"], true);
    let confirmed = shown_login_id(&handler).await.expect("a sign-in id");
    let second = send(
        &handler,
        json!({"id":"second","type":"login_api_key","provider":"faux","key":"sk-FAKEKEY-second"}),
    )
    .await;
    assert_eq!(second["success"], true);
    let newer = shown_login_id(&handler).await.expect("a sign-in id");
    assert_ne!(newer, confirmed);
    let newer_entry = storage.get("faux");
    let stale = send(
        &handler,
        json!({"id":"stale","type":"logout","provider":"faux","expectedLoginId":confirmed}),
    )
    .await;
    assert_eq!(stale["success"], false);
    assert_eq!(stale["errorCode"], "stale_login");
    assert_eq!(storage.get("faux"), newer_entry);
    assert_eq!(shown_login_id(&handler).await, Some(newer.clone()));
    let current = send(
        &handler,
        json!({"id":"current","type":"logout","provider":"faux","expectedLoginId":newer}),
    )
    .await;
    assert_eq!(current["success"], true);
    assert_eq!(storage.get("faux"), None);
    handler.dispose().await;
}

#[derive(Default)]
struct DeviceIdOAuth {
    seen_device_id: Arc<std::sync::Mutex<Option<Option<String>>>>,
}

#[async_trait::async_trait]
impl maho_ai::auth::types::OAuthAuth for DeviceIdOAuth {
    fn name(&self) -> &str {
        "Requires Device ID Fixture"
    }
    async fn login(
        &self,
        interaction: &maho_ai::auth::types::ProviderAuthInteraction,
    ) -> anyhow::Result<maho_ai::auth::types::OAuthCredential> {
        let device_id = interaction.device_id().map(str::to_owned);
        *self.seen_device_id.lock().expect("lock") = Some(device_id.clone());
        let device_id = device_id.ok_or_else(|| anyhow::anyhow!("device ID missing"))?;
        uuid::Uuid::parse_str(&device_id)?;
        Ok(maho_ai::auth::types::OAuthCredential::new(
            "fixture-access",
            "fixture-refresh",
            1.0,
        ))
    }
    async fn refresh(
        &self,
        _: &maho_ai::auth::types::OAuthCredential,
        _: &maho_ai::utils::abort::AbortSignal,
    ) -> anyhow::Result<maho_ai::auth::types::OAuthCredential> {
        Ok(Default::default())
    }
    async fn to_auth(
        &self,
        _: &maho_ai::auth::types::OAuthCredential,
    ) -> anyhow::Result<maho_ai::auth::types::ModelAuth> {
        Ok(Default::default())
    }
}

/// senpi#7133 (7127-rpc-siwc-device-id.test.ts): a sign-in started over RPC reaches the flow with this
/// installation's device ID, instead of failing before any URL is shown.
#[tokio::test]
async fn login_start_supplies_this_installations_device_id() {
    let temp = tempfile::tempdir().expect("root");
    let session = make_session(temp.path()).await;
    let seen = Arc::new(std::sync::Mutex::new(None));
    let flow = DeviceIdOAuth {
        seen_device_id: Arc::clone(&seen),
    };
    session
        .model_registry()
        .auth_storage
        .register_oauth_provider("chatgpt-subscription", Arc::new(flow));
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let handler = RpcConnectionHandler::create(
        session.clone(),
        Arc::new(move |event| {
            let _ = event_tx.send(event);
        }),
        Vec::new(),
    )
    .await;
    let started = send(
        &handler,
        json!({"id":"start","type":"login_start","provider":"chatgpt-subscription"}),
    )
    .await;
    assert_eq!(started["success"], true);
    let mut ended = None;
    while ended.is_none() {
        let event = tokio::time::timeout(std::time::Duration::from_secs(10), event_rx.recv())
            .await
            .expect("the login settles")
            .expect("an event");
        if event["type"] == "auth_login_end" {
            ended = Some(event);
        }
    }
    let ended = ended.expect("one end event");
    let device_id = seen
        .lock()
        .expect("lock")
        .clone()
        .flatten()
        .expect("the login flow saw a device id");
    assert!(uuid::Uuid::parse_str(&device_id).is_ok(), "{device_id}");
    let expected =
        maho_ai::cli::get_or_create_device_id_in(std::path::Path::new(&session.agent_dir()))
            .expect("device id");
    assert_eq!(device_id, expected);
    assert_eq!(ended["success"], true);
    handler.dispose().await;
}

/// senpi#7407 + senpi#7815 (review HIGH): `expectedLoginId` must not delete a linked store's credential — the
/// same refusal `logout` gives, with the `linked_signin` code.
#[cfg(unix)]
#[tokio::test]
async fn logout_with_expected_login_id_refuses_a_linked_store() {
    let temp = tempfile::tempdir().expect("root");
    let owner_dir = temp.path().join("owner");
    let dori_dir = temp.path().join("dori");
    std::fs::create_dir_all(&owner_dir).expect("owner dir");
    std::fs::create_dir_all(&dori_dir).expect("dori dir");
    let owner_auth = owner_dir.join("auth.json");
    std::fs::write(
        &owner_auth,
        "{\"faux\":{\"type\":\"api_key\",\"key\":\"secret\",\"loginId\":\"owner-login\"}}",
    )
    .expect("owner store");
    let dori_auth = dori_dir.join("auth.json");
    std::os::unix::fs::symlink(&owner_auth, &dori_auth).expect("link");
    let before = std::fs::read(&owner_auth).expect("owner bytes");

    let storage = std::sync::Arc::new(maho_core::auth_storage::AuthStorage::create(
        &dori_auth.to_string_lossy(),
    ));
    let runtime = ModelRuntime::create_sync(CreateModelRuntimeOptions {
        credentials: Some(storage.clone()),
        allow_model_network: Some(false),
        refresh_on_create: Some(false),
        auth_path: Some(dori_auth.clone()),
        ..Default::default()
    })
    .expect("runtime");
    let mut options = CreateAgentSessionOptions {
        cwd: Some(dori_dir.to_string_lossy().into_owned()),
        agent_dir: Some(dori_dir.to_string_lossy().into_owned()),
        model_runtime: Some(runtime),
        session_manager: Some(SessionManager::in_memory(
            &dori_dir.to_string_lossy(),
            None,
            None,
        )),
        settings_manager: Some(SettingsManager::from_storage(
            Box::new(InMemorySettingsStorage::default()),
            false,
        )),
        no_tools: Some(NoToolsMode::All),
        auto_title_sessions: Some(false),
        ..Default::default()
    };
    options.model = None;
    let session = create_agent_session(options)
        .await
        .expect("session")
        .session;
    let handler = RpcConnectionHandler::create(session, Arc::new(|_| {}), Vec::new()).await;
    let response = send(
        &handler,
        json!({"id":"out","type":"logout","provider":"faux","expectedLoginId":"owner-login"}),
    )
    .await;
    assert_eq!(response["success"], false);
    assert_eq!(response["errorCode"], "linked_signin");
    assert_eq!(std::fs::read(&owner_auth).expect("owner bytes"), before);
    handler.dispose().await;
}

/// senpi#7912 (review LOW): when the only account left is blocked, `next` is `null`, not omitted.
#[tokio::test]
async fn account_remove_with_only_a_blocked_account_left_answers_next_null() {
    let temp = tempfile::tempdir().expect("root");
    let session = make_session(temp.path()).await;
    session
        .model_registry()
        .auth_storage
        .set(
            "faux",
            Some(json!({
                "type":"api_key","key":"sk-a",
                "accounts":[
                    {"name":"a","key":"sk-a","source":"login"},
                    {"name":"b","key":"sk-b","source":"login","blockedReason":"auth_error","blockedUntil":4102444800000_u64}
                ]
            })),
        )
        .expect("seed the pool");
    let handler = RpcConnectionHandler::create(session, Arc::new(|_| {}), Vec::new()).await;
    let removed = send(
        &handler,
        json!({"id":"remove-a","type":"account_remove","provider":"faux","name":"a"}),
    )
    .await;
    assert_eq!(removed["success"], true, "{removed}");
    assert_eq!(removed["data"], json!({"next":null}));
    handler.dispose().await;
}

/// RPC integration fixture intent: `resolve` returns the test-local probe host for the regional
/// (`global`) answer and the catalog host (`None`) for the default (`mainland-cn`) answer, so the
/// wire outcome distinguishes the region-selected host. The unit fixture in
/// `api_key_login_credential.rs` instead asserts only its in-process login→resolve contract and
/// deliberately uses an unreachable `.example.test` host — the two fixtures look alike but prove
/// different layers.
struct RegionApiKeyAuth {
    regional_base_url: String,
}

#[async_trait::async_trait]
impl maho_ai::auth::types::ApiKeyAuth for RegionApiKeyAuth {
    fn name(&self) -> &str {
        "Region fixture key"
    }
    fn has_login(&self) -> bool {
        true
    }
    async fn login(
        &self,
        interaction: &maho_ai::auth::types::ProviderAuthInteraction,
    ) -> anyhow::Result<maho_ai::auth::types::ApiKeyCredential> {
        let answer = interaction
            .prompt(maho_ai::auth::types::AuthPrompt {
                kind: maho_ai::auth::types::AuthPromptKind::Select {
                    message: "Region".into(),
                    options: vec![
                        maho_ai::auth::types::AuthPromptOption {
                            id: "global".into(),
                            label: "Global".into(),
                            description: None,
                        },
                        maho_ai::auth::types::AuthPromptOption {
                            id: "mainland-cn".into(),
                            label: "Mainland China".into(),
                            description: None,
                        },
                    ],
                },
                signal: Some(interaction.signal.clone()),
            })
            .await?;
        let _key = interaction
            .prompt(maho_ai::auth::types::AuthPrompt {
                kind: maho_ai::auth::types::AuthPromptKind::Secret {
                    message: "key".into(),
                    placeholder: None,
                },
                signal: Some(interaction.signal.clone()),
            })
            .await?;
        Ok(maho_ai::auth::types::ApiKeyCredential {
            key: None,
            env: Some(maho_ai::types::ProviderEnv::from([(
                "ANSWERS".to_owned(),
                answer,
            )])),
            extra: Default::default(),
        })
    }
    async fn resolve(
        &self,
        _ctx: &dyn maho_ai::auth::types::AuthContext,
        credential: Option<&maho_ai::auth::types::ApiKeyCredential>,
        _signal: &maho_ai::utils::abort::AbortSignal,
    ) -> anyhow::Result<Option<maho_ai::auth::types::AuthResult>> {
        let answer = credential
            .and_then(|credential| credential.env.as_ref())
            .and_then(|env| env.get("ANSWERS"))
            .filter(|answer| answer.as_str() != "mainland-cn");
        Ok(answer.map(|_answer| maho_ai::auth::types::AuthResult {
            auth: maho_ai::auth::types::ModelAuth {
                base_url: Some(self.regional_base_url.clone()),
                ..Default::default()
            },
            ..Default::default()
        }))
    }
}

/// Local probe server for the region test: records each request's `Authorization` header and answers
/// 200 to the fixture key and 401 to the made-up control key `verify_api_key` probes with
/// (`UNCHECKABLE_CONTROL_KEY` in maho-core's verify_api_key.rs), so the key verifies `ok` exactly when
/// the probe reached this host.
async fn spawn_probe_server() -> (
    u16,
    Arc<std::sync::Mutex<Vec<String>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind probe server");
    let port = listener.local_addr().expect("probe server addr").port();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = seen.clone();
    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                match tokio::time::timeout(std::time::Duration::from_secs(2), stream.read(&mut buf))
                    .await
                {
                    Ok(Ok(0)) | Err(_) => break,
                    Ok(Ok(n)) => {
                        request.extend_from_slice(&buf[..n]);
                        if request.windows(4).any(|w| w == b"\r\n\r\n") || request.len() > 65536 {
                            break;
                        }
                    }
                    Ok(Err(_)) => break,
                }
            }
            let text = String::from_utf8_lossy(&request);
            let authorization = text
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.trim()
                        .eq_ignore_ascii_case("authorization")
                        .then(|| value.trim().to_owned())
                })
                .unwrap_or_default();
            let phrase = if authorization == "Bearer senpi-verify-control-not-a-real-key" {
                "401 Unauthorized"
            } else {
                "200 OK"
            };
            recorded
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(authorization);
            let response =
                format!("HTTP/1.1 {phrase}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });
    (port, seen, handle)
}

/// The faux provider with its own api-key auth swapped for `RegionApiKeyAuth`.
struct RegionProvider {
    inner: Arc<dyn maho_ai::models::Provider>,
    /// The catalog host's probe-server base URL: the faux model's own `api`/`base_url` cannot be probed
    /// over HTTP, so its models are repointed at the local catalog probe server.
    catalog_base_url: String,
    auth: maho_ai::auth::types::ProviderAuth,
}

impl maho_ai::models::Provider for RegionProvider {
    fn id(&self) -> &str {
        self.inner.id()
    }
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn auth(&self) -> Option<&maho_ai::auth::types::ProviderAuth> {
        Some(&self.auth)
    }
    fn get_models(&self) -> Vec<maho_ai::types::Model> {
        self.inner
            .get_models()
            .into_iter()
            .map(|mut model| {
                model.api = "openai-completions".to_owned();
                model.base_url = self.catalog_base_url.clone();
                model
            })
            .collect()
    }
    fn stream(
        &self,
        model: &maho_ai::types::Model,
        context: &maho_ai::types::Context,
        options: Option<maho_ai::types::StreamOptions>,
    ) -> maho_ai::types::AssistantMessageEventStream {
        self.inner.stream(model, context, options)
    }
    fn stream_simple(
        &self,
        model: &maho_ai::types::Model,
        context: &maho_ai::types::Context,
        options: Option<maho_ai::types::SimpleStreamOptions>,
    ) -> maho_ai::types::AssistantMessageEventStream {
        self.inner.stream_simple(model, context, options)
    }
}

/// senpi#5649 (review LOW): `verify_api_key` over RPC resolves a region through the provider's own login and
/// probes that host; the default region stays on the catalog host, and an unknown region fails the command
/// before any probe.
#[tokio::test]
async fn verify_api_key_with_a_region_probes_that_regions_host() {
    let temp = tempfile::tempdir().expect("root");
    // Two local probe servers: the catalog host and the regional host. Each records the Authorization
    // headers it was probed with, so the outcome shows which host a verify actually reached.
    let (catalog_port, catalog_seen, catalog_server) = spawn_probe_server().await;
    let (regional_port, regional_seen, regional_server) = spawn_probe_server().await;
    let catalog_base_url = format!("http://127.0.0.1:{catalog_port}");
    let provider =
        maho_ai::providers::faux::faux_provider(Default::default()).expect("valid faux provider");
    let mut model = provider
        .get_model(Some("faux-1"))
        .expect("the faux provider registers faux-1");
    // `verify_api_key` reads the registered provider's own api-key auth, so the faux provider is registered
    // with `RegionApiKeyAuth` as that auth: the region the login answers is the host the probe targets.
    // The faux model's own api/base_url cannot be probed over HTTP, so the session model is repointed at
    // the local catalog probe server with a probeable api (RegionProvider::get_models does the same for
    // the runtime's catalog).
    model.api = "openai-completions".to_owned();
    model.base_url = catalog_base_url.clone();
    let regional_provider: Arc<dyn maho_ai::models::Provider> = Arc::new(RegionProvider {
        inner: provider.provider.clone(),
        catalog_base_url: catalog_base_url.clone(),
        auth: maho_ai::auth::types::ProviderAuth {
            api_key: Some(Arc::new(RegionApiKeyAuth {
                regional_base_url: format!("http://127.0.0.1:{regional_port}"),
            })),
            oauth: None,
        },
    });
    let runtime = ModelRuntime::create_sync(CreateModelRuntimeOptions {
        models_path: Some(temp.path().join("models.json")),
        auth_path: Some(temp.path().join("auth.json")),
        providers: Some(vec![regional_provider]),
        ..Default::default()
    })
    .expect("valid model runtime");
    let cwd = temp.path().to_string_lossy().into_owned();
    let session = create_agent_session(CreateAgentSessionOptions {
        cwd: Some(cwd.clone()),
        agent_dir: Some(cwd.clone()),
        model_runtime: Some(runtime),
        model: Some(model),
        session_manager: Some(SessionManager::in_memory(&cwd, None, None)),
        settings_manager: Some(SettingsManager::from_storage(
            Box::new(InMemorySettingsStorage::default()),
            false,
        )),
        no_tools: Some(NoToolsMode::All),
        auto_title_sessions: Some(false),
        ..Default::default()
    })
    .await
    .expect("session")
    .session;
    let handler = RpcConnectionHandler::create(session, Arc::new(|_| {}), Vec::new()).await;

    // An unknown region fails exactly as `login_api_key` fails, before any probe.
    let unknown = send(
        &handler,
        json!({"id":"v-unknown","type":"verify_api_key","provider":"faux","key":"sk-test","region":"nowhere"}),
    )
    .await;
    assert_eq!(unknown["success"], false, "{unknown}");
    assert!(
        unknown["error"]
            .as_str()
            .unwrap_or_default()
            .contains("Unknown region \"nowhere\""),
        "{unknown}"
    );

    // A known region resolves through the provider's login+resolve; the probe and its control reach the
    // regional host (200 for the fixture key, 401 for the made-up control key), so the key verifies ok
    // and the catalog host saw nothing.
    let regional = send(
        &handler,
        json!({"id":"v-regional","type":"verify_api_key","provider":"faux","key":"sk-test","region":"global"}),
    )
    .await;
    assert_eq!(regional["success"], true, "{regional}");
    assert_eq!(regional["data"], json!({"ok": true}), "{regional}");
    assert!(
        regional_seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|header| header == "Bearer sk-test"),
        "regional host was not probed with the fixture key"
    );
    assert!(
        catalog_seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty(),
        "catalog host was probed for a regional verify"
    );

    // The default region keeps the catalog host: resolve returns no base URL, so the model's own
    // (catalog probe server) base URL is probed and verifies ok there; the regional host sees nothing new.
    let catalog = send(
        &handler,
        json!({"id":"v-catalog","type":"verify_api_key","provider":"faux","key":"sk-test","region":"mainland-cn"}),
    )
    .await;
    assert_eq!(catalog["success"], true, "{catalog}");
    assert_eq!(catalog["data"], json!({"ok": true}), "{catalog}");
    assert!(
        catalog_seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|header| header == "Bearer sk-test"),
        "catalog host was not probed with the fixture key"
    );
    assert_eq!(
        regional_seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len(),
        2,
        "regional host was probed again for the default region"
    );
    handler.dispose().await;
    catalog_server.abort();
    regional_server.abort();
}

/// senpi#7407 (review LOW): an OAuth sign-in stores a fresh `loginId`, and `get_auth_providers` carries it on
/// the OAuth row.
#[tokio::test]
async fn login_start_oauth_sign_in_stores_a_login_id() {
    let temp = tempfile::tempdir().expect("root");
    let session = make_session(temp.path()).await;
    let flow = DeviceIdOAuth {
        seen_device_id: Arc::new(std::sync::Mutex::new(None)),
    };
    session
        .model_registry()
        .auth_storage
        .register_oauth_provider("chatgpt-subscription", Arc::new(flow));
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let handler = RpcConnectionHandler::create(
        session.clone(),
        Arc::new(move |event| {
            let _sent = event_tx.send(event);
        }),
        Vec::new(),
    )
    .await;
    let started = send(
        &handler,
        json!({"id":"start","type":"login_start","provider":"chatgpt-subscription"}),
    )
    .await;
    assert_eq!(started["success"], true);
    let mut ended = None;
    while ended.is_none() {
        let event = tokio::time::timeout(std::time::Duration::from_secs(10), event_rx.recv())
            .await
            .expect("the login settles")
            .expect("an event");
        if event["type"] == "auth_login_end" {
            ended = Some(event);
        }
    }
    assert_eq!(ended.expect("one end event")["success"], true);
    let stored = session
        .model_registry()
        .auth_storage
        .get("chatgpt-subscription")
        .expect("stored credential");
    let login_id = stored["loginId"]
        .as_str()
        .expect("the oauth sign-in stores a loginId");
    assert!(uuid::Uuid::parse_str(login_id).is_ok(), "{login_id}");
    let providers = send(
        &handler,
        json!({"id":"providers","type":"get_auth_providers"}),
    )
    .await;
    assert!(
        providers["data"]["providers"]
            .as_array()
            .expect("providers")
            .iter()
            .any(|row| row["id"] == "chatgpt-subscription" && row["loginId"] == login_id),
        "{providers}"
    );
    handler.dispose().await;
}

/// senpi#7985 (rpc-stop-keep-person-queued.test.ts): a person's Stop (`abort { intent: "stop", keepQueued: true }`)
/// pauses automatic work as every Stop does, but the person's own queued input runs next once the stopped turn has
/// ended; the answer names it in `keptClientMessageIds`, and non-person input stays held behind the Stop.
// The kept run drives two full turns through both connections; a debug build needs more than the default
// test thread's stack for that, so it runs on a large-stack thread like the multi-session turn tests.
#[test]
fn a_stop_with_keep_queued_runs_the_persons_queued_input_next() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    use std::sync::atomic::AtomicUsize;

                    // The first provider call hangs (publishes nothing); later calls answer at once. Each call's last user text is
                    // recorded, and the second call notifies a watch so the test waits on that exact event.
                    let calls = Arc::new(AtomicUsize::new(0));
                    let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
                    let first_started = Arc::new(tokio::sync::Notify::new());
                    let second_started = Arc::new(tokio::sync::Notify::new());
                    let stream_fn: maho_agent::types::StreamFn = {
                        let calls = calls.clone();
                        let seen = seen.clone();
                        let first_started = first_started.clone();
                        let second_started = second_started.clone();
                        Arc::new(move |_model, context, _options| {
                            let index = calls.fetch_add(1, Ordering::SeqCst);
                            let last_text = context
                                .messages
                                .last()
                                .map(|message| {
                                    let value = serde_json::to_value(message).unwrap_or_default();
                                    match value["content"].as_str().map(str::to_owned) {
                                        Some(text) => text,
                                        None => value["content"]
                                            .as_array()
                                            .and_then(|blocks| {
                                                blocks
                                                    .iter()
                                                    .find_map(|block| block["text"].as_str().map(str::to_owned))
                                            })
                                            .unwrap_or_default(),
                                    }
                                })
                                .unwrap_or_default();
                            seen.lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .push(last_text);
                            if index == 0 {
                                first_started.notify_one();
                            } else if index == 1 {
                                second_started.notify_one();
                            }
                            let stream = maho_ai::types::AssistantMessageEventStream::assistant();
                            let message =
                                maho_ai::providers::faux::faux_assistant_message("answered", Default::default());
                            stream.push(maho_ai::types::AssistantMessageEvent::Start {
                                partial: message.clone(),
                            });
                            if index != 0 {
                                stream.push(maho_ai::types::AssistantMessageEvent::Done {
                                    reason: maho_ai::types::DoneReason::Stop,
                                    message,
                                });
                            }
                            stream
                        })
                    };

                    let temp = tempfile::tempdir().expect("root");
                    let session = make_session(temp.path()).await;
                    session.agent().set_stream_function(stream_fn);
                    // A Stop the stopped run has not finished answers early through the connection's output (senpi#7985).
                    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
                    let handler = RpcConnectionHandler::create(
                        session.clone(),
                        Arc::new(move |record| {
                            let _sent = out_tx.send(record);
                        }),
                        vec!["interactive_user".to_owned(), "person_inputs".to_owned()],
                    )
                    .await;
                    let declared = send(
                        &handler,
                        json!({"id":"client","type":"set_client_info","width":80,"capabilities":["interactive_user"]}),
                    )
                    .await;
                    assert_eq!(declared["success"], true, "{declared}");
                    let input_handler =
                        RpcConnectionHandler::create(session.clone(), Arc::new(|_| {}), Vec::new()).await;
                    let declared = send(
                        &input_handler,
                        json!({"id":"inputs","type":"set_client_info","width":80,"capabilities":["person_inputs"]}),
                    )
                    .await;
                    assert_eq!(declared["success"], true, "{declared}");
                    let info = send(&handler, json!({"id":"info","type":"get_protocol_info"})).await;
                    assert!(
                        info["data"]["capabilities"]
                            .as_array()
                            .is_some_and(|capabilities| capabilities
                                .iter()
                                .any(|value| value == "stop_keep_person_queued"))
                    );

                    // The first turn starts and hangs on its provider call.
                    let prompt_line =
                        json!({"id":"p","type":"prompt","message":"hang","clientMessageId":"hung-input"})
                            .to_string();
                    let prompt = handler.handle_input_line(&prompt_line);
                    let control = async {
                        tokio::time::timeout(std::time::Duration::from_secs(10), first_started.notified())
                            .await
                            .expect("the first turn started");

                        // The person's input queues behind the running turn; the bot's does too, unmarked.
                        let person = send(
                        &input_handler,
                        json!({"id":"q1","type":"follow_up","message":"run me next","clientMessageId":"kept-input","origin":"person"}),
                    )
                    .await;
                        assert_eq!(person["success"], true, "{person}");
                        let bot = send(
                        &input_handler,
                        json!({"id":"q2","type":"follow_up","message":"automatic","clientMessageId":"bot-input"}),
                    )
                    .await;
                        assert_eq!(bot["success"], true, "{bot}");

                        // The Stop keeps only the person's input and names it.
                        let stop_line =
                            json!({"id":"stop","type":"abort","intent":"stop","keepQueued":true}).to_string();
                        let stopped = match handler.handle_input_line(&stop_line).await.expect("dispatch") {
                            Some(line) => serde_json::from_str::<Value>(&line).expect("JSON response"),
                            None => loop {
                                let record = tokio::time::timeout(std::time::Duration::from_secs(10), out_rx.recv())
                                    .await
                                    .expect("the stop answered")
                                    .expect("connection output open");
                                if record["type"] == "response" && record["id"] == "stop" {
                                    break record;
                                }
                            },
                        };
                        assert_eq!(stopped["success"], true, "{stopped}");
                        assert_eq!(
                            stopped["data"]["keptClientMessageIds"],
                            json!(["kept-input"])
                        );

                        // The kept run starts with the person's text, ahead of the automatic input.
                        tokio::time::timeout(
                            std::time::Duration::from_secs(10),
                            second_started.notified(),
                        )
                        .await
                        .expect("the kept run started");
                        tokio::time::timeout(std::time::Duration::from_secs(10), session.wait_for_idle())
                            .await
                            .expect("the kept run settles");
                    };
                    let (prompt_result, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                        tokio::join!(prompt, control)
                    })
                    .await
                    .expect("prompt and stop settle");
                    assert!(prompt_result.is_ok(), "{prompt_result:?}");
                    let state = send(&handler, json!({"id":"state","type":"get_state"})).await;
                    assert_eq!(state["data"]["paused"], true);
                    let texts = seen
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    assert_eq!(texts.len(), 2, "{texts:?}");
                    assert!(texts[1].contains("run me next"), "{texts:?}");
                    assert!(
                        !texts.iter().any(|text| text.contains("automatic")),
                        "{texts:?}"
                    );
                    input_handler.dispose().await;
                    handler.dispose().await;
                })
        })
        .unwrap()
        .join()
        .unwrap();
}

/// senpi#7985: a prompt a person's connection queues behind the running turn (`streamingBehavior`) is kept by a Stop
/// with `keepQueued` like a person's steer or follow-up, and runs next.
// Like the test above, the kept run drives full turns, so it runs on a large-stack thread.
#[test]
fn a_queued_person_prompt_is_kept_by_a_stop_with_keep_queued() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    use std::sync::atomic::AtomicUsize;

                    // The first provider call hangs (publishes nothing) until the Stop aborts it; later calls answer
                    // at once. The call count is read once the kept run's own request started.
                    let calls = Arc::new(AtomicUsize::new(0));
                    let first_started = Arc::new(tokio::sync::Notify::new());
                    let second_started = Arc::new(tokio::sync::Notify::new());
                    let stream_fn: maho_agent::types::StreamFn = {
                        let calls = calls.clone();
                        let first_started = first_started.clone();
                        let second_started = second_started.clone();
                        Arc::new(move |_model, _context, _options| {
                            let index = calls.fetch_add(1, Ordering::SeqCst);
                            if index == 0 {
                                first_started.notify_one();
                            } else if index == 1 {
                                second_started.notify_one();
                            }
                            let stream = maho_ai::types::AssistantMessageEventStream::assistant();
                            let message =
                                maho_ai::providers::faux::faux_assistant_message("answered", Default::default());
                            stream.push(maho_ai::types::AssistantMessageEvent::Start {
                                partial: message.clone(),
                            });
                            if index != 0 {
                                stream.push(maho_ai::types::AssistantMessageEvent::Done {
                                    reason: maho_ai::types::DoneReason::Stop,
                                    message,
                                });
                            }
                            stream
                        })
                    };

                    let temp = tempfile::tempdir().expect("root");
                    let session = make_session(temp.path()).await;
                    session.agent().set_stream_function(stream_fn);
                    // A Stop the stopped run has not finished answers early through the connection's output.
                    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
                    let handler = RpcConnectionHandler::create(
                        session.clone(),
                        Arc::new(move |record| {
                            let _sent = out_tx.send(record);
                        }),
                        vec!["interactive_user".to_owned()],
                    )
                    .await;
                    let declared = send(
                        &handler,
                        json!({"id":"client","type":"set_client_info","width":80,"capabilities":["interactive_user"]}),
                    )
                    .await;
                    assert_eq!(declared["success"], true, "{declared}");
                    let input_handler =
                        RpcConnectionHandler::create(session.clone(), Arc::new(|_| {}), Vec::new()).await;
                    let declared = send(
                        &input_handler,
                        json!({"id":"inputs","type":"set_client_info","width":80,"capabilities":["person_inputs"]}),
                    )
                    .await;
                    assert_eq!(declared["success"], true, "{declared}");

                    // The first turn starts and hangs on its provider call.
                    let hang_line =
                        json!({"id":"p","type":"prompt","message":"hang","clientMessageId":"hung-input"})
                            .to_string();
                    let hung = handler.handle_input_line(&hang_line);
                    let control = async {
                        tokio::time::timeout(std::time::Duration::from_secs(10), first_started.notified())
                            .await
                            .expect("the first turn started");

                        // The person's prompt queues behind the running turn instead of starting one.
                        let queue_line = json!({"id":"q","type":"prompt","message":"run me next","streamingBehavior":"followUp","clientMessageId":"kept-prompt","origin":"person"}).to_string();
                        let queued = input_handler.handle_input_line(&queue_line).await;
                        assert!(queued.is_ok(), "{queued:?}");
                        // It waits in the queue under the id the client sent it with, which a Stop names.
                        let queued_inputs = session.get_queued_inputs();
                        assert_eq!(queued_inputs.len(), 1, "{queued_inputs:?}");
                        assert_eq!(queued_inputs[0].text, "run me next", "{queued_inputs:?}");
                        assert_eq!(
                            queued_inputs[0].client_message_id.as_deref(),
                            Some("kept-prompt"),
                            "{queued_inputs:?}"
                        );

                        let stop_line =
                            json!({"id":"stop","type":"abort","intent":"stop","keepQueued":true}).to_string();
                        let stopped = match handler.handle_input_line(&stop_line).await.expect("dispatch") {
                            Some(line) => serde_json::from_str::<Value>(&line).expect("JSON response"),
                            None => loop {
                                let record = tokio::time::timeout(std::time::Duration::from_secs(10), out_rx.recv())
                                    .await
                                    .expect("the stop answered")
                                    .expect("connection output open");
                                if record["type"] == "response" && record["id"] == "stop" {
                                    break record;
                                }
                            },
                        };
                        assert_eq!(stopped["success"], true, "{stopped}");
                        assert_eq!(
                            stopped["data"]["keptClientMessageIds"],
                            json!(["kept-prompt"]),
                            "{stopped}"
                        );

                        // The kept run starts with the queued prompt: its own provider request.
                        tokio::time::timeout(
                            std::time::Duration::from_secs(10),
                            second_started.notified(),
                        )
                        .await
                        .expect("the kept run started");
                        tokio::time::timeout(std::time::Duration::from_secs(10), session.wait_for_idle())
                            .await
                            .expect("the kept run settles");
                    };
                    let (hung_result, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                        tokio::join!(hung, control)
                    })
                    .await
                    .expect("prompt and stop settle");
                    assert!(hung_result.is_ok(), "{hung_result:?}");
                    assert_eq!(calls.load(Ordering::SeqCst), 2);
                    input_handler.dispose().await;
                    handler.dispose().await;
                })
        })
        .unwrap()
        .join()
        .unwrap();
}

/// `#8834`: media queued behind a running turn, by a client's prompt and by a reopened admission record, reaches the
/// user messages that follow it.
// Like the tests above, it drives full turns, so it runs on a large-stack thread.
#[test]
fn queued_and_restored_media_reach_the_user_messages_that_follow() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    use maho_ai::types::{
                        AssistantMessageEvent, AssistantMessageEventStream, DoneReason,
                    };
                    use maho_rpc::client_admission_record::{
                        PreparedAdmissionInput, PreparedInputMode, PreparedMedia,
                    };
                    use maho_rpc::effect_session::EffectSession;

                    let answer = || {
                        maho_ai::providers::faux::faux_assistant_message(
                            "answered",
                            Default::default(),
                        )
                    };
                    let done = move || AssistantMessageEvent::Done {
                        reason: DoneReason::Stop,
                        message: answer(),
                    };
                    // The first provider call stays open until the test ends it; later calls answer at once.
                    let first: Arc<std::sync::Mutex<Option<AssistantMessageEventStream>>> =
                        Arc::default();
                    let first_started = Arc::new(tokio::sync::Notify::new());
                    let stream_fn: maho_agent::types::StreamFn = {
                        let first = first.clone();
                        let first_started = first_started.clone();
                        Arc::new(move |_model, _context, _options| {
                            let stream = AssistantMessageEventStream::assistant();
                            stream.push(AssistantMessageEvent::Start { partial: answer() });
                            let mut first = first.lock().unwrap();
                            if first.is_none() {
                                *first = Some(stream.clone());
                                first_started.notify_one();
                            } else {
                                stream.push(done());
                            }
                            stream
                        })
                    };
                    let temp = tempfile::tempdir().expect("root");
                    let session = make_session(temp.path()).await;
                    session.agent().set_stream_function(stream_fn);
                    let handler =
                        RpcConnectionHandler::create(session.clone(), Arc::new(|_| {}), Vec::new())
                            .await;
                    let queue = |data: &str| {
                        json!({
                            "id":"q","type":"prompt","message":"queued","streamingBehavior":"followUp",
                            "clientMessageId":"m1",
                            "content":[{"type":"audio","data":data,"mimeType":"audio/wav"}]
                        })
                    };
                    let open_line = json!({"id":"p","type":"prompt","message":"open"}).to_string();
                    let open = handler.handle_input_line(&open_line);
                    let control = async {
                        tokio::time::timeout(
                            std::time::Duration::from_secs(10),
                            first_started.notified(),
                        )
                        .await
                        .expect("the first turn started");
                        let queued = handler.handle_input_line(&queue("AQID").to_string()).await;
                        assert!(queued.is_ok(), "{queued:?}");
                        // The admission record a reopen restores from holds the media too.
                        let record = session
                            .with_session_manager(|manager| manager.entries_of_types(&["custom"]))
                            .into_iter()
                            .map(|entry| entry["data"].clone())
                            .find(|data| data["clientMessageId"] == "m1" && data["state"] == "queued")
                            .expect("the queued admission record");
                        assert_eq!(
                            record["prepared"]["content"],
                            json!([{"type":"audio","data":"AQID","mimeType":"audio/wav"}])
                        );
                        maho_rpc::agent_effect_session::AgentEffectSession::new(
                            session.clone(),
                            "restored-media".into(),
                        )
                        .restore_queued_input(PreparedAdmissionInput {
                            client_message_id: Some("m2".into()),
                            client_turn_id: None,
                            text: "restored".into(),
                            content: Some(vec![PreparedMedia {
                                r#type: "video".into(),
                                data: "BAUG".into(),
                                mime_type: "video/mp4".into(),
                            }]),
                            images: None,
                            mode: PreparedInputMode::FollowUp,
                            enqueue_order: 1.0,
                        })
                        .await
                        .expect("restored");
                        assert_eq!(session.get_queued_inputs().len(), 2);
                        first
                            .lock()
                            .unwrap()
                            .as_ref()
                            .expect("the first stream")
                            .push(done());
                        tokio::time::timeout(
                            std::time::Duration::from_secs(10),
                            session.wait_for_idle(),
                        )
                        .await
                        .expect("the queued turns settle");
                    };
                    let (opened, ()) =
                        tokio::time::timeout(std::time::Duration::from_secs(30), async {
                            tokio::join!(open, control)
                        })
                        .await
                        .expect("every turn settles");
                    assert!(opened.is_ok(), "{opened:?}");
                    let content_of = |text: &str| {
                        session
                            .messages()
                            .iter()
                            .filter(|message| message.role() == "user")
                            .map(|message| serde_json::to_value(message).expect("user message"))
                            .find(|message| message["content"][0]["text"] == text)
                            .unwrap_or_else(|| panic!("no user message {text}"))["content"]
                            .clone()
                    };
                    assert_eq!(
                        content_of("queued")[1],
                        json!({"type":"audio","data":"AQID","mimeType":"audio/wav"})
                    );
                    assert_eq!(
                        content_of("restored")[1],
                        json!({"type":"video","data":"BAUG","mimeType":"video/mp4"})
                    );
                    // A resend of the same media is that admission; other media under its id is the conflict.
                    let before = session.messages().len();
                    let resent = send(&handler, queue("AQID")).await;
                    assert_eq!(resent["success"], true, "{resent}");
                    let changed = send(&handler, queue("BAUG")).await;
                    assert_eq!(changed["errorCode"], "client_message_id_conflict", "{changed}");
                    assert_eq!(session.messages().len(), before, "neither resend ran a turn");
                    handler.dispose().await;
                })
        })
        .unwrap()
        .join()
        .unwrap();
}

/// senpi#7985: the typed entry (a host session's) refuses `keepQueued` with `clearQueue` as the line entry does, with
/// the same `errorData` reason, before anything is aborted.
#[tokio::test]
async fn the_typed_abort_refuses_keep_queued_with_clear_queue_and_names_the_reason() {
    let temp = tempfile::tempdir().expect("root");
    let session = make_session(temp.path()).await;
    let command: maho_rpc::rpc_types::RpcCommand = serde_json::from_value(
        json!({"id":"c","type":"abort","clearQueue":true,"keepQueued":true}),
    )
    .expect("command");
    let response = serde_json::to_value(
        maho_rpc::connection_handler::handle_session_command(&session, &command)
            .await
            .expect("answered"),
    )
    .expect("JSON response");
    assert_eq!(response["success"], false, "{response}");
    assert_eq!(response["errorCode"], "keep_queued_conflict", "{response}");
    assert_eq!(response["errorData"]["reason"], "clear_queue", "{response}");
}

/// senpi#7985: an idle session has no run for a Stop to end, so an `interrupt` Stop with `keepQueued` interrupts
/// nothing and names no kept input.
#[tokio::test]
async fn an_interrupt_stop_with_keep_queued_on_an_idle_session_keeps_nothing() {
    let temp = tempfile::tempdir().expect("root");
    let session = make_session(temp.path()).await;
    let command: maho_rpc::rpc_types::RpcCommand = serde_json::from_value(
        json!({"id":"i","type":"interrupt","intent":"stop","keepQueued":true}),
    )
    .expect("command");
    let response = serde_json::to_value(
        maho_rpc::connection_handler::handle_session_command(&session, &command)
            .await
            .expect("answered"),
    )
    .expect("JSON response");
    assert_eq!(response["success"], true, "{response}");
    assert_eq!(response["data"]["interrupted"], false, "{response}");
    assert_eq!(
        response["data"]["keptClientMessageIds"],
        json!([]),
        "{response}"
    );
}

/// senpi#6511: a session whose runtime reads auth.json from `root` and whose catalog carries
/// configured `p/sol` and `q/luna` providers that only become available with a stored credential.
async fn make_session_with_auth_file(
    root: &std::path::Path,
) -> maho_core::agent_session::AgentSession {
    let cwd = root.to_string_lossy().into_owned();
    let manager = SessionManager::create(
        &cwd,
        Some(root.join("sessions").to_str().expect("directory")),
        None,
    );
    let models_path = root.join("models.json");
    std::fs::write(
        &models_path,
        r#"{"providers":{"p":{"api":"openai-completions","baseUrl":"http://localhost/v1","models":[{"id":"sol"}]},"q":{"api":"openai-completions","baseUrl":"http://localhost/v1","models":[{"id":"luna"}]}}}"#,
    )
    .expect("models.json");
    let auth_path = root.join("auth.json");
    std::fs::write(&auth_path, "{}").expect("auth.json");
    let provider =
        maho_ai::providers::faux::faux_provider(Default::default()).expect("valid faux provider");
    let model = provider.get_model(Some("faux-1")).expect("model");
    let runtime = ModelRuntime::create_sync(CreateModelRuntimeOptions {
        models_path: Some(models_path),
        auth_path: Some(auth_path),
        providers: Some(vec![provider.provider]),
        refresh_on_create: Some(false),
        ..Default::default()
    })
    .expect("valid model runtime");
    create_agent_session(CreateAgentSessionOptions {
        cwd: Some(cwd.clone()),
        agent_dir: Some(cwd),
        model_runtime: Some(runtime),
        model: Some(model),
        session_manager: Some(manager),
        settings_manager: Some(SettingsManager::from_storage(
            Box::new(InMemorySettingsStorage::default()),
            false,
        )),
        no_tools: Some(NoToolsMode::All),
        auto_title_sessions: Some(false),
        ..Default::default()
    })
    .await
    .expect("session")
    .session
}

/// senpi#6511: `set_model` acts on a sign-in another process saved, on both the direct route and
/// the effect route.
#[tokio::test]
async fn rpc_set_model_takes_a_sign_in_another_process_saved() {
    let temp = tempfile::tempdir().expect("root");
    let session = make_session_with_auth_file(temp.path()).await;
    let auth_path = temp.path().join("auth.json");
    session
        .model_runtime()
        .get_available(None)
        .await
        .expect("first availability pass");
    let handler =
        RpcConnectionHandler::create(session.clone(), Arc::new(|_event: Value| {}), Vec::new())
            .await;

    // Before the other process saves the sign-in, p is not an available model.
    let missing = send(
        &handler,
        json!({"id":"m1","type":"set_model","provider":"p","modelId":"sol"}),
    )
    .await;
    assert_eq!(missing["success"], false, "{missing}");

    std::fs::write(
        &auth_path,
        json!({"p":{"type":"api_key","key":"late-key"}}).to_string(),
    )
    .expect("save p");
    let direct = send(
        &handler,
        json!({"id":"m2","type":"set_model","provider":"p","modelId":"sol"}),
    )
    .await;
    assert_eq!(direct["success"], true, "{direct}");
    assert_eq!(session.model().provider, "p");
    assert_eq!(session.model().id, "sol");

    // The effect route refreshes the same way.
    std::fs::write(
        &auth_path,
        json!({"p":{"type":"api_key","key":"late-key"},"q":{"type":"api_key","key":"late-q"}})
            .to_string(),
    )
    .expect("save q");
    let effect = send(
        &handler,
        json!({"id":"m3","type":"set_model","provider":"q","modelId":"luna","effectId":"eff-1"}),
    )
    .await;
    assert_eq!(effect["success"], true, "{effect}");
    assert_eq!(session.model().provider, "q");
    assert_eq!(session.model().id, "luna");
    handler.dispose().await;
}

/// senpi#6511: `cycle_model` acts on a sign-in another process saved.
#[tokio::test]
async fn rpc_cycle_model_takes_a_sign_in_another_process_saved() {
    let temp = tempfile::tempdir().expect("root");
    let session = make_session_with_auth_file(temp.path()).await;
    let auth_path = temp.path().join("auth.json");
    let faux_model = session.model();
    let signed_in = session
        .model_runtime()
        .get_model("p", "sol")
        .expect("p/sol model");
    session.set_favorite_models(vec![
        maho_core::agent_session::SessionModelEntry {
            model: faux_model,
            thinking_level: None,
            thinking_selection: None,
            service_tier: None,
        },
        maho_core::agent_session::SessionModelEntry {
            model: signed_in,
            thinking_level: None,
            thinking_selection: None,
            service_tier: None,
        },
    ]);
    session
        .model_runtime()
        .get_available(None)
        .await
        .expect("first availability pass");
    assert!(
        !session
            .model_runtime()
            .get_available_snapshot()
            .iter()
            .any(|model| model.provider == "p")
    );

    std::fs::write(
        &auth_path,
        json!({"p":{"type":"api_key","key":"late-key"}}).to_string(),
    )
    .expect("save");
    let handler =
        RpcConnectionHandler::create(session.clone(), Arc::new(|_event: Value| {}), Vec::new())
            .await;
    let response = send(
        &handler,
        json!({"id":"c","type":"cycle_model","direction":"forward"}),
    )
    .await;
    assert_eq!(response["success"], true, "{response}");
    assert_eq!(response["data"]["model"]["provider"], "p", "{response}");
    assert_eq!(response["data"]["model"]["id"], "sol", "{response}");
    assert!(
        session
            .model_runtime()
            .get_available_snapshot()
            .iter()
            .any(|model| model.provider == "p" && model.id == "sol")
    );
    handler.dispose().await;
}

/// senpi#6511: `get_auth_providers` acts on a sign-in another process saved, even before the
/// runtime has run its first availability pass.
#[tokio::test]
async fn rpc_get_auth_providers_takes_a_sign_in_another_process_saved() {
    let temp = tempfile::tempdir().expect("root");
    let session = make_session_with_auth_file(temp.path()).await;
    let auth_path = temp.path().join("auth.json");
    let handler =
        RpcConnectionHandler::create(session.clone(), Arc::new(|_event: Value| {}), Vec::new())
            .await;
    let configured = |response: &Value| {
        response["data"]["providers"]
            .as_array()
            .expect("providers")
            .iter()
            .any(|provider| provider["id"] == "p" && provider["status"]["configured"] == true)
    };
    let before = send(&handler, json!({"id":"p1","type":"get_auth_providers"})).await;
    assert_eq!(before["success"], true, "{before}");
    assert!(!configured(&before), "{before}");

    std::fs::write(
        &auth_path,
        json!({"p":{"type":"api_key","key":"late-key"}}).to_string(),
    )
    .expect("save");
    let after = send(&handler, json!({"id":"p2","type":"get_auth_providers"})).await;
    assert_eq!(after["success"], true, "{after}");
    assert!(configured(&after), "{after}");
    handler.dispose().await;
}
