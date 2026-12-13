//! Who opened each listed thread (#15221 row 25), from this device's gateway store, which holds both ends of every
//! creation it took part in.
//!
//! Upstream counterpart: `thread/tools/parentage.ts` (`withParentage`, `withReadParentage`). `created_by:
//! { thread, device }` goes on each row the store knows, nothing on the rest. `children_of` keeps only the rows that
//! thread opened. Like the backlog, parentage is a detail: a store that cannot be read leaves an unfiltered listing
//! whole and names why; a filtered one cannot be answered without it, so it fails as data.

use serde_json::json;

use super::super::contracts_results::{ThreadCreatedBy, ThreadListOk, ThreadReadOk};
use super::super::errors::thread_tool_failure;
use super::super::store_api::GatewayStoreApi;
use super::super::store_ledger_ops::ThreadOpener;

fn created_by_of(opener: &ThreadOpener) -> ThreadCreatedBy {
    ThreadCreatedBy {
        thread: opener.creator_durable_id.clone(),
        device: opener.creator_device.clone(),
    }
}

/// A read names the thread's opener and carries its metadata value when this device's store holds them; a store
/// that cannot be read leaves the read whole and says why.
pub fn with_read_parentage(store: &dyn GatewayStoreApi, mut read: ThreadReadOk) -> ThreadReadOk {
    match (
        store.thread_opener(&read.thread),
        store.thread_metadata(&read.thread),
    ) {
        (Ok(opener), Ok(metadata)) => {
            read.created_by = opener.as_ref().map(created_by_of);
            read.metadata = metadata.map(|metadata| metadata.value);
            read
        }
        (Err(error), _) | (_, Err(error)) => {
            read.parentage_error = Some(error.message());
            read
        }
    }
}

/// `with_read_parentage` over a read already encoded as JSON (the tool's answer): the opener and metadata are
/// inserted when this device's store holds them, and a store that cannot be read names why instead of failing.
pub fn with_read_parentage_json(
    store: &dyn GatewayStoreApi,
    mut read: serde_json::Value,
) -> serde_json::Value {
    let Some(thread) = read
        .get("thread")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
    else {
        return read;
    };
    let insert = |read: &mut serde_json::Value, key: &str, value: serde_json::Value| {
        if let Some(object) = read.as_object_mut() {
            object.insert(key.to_owned(), value);
        }
    };
    match (store.thread_opener(&thread), store.thread_metadata(&thread)) {
        (Ok(opener), Ok(metadata)) => {
            if let Some(opener) = &opener {
                let by = created_by_of(opener);
                insert(
                    &mut read,
                    "created_by",
                    serde_json::to_value(&by).unwrap_or(serde_json::Value::Null),
                );
            }
            if let Some(metadata) = metadata {
                insert(&mut read, "metadata", metadata.value);
            }
            read
        }
        (Err(error), _) | (_, Err(error)) => {
            insert(
                &mut read,
                "parentage_error",
                serde_json::Value::String(error.message()),
            );
            read
        }
    }
}

/// Annotates a listing's rows with their openers and, when `children_of` is given, keeps only that thread's
/// children.
pub fn with_parentage(
    store: &dyn GatewayStoreApi,
    mut listed: ThreadListOk,
    children_of: Option<&str>,
) -> ThreadListOk {
    let ids: Vec<String> = listed
        .threads
        .iter()
        .map(|thread| thread.thread.clone())
        .collect();
    let openers = if ids.is_empty() {
        Ok(Default::default())
    } else {
        store.thread_openers(&ids)
    };
    match openers {
        Ok(openers) => {
            for thread in &mut listed.threads {
                thread.created_by = openers.get(&thread.thread).map(created_by_of);
            }
            if let Some(parent) = children_of {
                listed.threads.retain(|thread| {
                    thread
                        .created_by
                        .as_ref()
                        .is_some_and(|by| by.thread == parent)
                });
            }
            listed
        }
        Err(error) => {
            let reason = error.message();
            if let Some(parent) = children_of {
                let _ = parent;
                listed.threads.clear();
                listed.parentage_error = Some(reason);
            } else {
                listed.parentage_error = Some(reason);
            }
            listed
        }
    }
}

