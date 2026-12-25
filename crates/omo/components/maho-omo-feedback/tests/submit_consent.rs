//! Port of `feedback/submit-consent.test.ts` (#11638): consent is read again when the report is
//! sent, and the session-hash salt comes from the env the caller passes.
//!
//! Two fork divergences the cases are written around: the native gate also reads the first-run
//! consent answer (`record_omo_native_consent`) and the persisted `telemetry.enabled` setting, which
//! defaults to off (docs/divergences.md), so every consented case records the answer and turns the
//! setting on.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use chrono::{DateTime, Utc};
use maho_omo_feedback::collect_host::{
    HostFacts, HostSessionView, IdentityHashConsentFacts, collect_host_sections,
    identity_hashes_allowed,
};
use maho_omo_feedback::draft::{FeedbackDraft, FeedbackSectionId, Redaction, UploadRedactor};
use maho_omo_feedback::runtime::{FeedbackCore, FeedbackCoreConfig};
use maho_omo_feedback::submit::{SubmitResult, TransportRequest, TransportResponse};
use maho_omo_telemetry::omo_native_consent_marker::{ConsentAnswer, record_omo_native_consent};
use maho_omo_telemetry::product_identity::{get_omo_native_state_dir, hash_session_id};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const SESSION_ID: &str = "synthetic-session";

fn redactor() -> UploadRedactor {
    Arc::new(|text: &str| Redaction {
        text: text.to_string(),
        count: 0,
    })
}

fn install_id() -> String {
    "b".repeat(64)
}

fn install_hash() -> String {
    format!("{:x}", Sha256::digest(install_id().as_bytes()))
}

fn telemetry_env(env: &BTreeMap<String, String>) -> HashMap<String, String> {
    env.iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-10-28T00:00:00.000Z")
        .expect("fixed date")
        .with_timezone(&Utc)
}

fn write_telemetry_setting(root: &Path, enabled: bool) {
    let dir = root.join(".omo");
    std::fs::create_dir_all(&dir).expect("config dir");
    std::fs::write(
        dir.join("omo.json"),
        json!({ "telemetry": { "enabled": enabled } }).to_string(),
    )
    .expect("config");
}

/// A root with a project dir, an injected agent dir and a transport that records every body.
struct Harness {
    root: tempfile::TempDir,
    env: BTreeMap<String, String>,
    bodies: Arc<Mutex<Vec<String>>>,
    project_dir: std::path::PathBuf,
    core: FeedbackCore,
}

fn setup() -> Harness {
    let root = tempfile::tempdir().expect("tempdir");
    let home = root.path().to_string_lossy().into_owned();
    let agent_dir = root.path().join("agent");
    let env = BTreeMap::from([
        ("HOME".to_string(), home.clone()),
        ("USERPROFILE".to_string(), home),
        (
            "OMO_CODING_AGENT_DIR".to_string(),
            agent_dir.to_string_lossy().into_owned(),
        ),
        ("OMO_NATIVE_INSTALL_ID".to_string(), install_id()),
        // A temp HOME counts as an automated run under the native gate (#11421); this run opts in.
        ("OMO_TELEMETRY_ALLOW_AUTOMATION".to_string(), "1".into()),
    ]);
    record_omo_native_consent(
        &get_omo_native_state_dir(&telemetry_env(&env)),
        ConsentAnswer::Accepted,
    )
    .expect("consent");
    let bodies: Arc<Mutex<Vec<String>>> = Arc::default();
    let recorded = Arc::clone(&bodies);
    let state = root.path().to_path_buf();
    let core = FeedbackCore::new(FeedbackCoreConfig {
        env: env.clone(),
        now: Arc::new(now),
        omo_version: "synthetic".into(),
        maho_version: "synthetic".into(),
        channel: "test".into(),
        state_dir: Arc::new(move || state.join("state")),
        api_origin: Arc::new(|| "https://intake.invalid".into()),
        transport: Arc::new(move |request: TransportRequest| {
            recorded
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(request.body);
            Box::pin(async {
                Ok(TransportResponse {
                    status: 201,
                    body: r#"{"id":"rpt_synthetic"}"#.into(),
                })
            })
        }),
        logger: None,
    });
    let project_dir = root.path().join("project");
    std::fs::create_dir_all(&project_dir).expect("project dir");
    Harness {
        root,
        env,
        bodies,
        project_dir,
        core,
    }
}

