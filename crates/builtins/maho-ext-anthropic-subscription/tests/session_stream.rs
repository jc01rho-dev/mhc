#![cfg(unix)]

use maho_ext_anthropic_subscription::{
    continuity_turn_cost::ContinuityTurnCost,
    session_stream::{ResidentInput, SessionRegistry},
};
use serde_json::json;
use std::{collections::BTreeMap, os::unix::fs::PermissionsExt};

#[tokio::test]
async fn registry_reuses_process_for_delta_and_resumes_on_prompt_drift() {
    let directory = tempfile::tempdir().expect("dir");
    let executable = directory.path().join("claude");
    std::fs::write(&executable, "#!/usr/bin/python3\nimport json,sys,os\nfor line in sys.stdin:\n f=json.loads(line)\n if f['type']=='control_request':\n  print(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':f['request_id'],'response':{}}}),flush=True)\n else:\n  print(json.dumps({'type':'user','isReplay':True,'uuid':f['uuid']}),flush=True)\n  print(json.dumps({'type':'assistant','uuid':'assistant-'+f['uuid'],'parent_tool_use_id':None}),flush=True)\n  print(json.dumps({'type':'result','subtype':'success','user_message_uuid':f['uuid'],'result':str(os.getpid())}),flush=True)\n").expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    let environment = BTreeMap::new();
    let custom = BTreeMap::new();
    let mut registry = SessionRegistry::default();
    let mut processes = Vec::new();
    for (index, prompt) in ["original", "original", "changed"].into_iter().enumerate() {
        let messages: Vec<_> = (0..=index)
            .map(|i| json!({"role":"user","content":format!("turn {i}")}))
            .collect();
        let context = json!({"messages":messages});
        let options = json!({"cwd":directory.path(),"systemPrompt":prompt});
        let mut delivered = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            registry.turn(
                ResidentInput {
                    session: "session",
                    account: "default",
                    model: "model",
                    context: &context,
                    options: &options,
                    executable: &executable,
                    environment: &environment,
                    auth_lane: "ambient",
                    custom: &custom,
                    tool_note: None,
                    now: index as u64,
                    transcript_available: true,
                    signal: None,
                    credential_digest: None,
                    context_window: 0,
                    seed_model: None,
                    cold_seed_replay: None,
                    reseed: None,
                    verify_initialization: false,
                },
                |message| delivered.push(message),
            ),
        )
        .await
        .expect("bounded turn")
        .expect("resident turn");
        processes.push(delivered.last().expect("result")["result"].clone());
        assert_eq!(
            registry
                .bindings
                .get("session")
                .expect("binding")
                .sent_count,
            index + 1
        );
        assert!(
            registry.entries["session"]
                .assistant_uuid_by_index
                .contains_key(&(index + 1))
        );
        let observation = &registry.last_decisions["session"];
        assert_eq!(observation.kind, ["bootstrap", "delta", "fork"][index]);
        assert_eq!(observation.delta_messages, 1);
    }
    assert_eq!(processes[0], processes[1]);
    assert_ne!(processes[1], processes[2]);
    registry.close_all().await.expect("reaped");
    assert!(registry.entries.is_empty());
}

#[tokio::test]
async fn successful_tool_turn_records_the_host_denial_row_as_its_boundary_issue_6700() {
    let directory = tempfile::tempdir().expect("dir");
    let executable = directory.path().join("claude");
    std::fs::write(&executable, "#!/usr/bin/python3\nimport json,sys\nfor line in sys.stdin:\n f=json.loads(line)\n if f['type']=='control_request':\n  print(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':f['request_id'],'response':{}}}),flush=True)\n else:\n  print(json.dumps({'type':'user','isReplay':True,'uuid':f['uuid']}),flush=True)\n  print(json.dumps({'type':'assistant','uuid':'call-'+f['uuid'],'parent_tool_use_id':None,'message':{'content':[{'type':'tool_use'}]}}),flush=True)\n  print(json.dumps({'type':'user','uuid':'denial-'+f['uuid'],'parent_tool_use_id':None,'message':{'content':[{'type':'tool_result'}]}}),flush=True)\n  print(json.dumps({'type':'result','subtype':'success','user_message_uuid':f['uuid']}),flush=True)\n").expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    let environment = BTreeMap::new();
    let custom = BTreeMap::new();
    let mut registry = SessionRegistry::default();
    let context = json!({"messages":[{"role":"user","content":"first prompt"}]});
    let options = json!({"cwd":directory.path()});
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        registry.turn(
            ResidentInput {
                session: "session",
                account: "default",
                model: "model",
                context: &context,
                options: &options,
                executable: &executable,
                environment: &environment,
                auth_lane: "ambient",
                custom: &custom,
                tool_note: None,
                now: 1,
                transcript_available: true,
                signal: None,
                credential_digest: None,
                context_window: 0,
                seed_model: None,
                cold_seed_replay: None,
                reseed: None,
                verify_initialization: false,
            },
            |_| {},
        ),
    )
    .await
    .expect("bounded turn")
    .expect("resident turn");
    let entry = &registry.entries["session"];
    let boundary = entry
        .assistant_uuid_by_index
        .get(&1)
        .expect("boundary")
        .clone();
    assert!(boundary.starts_with("denial-"), "{boundary}");
    assert_eq!(
        registry
            .bindings
            .get("session")
            .expect("binding")
            .last_assistant_uuid,
        Some(boundary)
    );
    registry.close_all().await.expect("reaped");
}

#[tokio::test]
async fn persisted_binding_reattaches_only_with_verified_transcript() {
    use maho_ext_anthropic_subscription::{session_continuity::Snapshot, session_sync};
    for transcript in ["verified", "missing", "orphan"] {
        let verified = transcript == "verified";
        let directory = tempfile::tempdir().expect("directory");
        let executable = directory.path().join("claude");
        std::fs::write(&executable,"#!/usr/bin/python3\nimport json,sys\nfor line in sys.stdin:\n f=json.loads(line)\n if f['type']=='control_request': print(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':f['request_id'],'response':{}}}),flush=True)\n else:\n  print(json.dumps({'type':'user','isReplay':True,'uuid':f['uuid']}),flush=True)\n  print(json.dumps({'type':'result','subtype':'success','user_message_uuid':f['uuid']}),flush=True)\n").expect("script");
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
            .expect("permissions");
        let options = json!({"cwd":directory.path(),"systemPrompt":"original"});
        let previous = json!({"messages":[{"role":"user","content":"previous"}]});
        let hashes = session_sync::sent_message_hashes(&session_sync::sent_messages(&previous));
        let fingerprint =
            session_sync::config_fingerprint(&options, &previous, "ambient", "default");
        let sdk = "00000000-0000-0000-0000-000000000001";
        let config = directory.path().join("config");
        let project = config.join("projects").join("fixture-project");
        std::fs::create_dir_all(&project).expect("project");
        if transcript != "missing" {
            let mut text = format!(
                "{{\"type\":\"assistant\",\"uuid\":\"anchor\",\"sessionId\":\"{sdk}\",\"message\":{{\"content\":[]}}}}\n"
            );
            if transcript == "orphan" {
                text.push_str(&format!("{{\"type\":\"user\",\"uuid\":\"orphan\",\"parentUuid\":\"anchor\",\"sessionId\":\"{sdk}\",\"message\":{{\"content\":\"uncommitted\"}}}}\n"));
            }
            std::fs::write(project.join(format!("{sdk}.jsonl")), text).expect("transcript");
        }
        let environment = BTreeMap::from([
            (
                "CLAUDE_CONFIG_DIR".into(),
                config.to_string_lossy().into_owned(),
            ),
            (
                "CLAUDE_CODE_PROJECT_DIR_NAME".into(),
                "fixture-project".into(),
            ),
        ]);
        let custom = BTreeMap::new();
        let mut registry = SessionRegistry::default();
        registry.bindings.remember(
            "session",
            &Snapshot {
                sdk_session_id: sdk.into(),
                account_name: "default".into(),
                model_id: "model".into(),
                system_prompt_hash: fingerprint.system_prompt_hash,
                toolset_hash: fingerprint.toolset_hash,
                sent_count: 1,
                sent_hashes: Vec::new(),
                sent_prefix_hash: Some(session_sync::sent_hash_prefix_digest(&hashes, 1)),
                last_assistant_uuid: Some("anchor".into()),
                sdk_session_id_confirmed: Some(true),
                ..Default::default()
            },
        );
        let context = json!({"messages":[{"role":"user","content":"previous"},{"role":"user","content":"next"}]});
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            registry.turn(
                ResidentInput {
                    session: "session",
                    account: "default",
                    model: "model",
                    context: &context,
                    options: &options,
                    executable: &executable,
                    environment: &environment,
                    auth_lane: "ambient",
                    custom: &custom,
                    tool_note: None,
                    now: 1,
                    transcript_available: true,
                    signal: None,
                    credential_digest: None,
                    context_window: 0,
                    seed_model: None,
                    cold_seed_replay: None,
                    reseed: None,
                    verify_initialization: false,
                },
                |_| {},
            ),
        )
        .await
        .expect("bounded turn")
        .expect("turn");
        assert_eq!(
            registry.last_decisions["session"].reason,
            if verified {
                "registry_miss"
            } else {
                "transcript_missing"
            }
        );
        assert_eq!(
            registry.last_decisions["session"].delta_messages,
            if verified { 1 } else { 2 }
        );
        assert_eq!(
            registry.entries["session"].pump.sdk_session_id == sdk,
            verified
        );
        registry.close_all().await.expect("cleanup");
    }
}

