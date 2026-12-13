//! A hand-over or metadata change applied to one device's store (#15221 row 25).
//!
//! Upstream counterpart: `thread/ledger-change.ts`. The `extension_request` a hand-over or a metadata
//! change sends each other device it touches is `omo.thread.ledger`; this device's own omo answers it by
//! applying the same change to its own store. A device that has the child's row hands it over only from
//! the opener it records; one that has none (the new opener's device) records the new opener; one that
//! already names the new opener has nothing to do, so a repeated request is harmless.
//!
//! Trust boundary: the request reaches this device only as an `extension_request` the account's own relay
//! carried from another device of the same account, so the sending device is trusted to have checked the
//! caller (the current opener, or the SDK acting for the account). What this device still checks on its own
//! is the change against its own record: a row it holds is handed over only from the opener it records (never
//! from whoever the request names), a thread is never made its own opener, and metadata keeps its size limit.

use serde_json::{Value, json};

use super::store_api::GatewayStoreApi;
use super::store_ledger_ops::{HandOverRequest, HandOverResult, SetMetadataResult};

pub const THREAD_LEDGER_RPC: &str = "omo.thread.ledger";

#[derive(Debug, Clone, PartialEq)]
pub enum LedgerChange {
    HandOver {
        created: String,
        from: String,
        to: String,
        to_device: Option<String>,
    },
    SetMetadata {
        thread: String,
        value: Value,
        updated_by: Option<String>,
    },
}

/// What one device answered a ledger change with.
#[derive(Debug, Clone, PartialEq)]
pub enum LedgerAnswer {
    Ok,
    Refused {
        code: String,
        message: String,
        bytes: Option<usize>,
        limit: Option<usize>,
    },
}

fn text(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?;
    (!text.is_empty()).then(|| text.to_owned())
}

/// The change a ledger request carries, or none when it is no hand_over or set_metadata.
pub fn ledger_change_of(data: &Value) -> Option<LedgerChange> {
    let op = data.get("op")?.as_str()?;
    if op == "hand_over" {
        let created = text(data.get("created"))?;
        let from = text(data.get("from"))?;
        let to = text(data.get("to"))?;
        if created == to {
            return None;
        }
        return Some(LedgerChange::HandOver {
            created,
            from,
            to,
            to_device: text(data.get("to_device")),
        });
    }
    if op == "set_metadata" {
        let thread = text(data.get("thread"))?;
        let value = data.get("value")?.clone();
        return Some(LedgerChange::SetMetadata {
            thread,
            value,
            updated_by: text(data.get("updated_by")),
        });
    }
    None
}