fn session_ctx(project_dir: &Path) -> HostSessionView {
    HostSessionView {
        cwd: Some(project_dir.to_string_lossy().into_owned()),
        session_id: Some(SESSION_ID.into()),
        model: None,
        entries: Vec::new(),
    }
}

fn session_hash_of(draft: &FeedbackDraft) -> Option<String> {
    let identity = draft
        .sections
        .iter()
        .find(|section| section.id == FeedbackSectionId::Identity)?;
    identity
        .text
        .split('\n')
        .find_map(|line| line.strip_prefix("session   "))
        .map(str::to_string)
}

async fn prepare_then_submit(
    harness: &Harness,
    between: impl FnOnce(&Path),
) -> (SubmitResult, Vec<String>, Option<String>) {
    let redact = redactor();
    let draft = harness
        .core
        .prepare(Some(session_ctx(&harness.project_dir)), &json!({}), &redact);
    let session_hash = session_hash_of(&draft);
    between(harness.root.path());
    let result = harness
        .core
        .submit(
            &json!({"draftId": draft.draft_id, "kind": "bug", "description": "it broke"}),
            &redact,
            None,
        )
        .await;
    let bodies = harness
        .bodies
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    (result, bodies, session_hash)
}

#[tokio::test]
async fn given_consent_at_prepare_when_it_stays_on_until_submit_then_both_hashes_are_sent() {
    let harness = setup();
    write_telemetry_setting(harness.root.path(), true);
    let (result, bodies, session_hash) = prepare_then_submit(&harness, |_| {}).await;
    assert_eq!(
        result,
        SubmitResult::Sent {
            report_id: "rpt_synthetic".into()
        }
    );
    assert_eq!(bodies.len(), 1);
    let session_hash = session_hash.expect("session hash");
    assert_eq!(session_hash.len(), 64);
    let body: Value = serde_json::from_str(&bodies[0]).expect("json body");
    assert_eq!(body["installHash"], json!(install_hash()));
    assert_eq!(body["sessionHash"], json!(session_hash));
}

/// A `FeedbackCoreConfig` owns its env map, so the fork's runtime has no way to hand `submit` an env
/// that changed after `prepare`: the env opt-out is exercised on the gate `submit` asks
/// (`identity_hashes_allowed`), and the send-without-hashes path is the disk-config case below.
#[test]
fn given_consent_at_prepare_when_an_env_opt_out_is_set_before_submit_then_the_gate_withholds_the_hashes()
 {
    let harness = setup();
    write_telemetry_setting(harness.root.path(), true);
    let cwd = harness.project_dir.to_string_lossy().into_owned();
    let env = harness.env.clone();
    assert!(identity_hashes_allowed(&IdentityHashConsentFacts {
        env: &env,
        cwd: Some(&cwd),
    }));
    let mut opted_out = env.clone();
    opted_out.insert("DO_NOT_TRACK".into(), "1".into());
    assert!(!identity_hashes_allowed(&IdentityHashConsentFacts {
        env: &opted_out,
        cwd: Some(&cwd),
    }));
}

#[tokio::test]
async fn given_consent_at_prepare_when_telemetry_enabled_is_turned_off_on_disk_before_submit_then_no_hash_leaves()
 {
    let harness = setup();
    write_telemetry_setting(harness.root.path(), true);
    let (result, bodies, session_hash) =
        prepare_then_submit(&harness, |root| write_telemetry_setting(root, false)).await;
    assert_eq!(
        result,
        SubmitResult::Sent {
            report_id: "rpt_synthetic".into()
        }
    );
    assert_eq!(bodies.len(), 1);
    let raw = &bodies[0];
    let session_hash = session_hash.expect("session hash");
    assert_eq!(session_hash.len(), 64);
    let install_hash = install_hash();
    assert!(!raw.contains(&install_hash));
    assert!(!raw.contains(&session_hash));
    let body: Value = serde_json::from_str(raw).expect("json body");
    assert!(body.get("installHash").is_none());
    assert!(body.get("sessionHash").is_none());
    let sections = body["sections"].as_array().expect("sections");
    let ids: Vec<&str> = sections
        .iter()
        .filter_map(|section| section["id"].as_str())
        .collect();
    for expected in [
        "description",
        "identity",
        "environment",
        "config",
        "session",
    ] {
        assert!(ids.contains(&expected), "{expected} missing from {ids:?}");
    }
    let description = sections
        .iter()
        .find(|section| section["id"] == json!("description"))
        .expect("description section");
    assert_eq!(description["text"], json!("it broke"));
    let identity = sections
        .iter()
        .find(|section| section["id"] == json!("identity"))
        .expect("identity section");
    let identity_text = identity["text"].as_str().expect("identity text");
    assert!(identity_text.starts_with("device    "));
    assert!(!identity_text.contains(&install_hash));
    assert!(!identity_text.contains(&session_hash));
}

