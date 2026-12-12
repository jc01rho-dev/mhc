//! `host session accounts` (senpi `rpc/host-session-accounts.ts`, senpi#7900): a session's connected provider
//! accounts. Every field printed is copied by name from the engine's answer (never spread), so a credential the engine
//! might ever add to a row cannot reach stdout.
use crate::rpc_client::{RpcClient, RpcClientResult};
use serde_json::{Map, Value, json};

/// The fields of one account row a client may see.
const ACCOUNT_FIELDS: [&str; 7] = [
    "name",
    "displayName",
    "source",
    "blocked",
    "blockedReason",
    "blockedUntil",
    "pinned",
];

/// One account row reduced to [`ACCOUNT_FIELDS`]; an optional field the engine did not answer stays absent.
pub fn account_summary(account: &Value) -> Value {
    let mut summary = Map::new();
    for field in ACCOUNT_FIELDS {
        if let Some(value) = account.get(field).filter(|value| !value.is_null()) {
            summary.insert(field.to_owned(), value.clone());
        }
    }
    Value::Object(summary)
}

/// The providers of a `get_auth_providers` answer that have a sign-in configured, in its order.
pub fn configured_providers(answer: &Value) -> Vec<String> {
    answer["providers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["status"]["configured"] == true)
        .filter_map(|row| row["id"].as_str().map(str::to_owned))
        .collect()
}

/// Each configured provider with its accounts, summarized.
pub async fn list_host_session_accounts(client: &RpcClient) -> RpcClientResult<Vec<Value>> {
    let mut providers = Vec::new();
    for provider in configured_providers(&client.get_auth_providers().await?) {
        let answer = client.get_provider_accounts(&provider).await?;
        let accounts: Vec<Value> = answer["accounts"]
            .as_array()
            .into_iter()
            .flatten()
            .map(account_summary)
            .collect();
        providers.push(json!({"provider": provider, "accounts": accounts}));
    }
    Ok(providers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_summary_copies_only_the_named_fields() {
        let row = json!({"name":"work","displayName":"Work","source":"oauth","blocked":false,"pinned":true,
            "blockedReason":null,"access":"secret-token","refresh":"r","key":"sk-1"});
        assert_eq!(
            account_summary(&row),
            json!({"name":"work","displayName":"Work","source":"oauth","blocked":false,"pinned":true})
        );
    }

    #[test]
    fn only_configured_providers_are_listed() {
        let answer = json!({"providers":[
            {"id":"anthropic","status":{"configured":true}},
            {"id":"openai","status":{"configured":false}},
            {"id":"google","status":{}}
        ]});
        assert_eq!(configured_providers(&answer), vec!["anthropic"]);
    }
}