#[tokio::test]
async fn interrupt_receipt_controls_keep_or_close_without_taint() {
    for (receipt, keep) in [
        ("{'still_queued':[]}", true),
        ("{'still_queued':['pending']}", false),
        ("{}", false),
        ("{'still_queued':None}", false),
    ] {
        let directory = tempfile::tempdir().expect("dir");
        let executable = directory.path().join("claude");
        std::fs::write(&executable, format!("#!/usr/bin/python3\nimport json,sys\nu=None\nfor line in sys.stdin:\n f=json.loads(line)\n if f['type']=='control_request':\n  r={receipt} if f['request']['subtype']=='interrupt' else {{}}\n  print(json.dumps({{'type':'control_response','response':{{'subtype':'success','request_id':f['request_id'],'response':r}}}}),flush=True)\n  if f['request']['subtype']=='interrupt': print(json.dumps({{'type':'result','subtype':'success','user_message_uuid':u}}),flush=True)\n else:\n  u=f['uuid']\n  print(json.dumps({{'type':'user','isReplay':True,'uuid':u}}),flush=True)\n  print(json.dumps({{'type':'stream_event','event':{{'type':'message_start'}}}}),flush=True)\n")).expect("script");
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
            .expect("permissions");
        let environment = BTreeMap::new();
        let custom = BTreeMap::new();
        let mut registry = SessionRegistry::default();
        let context = json!({"messages":[{"role":"user","content":"interrupt"}]});
        let options = json!({"cwd":directory.path()});
        let controller = maho_ai::utils::abort::AbortController::new();
        let signal = controller.signal();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            registry.turn(
                ResidentInput {
                    session: "session",
                    account: "default",
                    model: "model",
                    context: &context,
                    options: &options,
                    executable: &executable,
                    environment: &environment,
                    auth_lane: "ambient",
                    custom: &custom,
                    tool_note: None,
                    now: 1,
                    transcript_available: true,
                    signal: Some(&signal),
                    credential_digest: None,
                    context_window: 0,
                    seed_model: None,
                    cold_seed_replay: None,
                    reseed: None,
                    verify_initialization: false,
                },
                |message| {
                    if message["type"] == "stream_event" {
                        controller.abort(None);
                    }
                    assert_ne!(message["type"], "result");
                },
            ),
        )
        .await
        .expect("bounded interrupt")
        .expect("interrupted turn");
        assert!(result.aborted);
        assert_eq!(
            registry.entries.contains_key("session"),
            keep,
            "receipt {receipt}"
        );
        assert!(
            registry
                .bindings
                .get("session")
                .expect("binding")
                .tainted_reason
                .is_none()
        );
        assert!(
            registry
                .bindings
                .get("session")
                .expect("retained binding")
                .sdk_session_id_confirmed
                == Some(true)
        );
        if keep {
            assert!(registry.entries["session"].evictable());
        } else {
            assert!(
                registry
                    .bindings
                    .get("session")
                    .expect("retry checkpoint")
                    .unanswered_turn_digest
                    .is_some()
            );
        }
        registry.close_all().await.expect("reaped");
    }
}

#[tokio::test]
async fn incomplete_interrupt_completion_expires_grace_and_closes_child() {
    for receipt in [
        "",
        "  if f['request']['subtype']=='interrupt': print(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':f['request_id'],'response':{'still_queued':[]}}}),flush=True)\n",
        "  if f['request']['subtype']=='interrupt': print(json.dumps({'type':'control_response','response':{'subtype':'error','request_id':f['request_id'],'error':'interrupt refused'}}),flush=True)\n",
    ] {
        let directory = tempfile::tempdir().expect("directory");
        let executable = directory.path().join("claude");
        let script="#!/usr/bin/python3\nimport json,sys\nfor line in sys.stdin:\n f=json.loads(line)\n if f['type']=='control_request':\n  if f['request']['subtype']=='initialize': print(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':f['request_id'],'response':{}}}),flush=True)\n".to_owned()+receipt+" else:\n  print(json.dumps({'type':'user','isReplay':True,'uuid':f['uuid']}),flush=True)\n  print(json.dumps({'type':'stream_event','event':{'type':'message_start'}}),flush=True)\n";
        std::fs::write(&executable, script).expect("script");
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
            .expect("permissions");
        let environment = BTreeMap::new();
        let custom = BTreeMap::new();
        let mut registry = SessionRegistry::default();
        let context = json!({"messages":[{"role":"user","content":"interrupt"}]});
        let options = json!({"cwd":directory.path()});
        let controller = maho_ai::utils::abort::AbortController::new();
        let signal = controller.signal();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            registry.turn(
                ResidentInput {
                    session: "session",
                    account: "default",
                    model: "model",
                    context: &context,
                    options: &options,
                    executable: &executable,
                    environment: &environment,
                    auth_lane: "ambient",
                    custom: &custom,
                    tool_note: None,
                    now: 1,
                    transcript_available: true,
                    signal: Some(&signal),
                    credential_digest: None,
                    context_window: 0,
                    seed_model: None,
                    cold_seed_replay: None,
                    reseed: None,
                    verify_initialization: false,
                },
                |message| {
                    if message["type"] == "stream_event" {
                        controller.abort(None);
                    }
                    assert_ne!(message["type"], "result");
                },
            ),
        )
        .await
        .expect("bounded interrupt grace")
        .expect("aborted completion");
        assert!(result.aborted);
        assert!(
            registry.entries.is_empty(),
            "a child without a completed interrupted turn cannot be retained"
        );
        assert!(registry.reapers.is_empty());
        let binding = registry
            .bindings
            .get("session")
            .expect("uncertain abort retains lineage");
        assert!(binding.tainted_reason.is_none());
        assert!(binding.unanswered_turn_digest.is_some());
        registry.close_all().await.expect("cleanup");
    }
}

#[tokio::test]
async fn abort_from_stream_callback_wins_over_already_queued_result() {
    let directory = tempfile::tempdir().expect("directory");
    let executable = directory.path().join("claude");
    std::fs::write(&executable,"#!/usr/bin/python3\nimport json,sys\nfor line in sys.stdin:\n f=json.loads(line)\n if f['type']=='control_request':\n  print(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':f['request_id'],'response':{'still_queued':[]}}}),flush=True)\n else:\n  frames=[{'type':'user','isReplay':True,'uuid':f['uuid']},{'type':'stream_event','event':{'type':'message_start'}},{'type':'result','subtype':'success','user_message_uuid':f['uuid']} ]\n  sys.stdout.write(''.join(json.dumps(frame)+'\\n' for frame in frames));sys.stdout.flush()\n").expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    let environment = BTreeMap::new();
    let custom = BTreeMap::new();
    let mut registry = SessionRegistry::default();
    let context = json!({"messages":[{"role":"user","content":"interrupt"}]});
    let options = json!({"cwd":directory.path()});
    let controller = maho_ai::utils::abort::AbortController::new();
    let signal = controller.signal();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        registry.turn(
            ResidentInput {
                session: "session",
                account: "default",
                model: "model",
                context: &context,
                options: &options,
                executable: &executable,
                environment: &environment,
                auth_lane: "ambient",
                custom: &custom,
                tool_note: None,
                now: 1,
                transcript_available: true,
                signal: Some(&signal),
                credential_digest: None,
                context_window: 0,
                seed_model: None,
                cold_seed_replay: None,
                reseed: None,
                verify_initialization: false,
            },
            |message| {
                if message["type"] == "stream_event" {
                    controller.abort(None);
                }
                assert_ne!(
                    message["type"], "result",
                    "an aborted turn cannot publish a success result"
                );
            },
        ),
    )
    .await
    .expect("bounded abort")
    .expect("completion");
    assert!(result.aborted);
    assert!(registry.entries["session"].evictable());
    registry.close_all().await.expect("cleanup");
}

fn files_under(directory: &std::path::Path) -> usize {
    std::fs::read_dir(directory).map_or(0, |entries| {
        entries
            .flatten()
            .map(|entry| {
                let path = entry.path();
                if path.is_dir() { files_under(&path) } else { 1 }
            })
            .sum()
    })
}

