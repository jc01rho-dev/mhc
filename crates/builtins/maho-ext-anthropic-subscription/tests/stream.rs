#![cfg(unix)]

use maho_ai::{
    auth::types::*,
    types::{ContentBlock, Context, Message, StopReason, UserContent, UserMessage},
};
use maho_ext_anthropic_subscription::{
    extension::AnthropicSubscriptionExtension, oauth_login::AnthropicSubscriptionOAuth,
};
use std::{collections::BTreeMap, os::unix::fs::PermissionsExt, sync::Arc};

struct Flow;
#[async_trait::async_trait]
impl OAuthAuth for Flow {
    fn name(&self) -> &str {
        "fixture"
    }
    async fn login(&self, _: &ProviderAuthInteraction) -> anyhow::Result<OAuthCredential> {
        panic!("no login")
    }
    async fn refresh(
        &self,
        _: &OAuthCredential,
        _: &maho_ai::utils::abort::AbortSignal,
    ) -> anyhow::Result<OAuthCredential> {
        panic!("ambient never refreshes")
    }
    async fn to_auth(&self, _: &OAuthCredential) -> anyhow::Result<ModelAuth> {
        Ok(ModelAuth::default())
    }
}

async fn turn(frame: serde_json::Value, resident: bool) -> maho_ai::types::AssistantMessage {
    turn_after(&[], frame, resident).await
}

/// One native turn in flight: the fixture directory and the extension live as long as its stream.
struct NativeTurn {
    _directory: tempfile::TempDir,
    extension: AnthropicSubscriptionExtension,
    stream: maho_ai::types::AssistantMessageEventStream,
}

/// Starts one native turn whose fixture prints `prelude` after the replay and before `frame`.
fn native_turn(
    prelude: &[serde_json::Value],
    mut frame: serde_json::Value,
    resident: bool,
) -> NativeTurn {
    let directory = tempfile::tempdir().expect("directory");
    let executable = directory.path().join("claude");
    frame["user_message_uuid"] = serde_json::Value::Null;
    let script = format!(
        "#!/usr/bin/python3\nimport json,sys\nf=json.loads(sys.stdin.readline())\nassert f['request']['subtype']=='initialize'\nprint(json.dumps({{'type':'control_response','response':{{'subtype':'success','request_id':f['request_id'],'response':{{}}}}}}),flush=True)\nf=json.loads(sys.stdin.readline())\nassert f['message']['content'][-1]['text']=='hello'\nif f.get('uuid'):\n print(json.dumps({{'type':'user','isReplay':True,'uuid':f['uuid']}}),flush=True)\nfor p in json.loads({}): print(json.dumps(p),flush=True)\nr=json.loads({})\nr['user_message_uuid']=f.get('uuid')\nprint(json.dumps(r),flush=True)\nfor line in sys.stdin: pass\n",
        serde_json::to_string(&serde_json::Value::from(prelude.to_vec()).to_string())
            .expect("literal"),
        serde_json::to_string(&frame.to_string()).expect("literal")
    );
    std::fs::write(&executable, script).expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    let model = maho_ai::models_generated::MODELS["anthropic"]
        .values()
        .next()
        .expect("model")
        .clone();
    let settings = Arc::new(|| {
        maho_ext_anthropic_subscription::settings::load(
            &serde_json::json!({}),
            &serde_json::Value::Null,
            &Default::default(),
        )
    });
    let oauth = Arc::new(AnthropicSubscriptionOAuth::native(
        Arc::new(maho_ai::auth::credential_store::InMemoryCredentialStore::new()),
        settings,
        executable.clone(),
    ));
    let extension = AnthropicSubscriptionExtension::native(
        oauth,
        executable,
        None,
        directory.path().into(),
        directory.path().join("agent"),
        BTreeMap::new(),
    );
    let options = resident.then(|| {
        let mut options = maho_ai::types::SimpleStreamOptions::default();
        options.stream.session_id = Some("resident".into());
        options.stream.request.stream_kind = Some(maho_ai::types::StreamKind::Main);
        options
    });
    let stream = (extension.stream)(
        &model,
        &Context {
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("hello".into()),
                timestamp: 1,
                client_message_id: None,
                client_turn_id: None,
                details: None,
                prompt_cache_breakpoint: None,
            })],
            ..Default::default()
        },
        options,
    );
    NativeTurn {
        _directory: directory,
        extension,
        stream,
    }
}

/// One native turn whose fixture prints `prelude` after the replay and before `frame`.
async fn turn_after(
    prelude: &[serde_json::Value],
    frame: serde_json::Value,
    resident: bool,
) -> maho_ai::types::AssistantMessage {
    let turn = native_turn(prelude, frame, resident);
    let registry = turn.extension.registry.clone();
    let output = tokio::time::timeout(std::time::Duration::from_secs(10), turn.stream.result())
        .await
        .expect("bounded native turn")
        .expect("output");
    if resident && output.stop_reason == StopReason::Error {
        assert!(registry.lock().await.entries.is_empty());
    }
    if resident
        && output
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("compactionOwner: \"senpi\""))
    {
        assert!(registry.lock().await.bindings.get("resident").is_none());
    }
    if resident && output.stop_reason == StopReason::Stop {
        assert_eq!(registry.lock().await.reapers.len(), 1);
    }
    registry.lock().await.close_all().await.expect("cleanup");
    assert!(registry.lock().await.reapers.is_empty());
    output
}

/// The agent loop sends the prompt and tools as a leading transcript system message (`build_provider_context`), never
/// in `Context.tools`. senpi `index.ts` replays it through `toBuiltinProviderContext`, so Claude Code is spawned with
/// the built-in tools and the custom-tools MCP server.
#[tokio::test]
async fn a_transcript_system_message_exposes_its_tools_to_claude_code() {
    let directory = tempfile::tempdir().expect("directory");
    let executable = directory.path().join("claude");
    let script = "#!/usr/bin/python3\nimport json,sys\nf=json.loads(sys.stdin.readline())\nseen={'tools':sys.argv[sys.argv.index('--tools')+1],'sdkMcpServers':f['request'].get('sdkMcpServers')}\nprint(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':f['request_id'],'response':{}}}),flush=True)\njson.loads(sys.stdin.readline())\nprint(json.dumps({'type':'result','subtype':'success','result':json.dumps(seen),'usage':{'input_tokens':1,'output_tokens':1},'stop_reason':'end_turn'}),flush=True)\nfor line in sys.stdin: pass\n";
    std::fs::write(&executable, script).expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    let model = maho_ai::models_generated::MODELS["anthropic"]
        .values()
        .next()
        .expect("model")
        .clone();
    let oauth = Arc::new(AnthropicSubscriptionOAuth::native(
        Arc::new(maho_ai::auth::credential_store::InMemoryCredentialStore::new()),
        Arc::new(|| {
            maho_ext_anthropic_subscription::settings::load(
                &serde_json::json!({}),
                &serde_json::Value::Null,
                &Default::default(),
            )
        }),
        executable.clone(),
    ));
    let extension = AnthropicSubscriptionExtension::native(
        oauth,
        executable,
        None,
        directory.path().into(),
        directory.path().join("agent"),
        BTreeMap::new(),
    );
    let tool = |name: &str| {
        serde_json::from_value::<maho_ai::types::Tool>(serde_json::json!({"name":name,"description":name,"parameters":{"type":"object","properties":{}}}))
            .expect("tool")
    };
    let context = Context {
        messages: vec![
            Message::System(maho_ai::types::SystemMessage {
                content: UserContent::Text("session prompt".into()),
                stable_prefix: None,
                sections: Default::default(),
                tools_added: vec![tool("read"), tool("bash"), tool("repoSearch")],
                tools_removed: Vec::new(),
                timestamp: 0,
            }),
            Message::User(UserMessage {
                content: UserContent::Text("hello".into()),
                timestamp: 1,
                client_message_id: None,
                client_turn_id: None,
                details: None,
                prompt_cache_breakpoint: None,
            }),
        ],
        ..Default::default()
    };
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        (extension.stream)(&model, &context, None).result(),
    )
    .await
    .expect("bounded native turn")
    .expect("output");
    let Some(ContentBlock::Text(text)) = output.content.first() else {
        panic!("no result text: {:?}", output.error_message);
    };
    let seen: serde_json::Value = serde_json::from_str(&text.text).expect("fixture report");
    assert_eq!(
        seen,
        serde_json::json!({"tools":"Read,Bash","sdkMcpServers":["custom-tools"]})
    );
}

