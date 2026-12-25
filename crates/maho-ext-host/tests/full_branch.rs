//! `SessionManager::get_full_branch` over a real session, through the extension host's bound adapter and the faux
//! harness's own session view: the history a compaction trimmed comes back, an abandoned branch does not.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use maho_core::session_manager::SessionManager;
use maho_ext_api::{EventKind, EventResult, Extension, ExtensionApi};
use maho_ext_host::loader::NativeExtensionFactory;
use maho_test_support::faux::load_script;
use maho_test_support::faux_session::FauxSession;

const BOUND: Duration = Duration::from_secs(10);

type Seen = Arc<Mutex<Vec<Vec<String>>>>;

fn full_branch(view: &dyn maho_ext_api::SessionManager) -> Vec<String> {
    view.get_full_branch()
        .into_iter()
        .map(|entry| entry.id)
        .collect()
}

struct Probe(Seen);

impl Extension for Probe {
    fn register(&self, api: &mut ExtensionApi) {
        let seen = self.0.clone();
        api.on(
            EventKind::BeforeAgentStart,
            Arc::new(move |_, ctx| {
                seen.lock()
                    .expect("seen")
                    .push(full_branch(ctx.session_manager.as_ref()));
                Box::pin(async { Ok(EventResult::None) })
            }),
        );
    }
}

fn append(manager: &mut SessionManager, role: &str) -> String {
    let entry =
        manager.append_message(serde_json::json!({ "role": role, "content": [], "timestamp": 1 }));
    entry["id"].as_str().expect("entry id").to_owned()
}

#[tokio::test]
async fn both_session_adapters_read_the_full_branch_across_a_compaction() {
    let seen: Seen = Arc::default();
    let session = FauxSession::new(load_script("hello").expect("shared faux script"))
        .with_native_extension(NativeExtensionFactory {
            path: "<full-branch>".into(),
            source_info: Default::default(),
            extension: Box::new(Probe(seen.clone())),
        });
    let live = tokio::time::timeout(BOUND, session.run_native_handle())
        .await
        .expect("the session boots in time")
        .expect("native session");
    let temp = tempfile::tempdir().expect("tempdir");
    let dir = temp.path().to_str().expect("utf8 dir");
    let expected = live.agent_session().with_session_manager_mut(|manager| {
        *manager = SessionManager::create("/workspace", Some(dir), None);
        let before = append(manager, "user");
        let reply = append(manager, "assistant");
        append(manager, "user");
        manager.set_leaf(Some(&reply)).expect("rewind");
        let kept = append(manager, "user");
        let answer = append(manager, "assistant");
        let compaction = manager.append_compaction("digest", &kept, 10, None, None, None);
        let compaction = compaction["id"].as_str().expect("compaction id").to_owned();
        vec![before, reply, kept, answer, compaction]
    });

    // The handle's runner was taken before the session bound its own, so it serves the harness's session view.
    tokio::time::timeout(BOUND, live.emit_before_agent_start("hello", "system"))
        .await
        .expect("before-agent-start completes")
        .expect("before-agent-start succeeds");
    assert_eq!(seen.lock().expect("seen").clone(), vec![expected.clone()]);

    // The session's own runner wraps its view in the host's bound adapter.
    let bound = live
        .agent_session()
        .extension_shortcut_context()
        .await
        .expect("the session's runner is bound");
    assert!(
        !bound
            .session_manager
            .get_branch()
            .iter()
            .any(|entry| entry.id == expected[0]),
        "the compaction trimmed the resident branch"
    );
    assert_eq!(full_branch(bound.session_manager.as_ref()), expected);
    live.close().await;
}