/// A Claude Code stand-in whose first process rejects the seeded turns (optionally after visible output) and
/// whose later processes answer; every process start appends to `starts`.
fn frames_rejection_script(directory: &std::path::Path, visible_first: bool) -> std::path::PathBuf {
    let executable = directory.join("claude");
    let starts = directory.join("starts");
    std::fs::write(&executable, format!("#!/usr/bin/python3\nimport json,sys,os\nstarts={}\nfirst=not os.path.exists(starts)\nopen(starts,'a').write('x')\nvisible_first={}\nfor line in sys.stdin:\n f=json.loads(line)\n if f['type']=='control_request':\n  print(json.dumps({{'type':'control_response','response':{{'subtype':'success','request_id':f['request_id'],'response':{{}}}}}}),flush=True)\n  continue\n print(json.dumps({{'type':'user','isReplay':True,'uuid':f['uuid']}}),flush=True)\n if first and not visible_first:\n  print(json.dumps({{'type':'stream_event','event':{{'type':'message_start'}}}}),flush=True)\n else:\n  print(json.dumps({{'type':'stream_event','event':{{'type':'content_block_start','index':0,'content_block':{{'type':'text','text':''}}}}}}),flush=True)\n if first:\n  print(json.dumps({{'type':'result','subtype':'success','is_error':True,'api_error_status':400,'result':'API Error: 400 invalid_request_error: messages.1.content.0: unexpected tool_use_id','user_message_uuid':f['uuid']}}),flush=True)\n else:\n  print(json.dumps({{'type':'result','subtype':'success','user_message_uuid':f['uuid'],'result':'flat answer'}}),flush=True)\n", serde_json::to_string(starts.to_str().expect("path")).expect("literal"), if visible_first { "True" } else { "False" })).expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    executable
}

async fn frames_rejection_turn(
    visible_first: bool,
) -> (
    tempfile::TempDir,
    SessionRegistry,
    Vec<serde_json::Value>,
    anyhow::Result<maho_ext_anthropic_subscription::session_registry_pump::TurnResult>,
) {
    let directory = tempfile::tempdir().expect("dir");
    let executable = frames_rejection_script(directory.path(), visible_first);
    let config = directory.path().join("claude-config");
    let environment = BTreeMap::from([(
        "CLAUDE_CONFIG_DIR".to_owned(),
        config.to_str().expect("path").to_owned(),
    )]);
    let custom = BTreeMap::new();
    let mut registry = SessionRegistry::default();
    let options = json!({"cwd":directory.path()});
    let mut first_answer =
        maho_ai::providers::faux::faux_assistant_message("first answer", Default::default());
    first_answer.api = "anthropic-messages".into();
    first_answer.provider = "anthropic".into();
    first_answer.model = "claude-test".into();
    let context = json!({"messages":[
        {"role":"user","content":"first","timestamp":1},
        serde_json::to_value(maho_ai::types::Message::Assistant(std::sync::Arc::new(first_answer)))
            .expect("assistant"),
        {"role":"user","content":"second","timestamp":2}
    ]});
    let seed_model = maho_ai::models_generated::MODELS["anthropic"]
        .values()
        .next()
        .expect("model")
        .clone();
    let mut delivered = Vec::new();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        registry.turn(
            ResidentInput {
                session: "session",
                account: "default",
                model: "model",
                context: &context,
                options: &options,
                executable: &executable,
                environment: &environment,
                auth_lane: "ambient",
                verify_initialization: false,
                custom: &custom,
                tool_note: None,
                now: 1,
                transcript_available: true,
                signal: None,
                credential_digest: None,
                context_window: 0,
                seed_model: Some(&seed_model),
                cold_seed_replay: None,
                reseed: None,
            },
            |message| delivered.push(message),
        ),
    )
    .await
    .expect("bounded turn");
    (directory, registry, delivered, result)
}

#[tokio::test]
async fn a_frames_seed_rejected_before_visible_output_reruns_flat_once() {
    let (directory, mut registry, delivered, result) = frames_rejection_turn(false).await;
    result.expect("the flat re-run answers");
    assert_eq!(
        std::fs::read_to_string(directory.path().join("starts")).expect("starts"),
        "xx",
        "the rejected frames process, then one flat process"
    );
    assert_eq!(
        delivered
            .iter()
            .filter(|message| message["type"] == "result")
            .map(|message| message["result"].clone())
            .collect::<Vec<_>>(),
        vec![json!("flat answer")]
    );
    assert_eq!(
        registry.last_decisions["session"].replay_mode.as_deref(),
        Some("flat"),
        "the turn's one observation is the flat re-run's"
    );
    assert_eq!(
        files_under(&directory.path().join("claude-config")),
        0,
        "the rejected seed's transcript is deleted"
    );
    registry.close_all().await.expect("cleanup");
}

/// A Claude Code stand-in whose first process refuses the request's cache breakpoints (the 400 the API sends for a
/// fifth marker or a 1-hour marker after a 5-minute one) before any visible output, and whose later processes answer.
/// Every process start appends to `starts`. The first process answers with the cache-breakpoint 400, later ones
/// with an answer.
fn cache_breakpoint_rejection_script(directory: &std::path::Path) -> std::path::PathBuf {
    let executable = directory.join("claude");
    let starts = directory.join("starts");
    std::fs::write(&executable, format!("#!/usr/bin/python3\nimport json,sys,os\nstarts={}\nfirst=not os.path.exists(starts)\nopen(starts,'a').write('x')\nfor line in sys.stdin:\n f=json.loads(line)\n if f['type']=='control_request':\n  print(json.dumps({{'type':'control_response','response':{{'subtype':'success','request_id':f['request_id'],'response':{{}}}}}}),flush=True)\n  continue\n print(json.dumps({{'type':'user','isReplay':True,'uuid':f['uuid']}}),flush=True)\n if first:\n  print(json.dumps({{'type':'stream_event','event':{{'type':'message_start'}}}}),flush=True)\n  print(json.dumps({{'type':'result','subtype':'success','is_error':True,'api_error_status':400,'result':'API Error: 400 invalid_request_error: A maximum of 4 blocks with cache_control may be provided. Found 5','user_message_uuid':f['uuid']}}),flush=True)\n else:\n  print(json.dumps({{'type':'stream_event','event':{{'type':'content_block_start','index':0,'content_block':{{'type':'text','text':''}}}}}}),flush=True)\n  print(json.dumps({{'type':'result','subtype':'success','user_message_uuid':f['uuid'],'result':'reseeded answer'}}),flush=True)\n", serde_json::to_string(starts.to_str().expect("path")).expect("literal"))).expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    executable
}

#[tokio::test]
async fn a_refused_cache_breakpoint_reseeds_the_turn_once() {
    let directory = tempfile::tempdir().expect("dir");
    let executable = cache_breakpoint_rejection_script(directory.path());
    let config = directory.path().join("claude-config");
    let environment = BTreeMap::from([(
        "CLAUDE_CONFIG_DIR".to_owned(),
        config.to_str().expect("path").to_owned(),
    )]);
    let custom = BTreeMap::new();
    let mut registry = SessionRegistry::default();
    let options = json!({"cwd":directory.path()});
    let mut first_answer =
        maho_ai::providers::faux::faux_assistant_message("first answer", Default::default());
    first_answer.api = "anthropic-messages".into();
    first_answer.provider = "anthropic".into();
    first_answer.model = "claude-test".into();
    let context = json!({"messages":[
        {"role":"user","content":"first","timestamp":1},
        serde_json::to_value(maho_ai::types::Message::Assistant(std::sync::Arc::new(first_answer)))
            .expect("assistant"),
        {"role":"user","content":"second","timestamp":2}
    ]});
    let seed_model = maho_ai::models_generated::MODELS["anthropic"]
        .values()
        .next()
        .expect("model")
        .clone();
    let mut delivered = Vec::new();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        registry.turn(
            ResidentInput {
                session: "session",
                account: "default",
                model: "model",
                context: &context,
                options: &options,
                executable: &executable,
                environment: &environment,
                auth_lane: "ambient",
                verify_initialization: false,
                custom: &custom,
                tool_note: None,
                now: 1,
                transcript_available: true,
                signal: None,
                credential_digest: None,
                context_window: 0,
                seed_model: Some(&seed_model),
                cold_seed_replay: None,
                reseed: None,
            },
            |message| delivered.push(message),
        ),
    )
    .await
    .expect("bounded turn");
    result.expect("the reseeded turn answers");
    assert_eq!(
        std::fs::read_to_string(directory.path().join("starts")).expect("starts"),
        "xx",
        "the refused process, then one reseeded process (no second fallback)"
    );
    assert_eq!(
        delivered
            .iter()
            .filter(|message| message["type"] == "result")
            .map(|message| message["result"].clone())
            .collect::<Vec<_>>(),
        vec![json!("reseeded answer")]
    );
    assert_eq!(
        registry.last_decisions["session"].reason, "cache_breakpoint_rejected",
        "the re-seed names why it re-sent the history"
    );
    assert_eq!(
        registry.last_decisions["session"].replay_mode.as_deref(),
        Some("flat"),
        "a refused request that was itself a seed re-seeds flat"
    );
    registry.close_all().await.expect("cleanup");
}