/// The filtered listing's refusal when the store cannot be read (#15221 row 25): `children_of` cannot be answered
/// without who opened each thread, so it fails as data rather than listing whole.
pub fn children_of_refusal(reason: &str) -> serde_json::Value {
    json!({
        "kind": "error",
        "error": thread_tool_failure(
            "host_unavailable",
            format!(
                "children_of needs this device's record of who opened each thread, and it could not be read: {reason}"
            ),
            "List again without children_of, or retry once the gateway store answers.",
            None,
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread::store::{GatewayStoreOptions, create_gateway_store};
    use crate::thread::store_extension_facade::ThreadCreationRecord;
    use std::sync::Arc;

    fn listing(threads: Vec<&str>) -> ThreadListOk {
        ThreadListOk {
            threads: threads
                .into_iter()
                .map(|thread| {
                    let mut row = crate::thread::thread_row::degraded_row(
                        &crate::thread::addressing::ThreadAddressEntry {
                            thread_id: thread.to_owned(),
                            name: thread.to_owned(),
                            cwd: "/w".into(),
                            status: crate::thread::contracts_results::ThreadStatus::Live,
                            updated_at: "t".into(),
                            session_ids: Vec::new(),
                            device: None,
                            aliases: Vec::new(),
                            row: None,
                        },
                    );
                    row.state = crate::thread::contracts_state::ThreadState::Idle;
                    row
                })
                .collect(),
            scope: "workspace".into(),
            inactive_truncated: None,
            inactive_dropped: None,
            listing: None,
            unanswered_endpoints: None,
            backlog_error: None,
            devices: None,
            remote_unavailable: None,
            aliases_unavailable: None,
            parentage_error: None,
        }
    }

    fn store() -> (
        tempfile::TempDir,
        Arc<crate::thread::store::SqliteGatewayStore>,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = create_gateway_store(GatewayStoreOptions::new(
            dir.path().to_string_lossy().into_owned(),
        ))
        .expect("store");
        store
            .record_thread_creation(
                &ThreadCreationRecord {
                    creator_durable_id: "lead".into(),
                    created_durable_id: "child-here".into(),
                    creator_device: Some("dev-a".into()),
                    created_device: None,
                },
                1,
            )
            .expect("record");
        store
            .record_thread_creation(
                &ThreadCreationRecord {
                    creator_durable_id: "lead".into(),
                    created_durable_id: "child-there".into(),
                    creator_device: Some("dev-a".into()),
                    created_device: Some("dev-b".into()),
                },
                2,
            )
            .expect("record");
        (dir, store)
    }

    #[test]
    fn known_openers_are_named_and_the_rest_name_none() {
        let (_dir, store) = store();
        let listed = with_parentage(
            store.as_ref(),
            listing(vec!["lead", "child-here", "child-there"]),
            None,
        );
        let rows: Vec<(String, Option<(String, Option<String>)>)> = listed
            .threads
            .iter()
            .map(|thread| {
                (
                    thread.thread.clone(),
                    thread
                        .created_by
                        .as_ref()
                        .map(|by| (by.thread.clone(), by.device.clone())),
                )
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                ("lead".into(), None),
                (
                    "child-here".into(),
                    Some(("lead".into(), Some("dev-a".into())))
                ),
                (
                    "child-there".into(),
                    Some(("lead".into(), Some("dev-a".into())))
                ),
            ]
        );
        assert_eq!(listed.parentage_error, None);
    }

    #[test]
    fn children_of_keeps_only_the_threads_that_thread_opened() {
        let (_dir, store) = store();
        let listed = with_parentage(
            store.as_ref(),
            listing(vec!["lead", "child-here", "child-there", "other"]),
            Some("lead"),
        );
        let names: Vec<&str> = listed
            .threads
            .iter()
            .map(|thread| thread.thread.as_str())
            .collect();
        assert_eq!(names, vec!["child-here", "child-there"]);
    }

    #[test]
    fn a_read_names_its_opener_and_carries_its_metadata() {
        let (_dir, store) = store();
        store
            .set_thread_metadata(
                "child-here",
                &json!({ "role": "reviewer" }),
                Some("lead"),
                3,
            )
            .expect("set");
        let read = ThreadReadOk {
            thread: "child-here".into(),
            link: "l".into(),
            items: Vec::new(),
            truncated: false,
            next_cursor: None,
            source: crate::thread::contracts_results::ThreadReadSource::LiveHost,
            permission_preset: None,
            source_incomplete: None,
            error_note: None,
            device: None,
            queued_turns: None,
            queued_turns_error: None,
            created_by: None,
            metadata: None,
            parentage_error: None,
        };
        let annotated = with_read_parentage(store.as_ref(), read);
        assert_eq!(
            annotated.created_by,
            Some(ThreadCreatedBy {
                thread: "lead".into(),
                device: Some("dev-a".into())
            })
        );
        assert_eq!(annotated.metadata, Some(json!({ "role": "reviewer" })));

        let plain = ThreadReadOk {
            thread: "lead".into(),
            ..ThreadReadOk {
                thread: "child-here".into(),
                link: "l".into(),
                items: Vec::new(),
                truncated: false,
                next_cursor: None,
                source: crate::thread::contracts_results::ThreadReadSource::LiveHost,
                permission_preset: None,
                source_incomplete: None,
                error_note: None,
                device: None,
                queued_turns: None,
                queued_turns_error: None,
                created_by: None,
                metadata: None,
                parentage_error: None,
            }
        };
        let annotated = with_read_parentage(store.as_ref(), plain);
        assert_eq!(annotated.created_by, None);
        assert_eq!(annotated.metadata, None);
        assert_eq!(annotated.parentage_error, None);
    }
}