#[tokio::test]
async fn native_turn_handshakes_projects_prompt_and_bills_result() {
    let output = turn(serde_json::json!({"type":"result","subtype":"success","result":"native","usage":{"input_tokens":3,"output_tokens":4},"stop_reason":"end_turn"}), false).await;
    assert_eq!(
        output.stop_reason,
        StopReason::Stop,
        "{:?}",
        output.error_message
    );
    assert_eq!(output.usage.total_tokens, 7);
    assert!(matches!(&output.content[0], ContentBlock::Text(text) if text.text == "native"));
}

#[tokio::test]
async fn overdeep_tool_arguments_are_incomplete_on_block_stop_and_query_failure() {
    use serde_json::json;

    let raw = format!(
        r#"{{"items":{}0{},"dryRun":true}}"#,
        "[".repeat(160),
        "]".repeat(160)
    );
    let start = json!({"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call","name":"Edit","input":{}}}});
    let delta = json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":raw}}});
    let stop = json!({"type":"stream_event","event":{"type":"content_block_stop","index":0}});
    let closed = turn_after(
        &[start.clone(), delta.clone(), stop],
        json!({"type":"result","subtype":"success","result":"","stop_reason":"tool_use","usage":{}}),
        false,
    ).await;
    let cut = turn_after(
        &[start, delta],
        json!({"type":"result","subtype":"error_during_execution","is_error":true,"errors":["failed"],"usage":{}}),
        false,
    ).await;
    assert_eq!(closed.stop_reason, StopReason::ToolUse);
    assert_eq!(cut.stop_reason, StopReason::Error);
    for output in [closed, cut] {
        let [ContentBlock::ToolCall(call)] = output.content.as_slice() else {
            panic!("expected one tool call");
        };
        assert!(call.arguments.is_empty());
        assert_eq!(call.incomplete, Some(true));
        assert!(call.error_message.is_some());
    }
}

#[tokio::test]
async fn structured_model_refusal_terminates_before_content() {
    let output = turn(serde_json::json!({"type":"system","subtype":"model_refusal_no_fallback","api_refusal_category":"cyber","api_refusal_explanation":"blocked","content":"Claude refused this request."}), false).await;
    assert_eq!(output.stop_reason, StopReason::Error);
    assert_eq!(
        output.error_message.as_deref(),
        Some("Claude refused this request (cyber): blocked")
    );
    assert!(output.content.is_empty());
}

#[tokio::test]
async fn legacy_assistant_refusal_is_surfaced() {
    let output = turn(serde_json::json!({"type":"assistant","message":{"stop_reason":"refusal","stop_details":{"category":"cyber","explanation":"blocked"}}}), false).await;
    assert_eq!(output.stop_reason, StopReason::Error);
    assert_eq!(
        output.error_message.as_deref(),
        Some("Claude refused this request (cyber): blocked")
    );
    assert!(output.content.is_empty());
}

#[tokio::test]
async fn native_failure_bills_tokens_and_returns_error_event() {
    let output = turn(serde_json::json!({"type":"result","subtype":"error_during_execution","errors":["failed"],"is_error":true,"usage":{"input_tokens":5,"output_tokens":2}}), false).await;
    assert_eq!(output.stop_reason, StopReason::Error);
    assert_eq!(output.usage.total_tokens, 7);
    assert!(output.error_message.is_some());
}

#[tokio::test]
async fn resident_failure_bills_tokens_and_removes_closed_process() {
    let output = turn(serde_json::json!({"type":"result","subtype":"error_during_execution","errors":["failed"],"is_error":true,"usage":{"input_tokens":5,"output_tokens":2}}), true).await;
    assert_eq!(output.stop_reason, StopReason::Error);
    assert_eq!(output.usage.total_tokens, 7);
    assert_eq!(output.diagnostics.expect("continuity").len(), 1);
}

#[tokio::test]
async fn native_factory_shares_resident_registry_and_cancels_reaper_on_close() {
    let output = turn(serde_json::json!({"type":"result","subtype":"success","result":"native","usage":{"input_tokens":3,"output_tokens":4},"stop_reason":"end_turn"}), true).await;
    assert_eq!(output.stop_reason, StopReason::Stop);
    assert_eq!(output.diagnostics.expect("continuity").len(), 1);
}

#[tokio::test]
async fn managed_native_failure_rotates_only_before_visible_delta() {
    use maho_ext_anthropic_subscription::accounts::{
        AccountSlot, AccountSource, add_account, empty_credential,
    };
    for visible in [false, true] {
        let directory = tempfile::tempdir().expect("directory");
        let executable = directory.path().join("claude");
        let attempts = directory.path().join("attempts");
        let script = format!(
            "#!/usr/bin/python3\nimport json,sys,os\nf=json.loads(sys.stdin.readline())\nprint(json.dumps({{'type':'control_response','response':{{'subtype':'success','request_id':f['request_id'],'response':{{}}}}}}),flush=True)\nf=json.loads(sys.stdin.readline())\nslot=os.environ['CLAUDE_CODE_OAUTH_TOKEN']\nwith open({},'a') as log: log.write(slot+'\\n')\nif slot=='fixture-a':\n if {}:\n  print(json.dumps({{'type':'stream_event','event':{{'type':'content_block_start','index':0,'content_block':{{'type':'text','text':''}}}}}}),flush=True)\n  print(json.dumps({{'type':'stream_event','event':{{'type':'content_block_delta','index':0,'delta':{{'type':'text_delta','text':'partial'}}}}}}),flush=True)\n print(json.dumps({{'type':'result','subtype':'error_during_execution','errors':['rate_limit'],'is_error':True}}),flush=True)\nelse:\n print(json.dumps({{'type':'result','subtype':'success','result':'rotated','usage':{{}},'stop_reason':'end_turn'}}),flush=True)\nfor line in sys.stdin: pass\n",
            serde_json::to_string(attempts.to_str().expect("path")).expect("literal"),
            if visible { "True" } else { "False" }
        );
        std::fs::write(&executable, script).expect("script");
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
            .expect("permissions");
        let store = Arc::new(maho_ai::auth::credential_store::InMemoryCredentialStore::new());
        let mut credential = empty_credential();
        for name in ["a", "b"] {
            credential = add_account(
                &credential,
                AccountSlot {
                    name: name.into(),
                    display_name: None,
                    refresh: "fixture".into(),
                    access: format!("fixture-{name}"),
                    expires: 9_000_000_000_000_000.0,
                    source: AccountSource::Login,
                    blocked_until: None,
                    block_reason: None,
                    ..Default::default()
                },
            )
            .expect("slot");
        }
        credential
            .extra
            .insert("pinned".into(), serde_json::json!("a"));
        store
            .modify(
                "anthropic-subscription",
                Box::new(move |_| Box::pin(async move { Ok(Some(Credential::OAuth(credential))) })),
                None,
            )
            .await
            .expect("seed");
        let settings = Arc::new(|| {
            maho_ext_anthropic_subscription::settings::load(
                &serde_json::json!({}),
                &serde_json::Value::Null,
                &Default::default(),
            )
        });
        let oauth = Arc::new(AnthropicSubscriptionOAuth::native(
            store.clone(),
            settings,
            executable.clone(),
        ));
        let agent_dir = directory.path().join("agent");
        let mut settings_manager = maho_core::settings_manager::SettingsManager::create(
            &agent_dir.to_string_lossy(),
            &agent_dir.to_string_lossy(),
            &agent_dir.to_string_lossy(),
            false,
        );
        maho_core::provider_consent::record_rotation_consent(
            &mut settings_manager,
            "anthropic-subscription",
        )
        .expect("record rotation consent");
        let extension = AnthropicSubscriptionExtension::native(
            oauth,
            executable,
            None,
            directory.path().into(),
            agent_dir,
            Default::default(),
        );
        let model = maho_ai::models_generated::MODELS["anthropic"]
            .values()
            .next()
            .expect("model")
            .clone();
        let stream = (extension.stream)(
            &model,
            &Context {
                messages: vec![Message::User(UserMessage {
                    content: UserContent::Text("hello".into()),
                    timestamp: 1,
                    client_message_id: None,
                    client_turn_id: None,
                    details: None,
                    prompt_cache_breakpoint: None,
                })],
                ..Default::default()
            },
            None,
        );
        let output = tokio::time::timeout(std::time::Duration::from_secs(10), stream.result())
            .await
            .expect("bounded turn")
            .expect("output");
        assert_eq!(
            std::fs::read_to_string(attempts).expect("attempt log"),
            if visible {
                "fixture-a\n"
            } else {
                "fixture-a\nfixture-b\n"
            }
        );
        assert_eq!(
            output.stop_reason,
            if visible {
                StopReason::Error
            } else {
                StopReason::Stop
            }
        );
        if visible {
            assert!(
                output
                    .error_message
                    .expect("error")
                    .starts_with("senpi:no-turn-retry:")
            );
        } else {
            assert!(matches!(&output.content[0],ContentBlock::Text(text) if text.text=="rotated"));
        }
        let stored = store
            .read("anthropic-subscription", None)
            .await
            .expect("read")
            .expect("stored")
            .into_oauth()
            .expect("oauth");
        assert_eq!(stored.extra["accounts"][0]["blockReason"], "rate_limit");
    }
}

