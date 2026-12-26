//! Port of senpi packages/agent/test/harness/jsonl-storage.test.ts.

use crate::support;

use std::sync::Arc;

use maho_agent::harness::context::BACKGROUND_CONTEXT;
use maho_agent::harness::env::nodejs::NodeExecutionEnv;
use maho_agent::harness::session::commit::{insert_entry, insert_usage};
use maho_agent::harness::session::jsonl::JsonlStorage;
use maho_agent::harness::session::jsonl::types::{
    JSONL_STORAGE_VERSION, JsonlStorageHeader, JsonlStorageOptions,
};
use maho_agent::harness::session::types::{
    EntryScan, NewEntry, NewUsageRow, ScanOrder, SessionStats, Storage, UsageScan,
};
use maho_agent::harness::session::values::{
    append_list, branch_tip, delete_list, list, session_name, set_value,
};
use maho_agent::harness::types::FileSystem;
use maho_ai::types::{Usage, UsageCost};

const NOW: i64 = 1_700_000_000_000;

fn temp_root(label: &str) -> String {
    let path = std::env::temp_dir().join(format!(
        "maho-jsonl-storage-{label}-{}-{}",
        std::process::id(),
        support::unique_suffix()
    ));
    std::fs::create_dir_all(&path).expect("temp root");
    path.to_string_lossy().into_owned()
}

fn file_system(root: &str) -> Arc<dyn FileSystem> {
    Arc::new(NodeExecutionEnv::new(root.to_owned()))
}

fn header(id: &str) -> JsonlStorageHeader {
    JsonlStorageHeader::new(id, JSONL_STORAGE_VERSION, NOW, "/workspace")
}

fn options(file_system: Arc<dyn FileSystem>, path: &str) -> JsonlStorageOptions {
    JsonlStorageOptions {
        file_system,
        path: path.to_owned(),
        now: Some(Arc::new(|| NOW)),
    }
}

fn usage(input: u64, output: u64, cache_read: u64, cache_write: u64) -> Usage {
    Usage {
        context_usage: None,
        input,
        output,
        cache_read,
        cache_write,
        cache_write_1h: None,
        reasoning: None,
        total_tokens: input + output + cache_read + cache_write,
        cost: UsageCost {
            input: 0.0,
            output: 0.0,
            cache_read: 0.0,
            cache_write: 0.0,
            total: 0.0,
        },
        ..Default::default()
    }
}

fn user_entry(id: &str, content: &str) -> NewEntry {
    NewEntry::message(
        id,
        None,
        maho_agent::types::AgentMessage::Llm(maho_ai::types::Message::User(
            maho_ai::types::UserMessage {
                content: maho_ai::types::UserContent::Text(content.to_owned()),
                timestamp: 1,
                client_message_id: None,
                client_turn_id: None,
                details: None,
                prompt_cache_breakpoint: None,
            },
        )),
    )
}