/// A Claude Code stand-in whose prompts are counted across processes: the first attempt answers, the
/// second (the delta turn on the reused process) refuses the request's cache breakpoints with the
/// 1-hour-after-5-minute wording, and the reseeded process answers. Every process start appends to `starts`.
fn delta_cache_breakpoint_script(directory: &std::path::Path) -> std::path::PathBuf {
    let executable = directory.join("claude");
    let starts = directory.join("starts");
    let attempts = directory.join("attempts");
    std::fs::write(&executable, format!("#!/usr/bin/python3\nimport json,sys,os\nstarts={}\nattempts={}\nopen(starts,'a').write('x')\nfor line in sys.stdin:\n f=json.loads(line)\n if f['type']=='control_request':\n  print(json.dumps({{'type':'control_response','response':{{'subtype':'success','request_id':f['request_id'],'response':{{}}}}}}),flush=True)\n  continue\n n=(len(open(attempts).read()) if os.path.exists(attempts) else 0)+1\n open(attempts,'a').write('x')\n print(json.dumps({{'type':'user','isReplay':True,'uuid':f['uuid']}}),flush=True)\n if n==1:\n  print(json.dumps({{'type':'result','subtype':'success','user_message_uuid':f['uuid'],'result':'first answer'}}),flush=True)\n elif n==2:\n  print(json.dumps({{'type':'result','subtype':'success','is_error':True,'api_error_status':400,'result':'API Error: 400 invalid_request_error: cache_control block must not come after a 5-minute block','user_message_uuid':f['uuid']}}),flush=True)\n else:\n  print(json.dumps({{'type':'stream_event','event':{{'type':'content_block_start','index':0,'content_block':{{'type':'text','text':''}}}}}}),flush=True)\n  print(json.dumps({{'type':'result','subtype':'success','user_message_uuid':f['uuid'],'result':'reseeded answer'}}),flush=True)\n",
        serde_json::to_string(starts.to_str().expect("path")).expect("literal"),
        serde_json::to_string(attempts.to_str().expect("path")).expect("literal"),
    ))
    .expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    executable
}

/// senpi#8628: a refused cache breakpoint on an existing resident delta turn re-sends the whole
/// history once as native frames (`flat: false`), not as a flat replay; the 1-hour-after-5-minute
/// wording is the refusal it recognises.
#[tokio::test]
async fn a_refused_cache_breakpoint_on_a_delta_turn_reseeds_native_frames_once() {
    let directory = tempfile::tempdir().expect("dir");
    let executable = delta_cache_breakpoint_script(directory.path());
    let config = directory.path().join("claude-config");
    let environment = BTreeMap::from([(
        "CLAUDE_CONFIG_DIR".to_owned(),
        config.to_str().expect("path").to_owned(),
    )]);
    let custom = BTreeMap::new();
    let mut registry = SessionRegistry::default();
    let options = json!({"cwd":directory.path()});
    let seed_model = maho_ai::models_generated::MODELS["anthropic"]
        .values()
        .next()
        .expect("model")
        .clone();
    let first_context = json!({"messages":[{"role":"user","content":"first","timestamp":1}]});
    let mut first_delivered = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        registry.turn(
            ResidentInput {
                session: "session",
                account: "default",
                model: "model",
                context: &first_context,
                options: &options,
                executable: &executable,
                environment: &environment,
                auth_lane: "ambient",
                verify_initialization: false,
                custom: &custom,
                tool_note: None,
                now: 1,
                transcript_available: true,
                signal: None,
                credential_digest: None,
                context_window: 0,
                seed_model: Some(&seed_model),
                cold_seed_replay: None,
                reseed: None,
            },
            |message| first_delivered.push(message),
        ),
    )
    .await
    .expect("bounded first turn")
    .expect("first turn");
    assert!(
        first_delivered
            .iter()
            .any(|message| message["type"] == "result" && message["result"] == "first answer"),
        "{first_delivered:?}"
    );
    assert_eq!(
        std::fs::read_to_string(directory.path().join("starts")).expect("starts"),
        "x",
        "the first turn reuses the first process"
    );

    let mut first_answer = maho_ai::providers::faux::faux_assistant_message(
        "first answer",
        maho_ai::providers::faux::FauxAssistantMessageOptions {
            timestamp: Some(2),
            ..Default::default()
        },
    );
    first_answer.api = "anthropic-messages".into();
    first_answer.provider = "anthropic".into();
    first_answer.model = "claude-test".into();
    let second_context = json!({"messages":[
        {"role":"user","content":"first","timestamp":1},
        serde_json::to_value(maho_ai::types::Message::Assistant(std::sync::Arc::new(first_answer)))
            .expect("assistant"),
        {"role":"user","content":"second","timestamp":3}
    ]});
    let mut delivered = Vec::new();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        registry.turn(
            ResidentInput {
                session: "session",
                account: "default",
                model: "model",
                context: &second_context,
                options: &options,
                executable: &executable,
                environment: &environment,
                auth_lane: "ambient",
                verify_initialization: false,
                custom: &custom,
                tool_note: None,
                now: 2,
                transcript_available: true,
                signal: None,
                credential_digest: None,
                context_window: 0,
                seed_model: Some(&seed_model),
                cold_seed_replay: None,
                reseed: None,
            },
            |message| delivered.push(message),
        ),
    )
    .await
    .expect("bounded delta turn");
    result.expect("the reseeded delta turn answers");
    assert_eq!(
        std::fs::read_to_string(directory.path().join("starts")).expect("starts"),
        "xx",
        "the refused delta process, then one native-frame reseed process"
    );
    assert_eq!(
        delivered
            .iter()
            .filter(|message| message["type"] == "result")
            .map(|message| message["result"].clone())
            .collect::<Vec<_>>(),
        vec![json!("reseeded answer")]
    );
    assert_eq!(registry.last_decisions["session"].kind, "flatten");
    assert_eq!(
        registry.last_decisions["session"].reason,
        "cache_breakpoint_rejected"
    );
    assert_eq!(
        registry.last_decisions["session"].replay_mode.as_deref(),
        Some("frames"),
        "a refused delta turn re-seeds as native frames (flat: false)"
    );
    registry.close_all().await.expect("cleanup");
}

/// A Claude Code stand-in that refuses every request's cache breakpoints, emitting an error frame and
/// then the failing result. Every process start appends to `starts`.
fn always_cache_breakpoint_rejection_script(directory: &std::path::Path) -> std::path::PathBuf {
    let executable = directory.join("claude");
    let starts = directory.join("starts");
    std::fs::write(&executable, format!("#!/usr/bin/python3\nimport json,sys\nstarts={}\nopen(starts,'a').write('x')\nfor line in sys.stdin:\n f=json.loads(line)\n if f['type']=='control_request':\n  print(json.dumps({{'type':'control_response','response':{{'subtype':'success','request_id':f['request_id'],'response':{{}}}}}}),flush=True)\n  continue\n print(json.dumps({{'type':'user','isReplay':True,'uuid':f['uuid']}}),flush=True)\n print(json.dumps({{'type':'assistant','error':'API Error: 400 invalid_request_error: cache_control block must not come after a 5-minute block','message':{{'content':[{{'type':'text','text':'rejected'}}]}}}}),flush=True)\n print(json.dumps({{'type':'result','subtype':'success','is_error':True,'api_error_status':400,'result':'API Error: 400 invalid_request_error: cache_control block must not come after a 5-minute block','user_message_uuid':f['uuid']}}),flush=True)\n",
        serde_json::to_string(starts.to_str().expect("path")).expect("literal"),
    ))
    .expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    executable
}

/// senpi#8628: when both the request and its single re-seed are refused, no third attempt starts and
/// the re-seed's error frame reaches the turn instead of being withheld as the first attempt's was.
#[tokio::test]
async fn a_reseed_refused_again_starts_two_processes_and_delivers_its_error_frame() {
    let directory = tempfile::tempdir().expect("dir");
    let executable = always_cache_breakpoint_rejection_script(directory.path());
    let environment = BTreeMap::new();
    let custom = BTreeMap::new();
    let mut registry = SessionRegistry::default();
    let context = json!({"messages":[{"role":"user","content":"first","timestamp":1}]});
    let options = json!({"cwd":directory.path()});
    let mut delivered = Vec::new();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        registry.turn(
            ResidentInput {
                session: "session",
                account: "default",
                model: "model",
                context: &context,
                options: &options,
                executable: &executable,
                environment: &environment,
                auth_lane: "ambient",
                verify_initialization: false,
                custom: &custom,
                tool_note: None,
                now: 1,
                transcript_available: true,
                signal: None,
                credential_digest: None,
                context_window: 0,
                seed_model: None,
                cold_seed_replay: None,
                reseed: None,
            },
            |message| delivered.push(message),
        ),
    )
    .await
    .expect("bounded double rejection");
    assert!(result.is_err(), "the second refusal ends the turn");
    assert_eq!(
        std::fs::read_to_string(directory.path().join("starts")).expect("starts"),
        "xx",
        "the refused request, then one re-seed (no third attempt)"
    );
    assert_eq!(
        delivered.len(),
        1,
        "only the re-seed's error frame is delivered: {delivered:?}"
    );
    assert_eq!(delivered[0]["type"], "assistant");
    assert!(
        delivered[0]["error"]
            .as_str()
            .is_some_and(|error| error.contains("cache_control block must not come after")),
        "{delivered:?}"
    );
    registry.close_all().await.expect("cleanup");
}