#[tokio::test]
async fn rotation_consent_gates_anthropic_subscription_stream() {
    use maho_ext_anthropic_subscription::accounts::{
        AccountSlot, AccountSource, add_account, empty_credential,
    };
    let directory = tempfile::tempdir().expect("directory");
    let executable = directory.path().join("claude");
    let attempts = directory.path().join("attempts");
    let script = format!(
        "#!/usr/bin/python3\nimport json,sys,os\nf=json.loads(sys.stdin.readline())\nprint(json.dumps({{'type':'control_response','response':{{'subtype':'success','request_id':f['request_id'],'response':{{}}}}}}),flush=True)\nf=json.loads(sys.stdin.readline())\nslot=os.environ['CLAUDE_CODE_OAUTH_TOKEN']\nwith open({},'a') as log: log.write(slot+'\\n')\nif slot=='fixture-a':\n print(json.dumps({{'type':'result','subtype':'error_during_execution','errors':['rate_limit'],'is_error':True}}),flush=True)\nelse:\n print(json.dumps({{'type':'result','subtype':'success','result':'rotated','usage':{{}},'stop_reason':'end_turn'}}),flush=True)\nfor line in sys.stdin: pass\n",
        serde_json::to_string(attempts.to_str().expect("path")).expect("literal")
    );
    std::fs::write(&executable, script).expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");

    let agent_dir = directory.path().join("agent");
    let mut settings_manager = maho_core::settings_manager::SettingsManager::create(
        &agent_dir.to_string_lossy(),
        &agent_dir.to_string_lossy(),
        &agent_dir.to_string_lossy(),
        false,
    );

    let make_run = |store: Arc<dyn CredentialStore>| {
        let executable = executable.clone();
        let agent_dir = agent_dir.clone();
        let directory = directory.path().to_path_buf();
        async move {
            let settings = Arc::new(|| {
                maho_ext_anthropic_subscription::settings::load(
                    &serde_json::json!({}),
                    &serde_json::Value::Null,
                    &Default::default(),
                )
            });
            let oauth = Arc::new(AnthropicSubscriptionOAuth::native(
                store,
                settings,
                executable.clone(),
            ));
            let extension = AnthropicSubscriptionExtension::native(
                oauth,
                executable,
                None,
                directory,
                agent_dir,
                Default::default(),
            );
            let model = maho_ai::models_generated::MODELS["anthropic"]
                .values()
                .next()
                .expect("model")
                .clone();
            let stream = (extension.stream)(
                &model,
                &Context {
                    messages: vec![Message::User(UserMessage {
                        content: UserContent::Text("hello".into()),
                        timestamp: 1,
                        client_message_id: None,
                        client_turn_id: None,
                        details: None,
                        prompt_cache_breakpoint: None,
                    })],
                    ..Default::default()
                },
                None,
            );
            tokio::time::timeout(std::time::Duration::from_secs(10), stream.result())
                .await
                .expect("bounded turn")
                .expect("output")
        }
    };

    let seed_store = || async {
        let store = Arc::new(maho_ai::auth::credential_store::InMemoryCredentialStore::new());
        let mut credential = empty_credential();
        for name in ["a", "b"] {
            credential = add_account(
                &credential,
                AccountSlot {
                    name: name.into(),
                    display_name: None,
                    refresh: "fixture".into(),
                    access: format!("fixture-{name}"),
                    expires: 9_000_000_000_000_000.0,
                    source: AccountSource::Login,
                    blocked_until: None,
                    block_reason: None,
                    ..Default::default()
                },
            )
            .expect("slot");
        }
        credential
            .extra
            .insert("pinned".into(), serde_json::json!("a"));
        store
            .modify(
                "anthropic-subscription",
                Box::new(move |_| Box::pin(async move { Ok(Some(Credential::OAuth(credential))) })),
                None,
            )
            .await
            .expect("seed");
        store
    };

    // 1. Two accounts and no consent -> exact attempt sequence [a1] and error text contains notice
    let _ = std::fs::remove_file(&attempts);
    let output1 = make_run(seed_store().await).await;
    assert_eq!(
        std::fs::read_to_string(&attempts).expect("attempts"),
        "fixture-a\n"
    );
    assert_eq!(output1.stop_reason, StopReason::Error);
    assert!(output1.error_message.as_deref().unwrap_or_default().contains("Automatic rotation across 2 accounts is off. Enable it with `mhc auth consent anthropic-subscription --rotation`."));

    // 2. With consent -> exact attempt sequence [a1, a2]
    let _ = std::fs::remove_file(&attempts);
    maho_core::provider_consent::record_rotation_consent(
        &mut settings_manager,
        "anthropic-subscription",
    )
    .expect("record");
    let output2 = make_run(seed_store().await).await;
    assert_eq!(
        std::fs::read_to_string(&attempts).expect("attempts"),
        "fixture-a\nfixture-b\n"
    );
    assert_eq!(output2.stop_reason, StopReason::Stop);

    // 3. After --revoke -> exact attempt sequence [a1] and error text contains notice
    let _ = std::fs::remove_file(&attempts);
    maho_core::provider_consent::revoke_rotation_consent(
        &mut settings_manager,
        "anthropic-subscription",
    )
    .expect("revoke");
    let output3 = make_run(seed_store().await).await;
    assert_eq!(
        std::fs::read_to_string(&attempts).expect("attempts"),
        "fixture-a\n"
    );
    assert_eq!(output3.stop_reason, StopReason::Error);
    assert!(output3.error_message.as_deref().unwrap_or_default().contains("Automatic rotation across 2 accounts is off. Enable it with `mhc auth consent anthropic-subscription --rotation`."));
}

