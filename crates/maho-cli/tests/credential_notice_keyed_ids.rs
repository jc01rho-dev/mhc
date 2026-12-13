//! senpi#3499: a notice id from slot names alone hid a different key saved under the same name, stale
//! seen ids survived until something new was marked, and model listing dropped a failed seen-file write.

use std::path::{Path, PathBuf};

use maho_cli::cli::runtime::{collect_auth_diagnostics, interactive_auth_notices};
use maho_core::auth_storage::AuthStorage;
use serde_json::{Value, json};

const EXPIRES: f64 = 4_102_444_800_000.0;
const NOTICE: &str = "an API key saved earlier";

fn oauth_slot() -> Value {
    json!({ "name": "default", "source": "login", "access": "old-access", "refresh": "old-refresh", "expires": EXPIRES })
}

fn pool(key: &str) -> Value {
    json!({
        "openrouter": {
            "type": "oauth",
            "access": "old-access",
            "refresh": "old-refresh",
            "expires": EXPIRES,
            "accounts": [oauth_slot(), { "name": "login-2", "source": "login", "key": key }],
        }
    })
}

fn pool_without_unused_key() -> Value {
    let mut data = pool("x");
    data["openrouter"]["accounts"] = json!([oauth_slot()]);
    data
}

struct Agent {
    _dir: tempfile::TempDir,
    auth_path: PathBuf,
    seen_path: PathBuf,
}

impl Agent {
    fn new(data: &Value) -> Self {
        let dir = tempfile::tempdir().expect("temp agent dir");
        let agent = dir.path().join("agent");
        std::fs::create_dir_all(&agent).expect("agent dir");
        let this = Self {
            auth_path: agent.join("auth.json"),
            seen_path: agent.join("auth-notices-seen.json"),
            _dir: dir,
        };
        this.write(data);
        this
    }

    fn write(&self, data: &Value) {
        write_json(&self.auth_path, data);
    }

    fn launch(&self) -> AuthStorage {
        AuthStorage::create(&self.auth_path.to_string_lossy())
    }

    fn seen_record(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(&self.seen_path).expect("seen record"))
            .expect("seen record json")
    }

    fn seen_ids(&self) -> Vec<Value> {
        self.seen_record()["ids"]
            .as_array()
            .cloned()
            .expect("seen ids array")
    }
}

fn write_json(path: &Path, data: &Value) {
    std::fs::write(path, serde_json::to_string(data).expect("json")).expect("write auth.json");
}

fn list_models(storage: &AuthStorage) -> Vec<String> {
    collect_auth_diagnostics(storage, "model listing", true)
}

fn count(lines: &[String]) -> usize {
    lines.iter().filter(|line| line.contains(NOTICE)).count()
}

#[test]
fn shows_the_notice_again_when_a_different_key_is_saved_under_the_same_slot_name() {
    let agent = Agent::new(&pool("sk-first-material-3499"));
    assert_eq!(count(&list_models(&agent.launch())), 1);
    assert_eq!(count(&list_models(&agent.launch())), 0);

    agent.write(&pool("sk-second-material-3499"));
    assert_eq!(count(&list_models(&agent.launch())), 1);
}

#[test]
fn keeps_key_material_out_of_the_seen_record_and_salts_it_per_directory() {
    let agent = Agent::new(&pool("sk-first-material-3499"));
    list_models(&agent.launch());
    let raw = std::fs::read_to_string(&agent.seen_path).expect("seen record");
    assert!(!raw.contains("sk-first-material-3499"));
    let parsed = agent.seen_record();
    assert!(parsed["salt"].as_str().expect("salt").len() >= 32);
    assert_eq!(agent.seen_ids().len(), 1);

    // Another directory with the same pool gets a different salt, so the ids cannot be compared
    // across stores.
    let other = Agent::new(&pool("sk-first-material-3499"));
    list_models(&other.launch());
    assert_ne!(other.seen_ids(), agent.seen_ids());
}

#[test]
fn prunes_stale_ids_even_when_nothing_new_is_marked_in_model_listing_and_the_tui() {
    let agent = Agent::new(&pool("sk-first-material-3499"));
    list_models(&agent.launch());
    assert_eq!(agent.seen_ids().len(), 1);

    agent.write(&pool_without_unused_key());
    assert_eq!(count(&list_models(&agent.launch())), 0);
    assert!(agent.seen_ids().is_empty());

    agent.write(&pool("sk-first-material-3499"));
    list_models(&agent.launch());
    agent.write(&pool_without_unused_key());
    let (messages, ids) = interactive_auth_notices(&agent.launch());
    assert!(messages.is_empty(), "{messages:?}");
    assert!(ids.is_empty());
    assert!(agent.seen_ids().is_empty());
}

#[test]
fn model_listing_reports_a_failed_seen_file_write() {
    let agent = Agent::new(&pool("sk-first-material-3499"));
    std::fs::create_dir_all(&agent.seen_path).expect("a directory where the seen record goes");
    let shown = list_models(&agent.launch());
    assert_eq!(count(&shown), 1);
    assert!(
        shown
            .iter()
            .any(|line| line.contains("Could not record which credential notices were shown")),
        "{shown:?}"
    );
}