#[test]
fn given_an_injected_env_naming_its_own_agent_dir_when_a_session_id_is_hashed_then_the_salt_is_read_from_that_dir()
 {
    let root = tempfile::tempdir().expect("tempdir");
    let injected = BTreeMap::from([(
        "OMO_CODING_AGENT_DIR".to_string(),
        root.path().join("agent").to_string_lossy().into_owned(),
    )]);
    // The fork's `hash_session_id` takes the state dir a caller resolved from its own env, so the
    // process env is never read; the other agent dir stays untouched under the same root.
    let state_dir = get_omo_native_state_dir(&telemetry_env(&injected));
    std::fs::create_dir_all(&state_dir).expect("salt dir");
    let salt = [7u8; 32];
    std::fs::write(state_dir.join("session-id-salt"), salt).expect("salt");

    let hash = hash_session_id(SESSION_ID, &state_dir).expect("session hash");

    let mut expected = Sha256::new();
    expected.update(salt);
    expected.update(SESSION_ID.as_bytes());
    assert_eq!(hash, format!("{:x}", expected.finalize()));
    assert!(
        !root
            .path()
            .join("process-agent")
            .join("omo-senpi")
            .join("omo-native")
            .join("session-id-salt")
            .exists()
    );
}

#[test]
fn given_an_injected_env_whose_agent_dir_has_no_salt_yet_when_feedback_is_collected_then_the_salt_is_created_there()
 {
    let root = tempfile::tempdir().expect("tempdir");
    let home = root.path().to_string_lossy().into_owned();
    let env = BTreeMap::from([
        ("HOME".to_string(), home.clone()),
        ("USERPROFILE".to_string(), home),
        (
            "OMO_CODING_AGENT_DIR".to_string(),
            root.path().join("agent").to_string_lossy().into_owned(),
        ),
        ("OMO_NATIVE_INSTALL_ID".to_string(), install_id()),
        ("OMO_TELEMETRY_ALLOW_AUTOMATION".to_string(), "1".into()),
    ]);
    let state_dir = get_omo_native_state_dir(&telemetry_env(&env));
    record_omo_native_consent(&state_dir, ConsentAnswer::Accepted).expect("consent");
    write_telemetry_setting(root.path(), true);

    let result = collect_host_sections(&HostFacts {
        env,
        omo_version: "synthetic".into(),
        maho_version: "synthetic".into(),
        channel: "test".into(),
        now: now(),
        // Upstream leaves the cwd unset; the temp root pins the project-config walk away from the
        // test runner's own cwd.
        session: Some(HostSessionView {
            cwd: Some(root.path().to_string_lossy().into_owned()),
            session_id: Some(SESSION_ID.into()),
            model: None,
            entries: Vec::new(),
        }),
    });

    let salt_path = state_dir.join("session-id-salt");
    assert!(salt_path.is_file());
    let mut expected = Sha256::new();
    expected.update(std::fs::read(&salt_path).expect("salt"));
    expected.update(SESSION_ID.as_bytes());
    assert_eq!(
        result.session_hash,
        Some(format!("{:x}", expected.finalize()))
    );
    assert!(
        !root
            .path()
            .join("process-agent")
            .join("omo-senpi")
            .join("omo-native")
            .join("session-id-salt")
            .exists()
    );
}