#[tokio::test]
async fn cli_account_blocks_rotate_with_consent_and_survive_fresh_stream_state() {
    use crate::fixture_credential_store::DiskStore;
    use maho_ext_anthropic_subscription::accounts::{
        AccountSlot, AccountStore, add_account, empty_credential,
    };
    use serde_json::{Value, json};

    const PROVIDER: &str = "anthropic-subscription";
    const FIRST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SECOND: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    for (failure, reason) in [
        ("You've hit your session limit · resets 3pm", "rate_limit"),
        ("authentication_failed: token revoked", "auth_error"),
    ] {
        let fixture = tempfile::tempdir().expect("fixture");
        let agent_dir = fixture.path().join("agent");
        std::fs::create_dir(&agent_dir).expect("agent directory");
        let auth_path = agent_dir.join("auth.json");
        let account_root = agent_dir.join("anthropic-subscription-claude");
        assert_eq!(
            maho_core::config::claude_cli_account_root(&agent_dir),
            account_root,
            "run fixture without a host Claude account-root override"
        );
        let shared = fixture.path().join("shared");
        let executable = fixture.path().join("claude-fixture");
        let attempts = fixture.path().join("attempts");
        let script = format!(
            r#"#!/usr/bin/python3
import json, os, sys
f = json.loads(sys.stdin.readline())
print(json.dumps({{'type':'control_response','response':{{'subtype':'success','request_id':f['request_id'],'response':{{'account':{{'apiProvider':'firstParty'}}}}}}}}),flush=True)
f = json.loads(sys.stdin.readline())
slot = os.path.basename(os.environ['CLAUDE_CONFIG_DIR'])
assert 'CLAUDE_CODE_OAUTH_TOKEN' not in os.environ
with open({}, 'a') as log:
    log.write(slot + '\n')
if slot == '{FIRST}':
    print(json.dumps({{'type':'result','subtype':'error_during_execution','errors':[{}],'is_error':True}}),flush=True)
else:
    assert slot == '{SECOND}'
    print(json.dumps({{'type':'result','subtype':'success','result':'rotated','usage':{{}},'stop_reason':'end_turn'}}),flush=True)
for line in sys.stdin: pass
"#,
            json!(attempts),
            json!(failure),
        );
        std::fs::write(&executable, script).expect("fixture script");
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
            .expect("executable fixture");
        let agent = agent_dir.to_string_lossy();
        let mut manager =
            maho_core::settings_manager::SettingsManager::create(&agent, &agent, &agent, false);
        maho_core::provider_consent::record_consent(&mut manager, PROVIDER)
            .expect("base provider consent");
        maho_core::provider_consent::record_rotation_consent(&mut manager, PROVIDER)
            .expect("rotation consent");
        let mut credential = empty_credential();
        for (name, dir_id) in [("fixture-first", FIRST), ("fixture-second", SECOND)] {
            credential = add_account(
                &credential,
                AccountSlot {
                    name: name.into(),
                    store: Some(AccountStore::ClaudeCli),
                    dir_id: Some(dir_id.into()),
                    ..Default::default()
                },
            )
            .expect("CLI account");
        }
        credential
            .extra
            .insert("pinned".into(), json!("fixture-first"));
        let model = maho_ai::models_generated::MODELS["anthropic"]
            .values()
            .next()
            .expect("model")
            .clone();
        let context = Context {
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("hello".into()),
                timestamp: 1,
                client_message_id: None,
                client_turn_id: None,
                details: None,
                prompt_cache_breakpoint: None,
            })],
            ..Default::default()
        };

        DiskStore::new(&auth_path)
            .modify(
                PROVIDER,
                Box::new(move |_| Box::pin(async move { Ok(Some(Credential::OAuth(credential))) })),
                None,
            )
            .await
            .expect("seed auth.json");
        for expected in [format!("{FIRST}\n{SECOND}\n"), format!("{SECOND}\n")] {
            let store = Arc::new(DiskStore::new(&auth_path));
            let deps = maho_ext_anthropic_subscription::stream::StreamDeps {
                executable: executable.clone(),
                source: None,
                cwd: fixture.path().to_owned(),
                agent_dir: agent_dir.clone(),
                environment: [
                    (
                        "CLAUDE_CONFIG_DIR".into(),
                        shared.to_string_lossy().into_owned(),
                    ),
                    ("HOME".into(), fixture.path().to_string_lossy().into_owned()),
                ]
                .into(),
                settings: maho_ext_anthropic_subscription::settings::load(
                    &json!({}),
                    &Value::Null,
                    &Default::default(),
                ),
                store: store.clone(),
                refresh: Arc::new(Flow),
                registry: Default::default(),
                watch: Default::default(),
                now: Arc::new(|| 1_700_000_000_000),
                linked_boundary: maho_ext_anthropic_subscription::claude_cli_linked_login::LinkedBoundary::default(),
            };
            let stream = maho_ext_anthropic_subscription::stream::stream_anthropic_subscription(
                model.clone(),
                context.clone(),
                None,
                deps,
            );
            let output = tokio::time::timeout(std::time::Duration::from_secs(10), stream.result())
                .await
                .expect("bounded fixture")
                .expect("output");
            assert_eq!(
                output.stop_reason,
                StopReason::Stop,
                "{:?}",
                output.error_message
            );
            assert_eq!(
                std::fs::read_to_string(&attempts).expect("attempt paths"),
                expected
            );
            std::fs::remove_file(&attempts).expect("reset attempt log");

            let stored = store
                .read(PROVIDER, None)
                .await
                .expect("read")
                .expect("stored");
            let first = &stored.as_oauth().expect("oauth").extra["accounts"][0];
            assert_eq!(first["blockReason"], reason);
            assert_eq!(first["blockedAt"], json!(1_700_000_000_000_f64));
            if reason == "auth_error" {
                assert_eq!(first["authVerdict"]["dirId"], FIRST);
            }
            assert!(first.get("access").is_none() && first.get("refresh").is_none());
        }
        let log = std::fs::read_to_string(agent_dir.join("logs/session.log")).expect("session log");
        let blocks: Vec<Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).expect("log JSON"))
            .filter(|event: &Value| event["event"] == "account_blocked")
            .collect();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["reason"], reason);
        assert_eq!(blocks[0]["source"], "shared");
        assert!(blocks[0]["actor"].is_string());
        assert!(!blocks[0].to_string().contains("fixture-first"));
        assert!(!blocks[0].to_string().contains(failure));
        let failovers: Vec<Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).expect("log JSON"))
            .filter(|event: &Value| event["event"] == "account_failover")
            .collect();
        assert_eq!(failovers.len(), 1, "{failovers:?}");
        assert_eq!(failovers[0]["reason"], reason);
        assert_eq!(
            failovers[0]["from"],
            maho_ext_anthropic_subscription::seat_digest::seat_digest(
                "fixture-first",
                Some(agent_dir.as_path())
            )
        );
        assert_eq!(
            failovers[0]["to"],
            maho_ext_anthropic_subscription::seat_digest::seat_digest(
                "fixture-second",
                Some(agent_dir.as_path())
            )
        );
        assert!(
            failovers[0]["error"]
                .as_str()
                .is_some_and(|error| error.contains(failure)),
            "{failovers:?}"
        );
        assert!(!failovers[0].to_string().contains("fixture-first"));
    }
}