#[tokio::test]
async fn a_frames_seed_rejected_after_visible_output_is_not_rerun() {
    let (directory, mut registry, delivered, result) = frames_rejection_turn(true).await;
    assert!(result.is_err(), "the rejection ends the turn");
    assert_eq!(
        std::fs::read_to_string(directory.path().join("starts")).expect("starts"),
        "x",
        "no flat re-run after visible output"
    );
    assert!(
        delivered
            .iter()
            .any(|message| message["type"] == "stream_event"
                && message["event"]["type"] == "content_block_start"),
        "the visible output reached the turn before the rejection: {delivered:?}"
    );
    registry.close_all().await.expect("cleanup");
}

#[tokio::test]
async fn a_cold_turn_resumes_the_native_frame_seed_it_wrote() {
    let directory = tempfile::tempdir().expect("dir");
    let executable = directory.path().join("claude");
    let argv = directory.path().join("argv");
    std::fs::write(&executable, format!("#!/usr/bin/python3\nimport json,sys\nopen({},'a').write(json.dumps(sys.argv[1:])+'\\n')\nfor line in sys.stdin:\n f=json.loads(line)\n if f['type']=='control_request':\n  print(json.dumps({{'type':'control_response','response':{{'subtype':'success','request_id':f['request_id'],'response':{{}}}}}}),flush=True)\n  continue\n print(json.dumps({{'type':'user','isReplay':True,'uuid':f['uuid']}}),flush=True)\n print(json.dumps({{'type':'stream_event','event':{{'type':'content_block_start','index':0,'content_block':{{'type':'text','text':''}}}}}}),flush=True)\n print(json.dumps({{'type':'result','subtype':'success','user_message_uuid':f['uuid'],'result':'seeded answer'}}),flush=True)\n", serde_json::to_string(argv.to_str().expect("path")).expect("literal"))).expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    let config = directory.path().join("claude-config");
    let environment = BTreeMap::from([(
        "CLAUDE_CONFIG_DIR".to_owned(),
        config.to_str().expect("path").to_owned(),
    )]);
    let custom = BTreeMap::new();
    let mut registry = SessionRegistry::default();
    let options = json!({"cwd":directory.path()});
    let mut answer = maho_ai::providers::faux::faux_assistant_message(
        "first answer",
        maho_ai::providers::faux::FauxAssistantMessageOptions {
            timestamp: Some(2),
            ..Default::default()
        },
    );
    answer.api = "anthropic-messages".into();
    answer.provider = "anthropic".into();
    answer.model = "claude-test".into();
    let context = json!({"messages":[
        {"role":"user","content":"first","timestamp":1},
        serde_json::to_value(maho_ai::types::Message::Assistant(std::sync::Arc::new(answer)))
            .expect("assistant"),
        {"role":"user","content":"next","timestamp":3}
    ]});
    let seed_model = maho_ai::models_generated::MODELS["anthropic"]
        .values()
        .next()
        .expect("model")
        .clone();
    let mut delivered = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        registry.turn(
            ResidentInput {
                session: "session",
                account: "default",
                model: "model",
                context: &context,
                options: &options,
                executable: &executable,
                environment: &environment,
                auth_lane: "ambient",
                verify_initialization: false,
                custom: &custom,
                tool_note: None,
                now: 1,
                transcript_available: true,
                signal: None,
                credential_digest: None,
                context_window: 0,
                seed_model: Some(&seed_model),
                cold_seed_replay: None,
                reseed: None,
            },
            |message| delivered.push(message),
        ),
    )
    .await
    .expect("bounded turn")
    .expect("seeded turn");
    // One process, resumed at the end of the transcript the seed wrote: no resume point, no fork.
    let launches: Vec<Vec<String>> = std::fs::read_to_string(&argv)
        .expect("argv")
        .lines()
        .map(|line| serde_json::from_str(line).expect("argv line"))
        .collect();
    assert_eq!(launches.len(), 1, "{launches:?}");
    let resumed = launches[0]
        .iter()
        .find_map(|arg| arg.strip_prefix("--resume="))
        .expect("resumes the seed");
    assert!(
        !launches[0]
            .iter()
            .any(|arg| arg.starts_with("--resume-session-at")
                || arg == "--fork-session"
                || arg.starts_with("--session-id")),
        "{launches:?}"
    );
    let transcript = maho_ext_anthropic_subscription::history_transcript::claude_transcript_path(
        Some(config.as_path()),
        directory.path(),
        resumed,
    );
    let written = std::fs::read_to_string(&transcript).expect("the seed transcript is written");
    // The seeded assistant uuid is injected under its sent count. Sent count only counts user and tool-result
    // messages (upstream `isTransmittedMessage`); the assistant itself is not sent, so this history's whole
    // preceding sent message is the one user turn: key 1, matching the live turn's `hashes.len()` key.
    let uuid = registry.entries["session"]
        .assistant_uuid_by_index
        .get(&1)
        .expect("the seeded assistant uuid")
        .clone();
    assert!(written.contains(&uuid), "{written}");
    assert_eq!(
        registry.last_decisions["session"].replay_mode.as_deref(),
        Some("frames")
    );
    assert!(
        delivered
            .iter()
            .any(|message| message["result"] == "seeded answer"),
        "{delivered:?}"
    );
    registry.close_all().await.expect("cleanup");
}

fn echo_script(directory: &std::path::Path) -> std::path::PathBuf {
    let executable = directory.join("claude");
    std::fs::write(&executable, "#!/usr/bin/python3\nimport json,sys,os\nfor line in sys.stdin:\n f=json.loads(line)\n if f['type']=='control_request':\n  print(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':f['request_id'],'response':{}}}),flush=True)\n else:\n  print(json.dumps({'type':'user','isReplay':True,'uuid':f['uuid']}),flush=True)\n  print(json.dumps({'type':'assistant','uuid':'assistant-'+f['uuid'],'parent_tool_use_id':None}),flush=True)\n  print(json.dumps({'type':'result','subtype':'success','user_message_uuid':f['uuid'],'result':str(os.getpid())}),flush=True)\n").expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    executable
}

#[tokio::test]
async fn a_refreshed_credential_reattaches_instead_of_reusing_the_old_process() {
    let directory = tempfile::tempdir().expect("dir");
    let executable = echo_script(directory.path());
    let environment = BTreeMap::new();
    let custom = BTreeMap::new();
    let mut registry = SessionRegistry::default();
    let options = json!({"cwd":directory.path()});
    let mut processes = Vec::new();
    for (index, digest) in ["token-1", "token-1", "token-2"].into_iter().enumerate() {
        let messages: Vec<_> = (0..=index)
            .map(|i| json!({"role":"user","content":format!("turn {i}")}))
            .collect();
        let context = json!({"messages":messages});
        let mut delivered = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            registry.turn(
                ResidentInput {
                    session: "session",
                    account: "default",
                    model: "model",
                    context: &context,
                    options: &options,
                    executable: &executable,
                    environment: &environment,
                    auth_lane: "ambient",
                    custom: &custom,
                    tool_note: None,
                    now: index as u64,
                    transcript_available: true,
                    signal: None,
                    credential_digest: Some(digest),
                    context_window: 0,
                    seed_model: None,
                    cold_seed_replay: None,
                    reseed: None,
                    verify_initialization: false,
                },
                |message| delivered.push(message),
            ),
        )
        .await
        .expect("bounded turn")
        .expect("resident turn");
        processes.push(delivered.last().expect("result")["result"].clone());
        assert_eq!(
            registry.entries["session"].credential_digest.as_deref(),
            Some(digest)
        );
    }
    assert_eq!(processes[0], processes[1]);
    assert_ne!(processes[1], processes[2]);
    assert_eq!(
        registry.last_decisions["session"].reason,
        "credential_refreshed"
    );
    registry.close_all().await.expect("reaped");
}

#[tokio::test]
async fn a_cold_seed_over_the_window_is_refused_before_dispatch() {
    let directory = tempfile::tempdir().expect("dir");
    let executable = directory.path().join("claude");
    let log = directory.path().join("prompts");
    std::fs::write(&executable, format!("#!/usr/bin/python3\nimport json,sys\nfor line in sys.stdin:\n f=json.loads(line)\n if f['type']=='control_request':\n  print(json.dumps({{'type':'control_response','response':{{'subtype':'success','request_id':f['request_id'],'response':{{}}}}}}),flush=True)\n else:\n  open({},'a').write('sent\\n')\n", serde_json::to_string(log.to_str().expect("path")).expect("literal"))).expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    let environment = BTreeMap::new();
    let custom = BTreeMap::new();
    let mut registry = SessionRegistry::default();
    let options = json!({"cwd":directory.path()});
    let context = json!({"messages":[{"role":"user","content":"x".repeat(4_000)}]});
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        registry.turn(
            ResidentInput {
                session: "cold",
                account: "default",
                model: "model",
                context: &context,
                options: &options,
                executable: &executable,
                environment: &environment,
                auth_lane: "ambient",
                verify_initialization: false,
                custom: &custom,
                tool_note: None,
                now: 1,
                transcript_available: true,
                signal: None,
                credential_digest: None,
                // No seed model, so no native-frame seed: the flat replay this window check
                // measures is the one dispatched, refused before dispatch as before.
                context_window: 100,
                seed_model: None,
                cold_seed_replay: None,
                reseed: None,
            },
            |_| {},
        ),
    )
    .await
    .expect("bounded turn")
    .expect_err("over budget");
    assert!(error.downcast_ref::<maho_ext_anthropic_subscription::cold_seed_budget::ColdSeedOverflowError>().is_some());
    assert!(!log.exists());
    assert!(registry.entries.is_empty());
    assert!(registry.dispatch_shapes["cold"].cold_seed);
    assert!(
        registry.dispatch_shapes["cold"]
            .estimated_tokens
            .expect("estimate")
            > 100
    );
    assert_eq!(registry.last_decisions["cold"].kind, "failed");
}

