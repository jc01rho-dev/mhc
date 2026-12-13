//! The opener a thread was made with, carried on the open and kept in a durable entry.
//!
//! Upstream counterpart: `thread/opened-by.ts`. `thread_create` puts its opener on the `open_session`
//! context (`opened_by`: the opener's thread and device); the new session copies it into a durable entry
//! (`omo-opened-by`) on its first start and records the creation in its own device's store on every start,
//! so a thread knows its opener where it runs, also after a restart re-opens it without the context. The
//! store keeps one row per pair, so recording again changes nothing.

use std::sync::Arc;

use serde_json::{Value, json};

use super::constants::THREAD_METADATA_MAX_BYTES;
use super::store_api::GatewayStoreApi;

pub const OPENED_BY_CONTEXT_KEY: &str = "opened_by";
pub const OPENED_BY_ENTRY: &str = "omo-opened-by";
pub const METADATA_CONTEXT_KEY: &str = "metadata";

/// The session that opened a new thread and its device (#15221 row 25), carried on the context like
/// `initial_skills`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenedBy {
    pub thread: String,
    pub device: String,
}

/// The `open_session` context a create sends on either leg: its initial skills, opener and metadata, each
/// only when present.
pub fn open_context(
    initial_skills: Option<&[String]>,
    opened_by: Option<&OpenedBy>,
    metadata: Option<&Value>,
) -> Option<Value> {
    let mut context = serde_json::Map::new();
    if let Some(skills) = initial_skills
        && !skills.is_empty()
    {
        context.insert(
            super::initial_skills::INITIAL_SKILLS_CONTEXT_KEY.to_owned(),
            Value::String(serde_json::to_string(&skills).unwrap_or_default()),
        );
    }
    if let Some(opened_by) = opened_by {
        context.insert(
            OPENED_BY_CONTEXT_KEY.to_owned(),
            Value::String(
                json!({ "thread": opened_by.thread, "device": opened_by.device }).to_string(),
            ),
        );
    }
    if let Some(metadata) = metadata {
        context.insert(
            METADATA_CONTEXT_KEY.to_owned(),
            Value::String(metadata.to_string()),
        );
    }
    (!context.is_empty()).then(|| Value::Object(context))
}

fn opened_by_from(value: Option<&Value>) -> Option<OpenedBy> {
    let parsed = match value? {
        Value::String(text) => serde_json::from_str::<Value>(text).ok()?,
        other => other.clone(),
    };
    let thread = parsed.get("thread")?.as_str()?;
    let device = parsed.get("device")?.as_str()?;
    (!thread.is_empty() && !device.is_empty()).then(|| OpenedBy {
        thread: thread.to_owned(),
        device: device.to_owned(),
    })
}

/// The opener a session's own entries already keep: the last `omo-opened-by` custom entry's data.
pub fn persisted_opener(entries: &[maho_ext_api::SessionEntry]) -> Option<OpenedBy> {
    for entry in entries.iter().rev() {
        if entry.kind == "custom"
            && entry.data.get("customType").and_then(Value::as_str) == Some(OPENED_BY_ENTRY)
        {
            return opened_by_from(entry.data.get("data"));
        }
    }
    None
}

/// Whether a metadata value fits the store's limit (#15221 row 25): at most 4 KB as JSON.
pub fn metadata_fits(value: &Value) -> bool {
    serde_json::to_string(value).map_or(false, |json| json.len() <= THREAD_METADATA_MAX_BYTES)
}