async fn managed_turn(
    script_body: &str,
    settings: serde_json::Value,
    consent: bool,
) -> (maho_ai::types::AssistantMessage, String, String) {
    use maho_ext_anthropic_subscription::accounts::{
        AccountSlot, AccountSource, add_account, empty_credential,
    };
    let directory = tempfile::tempdir().expect("directory");
    let executable = directory.path().join("claude");
    let attempts = directory.path().join("attempts");
    let prompts = directory.path().join("prompts");
    let script = format!(
        "#!/usr/bin/python3\nimport json,sys,os\nf=json.loads(sys.stdin.readline())\nprint(json.dumps({{'type':'control_response','response':{{'subtype':'success','request_id':f['request_id'],'response':{{}}}}}}),flush=True)\nf=json.loads(sys.stdin.readline())\nslot=os.environ['CLAUDE_CODE_OAUTH_TOKEN']\nwith open({},'a') as log: log.write(slot+'\\n')\nwith open({},'a') as log: log.write(json.dumps(f['message']['content'])+'\\n')\n{script_body}\nfor line in sys.stdin: pass\n",
        serde_json::to_string(attempts.to_str().expect("path")).expect("literal"),
        serde_json::to_string(prompts.to_str().expect("path")).expect("literal"),
    );
    std::fs::write(&executable, script).expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    let store = Arc::new(maho_ai::auth::credential_store::InMemoryCredentialStore::new());
    let mut credential = empty_credential();
    for name in ["a", "b"] {
        credential = add_account(
            &credential,
            AccountSlot {
                name: name.into(),
                refresh: "fixture".into(),
                access: format!("fixture-{name}"),
                expires: 9_000_000_000_000_000.0,
                source: AccountSource::Login,
                ..Default::default()
            },
        )
        .expect("slot");
    }
    credential
        .extra
        .insert("pinned".into(), serde_json::json!("a"));
    store
        .modify(
            "anthropic-subscription",
            Box::new(move |_| Box::pin(async move { Ok(Some(Credential::OAuth(credential))) })),
            None,
        )
        .await
        .expect("seed");
    let settings = Arc::new(move || {
        maho_ext_anthropic_subscription::settings::load(
            &settings,
            &serde_json::Value::Null,
            &Default::default(),
        )
    });
    let oauth = Arc::new(AnthropicSubscriptionOAuth::native(
        store.clone(),
        settings,
        executable.clone(),
    ));
    let agent_dir = directory.path().join("agent");
    if consent {
        let mut settings_manager = maho_core::settings_manager::SettingsManager::create(
            &agent_dir.to_string_lossy(),
            &agent_dir.to_string_lossy(),
            &agent_dir.to_string_lossy(),
            false,
        );
        maho_core::provider_consent::record_rotation_consent(
            &mut settings_manager,
            "anthropic-subscription",
        )
        .expect("record rotation consent");
    }
    let extension = AnthropicSubscriptionExtension::native(
        oauth,
        executable,
        None,
        directory.path().into(),
        agent_dir,
        Default::default(),
    );
    let model = maho_ai::models_generated::MODELS["anthropic"]
        .values()
        .next()
        .expect("model")
        .clone();
    let mut answer =
        maho_ai::providers::faux::faux_assistant_message("earlier answer", Default::default());
    answer.api = "anthropic-messages".into();
    answer.provider = "anthropic".into();
    answer.model = "claude-test".into();
    let stream = (extension.stream)(
        &model,
        &Context {
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("earlier".into()),
                    timestamp: 1,
                    client_message_id: None,
                    client_turn_id: None,
                    details: None,
                    prompt_cache_breakpoint: None,
                }),
                Message::Assistant(std::sync::Arc::new(answer)),
                Message::User(UserMessage {
                    content: UserContent::Text("hello".into()),
                    timestamp: 2,
                    client_message_id: None,
                    client_turn_id: None,
                    details: None,
                    prompt_cache_breakpoint: None,
                }),
            ],
            ..Default::default()
        },
        None,
    );
    let output = tokio::time::timeout(std::time::Duration::from_secs(10), stream.result())
        .await
        .expect("bounded turn")
        .expect("output");
    (
        output,
        std::fs::read_to_string(&attempts).unwrap_or_default(),
        std::fs::read_to_string(&prompts).unwrap_or_default(),
    )
}

/// senpi#8628: a one-shot request refused for its cache breakpoint before any visible output is sent
/// once more without senpi's breakpoint; the retry carries no cache_control and reports the diagnostic.
#[tokio::test]
async fn a_one_shot_cache_breakpoint_refusal_retries_once_without_the_breakpoint() {
    let body = "blocks=f['message']['content']\nif any(isinstance(block, dict) and 'cache_control' in block for block in blocks):\n print(json.dumps({'type':'result','subtype':'success','is_error':True,'api_error_status':400,'result':'API Error: 400 invalid_request_error: cache_control block must not come after a 5-minute block'}),flush=True)\nelse:\n print(json.dumps({'type':'result','subtype':'success','result':'retried without breakpoint','usage':{},'stop_reason':'end_turn'}),flush=True)";
    let (output, attempts, prompts) = managed_turn(body, serde_json::json!({}), true).await;
    assert_eq!(
        output.stop_reason,
        StopReason::Stop,
        "{:?}",
        output.error_message
    );
    assert!(
        output.content.iter().any(|block| {
            matches!(block, ContentBlock::Text(text) if text.text == "retried without breakpoint")
        }),
        "{:?}",
        output.content
    );
    assert_eq!(
        attempts.lines().count(),
        2,
        "the refused attempt, then one retry without the breakpoint"
    );
    let prompts: Vec<Vec<serde_json::Value>> = prompts
        .lines()
        .map(|line| serde_json::from_str(line).expect("prompt"))
        .collect();
    assert_eq!(prompts.len(), 2);
    assert!(
        prompts[0]
            .iter()
            .any(|block| block.get("cache_control").is_some()),
        "{:?}",
        prompts[0]
    );
    assert!(
        prompts[1]
            .iter()
            .all(|block| block.get("cache_control").is_none()),
        "{:?}",
        prompts[1]
    );
    assert!(output.diagnostics.as_ref().is_some_and(|diagnostics| {
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic.kind == "claude_sdk_oauth_cache_breakpoint_rejected")
    }));
}

/// senpi#8628: the resident lane never enters the one-shot breakpoint retry: its registry re-seeds
/// once itself and the second refusal ends the turn without a third process.
#[tokio::test]
async fn a_resident_cache_breakpoint_refusal_does_not_enter_the_one_shot_retry() {
    let directory = tempfile::tempdir().expect("directory");
    let executable = directory.path().join("claude");
    let starts = directory.path().join("starts");
    std::fs::write(&executable, format!("#!/usr/bin/python3\nimport json,sys\nstarts={}\nopen(starts,'a').write('x')\nfor line in sys.stdin:\n f=json.loads(line)\n if f['type']=='control_request':\n  print(json.dumps({{'type':'control_response','response':{{'subtype':'success','request_id':f['request_id'],'response':{{}}}}}}),flush=True)\n  continue\n print(json.dumps({{'type':'user','isReplay':True,'uuid':f['uuid']}}),flush=True)\n print(json.dumps({{'type':'result','subtype':'success','is_error':True,'api_error_status':400,'result':'API Error: 400 invalid_request_error: cache_control block must not come after a 5-minute block','user_message_uuid':f['uuid']}}),flush=True)\n", serde_json::to_string(starts.to_str().expect("path")).expect("literal"))).expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    let settings = Arc::new(|| {
        maho_ext_anthropic_subscription::settings::load(
            &serde_json::json!({}),
            &serde_json::Value::Null,
            &Default::default(),
        )
    });
    let oauth = Arc::new(AnthropicSubscriptionOAuth::native(
        Arc::new(maho_ai::auth::credential_store::InMemoryCredentialStore::new()),
        settings,
        executable.clone(),
    ));
    let extension = AnthropicSubscriptionExtension::native(
        oauth,
        executable,
        None,
        directory.path().into(),
        directory.path().join("agent"),
        BTreeMap::new(),
    );
    let model = maho_ai::models_generated::MODELS["anthropic"]
        .values()
        .next()
        .expect("model")
        .clone();
    let mut options = maho_ai::types::SimpleStreamOptions::default();
    options.stream.session_id = Some("resident".into());
    options.stream.request.stream_kind = Some(maho_ai::types::StreamKind::Main);
    let stream = (extension.stream)(
        &model,
        &Context {
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("hello".into()),
                timestamp: 1,
                client_message_id: None,
                client_turn_id: None,
                details: None,
                prompt_cache_breakpoint: None,
            })],
            ..Default::default()
        },
        Some(options),
    );
    let output = tokio::time::timeout(std::time::Duration::from_secs(10), stream.result())
        .await
        .expect("bounded resident turn")
        .expect("output");
    assert_eq!(output.stop_reason, StopReason::Error);
    assert!(
        output
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("cache_control block must not come after")),
        "{:?}",
        output.error_message
    );
    assert_eq!(
        std::fs::read_to_string(&starts).expect("starts"),
        "xx",
        "the rejected resident attempt and its registry re-seed, with no one-shot retry after them"
    );
    assert!(!output.diagnostics.as_ref().is_some_and(|diagnostics| {
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic.kind == "claude_sdk_oauth_cache_breakpoint_rejected")
    }));
    extension
        .registry
        .lock()
        .await
        .close_all()
        .await
        .expect("cleanup");
}

