//! The sub-session ledger (#15221 row 25), worker side: who opened which thread (`thread_creations`) and one opaque
//! JSON value per thread (`thread_metadata`). Rows are keyed by durable session ids; the device columns are hints, so a
//! store restored under a new device id still resolves. The opener's device and the hosting device each record a
//! creation, and a second record of the same pair only fills a device it did not know.
//!
//! Upstream counterpart: `thread/gateway/store-ledger-ops.ts`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::store_ops::{
    SqlAccess, SqlRow, StoreContext, StoreError, transaction, v_i64, v_opt_str, v_str,
};

use super::constants::THREAD_METADATA_MAX_BYTES;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadCreationRequest {
    pub creator_durable_id: String,
    pub created_durable_id: String,
    pub creator_device: Option<String>,
    pub created_device: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ThreadOpener {
    pub creator_durable_id: String,
    pub creator_device: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ThreadChild {
    pub created_durable_id: String,
    pub created_device: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HandOverRequest {
    pub created_durable_id: String,
    pub from_durable_id: String,
    pub to_durable_id: String,
    pub to_device: Option<String>,
    /// A device receiving the change may have no creation row yet or have recorded the same transfer already.
    #[serde(default)]
    pub replica: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HandOverResult {
    Ok,
    Refused { code: &'static str, message: String },
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SetMetadataResult {
    Ok,
    Refused {
        code: &'static str,
        message: String,
        bytes: usize,
        limit: usize,
    },
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ThreadMetadata {
    pub value: Value,
    pub updated_by: Option<String>,
    pub updated_at: i64,
}

// Both statements pick a thread's opener the same way: the newest created_at, then the highest rowid.
const OPENER_SQL: &str = "SELECT creator_durable_id, creator_device, created_at FROM thread_creations WHERE created_durable_id = ? ORDER BY created_at DESC, rowid DESC LIMIT 1";
const OPENERS_SQL: &str = "SELECT c.created_durable_id, c.creator_durable_id, c.creator_device, c.created_at FROM json_each(?) AS ids JOIN thread_creations AS c ON c.rowid = (SELECT rowid FROM thread_creations WHERE created_durable_id = ids.value ORDER BY created_at DESC, rowid DESC LIMIT 1)";

fn opener_from(row: &SqlRow) -> ThreadOpener {
    ThreadOpener {
        creator_durable_id: row
            .get("creator_durable_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        creator_device: row
            .get("creator_device")
            .and_then(Value::as_str)
            .map(str::to_owned),
        created_at: row.get("created_at").and_then(Value::as_i64).unwrap_or(0),
    }
}

fn opener_of(ctx: &StoreContext, created: &str) -> Result<Option<ThreadOpener>, StoreError> {
    Ok(ctx
        .one(OPENER_SQL, &[v_str(created)])?
        .map(|row| opener_from(&row)))
}

/// Whether `creator` opened `created`: a session op's `caller_created_target` reads it.
pub fn created_by(ctx: &StoreContext, creator: &str, created: &str) -> Result<bool, StoreError> {
    Ok(opener_of(ctx, created)?.is_some_and(|opener| opener.creator_durable_id == creator))
}

pub fn record_thread_creation(
    ctx: &StoreContext,
    request: &ThreadCreationRequest,
    now: i64,
) -> Result<(), StoreError> {
    transaction(ctx, "record_thread_creation", || {
        // A thread has one opener. A child re-records its first opener on every start; after a hand-over that is stale.
        if let Some(opener) = opener_of(ctx, &request.created_durable_id)?
            && opener.creator_durable_id != request.creator_durable_id
        {
            return Ok(());
        }
        ctx.run(
            "INSERT INTO thread_creations (creator_durable_id, created_durable_id, created_at, creator_device, created_device) VALUES (?, ?, ?, ?, ?) ON CONFLICT (creator_durable_id, created_durable_id) DO UPDATE SET creator_device = COALESCE(creator_device, excluded.creator_device), created_device = COALESCE(created_device, excluded.created_device)",
            &[
                v_str(&request.creator_durable_id),
                v_str(&request.created_durable_id),
                v_i64(now),
                v_opt_str(request.creator_device.clone()),
                v_opt_str(request.created_device.clone()),
            ],
        )?;
        Ok(())
    })
}

pub fn thread_opener(
    ctx: &StoreContext,
    created: &str,
) -> Result<Option<ThreadOpener>, StoreError> {
    opener_of(ctx, created)
}

/// The openers of several threads at once (a listing's rows), keyed by thread; a thread with none is absent.
pub fn thread_openers(
    ctx: &StoreContext,
    created: &[String],
) -> Result<BTreeMap<String, ThreadOpener>, StoreError> {
    let mut found = BTreeMap::new();
    match created {
        [] => {}
        [id] => {
            if let Some(opener) = opener_of(ctx, id)? {
                found.insert(id.clone(), opener);
            }
        }
        _ => {
            // One statement for the whole listing: each id's newest row through the thread_creations_created index.
            let ids: BTreeSet<&str> = created.iter().map(String::as_str).collect();
            let json = serde_json::to_string(&ids)
                .map_err(|error| StoreError::Message(error.to_string()))?;
            for row in ctx.all(OPENERS_SQL, &[v_str(json)])? {
                let id = row
                    .get("created_durable_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                found.insert(id, opener_from(&row));
            }
        }
    }
    Ok(found)
}

pub fn thread_children(ctx: &StoreContext, creator: &str) -> Result<Vec<ThreadChild>, StoreError> {
    let rows = ctx.all(
        "SELECT created_durable_id, created_device, created_at FROM thread_creations WHERE creator_durable_id = ? ORDER BY created_at, created_durable_id",
        &[v_str(creator)],
    )?;
    let mut children = Vec::new();
    for row in rows {
        let created = row
            .get("created_durable_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if opener_of(ctx, &created)?.is_some_and(|opener| opener.creator_durable_id == creator) {
            children.push(ThreadChild {
                created_durable_id: created,
                created_device: row
                    .get("created_device")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                created_at: row.get("created_at").and_then(Value::as_i64).unwrap_or(0),
            });
        }
    }
    Ok(children)
}

/// Moves a child to another opener; only its current opener may. The row keeps who handed it over.
pub fn hand_over_thread(
    ctx: &StoreContext,
    request: &HandOverRequest,
    now: i64,
) -> Result<HandOverResult, StoreError> {
    let applied = |opener: &Option<ThreadOpener>| {
        opener
            .as_ref()
            .is_some_and(|opener| opener.creator_durable_id == request.to_durable_id)
    };
    // A replay can finish in the read snapshot. Recheck after taking the writer lock in case another worker won.
    if request.replica && applied(&opener_of(ctx, &request.created_durable_id)?) {
        return Ok(HandOverResult::Ok);
    }
    transaction(ctx, "hand_over_thread", || {
        let opener = opener_of(ctx, &request.created_durable_id)?;
        if request.replica && applied(&opener) {
            return Ok(HandOverResult::Ok);
        }
        if opener.as_ref().map_or(!request.replica, |opener| {
            opener.creator_durable_id != request.from_durable_id
        }) {
            return Ok(HandOverResult::Refused {
                code: "not_creator",
                message: format!(
                    "{} did not open {}; only its opener can hand it over.",
                    request.from_durable_id, request.created_durable_id
                ),
            });
        }
        let mut created_device = None;
        if opener.is_some() {
            let created = ctx.one(
                "SELECT created_device FROM thread_creations WHERE creator_durable_id = ? AND created_durable_id = ?",
                &[
                    v_str(&request.from_durable_id),
                    v_str(&request.created_durable_id),
                ],
            )?;
            created_device = created
                .as_ref()
                .and_then(|row| row.get("created_device"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            ctx.run(
                "DELETE FROM thread_creations WHERE created_durable_id = ?",
                &[v_str(&request.created_durable_id)],
            )?;
        }
        ctx.run(
            "INSERT INTO thread_creations (creator_durable_id, created_durable_id, created_at, creator_device, created_device, handed_over_from) VALUES (?, ?, ?, ?, ?, ?)",
            &[
                v_str(&request.to_durable_id),
                v_str(&request.created_durable_id),
                v_i64(now),
                v_opt_str(request.to_device.clone()),
                v_opt_str(created_device),
                v_opt_str(opener.map(|opener| opener.creator_durable_id)),
            ],
        )?;
        Ok(HandOverResult::Ok)
    })
}

/// Marks that `durable_id` passed on the notice of outside send `notice_id`; true only the first time.
pub fn mark_notice_seen(
    ctx: &StoreContext,
    durable_id: &str,
    notice_id: &str,
    now: i64,
) -> Result<bool, StoreError> {
    transaction(ctx, "mark_notice_seen", || {
        Ok(ctx.run(
            "INSERT OR IGNORE INTO subsession_notices (durable_id, notice_id, seen_at) VALUES (?, ?, ?)",
            &[v_str(durable_id), v_str(notice_id), v_i64(now)],
        )? == 1)
    })
}

/// Takes back a mark whose notice could not be sent, so a later notice of the same send can try again.
pub fn forget_notice_seen(
    ctx: &StoreContext,
    durable_id: &str,
    notice_id: &str,
) -> Result<(), StoreError> {
    transaction(ctx, "forget_notice_seen", || {
        ctx.run(
            "DELETE FROM subsession_notices WHERE durable_id = ? AND notice_id = ?",
            &[v_str(durable_id), v_str(notice_id)],
        )?;
        Ok(())
    })
}

/// One JSON value per thread, at most 4 KB in UTF-8 bytes: a larger value is refused, never cut.
pub fn set_thread_metadata(
    ctx: &StoreContext,
    durable_id: &str,
    value: &Value,
    updated_by: Option<&str>,
    now: i64,
) -> Result<SetMetadataResult, StoreError> {
    let json = serde_json::to_string(value).unwrap_or_default();
    let bytes = json.len();
    if bytes > THREAD_METADATA_MAX_BYTES {
        return Ok(SetMetadataResult::Refused {
            code: "metadata_too_large",
            message: format!(
                "metadata is {bytes} bytes as JSON; the limit is {THREAD_METADATA_MAX_BYTES}."
            ),
            bytes,
            limit: THREAD_METADATA_MAX_BYTES,
        });
    }
    transaction(ctx, "set_thread_metadata", || {
        ctx.run(
            "INSERT INTO thread_metadata (durable_id, value_json, updated_by, updated_at) VALUES (?, ?, ?, ?) ON CONFLICT (durable_id) DO UPDATE SET value_json = excluded.value_json, updated_by = excluded.updated_by, updated_at = excluded.updated_at",
            &[
                v_str(durable_id),
                v_str(json.clone()),
                v_opt_str(updated_by.map(str::to_owned)),
                v_i64(now),
            ],
        )?;
        Ok(SetMetadataResult::Ok)
    })
}

pub fn thread_metadata(
    ctx: &StoreContext,
    durable_id: &str,
) -> Result<Option<ThreadMetadata>, StoreError> {
    let Some(row) = ctx.one(
        "SELECT value_json, updated_by, updated_at FROM thread_metadata WHERE durable_id = ?",
        &[v_str(durable_id)],
    )?
    else {
        return Ok(None);
    };
    let parsed = row
        .get("value_json")
        .and_then(Value::as_str)
        .and_then(|json| serde_json::from_str::<Value>(json).ok())
        .unwrap_or(Value::Null);
    Ok(Some(ThreadMetadata {
        value: parsed,
        updated_by: row
            .get("updated_by")
            .and_then(Value::as_str)
            .map(str::to_owned),
        updated_at: row.get("updated_at").and_then(Value::as_i64).unwrap_or(0),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread::store::create_gateway_store;
    use crate::thread::store_api::GatewayStoreApi;
    use crate::thread::store_extension_facade::ThreadCreationRecord;
    use std::sync::Arc;

    fn store() -> (
        tempfile::TempDir,
        Arc<crate::thread::store::SqliteGatewayStore>,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = create_gateway_store(crate::thread::store::GatewayStoreOptions::new(
            dir.path().to_string_lossy().into_owned(),
        ))
        .expect("store");
        (dir, store)
    }

    fn creation(creator: &str, created: &str) -> ThreadCreationRecord {
        ThreadCreationRecord {
            creator_durable_id: creator.to_owned(),
            created_durable_id: created.to_owned(),
            creator_device: None,
            created_device: None,
        }
    }

    #[test]
    fn a_creation_records_both_devices_and_reads_back() {
        let (_dir, store) = store();
        let mut record = creation("lead", "child");
        record.creator_device = Some("dev-a".to_owned());
        record.created_device = Some("dev-b".to_owned());
        store.record_thread_creation(&record, 7).expect("record");
        assert_eq!(
            store.thread_opener("child").expect("opener"),
            Some(ThreadOpener {
                creator_durable_id: "lead".to_owned(),
                creator_device: Some("dev-a".to_owned()),
                created_at: 7,
            })
        );
        assert_eq!(
            store.thread_children("lead").expect("children"),
            vec![ThreadChild {
                created_durable_id: "child".to_owned(),
                created_device: Some("dev-b".to_owned()),
                created_at: 7,
            }]
        );
        assert_eq!(store.thread_opener("lead").expect("none"), None);
        assert!(store.thread_children("child").expect("none").is_empty());
    }

    #[test]
    fn a_second_record_of_the_same_pair_stays_one_row() {
        let (_dir, store) = store();
        let mut record = creation("lead", "child");
        record.creator_device = Some("dev-a".to_owned());
        record.created_device = Some("dev-b".to_owned());
        store.record_thread_creation(&record, 7).expect("first");
        store.record_thread_creation(&record, 8).expect("second");
        let children = store.thread_children("lead").expect("children");
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].created_durable_id, "child");
    }

    #[test]
    fn a_handed_over_child_keeps_its_new_opener_when_the_first_opens_again() {
        let (_dir, store) = store();
        store
            .record_thread_creation(&creation("lead", "child"), 1)
            .expect("record");
        let handed = store
            .hand_over_thread(
                &HandOverRequest {
                    created_durable_id: "child".to_owned(),
                    from_durable_id: "lead".to_owned(),
                    to_durable_id: "heir".to_owned(),
                    to_device: None,
                    replica: false,
                },
                2,
            )
            .expect("hand over");
        assert_eq!(handed, HandOverResult::Ok);
        store
            .record_thread_creation(&creation("lead", "child"), 3)
            .expect("re-record");
        assert_eq!(
            store
                .thread_opener("child")
                .expect("opener")
                .expect("some")
                .creator_durable_id,
            "heir"
        );
        assert!(store.thread_children("lead").expect("children").is_empty());
    }

    #[test]
    fn a_hand_over_from_a_stranger_is_refused_not_creator() {
        let (_dir, store) = store();
        store
            .record_thread_creation(&creation("lead", "child"), 1)
            .expect("record");
        let refused = store
            .hand_over_thread(
                &HandOverRequest {
                    created_durable_id: "child".to_owned(),
                    from_durable_id: "stranger".to_owned(),
                    to_durable_id: "heir".to_owned(),
                    to_device: None,
                    replica: false,
                },
                2,
            )
            .expect("hand over");
        assert!(matches!(
            refused,
            HandOverResult::Refused {
                code: "not_creator",
                ..
            }
        ));
        assert_eq!(
            store
                .thread_opener("child")
                .expect("opener")
                .expect("some")
                .creator_durable_id,
            "lead"
        );
    }

    #[test]
    fn given_no_creation_record_when_asked_to_originate_a_hand_over_then_the_store_refuses_it_and_records_no_opener()
     {
        let (_dir, store) = store();
        let refused = store
            .hand_over_thread(
                &HandOverRequest {
                    created_durable_id: "child".to_owned(),
                    from_durable_id: "lead".to_owned(),
                    to_durable_id: "heir".to_owned(),
                    to_device: None,
                    replica: false,
                },
                2,
            )
            .expect("hand over");
        assert!(matches!(
            refused,
            HandOverResult::Refused {
                code: "not_creator",
                ..
            }
        ));
        assert_eq!(store.thread_opener("child").expect("opener"), None);
    }

    #[test]
    fn metadata_at_the_ceiling_round_trips_and_over_it_is_refused_uncut() {
        let (_dir, store) = store();
        let exact = serde_json::json!({ "note": "x".repeat(THREAD_METADATA_MAX_BYTES - 11) });
        assert_eq!(
            serde_json::to_string(&exact).expect("json").len(),
            THREAD_METADATA_MAX_BYTES
        );
        assert_eq!(
            store
                .set_thread_metadata("child", &exact, Some("lead"), 5)
                .expect("set"),
            SetMetadataResult::Ok
        );
        let read = store.thread_metadata("child").expect("read").expect("some");
        assert_eq!(read.value, exact);
        assert_eq!(read.updated_by.as_deref(), Some("lead"));

        let over = serde_json::json!({ "note": "é".repeat(2046) });
        assert_eq!(serde_json::to_string(&over).expect("json").len(), 4103);
        let refused = store
            .set_thread_metadata("child", &over, Some("lead"), 6)
            .expect("set over");
        assert!(matches!(
            refused,
            SetMetadataResult::Refused {
                code: "metadata_too_large",
                bytes: 4103,
                limit: 4096,
                ..
            }
        ));
        assert_eq!(
            store
                .thread_metadata("child")
                .expect("read")
                .expect("some")
                .value,
            exact
        );
    }

    #[test]
    fn a_notice_is_marked_seen_once() {
        let (_dir, store) = store();
        assert!(store.mark_notice_seen("lead", "dlv-1", 1).expect("first"));
        assert!(!store.mark_notice_seen("lead", "dlv-1", 2).expect("second"));
        store.forget_notice_seen("lead", "dlv-1").expect("forget");
        assert!(store.mark_notice_seen("lead", "dlv-1", 3).expect("again"));
    }
}
