//! Source: packages/memory-core/src/sync/{account/http.ts,genesis/phrase-gate.ts}.

use crate::sync::{
    contract_version::sync_request_headers,
    crypto::entry::Head,
    engine::{
        adapters::http_transport::{HttpRequest, HttpTransportOptions},
        error::{EngineError, EngineResult},
    },
    recovery::ports::{AppendResult, KeyringAppendRequest, TransportRefusal},
};
use serde::Serialize;
use serde_json::{Value, json};
#[derive(Debug)]
pub struct AccountHttpError {
    pub code: String,
    pub status: u16,
}
impl std::fmt::Display for AccountHttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "account sync request refused: {} ({})",
            self.code, self.status
        )
    }
}
impl std::error::Error for AccountHttpError {}

/// Why a device blocks a new recovery-phrase key (#16125).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PhraseKeyBlockerReason {
    OlderClient,
    NeverSynced,
    DuplicateRecord,
}

impl PhraseKeyBlockerReason {
    fn parse(value: &Value) -> Option<Self> {
        match value.as_str()? {
            "older_client" => Some(Self::OlderClient),
            "never_synced" => Some(Self::NeverSynced),
            "duplicate_record" => Some(Self::DuplicateRecord),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PhraseKeyBlocker {
    pub label: String,
    pub kind: String,
    pub platform: String,
    pub last_sync_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<PhraseKeyBlockerReason>,
}

fn safe_blocker_text(value: &Value) -> String {
    value
        .as_str()
        .unwrap_or("")
        .chars()
        .filter(|&ch| {
            !matches!(
                ch,
                '\u{0}'..='\u{1f}'
                    | '\u{7f}'..='\u{9f}'
                    | '\u{ad}'
                    | '\u{34f}'
                    | '\u{61c}'
                    | '\u{115f}'
                    | '\u{1160}'
                    | '\u{180e}'
                    | '\u{200b}'
                    | '\u{200e}'
                    | '\u{200f}'
                    | '\u{2028}'..='\u{202e}'
                    | '\u{2060}'..='\u{206f}'
                    | '\u{3164}'
                    | '\u{feff}'
                    | '\u{ffa0}'
                    | '\u{fff9}'..='\u{fffb}'
            )
        })
        .take(120)
        .collect()
}

pub fn phrase_key_blockers_of(value: &Value) -> Vec<PhraseKeyBlocker> {
    let Some(rows) = value.as_array() else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| {
            let label = safe_blocker_text(&row["label"]);
            if !label
                .chars()
                .any(|ch| !ch.is_whitespace() && !matches!(ch, '\u{200c}' | '\u{200d}'))
            {
                return None;
            }
            let last_sync_at = safe_blocker_text(&row["lastSyncAt"]);
            Some(PhraseKeyBlocker {
                label,
                kind: safe_blocker_text(&row["kind"]),
                platform: safe_blocker_text(&row["platform"]),
                last_sync_at: if last_sync_at.is_empty() {
                    safe_blocker_text(&row["last_sync_at"])
                } else {
                    last_sync_at
                },
                reason: PhraseKeyBlockerReason::parse(&row["reason"]),
            })
        })
        .take(20)
        .collect()
}

pub struct AccountState {
    pub head: Head,
    pub current_epoch: u64,
    pub rotation_pending: bool,
    /// The service accepts recovery-phrase keys (contract A1 floor read, #13335); an older service says nothing.
    pub accepts_phrase_keys: bool,
    pub phrase_key_blockers: Vec<PhraseKeyBlocker>,
}
#[derive(Clone)]
pub struct AccountHttp {
    pub options: HttpTransportOptions,
}
pub fn create_account_http(options: HttpTransportOptions) -> AccountHttp {
    AccountHttp { options }
}
impl AccountHttp {
    pub async fn send(
        &self,
        method: &'static str,
        path: &str,
        body: Option<Value>,
    ) -> EngineResult<(u16, Value)> {
        let token = (self.options.token)().await?;
        let mut headers = sync_request_headers(&token);
        if body.is_some() {
            headers.push(("content-type".into(), "application/json".into()));
        }
        let response = self
            .options
            .client
            .send(HttpRequest {
                method,
                url: format!("{}{path}", self.options.base_url),
                headers,
                body: body.map(|b| b.to_string().into_bytes()),
            })
            .await?;
        let value = if response.status == 204 {
            Value::Null
        } else if (200..300).contains(&response.status) {
            serde_json::from_slice(&response.body)?
        } else {
            serde_json::from_slice(&response.body).unwrap_or(Value::Null)
        };
        Ok((response.status, value))
    }
    pub fn response_error(status: u16, body: &Value) -> EngineError {
        EngineError::Account(AccountHttpError {
            status,
            code: if status >= 500 {
                "unavailable".into()
            } else {
                body["error"]["code"].as_str().unwrap_or("unknown").into()
            },
        })
    }
    pub async fn read(&self, path: &str) -> EngineResult<Value> {
        let (status, body) = self.send("GET", path, None).await?;
        if !(200..300).contains(&status) {
            return Err(Self::response_error(status, &body));
        }
        Ok(body)
    }
    pub async fn list_entries_after(&self, after: u64) -> EngineResult<Option<Vec<Value>>> {
        Ok(self
            .read(&format!("/v1/sync/entries?after={after}"))
            .await?["entries"]
            .as_array()
            .cloned())
    }
    pub async fn list_keys(&self) -> EngineResult<Option<Vec<Value>>> {
        Ok(self.read("/v1/sync/keys").await?["entries"]
            .as_array()
            .cloned())
    }
    pub async fn list_entries(&self) -> EngineResult<Option<Vec<Value>>> {
        self.list_entries_after(0).await
    }
    pub async fn list_recovery_wraps(&self) -> EngineResult<Option<Vec<Value>>> {
        Ok(self.read("/v1/sync/recovery-wraps").await?["wraps"]
            .as_array()
            .cloned())
    }
    fn keyring_body(request: KeyringAppendRequest) -> Value {
        json!({"record":request.record,"base_seq":request.base_seq,"link":request.link,"keyring_link":request.keyring_link,"record_sig":request.record_sig,"wraps":request.wraps})
    }
    async fn append(
        &self,
        path: &str,
        method: &'static str,
        body: Value,
    ) -> EngineResult<AppendResult> {
        let (status, body) = self.send(method, path, Some(body)).await?;
        if (200..300).contains(&status) {
            return body["seq"]
                .as_u64()
                .filter(|seq| *seq <= 9_007_199_254_740_991)
                .map(Ok)
                .ok_or_else(|| {
                    EngineError::Account(AccountHttpError {
                        code: "malformed_reply".into(),
                        status,
                    })
                });
        }
        if status >= 500 {
            return Err(Self::response_error(status, &body));
        }
        Ok(Err(match body["error"]["code"].as_str() {
            Some("stale_base") => TransportRefusal::StaleBase,
            Some("rate_limited") => TransportRefusal::RateLimited,
            Some("not_found") => TransportRefusal::NotFound,
            _ => TransportRefusal::Refused,
        }))
    }
    pub async fn append_keys(&self, request: KeyringAppendRequest) -> EngineResult<AppendResult> {
        self.append("/v1/sync/keys", "PUT", Self::keyring_body(request))
            .await
    }
    /// The first device's genesis (#13335, #14433): the same keyring route, carrying the serialized
    /// [`crate::sync::genesis::GenesisAppend`] as the stored intent keeps it, so a resumed run re-sends
    /// the exact transaction.
    pub async fn append_genesis(&self, request: &Value) -> EngineResult<AppendResult> {
        self.append("/v1/sync/keys", "PUT", request.clone()).await
    }
    pub async fn recovery_join(&self, request: KeyringAppendRequest) -> EngineResult<AppendResult> {
        self.append(
            "/v1/sync/recovery/join",
            "POST",
            Self::keyring_body(request),
        )
        .await
    }
    pub async fn state(&self) -> EngineResult<Option<AccountState>> {
        let body = self.read("/v1/sync/state").await?;
        Ok((|| {
            Some(AccountState {
                head: Head {
                    seq: body["head"]["seq"].as_u64()?,
                    link: body["head"]["link"].as_str()?.into(),
                    keyring_link: body["head"]["keyring_link"].as_str()?.into(),
                },
                current_epoch: body["current_epoch"].as_u64()?,
                rotation_pending: body["rotation_pending"] == true,
                accepts_phrase_keys: body["accepts_phrase_keys"] == true,
                phrase_key_blockers: phrase_key_blockers_of(&body["phrase_key_blockers"]),
            })
        })())
    }
}

// Recovery's object-safe transport is Send + Sync, whereas the engine's injected HTTP client is
// deliberately local (Rc). Account operations expose the same routes directly without claiming
// cross-thread safety for a local client.

#[cfg(test)]
#[path = "http_tests.rs"]
mod tests;