const RATE_LIMIT_ON_A: &str = "if slot=='fixture-a':\n print(json.dumps({'type':'result','subtype':'error_during_execution','errors':['rate_limit'],'is_error':True}),flush=True)\nelse:\n print(json.dumps({'type':'result','subtype':'success','result':'rotated','usage':{},'stop_reason':'end_turn'}),flush=True)";

#[tokio::test]
async fn account_fallback_off_keeps_the_turn_on_the_selected_account() {
    let (output, attempts, _) = managed_turn(
        RATE_LIMIT_ON_A,
        serde_json::json!({"anthropicSubscriptionProvider":{"accountFallback":false}}),
        true,
    )
    .await;
    assert_eq!(attempts, "fixture-a\n");
    assert_eq!(output.stop_reason, StopReason::Error);
    let (output, attempts, _) = managed_turn(RATE_LIMIT_ON_A, serde_json::json!({}), true).await;
    assert_eq!(attempts, "fixture-a\nfixture-b\n");
    assert_eq!(output.stop_reason, StopReason::Stop);
}

#[tokio::test]
async fn a_native_compaction_while_senpi_owns_compaction_stops_the_turn() {
    let body = "print(json.dumps({'type':'system','subtype':'compact_boundary','compact_metadata':{'trigger':'auto','pre_tokens':10}}),flush=True)\nprint(json.dumps({'type':'result','subtype':'success','result':'compacted','usage':{},'stop_reason':'end_turn'}),flush=True)";
    let (output, attempts, _) = managed_turn(body, serde_json::json!({}), true).await;
    assert_eq!(attempts, "fixture-a\n");
    assert_eq!(output.stop_reason, StopReason::Error);
    assert!(
        output
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("compactionOwner: \"senpi\""))
    );
    let (output, _, _) = managed_turn(
        body,
        serde_json::json!({"anthropicSubscriptionProvider":{"compactionOwner":"sdk"}}),
        true,
    )
    .await;
    assert_eq!(output.stop_reason, StopReason::Stop);
}

#[tokio::test]
async fn a_native_compaction_on_the_resident_lane_stops_the_turn_and_drops_the_lineage() {
    let boundary = serde_json::json!({"type":"system","subtype":"compact_boundary","compact_metadata":{"trigger":"auto","pre_tokens":10}});
    let result = serde_json::json!({"type":"result","subtype":"success","result":"compacted","usage":{},"stop_reason":"end_turn"});
    let output = turn_after(std::slice::from_ref(&boundary), result.clone(), true).await;
    assert_eq!(output.stop_reason, StopReason::Error);
    assert!(
        output
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("compactionOwner: \"senpi\""))
    );
    assert!(output.content.is_empty());
    let output = turn_after(&[], result, true).await;
    assert_eq!(output.stop_reason, StopReason::Stop);
}

#[tokio::test]
async fn a_managed_one_shot_prompt_marks_its_history_for_the_one_hour_cache() {
    let body = "print(json.dumps({'type':'result','subtype':'success','result':'ok','usage':{},'stop_reason':'end_turn'}),flush=True)";
    let (output, _, prompts) = managed_turn(body, serde_json::json!({}), true).await;
    assert_eq!(output.stop_reason, StopReason::Stop);
    let blocks: Vec<serde_json::Value> =
        serde_json::from_str(prompts.lines().next().expect("prompt")).expect("blocks");
    let marked: Vec<_> = blocks
        .iter()
        .filter_map(|block| block.get("cache_control"))
        .collect();
    assert_eq!(
        marked,
        [&serde_json::json!({"type":"ephemeral","ttl":"1h"})]
    );
}

/// senpi#2988: one ambient one-shot turn through a fake Claude Code that answers `initialize` with `account`,
/// returning the turn's output, each spawn's pinned `CLAUDE_CODE_PROMPT_CACHE_TTL`, and the prompt's cache markers.
async fn ambient_one_shot_turn(
    account: &str,
    environment: BTreeMap<String, String>,
    history: bool,
) -> (
    maho_ai::types::AssistantMessage,
    Vec<String>,
    Vec<serde_json::Value>,
) {
    let directory = tempfile::tempdir().expect("directory");
    let executable = directory.path().join("claude");
    let prompts = directory.path().join("prompts");
    let spawns = directory.path().join("spawns");
    let script = format!(
        "#!/usr/bin/python3\nimport json,sys,os\nf=json.loads(sys.stdin.readline())\nassert f['request']['subtype']=='initialize'\nwith open({},'a') as log: log.write(os.environ.get('CLAUDE_CODE_PROMPT_CACHE_TTL','')+'\\n')\nprint(json.dumps({{'type':'control_response','response':{{'subtype':'success','request_id':f['request_id'],'response':{{'account':{}}}}}}}),flush=True)\nline=sys.stdin.readline()\nif not line: sys.exit(0)\nf=json.loads(line)\nwith open({},'a') as log: log.write(json.dumps(f['message']['content'])+'\\n')\nprint(json.dumps({{'type':'result','subtype':'success','result':'ok','usage':{{}},'stop_reason':'end_turn'}}),flush=True)\nfor line in sys.stdin: pass\n",
        serde_json::to_string(spawns.to_str().expect("path")).expect("literal"),
        account,
        serde_json::to_string(prompts.to_str().expect("path")).expect("literal"),
    );
    std::fs::write(&executable, script).expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    let settings = Arc::new(|| {
        maho_ext_anthropic_subscription::settings::load(
            &serde_json::json!({}),
            &serde_json::Value::Null,
            &Default::default(),
        )
    });
    let oauth = Arc::new(AnthropicSubscriptionOAuth::native(
        Arc::new(maho_ai::auth::credential_store::InMemoryCredentialStore::new()),
        settings,
        executable.clone(),
    ));
    let extension = AnthropicSubscriptionExtension::native(
        oauth,
        executable,
        None,
        directory.path().into(),
        directory.path().join("agent"),
        environment,
    );
    let model = maho_ai::models_generated::MODELS["anthropic"]
        .values()
        .next()
        .expect("model")
        .clone();
    let mut messages = Vec::new();
    if history {
        let mut answer =
            maho_ai::providers::faux::faux_assistant_message("earlier answer", Default::default());
        answer.api = "anthropic-messages".into();
        answer.provider = "anthropic".into();
        answer.model = "claude-test".into();
        messages.push(Message::User(UserMessage {
            content: UserContent::Text("earlier".into()),
            timestamp: 1,
            client_message_id: None,
            client_turn_id: None,
            details: None,
            prompt_cache_breakpoint: None,
        }));
        messages.push(Message::Assistant(std::sync::Arc::new(answer)));
    }
    messages.push(Message::User(UserMessage {
        content: UserContent::Text("hello".into()),
        timestamp: 2,
        client_message_id: None,
        client_turn_id: None,
        details: None,
        prompt_cache_breakpoint: None,
    }));
    let context = Context {
        messages,
        ..Default::default()
    };
    let stream = (extension.stream)(&model, &context, None);
    let output = tokio::time::timeout(std::time::Duration::from_secs(10), stream.result())
        .await
        .expect("bounded turn")
        .expect("output");
    let spawned: Vec<String> = std::fs::read_to_string(&spawns)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    let marked: Vec<serde_json::Value> = std::fs::read_to_string(&prompts)
        .ok()
        .and_then(|prompts| {
            serde_json::from_str::<Vec<serde_json::Value>>(prompts.lines().next()?).ok()
        })
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|block| block.get("cache_control").cloned())
                .collect()
        })
        .unwrap_or_default();
    (output, spawned, marked)
}

fn subscription_account() -> &'static str {
    r#"{"subscriptionType":"Claude Max","apiProvider":"firstParty"}"#
}

