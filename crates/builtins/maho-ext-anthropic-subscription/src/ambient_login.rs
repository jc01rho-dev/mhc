//! Port of senpi `anthropic-subscription/ambient-login.ts` (senpi#2988).
//!
//! Claude Code writes its prompt cache for an hour on a subscription and for five minutes on an API key, where the
//! longer write costs more, so the account behind its own login is asked before the first request. It answers from
//! the login alone: no prompt is sent.
use crate::prompt_cache_ttl::PromptCacheTtl;
use maho_ai::utils::abort::AbortSignal;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);
/// A login can change while a host runs; an answer older than the longer cache lifetime is asked again.
const REMEMBER: Duration = Duration::from_secs(60 * 60);

static REMEMBERED: Mutex<BTreeMap<String, (Instant, PromptCacheTtl)>> = Mutex::new(BTreeMap::new());

/// The cache lifetime for Claude Code's own login (senpi#2988). No answer, or anything but a subscription, means five
/// minutes.
pub async fn ambient_cache_ttl(
    executable: &Path,
    environment: &BTreeMap<String, String>,
    cwd: &Path,
    signal: Option<&AbortSignal>,
) -> PromptCacheTtl {
    let key = json!([
        executable.to_string_lossy(),
        environment
            .get("HOME")
            .or_else(|| environment.get("USERPROFILE")),
        environment.get("CLAUDE_CONFIG_DIR"),
    ])
    .to_string();
    if let Some((at, ttl)) = REMEMBERED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
        .copied()
        && at.elapsed() < REMEMBER
    {
        return ttl;
    }
    let subscription = has_subscription(executable, environment, cwd, signal).await;
    let ttl = if subscription == Some(true) {
        PromptCacheTtl::OneHour
    } else {
        PromptCacheTtl::FiveMinutes
    };
    if subscription.is_some() {
        REMEMBERED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, (Instant::now(), ttl));
    }
    ttl
}

/// Whether Claude Code's own login is a subscription; `None` when it did not answer.
async fn has_subscription(
    executable: &Path,
    environment: &BTreeMap<String, String>,
    cwd: &Path,
    signal: Option<&AbortSignal>,
) -> Option<bool> {
    let options = json!({
        "env": environment,
        "cwd": cwd.to_string_lossy(),
        "settingSources": [],
        "tools": [],
        "persistSession": false,
    });
    let spawn = tokio::time::timeout(
        ANSWER_TIMEOUT,
        crate::sdk_boundary::SdkQueryHandle::spawn(executable, &options, environment),
    );
    let asked = match signal {
        Some(signal) => maho_ai::utils::abort::race_with_abort_signal(spawn, signal)
            .await
            .ok()?
            .ok()?,
        None => spawn.await.ok()?,
    };
    let handle = asked.ok()?;
    let answer = handle.initialization.clone();
    let _ = handle.close().await;
    let account = answer
        .get("account")
        .filter(|account| account.is_object())?;
    Some(
        account
            .get("subscriptionType")
            .is_some_and(Value::is_string)
            && account.get("apiProvider").and_then(Value::as_str) == Some("firstParty"),
    )
}

#[cfg(unix)]
#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    /// A fake Claude Code that answers `initialize` with `account` (or exits without an answer) and logs each spawn.
    fn executable(directory: &tempfile::TempDir, account: Option<&str>, spawns: &Path) -> PathBuf {
        let path = directory.path().join("claude");
        let answer = account.map_or_else(
            || "sys.exit(0)".to_owned(),
            |account| {
                format!(
                    "print(json.dumps({{'type':'control_response','response':{{'subtype':'success','request_id':f['request_id'],'response':{{'account':{account}}}}}}}),flush=True)\nfor line in sys.stdin: pass"
                )
            },
        );
        let script = format!(
            "#!/usr/bin/python3\nimport json,sys\nf=json.loads(sys.stdin.readline())\nassert f['request']['subtype']=='initialize'\nwith open({},'a') as log: log.write('spawn\\n')\n{answer}\n",
            serde_json::to_string(spawns.to_str().expect("path")).expect("literal"),
        );
        std::fs::write(&path, script).expect("script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
            .expect("permissions");
        path
    }

    fn home(name: &str) -> BTreeMap<String, String> {
        [("HOME".to_owned(), format!("/home/{name}"))]
            .into_iter()
            .collect()
    }

    async fn ttl(
        directory: &tempfile::TempDir,
        account: Option<&str>,
        name: &str,
    ) -> PromptCacheTtl {
        let spawns = directory.path().join("spawns");
        let executable = executable(directory, account, &spawns);
        ambient_cache_ttl(&executable, &home(name), directory.path(), None).await
    }

    #[tokio::test]
    async fn a_subscription_writes_for_an_hour_and_an_api_key_for_five_minutes() {
        for (name, account, expected) in [
            (
                "subscription",
                Some(r#"{"subscriptionType":"Claude Max","apiProvider":"firstParty"}"#),
                PromptCacheTtl::OneHour,
            ),
            (
                "api-key",
                Some(r#"{"tokenSource":"none","apiProvider":"firstParty"}"#),
                PromptCacheTtl::FiveMinutes,
            ),
            (
                "another-provider",
                Some(r#"{"subscriptionType":"Claude Max","apiProvider":"bedrock"}"#),
                PromptCacheTtl::FiveMinutes,
            ),
            ("no-answer", None, PromptCacheTtl::FiveMinutes),
        ] {
            let directory = tempfile::tempdir().expect("directory");
            assert_eq!(ttl(&directory, account, name).await, expected, "{name}");
        }
    }

    #[tokio::test]
    async fn asks_once_and_remembers_the_answer() {
        let directory = tempfile::tempdir().expect("directory");
        let spawns = directory.path().join("spawns");
        let subscription = executable(
            &directory,
            Some(r#"{"subscriptionType":"Claude Max","apiProvider":"firstParty"}"#),
            &spawns,
        );
        assert_eq!(
            ambient_cache_ttl(&subscription, &home("asked-once"), directory.path(), None).await,
            PromptCacheTtl::OneHour
        );
        // A later login kind is not asked again within the longer cache lifetime.
        let silent = executable(&directory, None, &spawns);
        assert_eq!(
            ambient_cache_ttl(&silent, &home("asked-once"), directory.path(), None).await,
            PromptCacheTtl::OneHour
        );
        let spawned = std::fs::read_to_string(&spawns).expect("spawns");
        assert_eq!(spawned.lines().count(), 1);
    }
}