/// Applies one change to this device's store.
pub fn apply_ledger_change(store: &dyn GatewayStoreApi, change: &LedgerChange) -> LedgerAnswer {
    match change {
        LedgerChange::SetMetadata {
            thread,
            value,
            updated_by,
        } => match store.set_thread_metadata(thread, value, updated_by.as_deref(), store.now()) {
            Ok(SetMetadataResult::Ok) => LedgerAnswer::Ok,
            Ok(SetMetadataResult::Refused {
                code,
                message,
                bytes,
                limit,
            }) => {
                let message = if code == "metadata_too_large" {
                    format!("metadata is {bytes} bytes; the limit is {limit}.")
                } else {
                    message
                };
                LedgerAnswer::Refused {
                    code: code.to_owned(),
                    message,
                    bytes: Some(bytes),
                    limit: Some(limit),
                }
            }
            Err(error) => LedgerAnswer::Refused {
                code: "invalid_arguments".to_owned(),
                message: error.message(),
                bytes: None,
                limit: None,
            },
        },
        LedgerChange::HandOver {
            created,
            from,
            to,
            to_device,
        } => {
            // A thread is never its own opener: the same guard `ledger_change_of` applies to a request, applied
            // here too so a change built in-process (the SDK without a surface) is refused the same way.
            if created == to {
                return LedgerAnswer::Refused {
                    code: "invalid_arguments".to_owned(),
                    message: format!("{created} cannot be handed over to itself."),
                    bytes: None,
                    limit: None,
                };
            }
            let opener = match store.thread_opener(created) {
                Ok(opener) => opener,
                Err(error) => {
                    return LedgerAnswer::Refused {
                        code: "invalid_arguments".to_owned(),
                        message: error.message(),
                        bytes: None,
                        limit: None,
                    };
                }
            };
            match opener {
                Some(opener) if opener.creator_durable_id == *to => LedgerAnswer::Ok,
                None => match store.record_thread_creation(
                    &super::store_extension_facade::ThreadCreationRecord {
                        creator_durable_id: to.clone(),
                        created_durable_id: created.clone(),
                        creator_device: to_device.clone(),
                        created_device: None,
                    },
                    store.now(),
                ) {
                    Ok(()) => LedgerAnswer::Ok,
                    Err(error) => LedgerAnswer::Refused {
                        code: "invalid_arguments".to_owned(),
                        message: error.message(),
                        bytes: None,
                        limit: None,
                    },
                },
                Some(_) => match store.hand_over_thread(
                    &HandOverRequest {
                        created_durable_id: created.clone(),
                        from_durable_id: from.clone(),
                        to_durable_id: to.clone(),
                        to_device: to_device.clone(),
                    },
                    store.now(),
                ) {
                    Ok(HandOverResult::Ok) => LedgerAnswer::Ok,
                    Ok(HandOverResult::Refused { code, message }) => LedgerAnswer::Refused {
                        code: code.to_owned(),
                        message,
                        bytes: None,
                        limit: None,
                    },
                    Err(error) => LedgerAnswer::Refused {
                        code: "invalid_arguments".to_owned(),
                        message: error.message(),
                        bytes: None,
                        limit: None,
                    },
                },
            }
        }
    }
}

