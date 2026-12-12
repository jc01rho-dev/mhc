//! senpi `core/auth-notices.ts`: the record of credential notices already shown (senpi#3486, #3499).

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use base64::Engine;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::auth_storage::{AuthNotice, write_auth_file};

/// A notice as the store derives it. `material` (the slots the notice is about, keys included) stays
/// in memory: the seen record only ever holds a keyed digest of it, so a different key saved under the
/// same slot name is a new problem (senpi#3499).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthNoticeSource {
    pub base_id: String,
    pub material: Option<String>,
    pub provider: String,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SeenRecord {
    salt: Option<String>,
    ids: BTreeSet<String>,
}

fn parse_seen_record(raw: &str) -> SeenRecord {
    let strings = |value: Option<&Value>| -> BTreeSet<String> {
        value
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(|id| id.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    match serde_json::from_str::<Value>(raw) {
        // Builds before senpi#3499 wrote a bare array of unsalted ids; none of them matches a keyed id,
        // so they are pruned.
        Ok(parsed @ Value::Array(_)) => SeenRecord {
            salt: None,
            ids: strings(Some(&parsed)),
        },
        Ok(Value::Object(record)) => SeenRecord {
            salt: record
                .get("salt")
                .and_then(Value::as_str)
                .filter(|salt| !salt.is_empty())
                .map(str::to_owned),
            ids: strings(record.get("ids")),
        },
        _ => SeenRecord::default(),
    }
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut block = [0u8; BLOCK];
    if key.len() > BLOCK {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|byte| byte ^ 0x36));
    inner.update(message);
    let inner_digest = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(block.map(|byte| byte ^ 0x5c));
    outer.update(inner_digest);
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&outer.finalize());
    digest
}

fn random_salt() -> String {
    let mut bytes = [0u8; 32];
    bytes[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    bytes[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// The record of notices already shown, beside auth.json (or in memory for a store without a file). It
/// holds a random per-directory salt and HMAC digests of the notice material, never the material itself.
pub struct SeenCredentialNotices {
    path: Option<PathBuf>,
    /// Serializes `pending` and `mark`: each reads the whole record, may create the salt and writes it back, so
    /// two concurrent calls would otherwise split the salt or overwrite each other's marks.
    operation: Mutex<()>,
    memory: Mutex<SeenRecord>,
    /// Created by this store; kept so ids stay stable within the process even when it cannot be stored.
    created_salt: Mutex<Option<String>>,
    write_failure_reported: AtomicBool,
}

impl SeenCredentialNotices {
    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            operation: Mutex::new(()),
            memory: Mutex::new(SeenRecord::default()),
            created_salt: Mutex::new(None),
            write_failure_reported: AtomicBool::new(false),
        }
    }

    /// Notices not yet recorded as seen; a changed problem gets a new id and shows again.
    pub fn pending(
        &self,
        sources: &[AuthNoticeSource],
        record_error: &dyn Fn(String),
    ) -> Vec<AuthNotice> {
        let _operation = self
            .operation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let record = self.read_record();
        self.resolve(sources, &record, record_error)
            .into_iter()
            .filter(|notice| !record.ids.contains(&notice.id))
            .collect()
    }

    /// Records `ids` as shown and drops ids of problems that no longer exist, even when nothing new is
    /// marked; the file is written only when that changes it. A failed write never panics: it is
    /// reported, and the notice may show again.
    pub fn mark(
        &self,
        sources: &[AuthNoticeSource],
        ids: &[String],
        record_error: &dyn Fn(String),
    ) {
        let _operation = self
            .operation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let record = self.read_record();
        let current: BTreeSet<String> = self
            .resolve(sources, &record, record_error)
            .into_iter()
            .map(|notice| notice.id)
            .collect();
        let seen: BTreeSet<String> = record
            .ids
            .iter()
            .chain(ids.iter())
            .filter(|id| current.contains(*id))
            .cloned()
            .collect();
        if seen == record.ids {
            return;
        }
        let salt = record.salt.clone().or_else(|| self.created_salt());
        self.write_record(&SeenRecord { salt, ids: seen }, record_error);
    }

    fn created_salt(&self) -> Option<String> {
        self.created_salt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// A keyed id needs the directory's salt; the first one is created and stored before any id is
    /// handed out.
    fn resolve(
        &self,
        sources: &[AuthNoticeSource],
        record: &SeenRecord,
        record_error: &dyn Fn(String),
    ) -> Vec<AuthNotice> {
        let mut salt = record.salt.clone().or_else(|| self.created_salt());
        sources
            .iter()
            .map(|source| {
                let id = match source.material.as_deref() {
                    None => source.base_id.clone(),
                    Some(material) => {
                        let key = match salt.clone() {
                            Some(key) => key,
                            None => {
                                let created = random_salt();
                                *self
                                    .created_salt
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                    Some(created.clone());
                                self.write_record(
                                    &SeenRecord {
                                        salt: Some(created.clone()),
                                        ids: record.ids.clone(),
                                    },
                                    record_error,
                                );
                                salt = Some(created.clone());
                                created
                            }
                        };
                        let digest = base64::engine::general_purpose::URL_SAFE_NO_PAD
                            .encode(hmac_sha256(key.as_bytes(), material.as_bytes()));
                        format!("{}:{}", source.base_id, &digest[..22])
                    }
                };
                AuthNotice {
                    id,
                    provider: source.provider.clone(),
                    message: source.message.clone(),
                }
            })
            .collect()
    }

    /// A failed write is reported once per store, and a notice may be shown again on the next start.
    fn write_record(&self, record: &SeenRecord, record_error: &dyn Fn(String)) {
        let Some(path) = self.path.as_deref() else {
            *self
                .memory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = record.clone();
            return;
        };
        let mut body = serde_json::Map::new();
        if let Some(salt) = record.salt.as_deref() {
            body.insert("salt".to_owned(), Value::String(salt.to_owned()));
        }
        body.insert(
            "ids".to_owned(),
            Value::Array(record.ids.iter().cloned().map(Value::String).collect()),
        );
        let text =
            serde_json::to_string_pretty(&Value::Object(body)).unwrap_or_else(|_| "{}".to_owned());
        let path_text = path.to_string_lossy().into_owned();
        if let Err(reason) = write_auth_file(&path_text, &text)
            && !self.write_failure_reported.swap(true, Ordering::SeqCst)
        {
            record_error(format!(
                "Could not record which credential notices were shown ({path_text}): {reason}. They may be shown again on the next start; check that the file is writable."
            ));
        }
    }

    fn read_record(&self) -> SeenRecord {
        let Some(path) = self.path.as_deref() else {
            return self
                .memory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
        };
        std::fs::read_to_string(path)
            .map(|raw| parse_seen_record(&raw))
            .unwrap_or_default()
    }
}

#[cfg(test)]
#[path = "auth_notices_tests.rs"]
mod tests;
