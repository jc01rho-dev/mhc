//! Port of `omo-native-account-home.test.ts` (#14187): the account home a component is given decides the
//! user's settings for every record judged by its writer's config selection, the send gate included. Before,
//! a selection naming no home fell back to the reading process's own home, so the same queue was sent or kept
//! depending on the machine that ran it.
//!
//! mhc telemetry is opt-in (docs/divergences.md SD-6) and has no root off-switch in the gate yet, so the
//! account home here turns telemetry ON and the record's own home leaves it off: the mirror image of the
//! upstream fixture, which only fails without the fix when the account home is the one that decides.

use std::path::Path;
use std::sync::{Arc, Mutex};

use futures::FutureExt;
use serde_json::Value;

use crate::index::SenpiTelemetryOptions;
use crate::omo_native_consent::NativeConsent;
use crate::omo_native_summary_wiring::{
    NativeCaptureState, NativeSummaryRecorderInput, create_native_summary_recorder,
};
use crate::session_role::TelemetrySessionRole;
use crate::session_summary_owner::ProcessOwner;
use crate::session_summary_purge::ConfigSelection;
use crate::session_summary_store::{
    ConsentScope, OWNER_STALE_MS, Probes, RecordConsent, WindowRecord, create_summary_storage,
};
use crate::session_summary_window::open_window;

fn write_user_config(home: &Path, body: &str) {
    std::fs::create_dir_all(home.join(".omo")).unwrap();
    std::fs::write(home.join(".omo").join("omo.jsonc"), body).unwrap();
}

fn selection(pairs: &[(&str, &str)]) -> ConfigSelection {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
        .collect()
}

/// A consenting process whose own HOME is the account home, reading the real config files (no injected gate).
fn options(account: &Path, state: &Path) -> SenpiTelemetryOptions {
    crate::telemetry_test_support::seed_consent(state);
    let home = account.to_string_lossy().into_owned();
    SenpiTelemetryOptions {
        env: Some(
            [
                ("POSTHOG_API_KEY", "fixture-key"),
                ("OMO_TELEMETRY_ALLOW_AUTOMATION", "1"),
                ("HOME", home.as_str()),
                ("USERPROFILE", home.as_str()),
            ]
            .into_iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect(),
        ),
        state_dir: Some(state.to_path_buf()),
        account_home_dir: Some(account.to_path_buf()),
        consent_now: Some(Arc::new(|| 1000.0)),
        ..Default::default()
    }
}

struct Fixture {
    _root: tempfile::TempDir,
    account: std::path::PathBuf,
    off_home: std::path::PathBuf,
    project: std::path::PathBuf,
    state: std::path::PathBuf,
}