/// Answers one `omo.thread.ledger` request: applies the change, or refuses a request that is no
/// hand_over or set_metadata.
pub fn answer_ledger_request(store: &dyn GatewayStoreApi, data: &Value) -> Value {
    let Some(change) = ledger_change_of(data) else {
        return json!({
            "kind": "refused",
            "code": "invalid_arguments",
            "message": "The ledger request is not a hand_over or set_metadata change.",
        });
    };
    match apply_ledger_change(store, &change) {
        LedgerAnswer::Ok => json!({ "kind": "ok" }),
        LedgerAnswer::Refused {
            code,
            message,
            bytes,
            limit,
        } => {
            let mut answer = json!({ "kind": "refused", "code": code, "message": message });
            if let (Some(bytes), Some(limit)) = (bytes, limit) {
                answer["bytes"] = json!(bytes);
                answer["limit"] = json!(limit);
            }
            answer
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread::store::{GatewayStoreOptions, create_gateway_store};
    use crate::thread::store_api::GatewayStoreApi;
    use crate::thread::store_extension_facade::ThreadCreationRecord;

    fn store() -> (
        tempfile::TempDir,
        std::sync::Arc<crate::thread::store::SqliteGatewayStore>,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = create_gateway_store(GatewayStoreOptions::new(
            dir.path().to_string_lossy().into_owned(),
        ))
        .expect("store");
        (dir, store)
    }

    fn record(store: &dyn GatewayStoreApi, creator: &str, created: &str) {
        store
            .record_thread_creation(
                &ThreadCreationRecord {
                    creator_durable_id: creator.into(),
                    created_durable_id: created.into(),
                    creator_device: None,
                    created_device: None,
                },
                store.now(),
            )
            .expect("record");
    }

    const HAND_OVER: &str =
        r#"{"op":"hand_over","created":"child","from":"lead","to":"heir","to_device":"dev-c"}"#;

    #[test]
    fn a_hand_over_applies_on_every_device_that_holds_the_row() {
        let change =
            ledger_change_of(&serde_json::from_str(HAND_OVER).expect("json")).expect("change");
        for seeded in [true, false] {
            let (_dir, device) = store();
            if seeded {
                record(device.as_ref(), "lead", "child");
            }
            assert_eq!(
                apply_ledger_change(device.as_ref(), &change),
                LedgerAnswer::Ok
            );
            let opener = device
                .thread_opener("child")
                .expect("read")
                .expect("opener");
            assert_eq!(opener.creator_durable_id, "heir");
            assert_eq!(opener.creator_device.as_deref(), Some("dev-c"));
            assert_eq!(
                apply_ledger_change(device.as_ref(), &change),
                LedgerAnswer::Ok
            );
        }
    }

    #[test]
    fn a_hand_over_from_another_opener_is_refused_and_the_row_stays() {
        let (_dir, device) = store();
        record(device.as_ref(), "other", "child");
        let change =
            ledger_change_of(&serde_json::from_str(HAND_OVER).expect("json")).expect("change");
        let answer = apply_ledger_change(device.as_ref(), &change);
        assert!(matches!(answer, LedgerAnswer::Refused { ref code, .. } if code == "not_creator"));
        assert_eq!(
            device
                .thread_opener("child")
                .expect("read")
                .expect("opener")
                .creator_durable_id,
            "other"
        );
    }

    #[test]
    fn metadata_over_the_limit_is_refused_through_a_ledger_request() {
        let (_dir, device) = store();
        let answer = answer_ledger_request(
            device.as_ref(),
            &json!({ "op": "set_metadata", "thread": "child", "value": "x".repeat(4096) }),
        );
        assert_eq!(answer["kind"], "refused");
        assert_eq!(answer["code"], "metadata_too_large");
        assert_eq!(answer["limit"], 4096);
        assert_eq!(device.thread_metadata("child").expect("read"), None);
    }

    #[test]
    fn a_request_that_is_no_change_is_refused_invalid_arguments() {
        let (_dir, device) = store();
        let answer = answer_ledger_request(device.as_ref(), &json!({ "op": "drop_table" }));
        assert_eq!(answer["kind"], "refused");
        assert_eq!(answer["code"], "invalid_arguments");
    }

    #[test]
    fn a_request_making_a_thread_its_own_opener_is_refused_and_records_nothing() {
        let (_dir, device) = store();
        let answer = answer_ledger_request(
            device.as_ref(),
            &json!({ "op": "hand_over", "created": "child", "from": "lead", "to": "child" }),
        );
        assert_eq!(answer["kind"], "refused");
        assert_eq!(answer["code"], "invalid_arguments");
        assert_eq!(device.thread_opener("child").expect("read"), None);
    }

    #[test]
    fn an_in_process_self_hand_over_is_refused_like_a_request() {
        let (_dir, device) = store();
        let answer = apply_ledger_change(
            device.as_ref(),
            &LedgerChange::HandOver {
                created: "child".into(),
                from: "lead".into(),
                to: "child".into(),
                to_device: None,
            },
        );
        assert!(
            matches!(answer, LedgerAnswer::Refused { ref code, .. } if code == "invalid_arguments")
        );
        assert_eq!(device.thread_opener("child").expect("read"), None);
    }

    #[test]
    fn a_request_naming_another_opener_than_this_device_records_changes_nothing() {
        let (_dir, device) = store();
        record(device.as_ref(), "lead", "child");
        let answer = answer_ledger_request(
            device.as_ref(),
            &json!({ "op": "hand_over", "created": "child", "from": "stranger", "to": "heir" }),
        );
        assert_eq!(answer["kind"], "refused");
        assert_eq!(answer["code"], "not_creator");
        assert_eq!(
            device
                .thread_opener("child")
                .expect("read")
                .expect("opener")
                .creator_durable_id,
            "lead"
        );
    }
}