#[tokio::test]
async fn a_native_frame_seed_over_the_window_is_refused_before_dispatch() {
    let directory = tempfile::tempdir().expect("dir");
    let executable = directory.path().join("claude");
    let log = directory.path().join("prompts");
    std::fs::write(&executable, format!("#!/usr/bin/python3\nimport json,sys\nfor line in sys.stdin:\n f=json.loads(line)\n if f['type']=='control_request':\n  print(json.dumps({{'type':'control_response','response':{{'subtype':'success','request_id':f['request_id'],'response':{{}}}}}}),flush=True)\n else:\n  open({},'a').write('sent\\n')\n", serde_json::to_string(log.to_str().expect("path")).expect("literal"))).expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    let config = directory.path().join("claude-config");
    let environment = BTreeMap::from([(
        "CLAUDE_CONFIG_DIR".to_owned(),
        config.to_str().expect("path").to_owned(),
    )]);
    let custom = BTreeMap::new();
    let mut registry = SessionRegistry::default();
    let options = json!({"cwd":directory.path()});
    // The history is long and the final prompt short: only the seeded history makes this re-send overflow.
    let answer = maho_ai::types::Message::Assistant(std::sync::Arc::new(
        maho_ai::providers::faux::faux_assistant_message("answer", Default::default()),
    ));
    let context = json!({"messages":[
        {"role":"user","content":"x".repeat(4_000),"timestamp":1},
        answer,
        {"role":"user","content":"next","timestamp":2}
    ]});
    let seed_model = maho_ai::models_generated::MODELS["anthropic"]
        .values()
        .next()
        .expect("model")
        .clone();
    // The turn takes the native-frame seed, not the flat replay the other window test measures.
    let messages: Vec<maho_ai::types::Message> =
        serde_json::from_value(context["messages"].clone()).expect("typed history");
    assert!(maho_ext_anthropic_subscription::cold_seed_frames::frames_apply(&messages));
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        registry.turn(
            ResidentInput {
                session: "cold",
                account: "default",
                model: "model",
                context: &context,
                options: &options,
                executable: &executable,
                environment: &environment,
                auth_lane: "ambient",
                verify_initialization: false,
                custom: &custom,
                tool_note: None,
                now: 1,
                transcript_available: true,
                signal: None,
                credential_digest: None,
                context_window: 100,
                seed_model: Some(&seed_model),
                cold_seed_replay: None,
                reseed: None,
            },
            |_| {},
        ),
    )
    .await
    .expect("bounded turn")
    .expect_err("over budget");
    assert!(error.downcast_ref::<maho_ext_anthropic_subscription::cold_seed_budget::ColdSeedOverflowError>().is_some());
    assert!(!log.exists(), "nothing was dispatched");
    assert!(registry.entries.is_empty());
    assert!(
        registry.dispatch_shapes["cold"]
            .estimated_tokens
            .expect("estimate")
            > 100,
        "the budget counts the seeded history, not only the final prompt"
    );
    assert_eq!(
        files_under(&config),
        0,
        "the refused seed leaves no transcript behind"
    );
}

#[tokio::test]
async fn a_turn_that_fails_before_dispatch_drops_the_previous_dispatch_shape() {
    use maho_ext_anthropic_subscription::session_stream::DispatchShape;
    let directory = tempfile::tempdir().expect("dir");
    let executable = directory.path().join("missing-claude");
    let environment = BTreeMap::new();
    let custom = BTreeMap::new();
    let mut registry = SessionRegistry::default();
    registry.dispatch_shapes.insert(
        "session".into(),
        DispatchShape {
            cold_seed: true,
            estimated_tokens: Some(9),
        },
    );
    let options = json!({"cwd":directory.path()});
    let context = json!({"messages":[{"role":"user","content":"hello"}]});
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        registry.turn(
            ResidentInput {
                session: "session",
                account: "default",
                model: "model",
                context: &context,
                options: &options,
                executable: &executable,
                environment: &environment,
                auth_lane: "ambient",
                custom: &custom,
                tool_note: None,
                now: 1,
                transcript_available: true,
                signal: None,
                credential_digest: None,
                context_window: 0,
                seed_model: None,
                cold_seed_replay: None,
                reseed: None,
                verify_initialization: false,
            },
            |_| {},
        ),
    )
    .await
    .expect("bounded turn");
    assert!(result.is_err());
    assert!(!registry.dispatch_shapes.contains_key("session"));
}

#[tokio::test]
async fn a_successful_turn_carries_its_cache_bill_on_the_continuity_observation() {
    let directory = tempfile::tempdir().expect("dir");
    let executable = directory.path().join("claude");
    std::fs::write(&executable, "#!/usr/bin/python3\nimport json,sys\nfor line in sys.stdin:\n f=json.loads(line)\n if f['type']=='control_request':\n  print(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':f['request_id'],'response':{}}}),flush=True)\n else:\n  print(json.dumps({'type':'user','isReplay':True,'uuid':f['uuid']}),flush=True)\n  print(json.dumps({'type':'assistant','uuid':'assistant-'+f['uuid'],'parent_tool_use_id':None}),flush=True)\n  print(json.dumps({'type':'result','subtype':'success','user_message_uuid':f['uuid'],'num_turns':2,'usage':{'input_tokens':12,'output_tokens':40,'cache_read_input_tokens':0,'cache_creation_input_tokens':397299}}),flush=True)\n").expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    let environment = BTreeMap::new();
    let custom = BTreeMap::new();
    let mut registry = SessionRegistry::default();
    let options = json!({"cwd":directory.path()});
    let context = json!({"messages":[{"role":"user","content":"hello"}]});
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        registry.turn(
            ResidentInput {
                session: "session",
                account: "default",
                model: "model",
                context: &context,
                options: &options,
                executable: &executable,
                environment: &environment,
                auth_lane: "ambient",
                seed_model: None,
                cold_seed_replay: None,
                reseed: None,
                verify_initialization: false,
                custom: &custom,
                tool_note: None,
                now: 0,
                transcript_available: true,
                signal: None,
                credential_digest: None,
                context_window: 0,
            },
            |_| {},
        ),
    )
    .await
    .expect("bounded turn")
    .expect("resident turn");
    let observation = &registry.last_decisions["session"];
    assert_eq!(observation.kind, "bootstrap");
    assert_eq!(observation.cost.cache_read, Some(0));
    assert_eq!(observation.cost.cache_write, Some(397_299));
    assert_eq!(observation.cost.input_tokens, Some(12));
    assert_eq!(observation.cost.num_turns, Some(2));
    let encoded = serde_json::to_value(observation).expect("observation");
    assert_eq!(encoded["cacheRead"], 0);
    assert_eq!(encoded["cacheWrite"], 397_299);
    assert_eq!(encoded["inputTokens"], 12);
    assert_eq!(encoded["numTurns"], 2);
    assert!(encoded.get("expectedRebuild").is_none());
    registry.close_all().await.expect("reaped");
}

#[tokio::test]
async fn each_completed_turn_emits_its_own_staged_decision_with_its_own_cache_bill() {
    let directory = tempfile::tempdir().expect("dir");
    let executable = directory.path().join("claude");
    std::fs::write(&executable, "#!/usr/bin/python3\nimport json,sys\nturns=0\nfor line in sys.stdin:\n f=json.loads(line)\n if f['type']=='control_request':\n  print(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':f['request_id'],'response':{}}}),flush=True)\n else:\n  turns+=1\n  print(json.dumps({'type':'user','isReplay':True,'uuid':f['uuid']}),flush=True)\n  print(json.dumps({'type':'assistant','uuid':'assistant-'+f['uuid'],'parent_tool_use_id':None}),flush=True)\n  print(json.dumps({'type':'result','subtype':'success','user_message_uuid':f['uuid'],'num_turns':turns,'usage':{'input_tokens':turns,'cache_read_input_tokens':1000*turns,'cache_creation_input_tokens':10*turns}}),flush=True)\n").expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    let environment = BTreeMap::new();
    let custom = BTreeMap::new();
    let mut registry = SessionRegistry::default();
    let options = json!({"cwd":directory.path()});
    for (index, kind) in ["bootstrap", "delta"].into_iter().enumerate() {
        let messages: Vec<_> = (0..=index)
            .map(|i| json!({"role":"user","content":format!("turn {i}")}))
            .collect();
        let context = json!({"messages":messages});
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            registry.turn(
                ResidentInput {
                    session: "session",
                    account: "default",
                    model: "model",
                    context: &context,
                    options: &options,
                    executable: &executable,
                    environment: &environment,
                    auth_lane: "ambient",
                    seed_model: None,
                    cold_seed_replay: None,
                    reseed: None,
                    verify_initialization: false,
                    custom: &custom,
                    tool_note: None,
                    now: index as u64,
                    transcript_available: true,
                    signal: None,
                    credential_digest: None,
                    context_window: 0,
                },
                |_| {},
            ),
        )
        .await
        .expect("bounded turn")
        .expect("resident turn");
        let turns = index as u64 + 1;
        let observation = &registry.last_decisions["session"];
        assert_eq!(observation.kind, kind);
        assert_eq!(
            observation.cost,
            ContinuityTurnCost {
                cache_read: Some(1000 * turns),
                cache_write: Some(10 * turns),
                input_tokens: Some(turns),
                num_turns: Some(turns),
            }
        );
    }
    registry.close_all().await.expect("reaped");
}