/// senpi#2988: Claude Code's own login is a subscription or an API key, so a one-shot prompt on the ambient lane asks
/// the login's account before its first request and marks its history for that account's cache lifetime.
#[tokio::test]
async fn an_ambient_one_shot_prompt_marks_its_history_for_the_login_kind_cache() {
    let (output, spawned, marked) =
        ambient_one_shot_turn(subscription_account(), BTreeMap::new(), true).await;
    assert_eq!(
        output.stop_reason,
        StopReason::Stop,
        "{:?}",
        output.error_message
    );
    assert_eq!(
        spawned,
        ["", "1h"],
        "the login is asked, then the request pinned"
    );
    assert_eq!(marked, [serde_json::json!({"type":"ephemeral","ttl":"1h"})]);
}

/// senpi#2988: an API-key or non-first-party login writes five-minute caches, so its history is marked 5m.
#[tokio::test]
async fn an_ambient_api_key_one_shot_prompt_marks_its_history_for_five_minutes() {
    for account in [
        r#"{"tokenSource":"none","apiProvider":"firstParty"}"#,
        r#"{"subscriptionType":"Claude Max","apiProvider":"bedrock"}"#,
    ] {
        let (output, spawned, marked) = ambient_one_shot_turn(account, BTreeMap::new(), true).await;
        assert_eq!(
            output.stop_reason,
            StopReason::Stop,
            "{account}: {:?}",
            output.error_message
        );
        assert_eq!(spawned, ["", "5m"], "{account}");
        assert_eq!(
            marked,
            [serde_json::json!({"type":"ephemeral","ttl":"5m"})],
            "{account}"
        );
    }
}

/// senpi#2988: a first message has no history to mark, so the ambient lane does not ask the login at all.
#[tokio::test]
async fn an_ambient_first_message_skips_the_login_probe() {
    let (output, spawned, marked) =
        ambient_one_shot_turn(subscription_account(), BTreeMap::new(), false).await;
    assert_eq!(
        output.stop_reason,
        StopReason::Stop,
        "{:?}",
        output.error_message
    );
    assert_eq!(spawned, [""], "only the request itself is spawned");
    assert!(
        marked.is_empty(),
        "nothing to mark without history: {marked:?}"
    );
}

/// senpi#2988: a lifetime set by hand already pins the request, so the ambient lane does not ask the login.
#[tokio::test]
async fn an_ambient_one_shot_prompt_with_a_manual_lifetime_skips_the_login_probe() {
    for (name, value) in [
        ("CLAUDE_CODE_PROMPT_CACHE_TTL", "5m"),
        ("FORCE_PROMPT_CACHING_5M", "1"),
    ] {
        let environment = BTreeMap::from([(name.to_owned(), value.to_owned())]);
        let (output, spawned, marked) =
            ambient_one_shot_turn(subscription_account(), environment, true).await;
        assert_eq!(
            output.stop_reason,
            StopReason::Stop,
            "{name}: {:?}",
            output.error_message
        );
        assert_eq!(spawned, ["5m"], "{name}");
        assert_eq!(
            marked,
            [serde_json::json!({"type":"ephemeral","ttl":"5m"})],
            "{name}"
        );
    }
}

/// senpi#5580: settings are read per turn, so the first turn admitted after `resumeMode` is turned off closes the
/// resident process the lane left, instead of leaving it to the idle reaper.
#[tokio::test]
async fn turning_resume_mode_off_closes_the_resident_process() {
    let directory = tempfile::tempdir().expect("directory");
    let executable = directory.path().join("claude");
    let script = "#!/usr/bin/python3\nimport json,sys\nf=json.loads(sys.stdin.readline())\nprint(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':f['request_id'],'response':{}}}),flush=True)\nfor line in sys.stdin:\n f=json.loads(line)\n if f.get('uuid'): print(json.dumps({'type':'user','isReplay':True,'uuid':f['uuid']}),flush=True)\n print(json.dumps({'type':'result','subtype':'success','result':'ok','user_message_uuid':f.get('uuid'),'usage':{'input_tokens':1,'output_tokens':1},'stop_reason':'end_turn'}),flush=True)\n";
    std::fs::write(&executable, script).expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    let model = maho_ai::models_generated::MODELS["anthropic"]
        .values()
        .next()
        .expect("model")
        .clone();
    let resume_off = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let settings = {
        let resume_off = resume_off.clone();
        Arc::new(move || {
            let global = if resume_off.load(std::sync::atomic::Ordering::SeqCst) {
                serde_json::json!({"anthropicSubscriptionProvider": {"resumeMode": "off"}})
            } else {
                serde_json::json!({})
            };
            maho_ext_anthropic_subscription::settings::load(
                &global,
                &serde_json::Value::Null,
                &Default::default(),
            )
        })
    };
    let oauth = Arc::new(AnthropicSubscriptionOAuth::native(
        Arc::new(maho_ai::auth::credential_store::InMemoryCredentialStore::new()),
        settings,
        executable.clone(),
    ));
    let extension = AnthropicSubscriptionExtension::native(
        oauth,
        executable,
        None,
        directory.path().into(),
        directory.path().join("agent"),
        BTreeMap::new(),
    );
    let context = Context {
        messages: vec![Message::User(UserMessage {
            content: UserContent::Text("hello".into()),
            timestamp: 1,
            client_message_id: None,
            client_turn_id: None,
            details: None,
            prompt_cache_breakpoint: None,
        })],
        ..Default::default()
    };
    let main_turn = || {
        let mut options = maho_ai::types::SimpleStreamOptions::default();
        options.stream.session_id = Some("resident".into());
        options.stream.request.stream_kind = Some(maho_ai::types::StreamKind::Main);
        Some(options)
    };
    let first = (extension.stream)(&model, &context, main_turn());
    let first = tokio::time::timeout(std::time::Duration::from_secs(10), first.result())
        .await
        .expect("bounded resident turn")
        .expect("output");
    assert_eq!(
        first.stop_reason,
        StopReason::Stop,
        "{:?}",
        first.error_message
    );
    assert!(
        extension
            .registry
            .lock()
            .await
            .entries
            .contains_key("resident")
    );

    resume_off.store(true, std::sync::atomic::Ordering::SeqCst);
    let second = (extension.stream)(&model, &context, main_turn());
    let second = tokio::time::timeout(std::time::Duration::from_secs(10), second.result())
        .await
        .expect("bounded one-shot turn")
        .expect("output");
    assert_eq!(
        second.stop_reason,
        StopReason::Stop,
        "{:?}",
        second.error_message
    );
    assert!(extension.registry.lock().await.entries.is_empty());
    extension
        .registry
        .lock()
        .await
        .close_all()
        .await
        .expect("cleanup");
}

/// senpi a204138bf9 (`anthropic-subscription-output-limit-continuation.test.ts`): Claude Code's output-limit recovery
/// streams a second Anthropic response inside one query when the first stops at its output cap, and a retried request
/// restarts one the same way. Every response numbers its blocks from zero and reports its usage from zero, and a restart
/// can arrive while the earlier block is still open. The real lane, behind the real text-tool-call recovery middleware,
/// presents the responses as one assistant message with a sequential event protocol.
mod output_limit_continuation {
    use super::*;
    use maho_ai::tool_call_middleware::recovery_stream_wrapper::{
        InvokeRecoveryOptions, wrap_stream_with_invoke_recovery,
    };
    use maho_ai::types::AssistantMessageEvent as Event;
    use maho_ext_anthropic_subscription::stream_events::RESPONSE_RESTART_DIAGNOSTIC;
    use serde_json::{Value, json};

    fn stream_event(event: Value) -> Value {
        json!({"type":"stream_event","event":event,"parent_tool_use_id":null,"uuid":"evt","session_id":"s"})
    }

    fn message_start(id: &str, cache_read: u64) -> Value {
        stream_event(
            json!({"type":"message_start","message":{"id":id,"usage":{"input_tokens":2,"output_tokens":0,"cache_read_input_tokens":cache_read,"cache_creation_input_tokens":100}}}),
        )
    }

    fn thinking_start(index: u64) -> Value {
        stream_event(
            json!({"type":"content_block_start","index":index,"content_block":{"type":"thinking","thinking":"","signature":""}}),
        )
    }

    fn thinking_delta(index: u64, text: &str) -> Value {
        stream_event(
            json!({"type":"content_block_delta","index":index,"delta":{"type":"thinking_delta","thinking":text}}),
        )
    }