#[tokio::test]
async fn replays_whole_list_deletion_without_resurrecting_earlier_appends() {
    let root = temp_root("list-delete");
    let file_system = file_system(&root);
    let options = options(file_system.clone(), "list-delete.jsonl");
    let events = list("test.events", "").expect("address");
    let storage = JsonlStorage::create(
        options.clone(),
        header("list-delete"),
        Vec::new(),
        &BACKGROUND_CONTEXT,
    )
    .await
    .expect("create");
    storage
        .commit(
            vec![
                maho_agent::harness::session::types::Write::List(append_list(
                    &events,
                    serde_json::json!("first"),
                )),
                maho_agent::harness::session::types::Write::List(append_list(
                    &events,
                    serde_json::json!("second"),
                )),
            ],
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("append");
    storage
        .commit(
            vec![maho_agent::harness::session::types::Write::List(
                delete_list(&events),
            )],
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("delete");
    storage.close(&BACKGROUND_CONTEXT).await;

    let reopened = JsonlStorage::open(options, &BACKGROUND_CONTEXT)
        .await
        .expect("reopen");
    assert!(
        reopened
            .read_list(&events, None, &BACKGROUND_CONTEXT)
            .await
            .expect("list")
            .is_empty()
    );
    let recreated = reopened
        .commit(
            vec![maho_agent::harness::session::types::Write::List(
                append_list(&events, serde_json::json!("after")),
            )],
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("recreate");
    assert_eq!(recreated.first_seq, 4);
    let elements = reopened
        .read_list(&events, None, &BACKGROUND_CONTEXT)
        .await
        .expect("list");
    assert_eq!(elements.len(), 1);
    assert_eq!(elements[0].seq, 4);
    assert_eq!(elements[0].value, serde_json::json!("after"));
    reopened.close(&BACKGROUND_CONTEXT).await;
    std::fs::remove_dir_all(&root).expect("cleanup");
}

#[tokio::test]
async fn writes_one_line_per_transaction_and_replays_stamped_state() {
    let root = temp_root("round-trip");
    let file_system = file_system(&root);
    let options = options(file_system.clone(), "session.jsonl");
    let storage = JsonlStorage::create(
        options.clone(),
        header("round-trip"),
        Vec::new(),
        &BACKGROUND_CONTEXT,
    )
    .await
    .expect("create");
    let committed = storage
        .commit(
            vec![
                insert_entry(user_entry("root", "hello")),
                maho_agent::harness::session::types::Write::Value(set_value(
                    &branch_tip("main"),
                    serde_json::json!("root"),
                )),
                insert_usage(NewUsageRow {
                    id: "usage".to_owned(),
                    usage: usage(1, 2, 0, 0),
                    entry_id: Some("root".to_owned()),
                    adjustment: false,
                    details: None,
                }),
            ],
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("commit");
    storage
        .commit(
            vec![maho_agent::harness::session::types::Write::Value(
                set_value(&session_name(), serde_json::json!("name")),
            )],
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("name");
    storage.close(&BACKGROUND_CONTEXT).await;

    let content = std::fs::read_to_string(format!("{root}/session.jsonl")).expect("content");
    let lines: Vec<&str> = content.trim_end().split('\n').collect();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(lines[0]).expect("header"),
        serde_json::to_value(header("round-trip")).expect("header")
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(lines[1])
            .expect("transaction")
            .as_array()
            .map(Vec::len),
        Some(3)
    );
    assert!(
        !serde_json::from_str::<serde_json::Value>(lines[2])
            .expect("transaction")
            .is_array()
    );

    let reopened = JsonlStorage::open(options, &BACKGROUND_CONTEXT)
        .await
        .expect("reopen");
    let entries = reopened
        .get_entries(vec!["root".to_owned()], &BACKGROUND_CONTEXT)
        .await
        .expect("entries");
    let root_entry = entries.get("root").expect("root entry");
    assert_eq!(root_entry.seq, committed.seqs[0]);
    assert_eq!(root_entry.timestamp, committed.timestamp);
    let stored = reopened
        .get_value(&branch_tip("main"), &BACKGROUND_CONTEXT)
        .await
        .expect("value")
        .expect("branch tip");
    assert_eq!(stored.value, serde_json::json!("root"));
    assert_eq!(stored.seq, committed.seqs[1]);
    let usage_rows = reopened
        .scan_usage(
            UsageScan {
                order: Some(ScanOrder::Asc),
                ..Default::default()
            },
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("usage");
    assert_eq!(usage_rows.len(), 1);
    assert_eq!(usage_rows[0].id, "usage");
    assert_eq!(usage_rows[0].seq, committed.seqs[2]);

    let historical = SessionStats {
        message_count: 1,
        usage: usage(1, 2, 0, 0),
    };
    assert_eq!(
        reopened
            .get_stats(&BACKGROUND_CONTEXT)
            .await
            .expect("stats"),
        historical
    );
    let next = reopened
        .commit(Vec::new(), &BACKGROUND_CONTEXT)
        .await
        .expect("next");
    assert_eq!(next.first_seq, 5);
    assert_eq!(next.stats, historical);
    reopened.close(&BACKGROUND_CONTEXT).await;
    std::fs::remove_dir_all(&root).expect("cleanup");
}

async fn seed(root: &str) -> (Arc<dyn FileSystem>, JsonlStorageOptions, String) {
    let file_system = file_system(root);
    let options = options(file_system.clone(), "session.jsonl");
    let storage = JsonlStorage::create(
        options.clone(),
        header("torn"),
        Vec::new(),
        &BACKGROUND_CONTEXT,
    )
    .await
    .expect("create");
    storage
        .commit(
            vec![insert_entry(user_entry("kept", "kept"))],
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("commit");
    storage.close(&BACKGROUND_CONTEXT).await;
    let prefix = std::fs::read_to_string(format!("{root}/session.jsonl")).expect("prefix");
    (file_system, options, prefix)
}

#[tokio::test]
async fn discards_an_unterminated_final_object_line_and_truncates_before_admitting_writes() {
    let root = temp_root("torn-object");
    let (file_system, options, prefix) = seed(&root).await;
    let torn = serde_json::json!({
        "kind": "entry", "id": "torn", "parentId": null, "type": "message",
        "message": { "role": "user", "content": "torn", "timestamp": 1 },
        "seq": 2, "timestamp": NOW
    });
    file_system
        .append_file(
            "session.jsonl",
            torn.to_string().as_bytes(),
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("append torn");

    let reopened = JsonlStorage::open(options, &BACKGROUND_CONTEXT)
        .await
        .expect("reopen");
    let entries = reopened
        .get_entries(
            vec!["kept".to_owned(), "torn".to_owned()],
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("entries");
    assert!(!entries.contains_key("torn"));
    assert!(entries.contains_key("kept"));
    assert_eq!(
        std::fs::read_to_string(format!("{root}/session.jsonl")).expect("content"),
        prefix
    );
    assert!(!std::path::Path::new(&format!("{root}/session.jsonl.tmp")).exists());

    let next = reopened
        .commit(
            vec![insert_entry(user_entry("after", "after"))],
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("commit");
    assert_eq!(next.first_seq, 2);
    reopened.close(&BACKGROUND_CONTEXT).await;
    std::fs::remove_dir_all(&root).expect("cleanup");
}

#[tokio::test]
async fn discards_a_torn_array_line_wholly_including_list_elements() {
    let root = temp_root("torn-array");
    let (file_system, options, prefix) = seed(&root).await;
    let events = list("test.events", "").expect("address");
    let torn = serde_json::json!([
        {
            "kind": "entry", "id": "torn-a", "parentId": null, "type": "message",
            "message": { "role": "user", "content": "torn-a", "timestamp": 1 },
            "seq": 2, "timestamp": NOW
        },
        { "kind": "value", "op": "set", "seq": 3, "namespace": "pi.session.name", "key": "", "value": "lost" },
        { "kind": "list", "op": "append", "seq": 4, "namespace": "test.events", "key": "", "value": "lost" }
    ]);
    file_system
        .append_file(
            "session.jsonl",
            torn.to_string().as_bytes(),
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("append torn");

    let reopened = JsonlStorage::open(options, &BACKGROUND_CONTEXT)
        .await
        .expect("reopen");
    assert!(
        !reopened
            .get_entries(vec!["torn-a".to_owned()], &BACKGROUND_CONTEXT)
            .await
            .expect("entries")
            .contains_key("torn-a")
    );
    assert!(
        reopened
            .get_value(&session_name(), &BACKGROUND_CONTEXT)
            .await
            .expect("value")
            .is_none()
    );
    assert!(
        reopened
            .read_list(&events, None, &BACKGROUND_CONTEXT)
            .await
            .expect("list")
            .is_empty()
    );
    assert_eq!(
        std::fs::read_to_string(format!("{root}/session.jsonl")).expect("content"),
        prefix
    );
    reopened.close(&BACKGROUND_CONTEXT).await;
    std::fs::remove_dir_all(&root).expect("cleanup");
}

#[tokio::test]
async fn rejects_a_malformed_interior_line_without_rewriting() {
    let root = temp_root("malformed-interior");
    let (file_system, options, prefix) = seed(&root).await;
    let corrupted = format!(
        "{prefix}not-json\n{}\n",
        serde_json::json!({ "kind": "value", "op": "set", "seq": 2, "namespace": "pi.session.name", "key": "", "value": "after" })
    );
    file_system
        .write_file("session.jsonl", corrupted.as_bytes(), &BACKGROUND_CONTEXT)
        .await
        .expect("write");

    let error = JsonlStorage::open(options, &BACKGROUND_CONTEXT)
        .await
        .err()
        .expect("malformed");
    assert!(error.message.contains("line 3"), "{}", error.message);
    assert_eq!(
        std::fs::read_to_string(format!("{root}/session.jsonl")).expect("content"),
        corrupted
    );
    assert!(!std::path::Path::new(&format!("{root}/session.jsonl.tmp")).exists());
    std::fs::remove_dir_all(&root).expect("cleanup");
}

#[tokio::test]
async fn rejects_a_complete_malformed_final_line_without_rewriting() {
    let root = temp_root("malformed-final");
    let (file_system, options, prefix) = seed(&root).await;
    let corrupted = format!("{prefix}not-json\n");
    file_system
        .write_file("session.jsonl", corrupted.as_bytes(), &BACKGROUND_CONTEXT)
        .await
        .expect("write");

    let error = JsonlStorage::open(options, &BACKGROUND_CONTEXT)
        .await
        .err()
        .expect("malformed");
    assert!(error.message.contains("line 3"), "{}", error.message);
    assert_eq!(
        std::fs::read_to_string(format!("{root}/session.jsonl")).expect("content"),
        corrupted
    );
    std::fs::remove_dir_all(&root).expect("cleanup");
}

#[tokio::test]
async fn rejects_a_complete_final_line_with_invalid_transaction_framing() {
    let root = temp_root("invalid-framing");
    let (file_system, options, prefix) = seed(&root).await;
    let corrupted = format!(
        "{prefix}{}\n",
        serde_json::json!({ "kind": "nope", "seq": 2 })
    );
    file_system
        .write_file("session.jsonl", corrupted.as_bytes(), &BACKGROUND_CONTEXT)
        .await
        .expect("write");

    let error = JsonlStorage::open(options, &BACKGROUND_CONTEXT)
        .await
        .err()
        .expect("invalid framing");
    assert!(error.message.contains("line 3"), "{}", error.message);
    assert_eq!(
        std::fs::read_to_string(format!("{root}/session.jsonl")).expect("content"),
        corrupted
    );
    std::fs::remove_dir_all(&root).expect("cleanup");
}

#[tokio::test]
async fn rejects_an_unterminated_header() {
    let root = temp_root("torn-header");
    let file_system = file_system(&root);
    let options = options(file_system.clone(), "session.jsonl");
    let serialized = serde_json::to_string(&header("torn")).expect("header");
    file_system
        .write_file(
            "session.jsonl",
            &serialized.as_bytes()[..serialized.len() - 4],
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("write");

    let error = JsonlStorage::open(options, &BACKGROUND_CONTEXT)
        .await
        .err()
        .expect("torn header");
    assert!(
        error.message.contains("missing header"),
        "{}",
        error.message
    );
    std::fs::remove_dir_all(&root).expect("cleanup");
}

#[tokio::test]
async fn scan_entries_orders_and_filters_stamped_entries() {
    let root = temp_root("scan-entries");
    let file_system = file_system(&root);
    let options = options(file_system.clone(), "session.jsonl");
    let storage = JsonlStorage::create(options, header("scan"), Vec::new(), &BACKGROUND_CONTEXT)
        .await
        .expect("create");
    storage
        .commit(
            vec![
                insert_entry(user_entry("a", "a")),
                insert_entry(user_entry("b", "b")),
                insert_entry(user_entry("c", "c")),
            ],
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("commit");

    let ascending = storage
        .scan_entries(
            EntryScan {
                order: Some(ScanOrder::Asc),
                limit: Some(2),
                ..Default::default()
            },
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("ascending");
    assert_eq!(
        ascending
            .iter()
            .map(|entry| entry.id.as_str())
            .collect::<Vec<&str>>(),
        vec!["a", "b"]
    );
    let descending = storage
        .scan_entries(
            EntryScan {
                order: Some(ScanOrder::Desc),
                ..Default::default()
            },
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("descending");
    assert_eq!(
        descending
            .iter()
            .map(|entry| entry.id.as_str())
            .collect::<Vec<&str>>(),
        vec!["c", "b", "a"]
    );
    storage.close(&BACKGROUND_CONTEXT).await;
    std::fs::remove_dir_all(&root).expect("cleanup");
}

/// senpi#7445 (ledger row 169, review finding (b)): the storage records where each line of the file sits
/// on one stated basis (byte offsets from the file's first byte) and keeps it true as its writer appends,
/// so a line appended after the load reads back by its recorded range.
#[tokio::test]
async fn line_byte_ranges_follow_the_writer_and_read_back_each_line() {
    let root = temp_root("line-ranges");
    let options = options(file_system(&root), "line-ranges.jsonl");
    let storage = JsonlStorage::create(
        options,
        header("line-ranges"),
        vec![insert_entry(user_entry("a", "first"))],
        &BACKGROUND_CONTEXT,
    )
    .await
    .expect("create");
    let loaded = storage.line_byte_ranges();
    // The file holds a header line and one entry line, and the index covers exactly the file's bytes.
    let path = std::path::Path::new(&root).join("line-ranges.jsonl");
    let opened = std::fs::read_to_string(&path).expect("read");
    assert_eq!(loaded.len(), 2, "the header line and the entry line");
    assert_eq!(loaded.covered_bytes(), opened.len());
    assert_eq!(
        loaded.line(&opened, 0).map(|line| line.starts_with('{')),
        Some(true)
    );
    assert_eq!(
        loaded.line(&opened, 1).map(|line| line.starts_with('{')),
        Some(true)
    );

    storage
        .commit(
            vec![insert_entry(user_entry("b", "second"))],
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("append");
    let appended = storage.line_byte_ranges();
    assert_eq!(appended.len(), 3, "the append extended the index");
    let written = std::fs::read_to_string(&path).expect("read");
    assert_eq!(appended.covered_bytes(), written.len());
    assert_eq!(
        appended.get(2),
        Some(loaded.covered_bytes()..written.trim_end_matches('\n').len()),
        "the appended line starts where the loaded bytes ended"
    );
    for index in 0..3 {
        let line = appended
            .line(&written, index)
            .unwrap_or_else(|| panic!("line {index} reads back"));
        assert!(line.starts_with('{'), "{line}");
    }
    // The same basis a load reads at: the text the storage answers for a line is that line of the file.
    assert_eq!(
        storage
            .line_text(2, &BACKGROUND_CONTEXT)
            .await
            .expect("read"),
        appended.line(&written, 2).map(str::to_owned)
    );
    storage.close(&BACKGROUND_CONTEXT).await;
    std::fs::remove_dir_all(&root).expect("cleanup");
}

#[tokio::test]
async fn line_byte_ranges_cover_opened_v4_file_and_subsequent_appends() {
    let root = temp_root("line-ranges-open");
    let (_, options, prefix) = seed(&root).await;
    let reopened = JsonlStorage::open(options, &BACKGROUND_CONTEXT)
        .await
        .expect("reopen");
    let loaded = reopened.line_byte_ranges();
    assert_eq!(loaded.len(), 2, "header and seeded entry");
    assert_eq!(loaded.covered_bytes(), prefix.len());
    assert_eq!(reopened.line_range(1), loaded.get(1));
    assert_eq!(
        reopened
            .line_text(1, &BACKGROUND_CONTEXT)
            .await
            .expect("read line 1"),
        loaded.line(&prefix, 1).map(str::to_owned)
    );

    reopened
        .commit(
            vec![insert_entry(user_entry("next", "after reopen"))],
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("append after reopen");
    let written = std::fs::read_to_string(format!("{root}/session.jsonl")).expect("read");
    let updated = reopened.line_byte_ranges();
    assert_eq!(updated.len(), 3);
    assert_eq!(updated.covered_bytes(), written.len());
    assert_eq!(
        reopened
            .line_text(2, &BACKGROUND_CONTEXT)
            .await
            .expect("read line 2"),
        updated.line(&written, 2).map(str::to_owned)
    );
    reopened.close(&BACKGROUND_CONTEXT).await;
    std::fs::remove_dir_all(&root).expect("cleanup");
}

#[tokio::test]
async fn line_byte_ranges_exclude_a_torn_tail_and_stay_aligned_after_append() {
    let root = temp_root("line-ranges-torn");
    let (fs, options, prefix) = seed(&root).await;
    fs.append_file(
        "session.jsonl",
        b"{\"kind\":\"entry\",\"id\":\"torn\"",
        &BACKGROUND_CONTEXT,
    )
    .await
    .expect("append torn tail");

    let reopened = JsonlStorage::open(options, &BACKGROUND_CONTEXT)
        .await
        .expect("reopen torn");
    let loaded = reopened.line_byte_ranges();
    assert_eq!(loaded.len(), 2, "torn tail must not be indexed");
    assert_eq!(
        loaded.covered_bytes(),
        prefix.len(),
        "covered bytes must match the repaired file on disk"
    );
    assert_eq!(
        reopened
            .line_text(2, &BACKGROUND_CONTEXT)
            .await
            .expect("no line 2"),
        None
    );

    reopened
        .commit(
            vec![insert_entry(user_entry("after", "clean append"))],
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("commit after torn repair");
    let written = std::fs::read_to_string(format!("{root}/session.jsonl")).expect("read");
    let updated = reopened.line_byte_ranges();
    assert_eq!(updated.len(), 3);
    assert_eq!(updated.covered_bytes(), written.len());
    let line2 = reopened
        .line_text(2, &BACKGROUND_CONTEXT)
        .await
        .expect("read line 2")
        .expect("line 2 exists");
    assert!(line2.contains("\"clean append\""), "{line2}");
    assert_eq!(Some(line2.as_str()), updated.line(&written, 2));
    reopened.close(&BACKGROUND_CONTEXT).await;
    std::fs::remove_dir_all(&root).expect("cleanup");
}

#[tokio::test]
async fn line_byte_ranges_rebuild_after_legacy_v3_upgrade_and_subsequent_appends() {
    let root = temp_root("line-ranges-v3");
    let fs = file_system(&root);
    let legacy = format!(
        "{}\n{}\n",
        serde_json::json!({
            "type": "session",
            "version": 3,
            "id": "legacy-ranges",
            "timestamp": "2023-11-14T22:13:20.000Z",
            "cwd": "/workspace"
        }),
        serde_json::json!({
            "type": "message",
            "id": "old-1",
            "parentId": null,
            "timestamp": "2023-11-14T22:13:20.000Z",
            "message": {
                "role": "user",
                "content": [{"type": "text", "text": "from v3"}],
                "timestamp": NOW
            }
        })
    );
    fs.write_file("legacy.jsonl", legacy.as_bytes(), &BACKGROUND_CONTEXT)
        .await
        .expect("write legacy");

    let storage = JsonlStorage::open(options(fs, "legacy.jsonl"), &BACKGROUND_CONTEXT)
        .await
        .expect("open v3");
    assert!(storage.is_legacy_v3());

    storage
        .commit(
            vec![insert_entry(user_entry("new-1", "after upgrade"))],
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("upgrade commit");
    assert!(!storage.is_legacy_v3());

    let rewritten = std::fs::read_to_string(format!("{root}/legacy.jsonl")).expect("read v4");
    let ranges = storage.line_byte_ranges();
    assert_eq!(ranges.covered_bytes(), rewritten.len());
    assert_eq!(ranges.len(), rewritten.lines().count());
    for idx in 0..ranges.len() {
        assert_eq!(
            storage
                .line_text(idx, &BACKGROUND_CONTEXT)
                .await
                .expect("read upgraded line"),
            ranges.line(&rewritten, idx).map(str::to_owned),
            "line {idx}"
        );
    }

    storage
        .commit(
            vec![insert_entry(user_entry("new-2", "second v4 append"))],
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("post-upgrade append");
    let after_append = std::fs::read_to_string(format!("{root}/legacy.jsonl")).expect("read");
    let extended = storage.line_byte_ranges();
    assert_eq!(extended.len(), ranges.len() + 1);
    assert_eq!(extended.covered_bytes(), after_append.len());
    let last_idx = extended.len() - 1;
    let last_line = storage
        .line_text(last_idx, &BACKGROUND_CONTEXT)
        .await
        .expect("read appended")
        .expect("appended line");
    assert!(last_line.contains("\"second v4 append\""), "{last_line}");
    storage.close(&BACKGROUND_CONTEXT).await;
    std::fs::remove_dir_all(&root).expect("cleanup");
}
