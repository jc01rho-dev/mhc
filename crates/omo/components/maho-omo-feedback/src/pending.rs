//! Port of `feedback/pending.ts`: keep a failed report on disk until an explicit retry.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use maho_ext_api::NotificationType;
use maho_omo_memory::device_session::account_source::CredentialStore;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::collect_host::{IdentityHashConsentFacts, identity_hashes_allowed};
use crate::runtime::{
    CHOICE_CANCEL, CHOICE_SEND, FeedbackCommandUi, FeedbackReplay, cli_access_token, result_message,
};
use crate::submit::{
    FeedbackSubmitRefusal, SubmitResult, TransmitOptions, feedback_uploads_disabled,
    is_feedback_idempotency_key, transmit_report,
};

const SAVED_UNREADABLE: &str =
    "Cannot read this saved report for the current service. Check the retry key.";
pub(crate) const SAVE_FAILED: &str =
    "Could not save locally. Check disk space and permissions before submitting again.";

/// One report body and the idempotency key it was built under.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingReport {
    pub json: String,
    pub key: String,
}

fn scope(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}

fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// Whether only an account may resend a report that did not go out: the failed send carried one, or
/// the intake asked for one.
// SAFETY-DIVERGENCE(packages/omo-senpi/src/components/feedback/runtime.ts): upstream saves only whether the failed send carried a token, so a report refused for want of a sign-in is resent anonymously, and refused again, even after `omo login`; mhc saves that it needs an account.
pub(crate) fn needs_account(signed_in: bool, result: &SubmitResult) -> bool {
    signed_in
        || matches!(
            result,
            SubmitResult::Refused(FeedbackSubmitRefusal::SignInRequired)
        )
}

/// Save a failed report under `<stateDir>/feedback/<key>.json`, scoped to the service origin and
/// project cwd it was built for. `signed_in` is whether only an account may resend it. Returns
/// whether the private file was written; a key [`retry_pending`] would refuse is not saved.
pub fn save_pending(
    state_dir: &Path,
    pending: &PendingReport,
    api: &str,
    signed_in: bool,
    cwd: Option<&str>,
) -> bool {
    if !is_feedback_idempotency_key(&pending.key) {
        return false;
    }
    let dir = state_dir.join("feedback");
    let temp = dir.join(uuid::Uuid::new_v4().to_string());
    let contents = json!({
        "json": &pending.json,
        "key": &pending.key,
        "origin": scope(api),
        "signedIn": signed_in,
        "project": scope(cwd.unwrap_or("")),
    })
    .to_string();
    let saved = crate::submit::create_private_dir(&dir)
        .and_then(|()| crate::submit::write_private_new(&temp, &contents))
        .and_then(|()| fs::rename(&temp, dir.join(format!("{}.json", pending.key))));
    if saved.is_err() {
        let _ = fs::remove_file(&temp);
    }
    saved.is_ok()
}

