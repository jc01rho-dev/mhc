use maho_core::compaction::compaction::{estimate_tokens, find_cut_point, prepare_compaction};
use maho_core::compaction::settings::default_compaction_settings;
use maho_core::session_manager::{
    SessionManager, build_session_context, session_entry_to_context_messages,
};
use serde_json::{Value, json};

const BRIEF: &str = "Task brief: map the command queue publication path and cite every move.";

fn user_entry(id: &str, parent: Option<&str>, text: &str) -> Value {
    json!({"type":"message","id":id,"parentId":parent,"message":{"role":"user","content":text,"timestamp":0}})
}

fn assistant_entry(id: &str, parent: &str, text: &str) -> Value {
    json!({"type":"message","id":id,"parentId":parent,"message":{"role":"assistant","content":[{"type":"text","text":text}],"api":"faux","provider":"faux","model":"m","stopReason":"stop","usage":{"input":1,"output":1,"cacheRead":0,"cacheWrite":0,"totalTokens":2,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},"timestamp":0}})
}

fn brief_count(messages: &[Value]) -> usize {
    messages
        .iter()
        .filter(|message| {
            message.get("role").and_then(Value::as_str) == Some("user")
                && message["content"].to_string().contains(BRIEF)
        })
        .count()
}

fn long_session(manager: &mut SessionManager) -> String {
    manager.append_message(json!({"role":"user","content":BRIEF,"timestamp":0}));
    manager.append_message(
        json!({"role":"assistant","content":[{"type":"text","text":"first answer"}],"timestamp":1}),
    );
    manager.append_message(
        json!({"role":"user","content":"wake: no active task after compaction?","timestamp":2}),
    );
    manager.append_message(json!({"role":"assistant","content":[{"type":"text","text":"second answer"}],"timestamp":3}));
    let kept =
        manager.append_message(json!({"role":"user","content":"latest request","timestamp":4}));
    manager.append_message(json!({"role":"assistant","content":[{"type":"text","text":"latest answer"}],"timestamp":5}));
    kept["id"].as_str().expect("kept id").to_owned()
}

#[test]
fn pins_the_brief_once_when_it_lies_before_the_kept_window() {
    let mut manager = SessionManager::in_memory("", None, None);
    let kept = long_session(&mut manager);
    manager.append_compaction("first summary", &kept, 100, None, None, None);
    assert_eq!(brief_count(&manager.current_context().messages), 1);

    manager.append_message(json!({"role":"user","content":"later request","timestamp":6}));
    let later_kept = manager.append_message(
        json!({"role":"assistant","content":[{"type":"text","text":"later answer"}],"timestamp":7}),
    );
    manager.append_compaction(
        "second summary",
        later_kept["id"].as_str().expect("later kept id"),
        100,
        None,
        None,
        None,
    );
    let context = manager.current_context();
    assert_eq!(brief_count(&context.messages), 1);
    assert_eq!(context.messages[0]["role"], "user");
    assert_eq!(context.messages[1]["role"], "compactionSummary");
}

#[test]
fn does_not_pin_a_brief_the_kept_window_already_holds() {
    let mut manager = SessionManager::in_memory("", None, None);
    let brief = manager.append_message(json!({"role":"user","content":BRIEF,"timestamp":0}));
    manager.append_message(
        json!({"role":"assistant","content":[{"type":"text","text":"answer"}],"timestamp":1}),
    );
    let compaction = manager.append_compaction(
        "summary",
        brief["id"].as_str().expect("brief id"),
        100,
        None,
        None,
        None,
    );
    assert!(compaction.get("firstUserMessage").is_none());
    assert_eq!(brief_count(&manager.current_context().messages), 1);
}

#[test]
fn keeps_the_pinned_brief_after_the_session_file_is_reopened() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().to_string_lossy().into_owned();
    let mut manager = SessionManager::create(&path, Some(&path), None);
    let kept = long_session(&mut manager);
    manager.append_compaction("summary", &kept, 100, None, None, None);
    let file = manager.session_file().expect("session file").to_owned();
    drop(manager);

    let mut reopened = SessionManager::open(&file, Some(&path), None, None).expect("reopen");
    reopened.append_message(json!({"role":"user","content":"request after reopen","timestamp":6}));
    let later_kept = reopened.append_message(json!({"role":"assistant","content":[{"type":"text","text":"answer after reopen"}],"timestamp":7}));
    reopened.append_compaction(
        "summary after reopen",
        later_kept["id"].as_str().expect("later kept id"),
        100,
        None,
        None,
        None,
    );
    assert_eq!(brief_count(&reopened.current_context().messages), 1);

    let again = SessionManager::open(&file, Some(&path), None, None).expect("reopen again");
    assert_eq!(brief_count(&again.current_context().messages), 1);
}

