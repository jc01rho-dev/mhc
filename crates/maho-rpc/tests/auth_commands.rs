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
    assert!(event_rx.try_recv().is_err());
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