/// Resend one saved report after the person confirms; anything but a sent report leaves the local
/// copy in place for another explicit retry.
pub async fn retry_pending(
    replay: &FeedbackReplay,
    api_origin: &str,
    env: &BTreeMap<String, String>,
    credential_store: Option<Arc<dyn CredentialStore>>,
    key: &str,
    ui: &dyn FeedbackCommandUi,
) {
    if !is_feedback_idempotency_key(key) {
        ui.notify(
            "Use /bug retry <saved report key>.",
            NotificationType::Error,
        );
        return;
    }
    if feedback_uploads_disabled(env) {
        ui.notify(
            "Uploads are off. Your report stays local.",
            NotificationType::Warning,
        );
        return;
    }
    let path = replay
        .state_dir
        .join("feedback")
        .join(format!("{key}.json"));
    let Some(saved) = fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    else {
        ui.notify(SAVED_UNREADABLE, NotificationType::Error);
        return;
    };
    let saved_key = saved.get("key").and_then(Value::as_str);
    let saved_origin = saved.get("origin").and_then(Value::as_str);
    let saved_json = saved.get("json").and_then(Value::as_str);
    let saved_signed_in = saved.get("signedIn").and_then(Value::as_bool);
    let (Some(saved_key), Some(saved_origin), Some(json_body), Some(saved_signed_in)) =
        (saved_key, saved_origin, saved_json, saved_signed_in)
    else {
        ui.notify(SAVED_UNREADABLE, NotificationType::Error);
        return;
    };
    let origin = scope(api_origin);
    if saved_key != key || saved_origin != origin.as_str() {
        ui.notify(SAVED_UNREADABLE, NotificationType::Error);
        return;
    }
    let Ok(body) = serde_json::from_str::<Value>(json_body) else {
        ui.notify(SAVED_UNREADABLE, NotificationType::Error);
        return;
    };
    let has_identity_hash = ["installHash", "sessionHash"]
        .into_iter()
        .any(|field| body.get(field).is_some_and(is_truthy));
    if has_identity_hash {
        let project = scope(replay.cwd.as_deref().unwrap_or(""));
        let project_matches = saved
            .get("project")
            .and_then(Value::as_str)
            .is_some_and(|saved_project| saved_project == project.as_str());
        let allowed = project_matches
            && identity_hashes_allowed(&IdentityHashConsentFacts {
                env,
                cwd: replay.cwd.as_deref(),
            });
        if !allowed {
            ui.notify(
                "Identity consent changed. Create a new /bug report instead.",
                NotificationType::Warning,
            );
            return;
        }
    }
    // Only a report that needs an account reads the stored sign-in: the OS store can prompt.
    let access_token = if saved_signed_in {
        let (token, _) = cli_access_token(api_origin, env, credential_store).await;
        if token.as_deref().is_none_or(str::is_empty) {
            ui.notify(
                &format!("Run omo login first, then /bug retry {key}. Your report stays local."),
                NotificationType::Warning,
            );
            return;
        }
        token
    } else {
        None
    };
    let title = format!(
        "Resend the saved report {}?",
        if saved_signed_in {
            "with your current account"
        } else {
            "anonymously"
        }
    );
    let choices = [CHOICE_SEND.to_string(), CHOICE_CANCEL.to_string()];
    let choice = ui.select(&title, &choices).await;
    if choice.as_deref() != Some(CHOICE_SEND) {
        return;
    }
    let transmit = TransmitOptions {
        redact: Arc::clone(&replay.redact),
        state_dir: replay.state_dir.clone(),
        api_origin: api_origin.to_string(),
        access_token,
        transport: Arc::clone(&replay.transport),
    };
    let result = transmit_report(&transmit, json_body, key, false).await;
    if !matches!(&result, SubmitResult::Sent { .. }) {
        // A sign-in the intake asks for only now has to reach the saved copy, or the next retry goes
        // out anonymously again.
        let signed_in = needs_account(saved_signed_in, &result);
        let kept = signed_in == saved_signed_in
            || save_pending(
                &replay.state_dir,
                &PendingReport {
                    json: json_body.to_string(),
                    key: key.to_string(),
                },
                api_origin,
                signed_in,
                replay.cwd.as_deref(),
            );
        let tail = if kept {
            format!("Still saved locally. /bug retry {key}")
        } else {
            SAVE_FAILED.to_string()
        };
        ui.notify(
            &format!("{} {tail}", result_message(&result)),
            NotificationType::Error,
        );
        return;
    }
    if fs::remove_file(&path).is_err() {
        ui.notify(
            &format!(
                "{} Could not remove the local copy.",
                result_message(&result)
            ),
            NotificationType::Warning,
        );
        return;
    }
    ui.notify(&result_message(&result), NotificationType::Info);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_no_retry_accepts_is_never_written_to_disk() {
        let root = tempfile::tempdir().expect("tempdir");
        let state_dir = root.path().join("state");
        for key in ["", "../escaped", "feedback-abc", "feedback-drf_a/b"] {
            let pending = PendingReport {
                json: "{}".into(),
                key: key.into(),
            };
            assert!(
                !save_pending(&state_dir, &pending, "https://api.omo.dev", false, None),
                "{key}"
            );
        }
        assert_eq!(fs::read_dir(root.path()).expect("root").count(), 0);
    }
}