fn fixture() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let account = root.path().join("account");
    let off_home = root.path().join("own-home");
    let project = root.path().join("project");
    let state = root.path().join("state");
    for dir in [&account, &off_home, &project, &state] {
        std::fs::create_dir_all(dir).unwrap();
    }
    write_user_config(&account, r#"{"telemetry":{"enabled":true}}"#);
    write_user_config(&off_home, r#"{"telemetry":{"enabled":false}}"#);
    Fixture {
        _root: root,
        account,
        off_home,
        project,
        state,
    }
}

#[test]
fn the_send_gate_judges_a_selection_naming_no_home_by_the_injected_account_home() {
    let fixture = fixture();
    let consent = NativeConsent::new(&options(&fixture.account, &fixture.state));
    let cwd = Some(fixture.project.to_string_lossy().into_owned());
    // The process HOME is dropped with the selection keys, so only the injected account home can decide.
    assert!(consent.is_scope_consented(&ConsentScope {
        cwd: cwd.clone(),
        config: Some(selection(&[])),
    }));
    // A record naming the home its writer read is judged by that home.
    let off_home = fixture.off_home.to_string_lossy().into_owned();
    assert!(!consent.is_scope_consented(&ConsentScope {
        cwd,
        config: Some(selection(&[("HOME", off_home.as_str())])),
    }));
}

#[test]
fn an_injected_account_home_that_is_off_outvotes_the_process_home() {
    let fixture = fixture();
    let mut options = options(&fixture.account, &fixture.state);
    options.account_home_dir = Some(fixture.off_home.clone());
    let consent = NativeConsent::new(&options);
    // The process HOME enables telemetry, but the injected account home does not: the account home decides.
    assert!(!consent.is_scope_consented(&ConsentScope {
        cwd: Some(fixture.project.to_string_lossy().into_owned()),
        config: Some(selection(&[])),
    }));
}

fn dead_owner_window(scope: ConsentScope, session_hash: &str) -> WindowRecord {
    let stale_heartbeat_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as f64
        - OWNER_STALE_MS
        - 60_000.0;
    WindowRecord {
        consent: RecordConsent::Enabled,
        scope: Some(scope),
        session_hash: session_hash.to_string(),
        session_role: TelemetrySessionRole::Root,
        owner: ProcessOwner {
            pid: 2_147_483_647,
            boot_id: "boot-dead".into(),
        },
        heartbeat_at: stale_heartbeat_at,
        epoch: Some("0123456789abcdef".into()),
        seq: 3,
        sample_rate: 0.0,
        window_id: Some(uuid::Uuid::new_v4().to_string()),
        window: Some(open_window(1000.0, 1.0)),
    }
}

#[tokio::test]
async fn a_consented_sweep_sends_the_record_naming_no_home_and_keeps_the_one_its_own_home_opted_out_of()
 {
    let fixture = fixture();
    let account_hash = "a".repeat(64);
    let own_home_hash = "b".repeat(64);
    let cwd = Some(fixture.project.to_string_lossy().into_owned());
    let off_home = fixture.off_home.to_string_lossy().into_owned();
    let seed = create_summary_storage(
        &fixture.state,
        ProcessOwner {
            pid: 2_147_483_647,
            boot_id: "boot-dead".into(),
        },
        Probes {
            is_pid_alive: Some(Arc::new(|_| false)),
            process_start_time: Some(Arc::new(|_| None)),
        },
        None,
    );
    seed.write_window(
        &account_hash,
        &dead_owner_window(
            ConsentScope {
                cwd: cwd.clone(),
                config: Some(selection(&[])),
            },
            &account_hash,
        ),
    )
    .unwrap();
    seed.write_window(
        &own_home_hash,
        &dead_owner_window(
            ConsentScope {
                cwd,
                config: Some(selection(&[("HOME", off_home.as_str())])),
            },
            &own_home_hash,
        ),
    )
    .unwrap();

    let consent = NativeConsent::new(&options(&fixture.account, &fixture.state));
    consent.set_cwd(&fixture.project);
    let sent = Arc::new(Mutex::new(Vec::<String>::new()));
    let observed = Arc::clone(&sent);
    let state = Arc::new(NativeCaptureState::default());
    state.set_capture(Arc::new(
        move |name: &str,
              properties: serde_json::Map<String, Value>,
              _options: Option<telemetry_core::EventTelemetryCaptureOptions>| {
            if name == "session_summary" {
                let hash = properties
                    .get("$session_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                observed.lock().unwrap().push(hash);
            }
            Some(async { Ok(()) }.boxed())
        },
    ));
    *state.is_send_allowed.lock().unwrap() = Some(Arc::new(|| true));
    let own_pid = std::process::id();
    let recorder = create_native_summary_recorder(&NativeSummaryRecorderInput {
        state,
        consent,
        state_dir: fixture.state.clone(),
        env: telemetry_core::TelemetryEnv::new(),
        cwd: Some(fixture.project.clone()),
        session_role: TelemetrySessionRole::Root,
        raw_turn_sample_rate: Some(0.0),
        is_pid_alive: Some(Arc::new(move |pid: u32| pid == own_pid)),
        diagnostics: None,
    });

    recorder.recover().await;

    assert_eq!(*sent.lock().unwrap(), vec![account_hash]);
}