#[tokio::test]
async fn a_restored_binding_for_another_model_is_observed_as_an_expected_rebuild() {
    use maho_ext_anthropic_subscription::{session_continuity::Snapshot, session_sync};
    let directory = tempfile::tempdir().expect("directory");
    let executable = directory.path().join("claude");
    std::fs::write(&executable, "#!/usr/bin/python3\nimport json,sys\nfor line in sys.stdin:\n f=json.loads(line)\n if f['type']=='control_request': print(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':f['request_id'],'response':{}}}),flush=True)\n else:\n  print(json.dumps({'type':'user','isReplay':True,'uuid':f['uuid']}),flush=True)\n  print(json.dumps({'type':'result','subtype':'success','user_message_uuid':f['uuid']}),flush=True)\n").expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    let options = json!({"cwd":directory.path(),"systemPrompt":"original"});
    let previous = json!({"messages":[{"role":"user","content":"previous"}]});
    let hashes = session_sync::sent_message_hashes(&session_sync::sent_messages(&previous));
    let fingerprint = session_sync::config_fingerprint(&options, &previous, "ambient", "default");
    let sdk = "00000000-0000-0000-0000-000000000001";
    let config = directory.path().join("config");
    let project = config.join("projects").join("fixture-project");
    std::fs::create_dir_all(&project).expect("project");
    let transcript = format!(
        "{{\"type\":\"assistant\",\"uuid\":\"anchor\",\"sessionId\":\"{sdk}\",\"message\":{{\"content\":[]}}}}\n"
    );
    std::fs::write(project.join(format!("{sdk}.jsonl")), transcript).expect("transcript");
    let environment = BTreeMap::from([
        (
            "CLAUDE_CONFIG_DIR".into(),
            config.to_string_lossy().into_owned(),
        ),
        (
            "CLAUDE_CODE_PROJECT_DIR_NAME".into(),
            "fixture-project".into(),
        ),
    ]);
    let custom = BTreeMap::new();
    let mut registry = SessionRegistry::default();
    registry.bindings.remember(
        "session",
        &Snapshot {
            sdk_session_id: sdk.into(),
            account_name: "default".into(),
            model_id: "previous-model".into(),
            system_prompt_hash: fingerprint.system_prompt_hash,
            toolset_hash: fingerprint.toolset_hash,
            sent_count: 1,
            sent_hashes: Vec::new(),
            sent_prefix_hash: Some(session_sync::sent_hash_prefix_digest(&hashes, 1)),
            last_assistant_uuid: Some("anchor".into()),
            sdk_session_id_confirmed: Some(true),
            ..Default::default()
        },
    );
    let context =
        json!({"messages":[{"role":"user","content":"previous"},{"role":"user","content":"next"}]});
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        registry.turn(
            ResidentInput {
                session: "session",
                account: "default",
                model: "model",
                context: &context,
                options: &options,
                executable: &executable,
                environment: &environment,
                auth_lane: "ambient",
                seed_model: None,
                cold_seed_replay: None,
                reseed: None,
                verify_initialization: false,
                custom: &custom,
                tool_note: None,
                now: 1,
                transcript_available: true,
                signal: None,
                credential_digest: None,
                context_window: 0,
            },
            |_| {},
        ),
    )
    .await
    .expect("bounded turn")
    .expect("turn");
    let observation = &registry.last_decisions["session"];
    assert_eq!(observation.kind, "flatten");
    assert_eq!(observation.reason, "model_changed");
    assert_eq!(observation.expected_rebuild, Some(true));
    registry.close_all().await.expect("cleanup");
}

#[tokio::test]
async fn a_failed_attempt_is_observed_as_failed_not_flatten() {
    let directory = tempfile::tempdir().expect("dir");
    let executable = directory.path().join("claude");
    std::fs::write(&executable, "#!/usr/bin/python3\nimport json,sys\nfor line in sys.stdin:\n f=json.loads(line)\n if f['type']=='control_request':\n  print(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':f['request_id'],'response':{}}}),flush=True)\n else:\n  print(json.dumps({'type':'user','isReplay':True,'uuid':f['uuid']}),flush=True)\n  sys.exit(3)\n").expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    let environment = BTreeMap::new();
    let custom = BTreeMap::new();
    let mut registry = SessionRegistry::default();
    let options = json!({"cwd":directory.path()});
    let context = json!({"messages":[{"role":"user","content":"hello"}]});
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        registry.turn(
            ResidentInput {
                session: "session",
                account: "default",
                model: "model",
                context: &context,
                options: &options,
                executable: &executable,
                environment: &environment,
                auth_lane: "ambient",
                custom: &custom,
                tool_note: None,
                now: 1,
                transcript_available: true,
                signal: None,
                credential_digest: None,
                context_window: 0,
                seed_model: None,
                cold_seed_replay: None,
                reseed: None,
                verify_initialization: false,
            },
            |_| {},
        ),
    )
    .await
    .expect("bounded turn");
    assert!(result.is_err());
    let observation = &registry.last_decisions["session"];
    assert_eq!(observation.kind, "failed");
    assert_eq!(observation.cost, ContinuityTurnCost::default());
    assert_eq!(observation.expected_rebuild, None);
}

#[tokio::test]
async fn a_rejected_fork_point_recovers_at_an_earlier_verified_boundary() {
    use maho_ext_anthropic_subscription::{session_continuity::Snapshot, session_sync};
    let directory = tempfile::tempdir().expect("directory");
    let executable = directory.path().join("claude");
    let spawns = directory.path().join("spawns");
    std::fs::write(&executable, format!("#!/usr/bin/python3\nimport json,sys\nopen({},'a').write(' '.join(sys.argv[1:])+'\\n')\nat=[a for a in sys.argv if a.startswith('--resume-session-at=')]\nfor line in sys.stdin:\n f=json.loads(line)\n if f['type']=='control_request':\n  if at and at[0].endswith('=a2'):\n   print(json.dumps({{'type':'control_response','response':{{'subtype':'error','request_id':f['request_id'],'error':'No message found with message.uuid of: a2'}}}}),flush=True)\n   sys.exit(0)\n  print(json.dumps({{'type':'control_response','response':{{'subtype':'success','request_id':f['request_id'],'response':{{}}}}}}),flush=True)\n else:\n  print(json.dumps({{'type':'user','isReplay':True,'uuid':f['uuid']}}),flush=True)\n  print(json.dumps({{'type':'result','subtype':'success','user_message_uuid':f['uuid']}}),flush=True)\n", serde_json::to_string(spawns.to_str().expect("path")).expect("literal"))).expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    let options = json!({"cwd":directory.path(),"systemPrompt":"original"});
    let messages: Vec<_> = (1..=3)
        .map(|i| json!({"role":"user","content":format!("m{i}")}))
        .collect();
    let previous = json!({"messages":messages});
    let hashes = session_sync::sent_message_hashes(&session_sync::sent_messages(&previous));
    let fingerprint = session_sync::config_fingerprint(&options, &previous, "ambient", "default");
    let sdk = "00000000-0000-0000-0000-000000000002";
    let config = directory.path().join("config");
    let project = config.join("projects").join("fixture-project");
    std::fs::create_dir_all(&project).expect("project");
    let transcript = format!(
        "{{\"type\":\"assistant\",\"uuid\":\"a1\",\"parentUuid\":null,\"sessionId\":\"{sdk}\",\"message\":{{\"content\":[]}}}}\n{{\"type\":\"assistant\",\"uuid\":\"a2\",\"parentUuid\":\"a1\",\"sessionId\":\"{sdk}\",\"message\":{{\"content\":[]}}}}\n"
    );
    std::fs::write(project.join(format!("{sdk}.jsonl")), transcript).expect("transcript");
    let environment = BTreeMap::from([
        (
            "CLAUDE_CONFIG_DIR".into(),
            config.to_string_lossy().into_owned(),
        ),
        (
            "CLAUDE_CODE_PROJECT_DIR_NAME".into(),
            "fixture-project".into(),
        ),
    ]);
    let custom = BTreeMap::new();
    let mut registry = SessionRegistry::default();
    registry.bindings.remember(
        "session",
        &Snapshot {
            sdk_session_id: sdk.into(),
            account_name: "default".into(),
            model_id: "model".into(),
            system_prompt_hash: fingerprint.system_prompt_hash,
            toolset_hash: fingerprint.toolset_hash,
            sent_count: 3,
            sent_hashes: hashes.clone(),
            last_assistant_uuid: Some("a2".into()),
            assistant_uuid_by_index: [(1, "a1".into()), (2, "a2".into())].into(),
            sdk_session_id_confirmed: Some(true),
            ..Default::default()
        },
    );
    let mut changed = messages.clone();
    changed[2] = json!({"role":"user","content":"edited"});
    changed.push(json!({"role":"user","content":"next"}));
    let context = json!({"messages":changed});
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        registry.turn(
            ResidentInput {
                session: "session",
                account: "default",
                model: "model",
                context: &context,
                options: &options,
                executable: &executable,
                environment: &environment,
                auth_lane: "ambient",
                custom: &custom,
                tool_note: None,
                now: 1,
                transcript_available: true,
                signal: None,
                credential_digest: None,
                context_window: 0,
                seed_model: None,
                cold_seed_replay: None,
                reseed: None,
                verify_initialization: false,
            },
            |_| {},
        ),
    )
    .await
    .expect("bounded turn")
    .expect("recovered turn");
    assert_eq!(registry.checkpoint_recoveries.get("session"), Some(&(2, 1)));
    let spawned = std::fs::read_to_string(&spawns).expect("spawns");
    assert!(
        spawned
            .lines()
            .any(|line| line.contains("--resume-session-at=a1")),
        "{spawned}"
    );
    registry.close_all().await.expect("cleanup");
}