/// The metadata a create sent on the context, stored the first time only: a later change through the SDK
/// stays.
fn keep_metadata(
    store: &dyn GatewayStoreApi,
    own: &str,
    carried: Option<&str>,
    opened_by: Option<&str>,
    log: &dyn Fn(&str),
) {
    let Some(carried) = carried else { return };
    let Ok(value) = serde_json::from_str::<Value>(carried) else {
        log("thread: the metadata this session was opened with was not stored: invalid JSON");
        return;
    };
    match store.thread_metadata(own) {
        Ok(Some(_)) => {}
        Ok(None) => {
            if let Ok(result) = store.set_thread_metadata(own, &value, opened_by, store.now())
                && let super::store_ledger_ops::SetMetadataResult::Refused { code, .. } = result
            {
                log(&format!(
                    "thread: the metadata this session was opened with was refused: {code}"
                ));
            }
        }
        Err(error) => log(&format!(
            "thread: the metadata this session was opened with was not stored: {}",
            error.message()
        )),
    }
}

/// One session start of the hosting device's half: record its opener (and the metadata it was opened with,
/// first time only), keeping the entry when none is kept yet. An opener naming the session itself records
/// nothing.
pub fn record_opened_by(
    store: &Arc<dyn GatewayStoreApi>,
    context: &std::collections::BTreeMap<String, String>,
    entries: &[maho_ext_api::SessionEntry],
    own: &str,
    this_device: Option<&str>,
    append: &dyn Fn(&str, Option<Value>) -> Result<(), maho_ext_api::ExtensionFailure>,
    log: &dyn Fn(&str),
) {
    let kept = persisted_opener(entries);
    let carried = context
        .get(OPENED_BY_CONTEXT_KEY)
        .map(|value| Value::String(value.clone()));
    let opener = kept.clone().or_else(|| opened_by_from(carried.as_ref()));
    keep_metadata(
        store.as_ref(),
        own,
        context.get(METADATA_CONTEXT_KEY).map(String::as_str),
        opener.as_ref().map(|opener| opener.thread.as_str()),
        log,
    );
    let Some(opener) = opener else { return };
    if opener.thread == own {
        return;
    }
    if kept.is_none()
        && let Err(error) = append(
            OPENED_BY_ENTRY,
            Some(json!({ "thread": opener.thread, "device": opener.device })),
        )
    {
        log(&format!(
            "thread: the opener of this session ({}) was not kept in an entry: {error}",
            opener.thread
        ));
    }
    if let Err(error) = store.record_thread_creation(
        &super::store_extension_facade::ThreadCreationRecord {
            creator_durable_id: opener.thread.clone(),
            created_durable_id: own.to_owned(),
            creator_device: Some(opener.device.clone()),
            created_device: this_device.map(str::to_owned),
        },
        store.now(),
    ) {
        log(&format!(
            "thread: the opener of this session ({}) was not recorded on this device: {}",
            opener.thread,
            error.message()
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread::store::{GatewayStoreOptions, create_gateway_store};

    fn entry(data: Value) -> maho_ext_api::SessionEntry {
        maho_ext_api::SessionEntry {
            id: "e1".into(),
            parent_id: None,
            timestamp: "t".into(),
            kind: "custom".into(),
            data: json!({ "type": "custom", "customType": OPENED_BY_ENTRY, "data": data }),
        }
    }

    #[test]
    fn open_context_carries_each_piece_only_when_present() {
        assert_eq!(open_context(None, None, None), None);
        let opener = OpenedBy {
            thread: "lead".into(),
            device: "dev-a".into(),
        };
        let context = open_context(
            Some(&["programming".to_owned()]),
            Some(&opener),
            Some(&json!({ "role": "worker" })),
        )
        .expect("context");
        assert_eq!(context["initial_skills"], json!("[\"programming\"]"));
        assert_eq!(
            context["opened_by"],
            json!("{\"thread\":\"lead\",\"device\":\"dev-a\"}")
        );
        assert_eq!(context["metadata"], json!("{\"role\":\"worker\"}"));
    }

    #[test]
    fn a_malformed_opener_reads_as_none() {
        assert_eq!(opened_by_from(None), None);
        assert_eq!(
            opened_by_from(Some(&Value::String("{not json".into()))),
            None
        );
        assert_eq!(
            opened_by_from(Some(&json!({ "thread": "", "device": "d" }))),
            None
        );
        assert_eq!(
            opened_by_from(Some(&json!({ "thread": "a", "device": "b" }))),
            Some(OpenedBy {
                thread: "a".into(),
                device: "b".into()
            })
        );
    }

    #[test]
    fn the_persisted_opener_is_the_last_entry_of_its_type() {
        let entries = vec![
            entry(json!({ "thread": "first", "device": "d1" })),
            entry(json!({ "thread": "second", "device": "d2" })),
        ];
        assert_eq!(persisted_opener(&entries).expect("opener").thread, "second");
        assert_eq!(persisted_opener(&[]), None);
    }

    #[test]
    fn a_session_start_records_the_opener_once_and_keeps_metadata_first_time_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn GatewayStoreApi> = create_gateway_store(GatewayStoreOptions::new(
            dir.path().to_string_lossy().into_owned(),
        ))
        .expect("store");
        let context: std::collections::BTreeMap<String, String> = [
            (
                OPENED_BY_CONTEXT_KEY.to_owned(),
                "{\"thread\":\"dur-lead\",\"device\":\"dev-a\"}".to_owned(),
            ),
            (
                METADATA_CONTEXT_KEY.to_owned(),
                "{\"role\":\"worker\"}".to_owned(),
            ),
        ]
        .into_iter()
        .collect();
        let kept: std::sync::Mutex<Vec<(String, Option<Value>)>> =
            std::sync::Mutex::new(Vec::new());
        let record = |store: &Arc<dyn GatewayStoreApi>, entries: &[maho_ext_api::SessionEntry]| {
            record_opened_by(
                store,
                &context,
                entries,
                "dur-child",
                Some("dev-b"),
                &|custom_type, data| {
                    kept.lock()
                        .expect("kept")
                        .push((custom_type.to_owned(), data));
                    Ok(())
                },
                &|line| panic!("unexpected log: {line}"),
            );
        };
        record(&store, &[]);
        let opener = store
            .thread_opener("dur-child")
            .expect("read")
            .expect("opener");
        assert_eq!(opener.creator_durable_id, "dur-lead");
        assert_eq!(opener.creator_device.as_deref(), Some("dev-a"));
        let children = store.thread_children("dur-lead").expect("children");
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].created_device.as_deref(), Some("dev-b"));
        assert_eq!(
            store
                .thread_metadata("dur-child")
                .expect("read")
                .expect("metadata")
                .value,
            json!({ "role": "worker" })
        );
        assert_eq!(kept.lock().expect("kept").len(), 1);

        store
            .set_thread_metadata(
                "dur-child",
                &json!({ "role": "reviewer" }),
                None,
                store.now(),
            )
            .expect("change");
        let entries = vec![entry(json!({ "thread": "dur-lead", "device": "dev-a" }))];
        record(&store, &entries);
        assert_eq!(
            store
                .thread_metadata("dur-child")
                .expect("read")
                .expect("metadata")
                .value,
            json!({ "role": "reviewer" })
        );
        assert_eq!(
            store.thread_children("dur-lead").expect("children").len(),
            1,
            "a restart re-records the same pair as one row"
        );
        assert_eq!(
            kept.lock().expect("kept").len(),
            1,
            "the entry is written once"
        );
    }

    #[test]
    fn a_session_with_no_opener_records_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn GatewayStoreApi> = create_gateway_store(GatewayStoreOptions::new(
            dir.path().to_string_lossy().into_owned(),
        ))
        .expect("store");
        let context = std::collections::BTreeMap::new();
        record_opened_by(
            &store,
            &context,
            &[],
            "dur-child",
            Some("dev-b"),
            &|_, _| panic!("no entry may be written"),
            &|line| panic!("unexpected log: {line}"),
        );
        assert_eq!(store.thread_opener("dur-child").expect("read"), None);
    }
}