#[test]
fn charges_the_pinned_brief_against_the_kept_window_budget() {
    let brief = format!("{BRIEF} {}", "scope ".repeat(100));
    let mut entries = vec![user_entry("b0", None, &brief)];
    let mut parent = "b0".to_owned();
    for turn in 0..6 {
        let answer = format!("a{turn}");
        entries.push(assistant_entry(
            &answer,
            &parent,
            &format!("answer {turn} ").repeat(40),
        ));
        parent = answer;
        let follow = format!("u{turn}");
        entries.push(user_entry(
            &follow,
            Some(&parent.clone()),
            &format!("follow-up {turn} ").repeat(40),
        ));
        parent = follow;
    }
    let keep_recent_tokens = 300i64;
    let cut_at = |budget: i64| {
        entries[find_cut_point(&entries, 0, entries.len(), budget).first_kept_entry_index]["id"]
            .as_str()
            .expect("cut id")
            .to_owned()
    };
    let brief_message = json!({"role":"user","content":brief,"timestamp":0});
    let charged_cut = cut_at(keep_recent_tokens - estimate_tokens(&brief_message) as i64);
    assert_ne!(charged_cut, cut_at(keep_recent_tokens));

    let mut settings = default_compaction_settings();
    settings.keep_recent_tokens = keep_recent_tokens;
    let preparation = prepare_compaction(&entries, &settings, false, false).expect("preparation");
    assert_eq!(preparation.first_kept_entry_id, charged_cut);
}

#[test]
fn keeps_an_oversized_brief_verbatim_and_shrinks_to_the_newest_turn() {
    let oversized = format!("{BRIEF} {}", "context ".repeat(4_000));
    let entries = vec![
        user_entry("b0", None, &oversized),
        assistant_entry("a0", "b0", "answer one"),
        user_entry("u1", Some("a0"), "follow-up one"),
        assistant_entry("a1", "u1", "answer two"),
        user_entry("u2", Some("a1"), "follow-up two"),
        assistant_entry("a2", "u2", "answer three"),
    ];
    let mut settings = default_compaction_settings();
    settings.keep_recent_tokens =
        (estimate_tokens(&json!({"role":"user","content":oversized,"timestamp":0})) / 2) as i64;
    let preparation = prepare_compaction(&entries, &settings, false, false).expect("preparation");
    assert_eq!(preparation.first_kept_entry_id, "u2");
    assert!(!preparation.is_split_turn);
}

#[test]
fn a_first_prompt_left_out_of_the_projection_is_never_pinned() {
    let refused = user_entry("r0", None, "refused first prompt");
    let kept = user_entry("k1", Some("r0"), "kept request");
    let kept_messages = [json!({"role":"user","content":"kept request","timestamp":0})];
    // The projection carries nothing for the first entry, so the brief is the next user message the
    // model still sees, never the left-out prompt.
    let nothing: [Value; 0] = [];
    let rows: Vec<(&Value, &[Value])> = vec![(&refused, &nothing[..]), (&kept, &kept_messages[..])];
    let located = maho_core::session_brief::find_session_brief(&rows).expect("brief");
    assert_eq!(located.brief.entry_id, "k1");
    assert_eq!(located.holder["id"], "k1");
    // With every user message left out there is nothing to pin.
    let only_refused: Vec<(&Value, &[Value])> = vec![(&refused, &nothing[..])];
    assert!(maho_core::session_brief::find_session_brief(&only_refused).is_none());
}

#[test]
fn a_compaction_projects_its_system_message_pin_and_summary_once_in_that_order() {
    let entries = vec![
        user_entry("b0", None, BRIEF),
        assistant_entry("a0", "b0", "answer one"),
        user_entry("u1", Some("a0"), "latest request"),
        json!({"type":"compaction","id":"c1","parentId":"u1","timestamp":"2025-01-01T00:00:00.000Z",
            "summary":"summary","firstKeptEntryId":"u1","tokensBefore":10,
            "systemMessage":{"role":"custom","customType":"note","content":"system note","display":false},
            "firstUserMessage":{"entryId":"b0","message":{"role":"user","content":BRIEF,"timestamp":0}}}),
    ];
    let compaction = entries.last().expect("compaction");
    let roles: Vec<String> = session_entry_to_context_messages(compaction)
        .iter()
        .map(|message| message["role"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(roles, ["custom", "user", "compactionSummary"]);
    let context = build_session_context(&entries, None);
    let context_roles: Vec<&str> = context
        .messages
        .iter()
        .map(|message| message["role"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        context_roles,
        ["custom", "user", "compactionSummary", "user"]
    );
    assert_eq!(brief_count(&context.messages), 1);
}

#[test]
fn the_preview_pin_matches_the_appended_pin_for_a_brief_big_enough_to_be_externalized() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().to_string_lossy().into_owned();
    // Over the resident store's 32 KiB string threshold, so a reopened session holds it as a resident
    // string the append path materializes.
    let big = format!("{BRIEF} {}", "scope ".repeat(8_000));
    let mut manager = SessionManager::create(&path, Some(&path), None);
    manager.append_message(json!({"role":"user","content":big,"timestamp":0}));
    manager.append_message(
        json!({"role":"assistant","content":[{"type":"text","text":"first answer"}],"timestamp":1}),
    );
    let kept =
        manager.append_message(json!({"role":"user","content":"latest request","timestamp":2}));
    let kept_id = kept["id"].as_str().expect("kept id").to_owned();
    let file = manager.session_file().expect("session file").to_owned();
    drop(manager);

    let mut reopened = SessionManager::open(&file, Some(&path), None, None).expect("reopen");
    let preview =
        maho_core::session_brief::pin_before_kept_window(&reopened.current_branch(), &kept_id)
            .expect("preview pin");
    let appended = reopened.append_compaction("summary", &kept_id, 100, None, None, None);
    assert_eq!(preview["message"], appended["firstUserMessage"]["message"]);
    assert_eq!(preview["message"]["content"], big);
    assert_eq!(
        estimate_tokens(&preview["message"]),
        estimate_tokens(&appended["firstUserMessage"]["message"])
    );
}