/// The idle-resident cap holds when a turn settles, not only when the next entry is admitted: with a cap of one, the
/// second session's finished turn retires the first session's idle process and keeps its own.
#[tokio::test]
async fn a_settled_turn_trims_idle_residents_beyond_the_cap() {
    let directory = tempfile::tempdir().expect("dir");
    let executable = directory.path().join("claude");
    std::fs::write(&executable, "#!/usr/bin/python3\nimport json,sys\nfor line in sys.stdin:\n f=json.loads(line)\n if f['type']=='control_request':\n  print(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':f['request_id'],'response':{}}}),flush=True)\n else:\n  print(json.dumps({'type':'user','isReplay':True,'uuid':f['uuid']}),flush=True)\n  print(json.dumps({'type':'result','subtype':'success','user_message_uuid':f['uuid']}),flush=True)\n").expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    let environment = BTreeMap::new();
    let custom = BTreeMap::new();
    let mut registry = SessionRegistry::default();
    registry.set_max_idle_entries(1);
    for (index, session) in ["first", "second"].into_iter().enumerate() {
        let context = json!({"messages":[{"role":"user","content":"turn"}]});
        let options = json!({"cwd":directory.path(),"systemPrompt":"original"});
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            registry.turn(
                ResidentInput {
                    session,
                    account: "default",
                    model: "model",
                    context: &context,
                    options: &options,
                    executable: &executable,
                    environment: &environment,
                    auth_lane: "ambient",
                    seed_model: None,
                    cold_seed_replay: None,
                    reseed: None,
                    verify_initialization: false,
                    custom: &custom,
                    tool_note: None,
                    now: index as u64,
                    transcript_available: true,
                    signal: None,
                    credential_digest: None,
                    context_window: 0,
                },
                |_| {},
            ),
        )
        .await
        .expect("bounded turn")
        .expect("resident turn");
    }
    assert_eq!(
        registry.entries.keys().collect::<Vec<_>>(),
        ["second"],
        "the settled turn keeps itself and retires the older idle resident"
    );
    registry.close_all().await.expect("reaped");
}

/// A settled child's release closes its idle resident process now, without waiting out the interactive idle TTL
/// (senpi#5689), and a session that is not there is a no-op.
#[tokio::test]
async fn a_settled_childs_idle_resident_is_released_now() {
    let directory = tempfile::tempdir().expect("dir");
    let executable = directory.path().join("claude");
    std::fs::write(&executable, "#!/usr/bin/python3\nimport json,sys\nfor line in sys.stdin:\n f=json.loads(line)\n if f['type']=='control_request':\n  print(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':f['request_id'],'response':{}}}),flush=True)\n else:\n  print(json.dumps({'type':'user','isReplay':True,'uuid':f['uuid']}),flush=True)\n  print(json.dumps({'type':'result','subtype':'success','user_message_uuid':f['uuid']}),flush=True)\n").expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    let environment = BTreeMap::new();
    let custom = BTreeMap::new();
    let mut registry = SessionRegistry::default();
    let context = json!({"messages":[{"role":"user","content":"turn"}]});
    let options = json!({"cwd":directory.path(),"systemPrompt":"original"});
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        registry.turn(
            ResidentInput {
                session: "child",
                account: "default",
                model: "model",
                context: &context,
                options: &options,
                executable: &executable,
                environment: &environment,
                auth_lane: "ambient",
                seed_model: None,
                cold_seed_replay: None,
                reseed: None,
                verify_initialization: false,
                custom: &custom,
                tool_note: None,
                now: 0,
                transcript_available: true,
                signal: None,
                credential_digest: None,
                context_window: 0,
            },
            |_| {},
        ),
    )
    .await
    .expect("bounded turn")
    .expect("resident turn");
    assert!(registry.entries.contains_key("child"));
    registry
        .release_when_idle("missing", "child_settled")
        .await
        .expect("a session that is not resident is a no-op");
    assert!(registry.entries.contains_key("child"));
    registry
        .release_when_idle("child", "child_settled")
        .await
        .expect("release");
    assert!(
        registry.entries.is_empty(),
        "the idle child's process is retired now"
    );
}

#[tokio::test]
async fn a_flat_cold_turn_replays_same_model_thinking_through_the_seed_model() {
    let directory = tempfile::tempdir().expect("dir");
    let executable = directory.path().join("claude");
    let log = directory.path().join("prompts");
    std::fs::write(
        &executable,
        format!(
            "#!/usr/bin/python3\nimport json,sys\nfor line in sys.stdin:\n f=json.loads(line)\n if f['type']=='control_request':\n  print(json.dumps({{'type':'control_response','response':{{'subtype':'success','request_id':f['request_id'],'response':{{}}}}}}),flush=True)\n else:\n  open({},'a').write(line)\n  print(json.dumps({{'type':'user','isReplay':True,'uuid':f['uuid']}}),flush=True)\n  print(json.dumps({{'type':'assistant','uuid':'assistant-'+f['uuid'],'parent_tool_use_id':None}}),flush=True)\n  print(json.dumps({{'type':'result','subtype':'success','user_message_uuid':f['uuid'],'result':'flat answer'}}),flush=True)\n",
            serde_json::to_string(log.to_str().expect("path")).expect("literal")
        ),
    )
    .expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    let environment = BTreeMap::new();
    let custom = BTreeMap::new();
    let mut registry = SessionRegistry::default();
    let options = json!({"cwd":directory.path()});
    let seed_model = maho_ai::models_generated::MODELS["anthropic"]
        .values()
        .next()
        .expect("model")
        .clone();
    let context = json!({"messages":[
        {"role":"user","content":"first","timestamp":1},
        {"role":"assistant","provider":seed_model.provider,"api":seed_model.api,"model":seed_model.id,
         "content":[{"type":"thinking","thinking":"Own plan."},{"type":"text","text":"own answer"}],
         "usage":{"input":1,"output":1,"cacheRead":0,"cacheWrite":0,"totalTokens":2,
                  "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},
         "stopReason":"stop","timestamp":2},
        {"role":"assistant","provider":"other-provider","api":"openai-completions","model":"other-model",
         "content":[{"type":"thinking","thinking":"Foreign plan."},{"type":"text","text":"foreign answer"}],
         "usage":{"input":1,"output":1,"cacheRead":0,"cacheWrite":0,"totalTokens":2,
                  "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},
         "stopReason":"stop","timestamp":3},
        {"role":"user","content":"next","timestamp":4}
    ]});
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        registry.turn(
            ResidentInput {
                session: "flat",
                account: "default",
                model: "model",
                context: &context,
                options: &options,
                executable: &executable,
                environment: &environment,
                auth_lane: "ambient",
                verify_initialization: false,
                custom: &custom,
                tool_note: None,
                now: 1,
                transcript_available: true,
                signal: None,
                credential_digest: None,
                context_window: 0,
                seed_model: Some(&seed_model),
                cold_seed_replay: Some("flat"),
                reseed: None,
            },
            |_| {},
        ),
    )
    .await
    .expect("bounded turn")
    .expect("resident turn");
    let prompt = std::fs::read_to_string(&log).expect("prompt log");
    assert!(
        prompt.contains("Own plan."),
        "same-model thinking must replay: {prompt}"
    );
    assert!(prompt.contains("own answer"));
    assert!(
        !prompt.contains("Foreign plan."),
        "foreign thinking must stay out: {prompt}"
    );
    assert!(prompt.contains("foreign answer"));
    assert_eq!(
        registry.last_decisions["flat"].replay_mode.as_deref(),
        Some("flat")
    );
    registry.close_all().await.expect("reaped");
}