    fn block_stop(index: u64) -> Value {
        stream_event(json!({"type":"content_block_stop","index":index}))
    }

    fn thinking_block(index: u64, text: &str) -> Vec<Value> {
        vec![
            thinking_start(index),
            thinking_delta(index, text),
            stream_event(
                json!({"type":"content_block_delta","index":index,"delta":{"type":"signature_delta","signature":format!("sig-{index}")}}),
            ),
            block_stop(index),
        ]
    }

    fn text_block(index: u64, text: &str) -> Vec<Value> {
        vec![
            stream_event(
                json!({"type":"content_block_start","index":index,"content_block":{"type":"text","text":""}}),
            ),
            stream_event(
                json!({"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":text}}),
            ),
            block_stop(index),
        ]
    }

    fn message_end(stop_reason: &str, output_tokens: u64) -> Vec<Value> {
        vec![
            stream_event(
                json!({"type":"message_delta","delta":{"stop_reason":stop_reason},"usage":{"output_tokens":output_tokens}}),
            ),
            stream_event(json!({"type":"message_stop"})),
        ]
    }

    /// Claude Code's meta prompt before the continuation response.
    fn nudge() -> Value {
        json!({"type":"user","message":{"role":"user","content":"Output token limit hit. Resume directly — no apology, no recap of what you were doing. Pick up mid-thought if that is where the cut happened."},"parent_tool_use_id":null,"uuid":"nudge-1","session_id":"s","isMeta":true})
    }

    /// The continuation response: one thinking block, then the visible answer.
    fn continuation() -> Vec<Value> {
        [
            vec![message_start("msg-2", 515_000)],
            thinking_block(0, "resumed reasoning"),
            text_block(1, "Done."),
            message_end("end_turn", 50),
        ]
        .concat()
    }

    fn result() -> Value {
        json!({"type":"result","subtype":"success","result":"Done.","stop_reason":"end_turn","usage":{"input_tokens":4,"output_tokens":64_050,"cache_read_input_tokens":1_003_121,"cache_creation_input_tokens":200}})
    }

    struct Scenario {
        name: &'static str,
        messages: Vec<Value>,
        thinking: &'static [&'static str],
        restarts: &'static [u64],
    }

    fn scenarios() -> Vec<Scenario> {
        vec![
            Scenario {
                name: "a continuation after a response the cap stopped between blocks",
                messages: [
                    vec![message_start("msg-1", 488_121)],
                    thinking_block(0, "long reasoning"),
                    thinking_block(1, "more reasoning"),
                    message_end("max_tokens", 64_000),
                    vec![nudge()],
                    continuation(),
                ]
                .concat(),
                thinking: &["long reasoning", "more reasoning", "resumed reasoning"],
                restarts: &[0],
            },
            Scenario {
                name: "a continuation after a response the cap stopped inside a block",
                messages: [
                    vec![message_start("msg-1", 488_121)],
                    thinking_block(0, "long reasoning"),
                    vec![thinking_start(1), thinking_delta(1, "cut mid-")],
                    message_end("max_tokens", 64_000),
                    vec![nudge()],
                    continuation(),
                ]
                .concat(),
                thinking: &["long reasoning", "cut mid-", "resumed reasoning"],
                restarts: &[1],
            },
            Scenario {
                name: "a restarted response while its first block is still open",
                messages: [
                    vec![message_start("msg-1", 488_121)],
                    thinking_block(0, "long reasoning"),
                    message_end("max_tokens", 64_000),
                    vec![
                        nudge(),
                        message_start("msg-2a", 515_000),
                        thinking_start(0),
                        thinking_delta(0, "lost attempt"),
                    ],
                    continuation(),
                ]
                .concat(),
                thinking: &["long reasoning", "lost attempt", "resumed reasoning"],
                restarts: &[0, 1],
            },
            Scenario {
                name: "a block re-emitted at the same index without the open block's stop",
                messages: [
                    vec![
                        message_start("msg-1", 488_121),
                        thinking_start(0),
                        thinking_delta(0, "first"),
                        thinking_start(0),
                        thinking_delta(0, "second"),
                        block_stop(0),
                    ],
                    text_block(1, "Done."),
                    message_end("end_turn", 50),
                ]
                .concat(),
                thinking: &["first", "second"],
                restarts: &[],
            },
        ]
    }

    #[tokio::test]
    async fn a_restarted_response_streams_one_sequential_assistant_message() {
        let read = serde_json::from_value::<maho_ai::types::Tool>(json!({"name":"read","description":"Read a file","parameters":{"type":"object","properties":{"path":{"type":"string"}}}}))
            .expect("tool");
        for scenario in scenarios() {
            let name = scenario.name;
            let turn = native_turn(&scenario.messages, result(), false);
            let wrapped = wrap_stream_with_invoke_recovery(
                turn.stream.clone(),
                vec![read.clone()],
                InvokeRecoveryOptions::default(),
            );
            let events = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                let mut events = Vec::new();
                while let Ok(Some(event)) = wrapped.next().await {
                    events.push(event);
                }
                events
            })
            .await
            .expect("bounded native turn");
            let errors: Vec<Option<String>> = events
                .iter()
                .filter_map(|event| match event {
                    Event::Error { error, .. } => Some(error.error_message.clone()),
                    _ => None,
                })
                .collect();
            assert!(errors.is_empty(), "{name}: {errors:?}");
            let message = wrapped.result().await.expect("message");
            assert_eq!(message.stop_reason, StopReason::Stop, "{name}");
            let thinking: Vec<&str> = message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Thinking(block) => Some(block.thinking.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(thinking, scenario.thinking, "{name}");
            let texts: Vec<&str> = message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text(block) => Some(block.text.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(texts, ["Done."], "{name}");
            let thinking_starts: Vec<usize> = events
                .iter()
                .filter_map(|event| match event {
                    Event::ThinkingStart { content_index, .. } => Some(*content_index),
                    _ => None,
                })
                .collect();
            assert_eq!(
                thinking_starts,
                (0..scenario.thinking.len()).collect::<Vec<_>>(),
                "{name}"
            );
            let ends = events
                .iter()
                .filter(|event| matches!(event, Event::ThinkingEnd { .. } | Event::TextEnd { .. }))
                .count();
            assert_eq!(ends, scenario.thinking.len() + 1, "{name}");
            // One diagnostic per later response: how many SDK-left-open blocks the provider had to end for it.
            let output = turn.stream.result().await.expect("provider output");
            let restarts: Vec<&serde_json::Map<String, Value>> = output
                .diagnostics
                .iter()
                .flatten()
                .filter(|diagnostic| diagnostic.kind == RESPONSE_RESTART_DIAGNOSTIC)
                .filter_map(|diagnostic| diagnostic.details.as_ref())
                .collect();
            let closed: Vec<u64> = restarts
                .iter()
                .filter_map(|details| details.get("closedBlocks").and_then(Value::as_u64))
                .collect();
            assert_eq!(closed, scenario.restarts, "{name}");
            if let Some(first) = restarts.first() {
                assert_eq!(
                    first.get("previousStopReason").and_then(Value::as_str),
                    Some("length"),
                    "{name}"
                );
            }
            turn.extension
                .registry
                .lock()
                .await
                .close_all()
                .await
                .expect("cleanup");
        }
    }

    #[tokio::test]
    async fn the_terminal_result_bills_the_query_while_the_latest_response_stays_the_request_context()
     {
        let scenario = scenarios().into_iter().next().expect("scenario");
        let output = turn_after(&scenario.messages, result(), false).await;
        let usage = &output.usage;
        assert_eq!(
            (
                usage.input,
                usage.output,
                usage.cache_read,
                usage.cache_write
            ),
            (4, 64_050, 1_003_121, 200)
        );
        assert_eq!(usage.total_tokens, 4 + 64_050 + 1_003_121 + 200);
        let Some(Some(request)) = &usage.context_usage else {
            panic!("request context usage");
        };
        assert_eq!((request.input, request.output), (2 + 515_000 + 100, 50));
    }
}
