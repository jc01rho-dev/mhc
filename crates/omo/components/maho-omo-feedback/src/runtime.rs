//! Port of `feedback/runtime.ts`: the draft store, the upload and the TUI command flow.
//!
//! Upstream split this file into a lazily imported sidecar; natively it is an ordinary module, so
//! the TUI flow lives here and always loads.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};

use chrono::{DateTime, Utc};
use maho_ext_api::{ComponentLogger, NotificationType, UiFuture};
use maho_omo_memory::device_session::account_source::CredentialStore;
use maho_omo_memory::device_session::credential_store::OsCredentialStore;
use regex::Regex;
use serde_json::Value;

use crate::collect_host::{
    HostFacts, HostSessionView, IdentityHashConsentFacts, collect_host_sections,
    identity_hashes_allowed,
};
use crate::draft::{
    BuildDraftOptions, CollectedSection, FeedbackDestination, FeedbackDraft, FeedbackDraftSection,
    FeedbackKind, FeedbackSectionId, UploadRedactor, build_draft, byte_length,
};
use crate::pending::{PendingReport, retry_pending, save_pending};
use crate::submit::{
    FeedbackSubmitRefusal, ReportClient, ReportTransport, ServiceRefusal, SubmitCapture,
    SubmitOptions, SubmitResult, feedback_uploads_disabled, submit_report,
};

const DRAFT_TTL_MS: i64 = 30 * 60 * 1000;
pub const MAX_DRAFTS: usize = 8;

/// The live session a report can include. `entries` are raw session entry objects.
pub type FeedbackSession = HostSessionView;

pub struct FeedbackCoreConfig {
    pub env: BTreeMap<String, String>,
    pub now: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
    pub omo_version: String,
    pub maho_version: String,
    pub channel: String,
    pub state_dir: Arc<dyn Fn() -> std::path::PathBuf + Send + Sync>,
    pub api_origin: Arc<dyn Fn() -> String + Send + Sync>,
    pub transport: ReportTransport,
    /// Receives `feedback.report_rejected` when the service refuses a report.
    pub logger: Option<Arc<dyn ComponentLogger>>,
}

#[derive(Clone)]
struct StoredDraft {
    draft: FeedbackDraft,
    client: ReportClient,
    install_hash: Option<String>,
    session_hash: Option<String>,
    /// The session cwd the hashes' consent was read for; submit reads it again for the same scope.
    cwd: Option<String>,
    expires_at: i64,
}

/// The draft without the identity lines that carry a withheld hash, so the value leaves the machine
/// nowhere.
fn without_identity_hashes(draft: &FeedbackDraft, hashes: &[String]) -> FeedbackDraft {
    let sections: Vec<_> = draft
        .sections
        .iter()
        .map(|section| {
            if section.id != FeedbackSectionId::Identity {
                return section.clone();
            }
            let text = section
                .text
                .split('\n')
                .filter(|line| !hashes.iter().any(|hash| line.contains(hash.as_str())))
                .collect::<Vec<_>>()
                .join("\n");
            let bytes = byte_length(&text);
            FeedbackDraftSection {
                text,
                bytes,
                ..section.clone()
            }
        })
        .collect();
    let total_bytes = sections.iter().map(|section| section.bytes).sum();
    FeedbackDraft {
        sections,
        total_bytes,
        ..draft.clone()
    }
}

pub struct FeedbackCore {
    config: FeedbackCoreConfig,
    /// Insertion-ordered like a JS `Map`: the oldest draft is evicted first.
    drafts: Mutex<Vec<(String, StoredDraft)>>,
}

fn string_field<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input.get(key).and_then(Value::as_str)
}

/// Client-supplied sections: only `logs` and `crash`, only with string text.
fn client_sections(input: &Value) -> Vec<CollectedSection> {
    let Some(raw) = input.get("sections").and_then(Value::as_array) else {
        return Vec::new();
    };
    raw.iter()
        .filter_map(|entry| {
            let id = FeedbackSectionId::parse(entry.get("id")?.as_str()?)?;
            if !matches!(id, FeedbackSectionId::Logs | FeedbackSectionId::Crash) {
                return None;
            }
            Some(CollectedSection::new(id, entry.get("text")?.as_str()?))
        })
        .collect()
}

static ID_VALUE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_.:@-]{1,128}$").ok());
static EMAIL_VALUE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[^\s@]{1,64}@[^\s@]{1,190}$").ok());

#[derive(Clone, Copy)]
enum Shape {
    Id,
    Email,
    Free,
}

const IDENTITY_FIELDS: [(&str, &str, Shape); 7] = [
    ("account", "accountId", Shape::Id),
    ("user", "userId", Shape::Id),
    ("email", "email", Shape::Email),
    ("name", "displayName", Shape::Free),
    ("plan", "plan", Shape::Id),
    ("device", "deviceId", Shape::Id),
    ("device name", "deviceName", Shape::Free),
];

fn matches_shape(pattern: &LazyLock<Option<Regex>>, value: &str) -> bool {
    // A pattern that failed to build rejects every value (fail closed).
    pattern.as_ref().is_some_and(|regex| regex.is_match(value))
}

fn single_line(value: &str) -> Option<String> {
    let mut collapsed = String::new();
    let mut in_control = false;
    for ch in value.chars() {
        if (ch as u32) < 0x20 || ch == '\u{7f}' {
            if !in_control {
                collapsed.push(' ');
            }
            in_control = true;
        } else {
            in_control = false;
            collapsed.push(ch);
        }
    }
    let line = collapsed.trim();
    (!line.is_empty() && line.encode_utf16().count() <= 120).then(|| line.to_string())
}

fn label(label: &str, value: &str) -> String {
    format!("{label:<12}{value}")
}

/// Builds the desktop's identity lines from named fields only. Every value goes through the upload
/// redactor and is dropped when the redactor finds anything in it; ids and the email must also match
/// their shape. The email is checked as its two halves so the redactor's own email rule does not
/// remove the address we are collecting on purpose.
pub fn client_identity_lines(input: &Value, redact: &UploadRedactor) -> Vec<String> {
    let Some(identity) = input.get("identity").filter(|value| value.is_object()) else {
        return Vec::new();
    };
    let clean = |value: &str| redact(value).count == 0;
    IDENTITY_FIELDS
        .iter()
        .filter_map(|(name, key, shape)| {
            let value = identity.get(*key)?.as_str()?;
            match shape {
                Shape::Id => {
                    (matches_shape(&ID_VALUE, value) && clean(value)).then(|| label(name, value))
                }
                Shape::Email => {
                    if !matches_shape(&EMAIL_VALUE, value) {
                        return None;
                    }
                    let at = value.rfind('@')?;
                    (clean(&value[..at]) && clean(&value[at + 1..])).then(|| label(name, value))
                }
                Shape::Free => {
                    let line = single_line(value)?;
                    clean(&line).then(|| label(name, &line))
                }
            }
        })
        .collect()
}

fn merge_sections(
    host: Vec<CollectedSection>,
    client: Vec<CollectedSection>,
    identity_lines: &[String],
) -> Vec<CollectedSection> {
    let mut merged = host;
    for section in client {
        match merged.iter_mut().find(|existing| existing.id == section.id) {
            Some(existing) => {
                let text = format!("{}\n{}", section.text, existing.text);
                *existing = CollectedSection { text, ..section };
            }
            None => merged.push(section),
        }
    }
    if !identity_lines.is_empty() {
        let position = merged
            .iter()
            .position(|section| section.id == FeedbackSectionId::Identity);
        let mut lines = identity_lines.to_vec();
        if let Some(index) = position {
            lines.push(merged[index].text.clone());
        }
        let section = CollectedSection::verbatim(FeedbackSectionId::Identity, lines.join("\n"));
        match position {
            Some(index) => merged[index] = section,
            None => merged.push(section),
        }
    }
    merged
}

impl FeedbackCore {
    pub fn new(config: FeedbackCoreConfig) -> Self {
        Self {
            config,
            drafts: Mutex::new(Vec::new()),
        }
    }

    fn drafts(&self) -> std::sync::MutexGuard<'_, Vec<(String, StoredDraft)>> {
        self.drafts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `session` is `None` for a report without a conversation (also the excluded-session case).
    pub fn prepare(
        &self,
        session: Option<FeedbackSession>,
        input: &Value,
        redact: &UploadRedactor,
    ) -> FeedbackDraft {
        let config = &self.config;
        let now = (config.now)();
        let cwd = session.as_ref().and_then(|session| session.cwd.clone());
        let host = collect_host_sections(&HostFacts {
            env: config.env.clone(),
            omo_version: config.omo_version.clone(),
            maho_version: config.maho_version.clone(),
            channel: config.channel.clone(),
            now,
            session,
        });
        let signed_in = input.get("accessToken").is_some_and(Value::is_string);
        let draft = build_draft(BuildDraftOptions {
            draft_id: format!("drf_{}", uuid::Uuid::new_v4()),
            collected: &merge_sections(
                host.sections,
                client_sections(input),
                &client_identity_lines(input, redact),
            ),
            redact,
            destination: if feedback_uploads_disabled(&config.env)
                || (config.api_origin)().trim().is_empty()
            {
                FeedbackDestination::Local
            } else {
                FeedbackDestination::Intake
            },
            signed_in,
        });
        let now_ms = (config.now)().timestamp_millis();
        let mut drafts = self.drafts();
        drafts.retain(|(_, stored)| stored.expires_at >= now_ms);
        while drafts.len() >= MAX_DRAFTS {
            drafts.remove(0);
        }
        let app = if config.env.get("OMO_NATIVE_SURFACE").map(String::as_str) == Some("desktop") {
            "desktop"
        } else {
            "cli"
        };
        drafts.push((
            draft.draft_id.clone(),
            StoredDraft {
                draft: draft.clone(),
                client: ReportClient {
                    app: app.into(),
                    omo: config.omo_version.clone(),
                    maho: config.maho_version.clone(),
                    os: std::env::consts::OS.into(),
                    arch: std::env::consts::ARCH.into(),
                    locale: config
                        .env
                        .get("LANG")
                        .and_then(|lang| lang.split('.').next())
                        .map(|lang| lang.replace('_', "-"))
                        .filter(|lang| !lang.is_empty() && lang != "C" && lang != "POSIX")
                        .unwrap_or_else(|| "unknown".into()),
                    channel: config.channel.clone(),
                    device_name: None,
                },
                install_hash: host.install_hash,
                session_hash: host.session_hash,
                cwd,
                expires_at: now_ms + DRAFT_TTL_MS,
            },
        ));
        draft
    }

    /// An unknown (or expired) draft is `unavailable`. A finished draft is dropped, except when the
    /// intake refused it for a reason a retry can fix (network, rate limit).
    pub async fn submit(
        &self,
        input: &Value,
        redact: &UploadRedactor,
        capture: Option<SubmitCapture>,
    ) -> SubmitResult {
        let stored = string_field(input, "draftId").and_then(|id| {
            self.drafts()
                .iter()
                .find(|(key, _)| key == id)
                .map(|(_, stored)| stored.clone())
        });
        let Some(stored) = stored else {
            return SubmitResult::Refused(FeedbackSubmitRefusal::Unavailable);
        };
        // Consent is read again at send time, fresh, through the gate prepare used: a withdrawal after
        // the draft was prepared drops the hashes (and their identity lines) and the rest of the report
        // is still sent (#11638).
        let captured: Vec<String> = [stored.install_hash.clone(), stored.session_hash.clone()]
            .into_iter()
            .flatten()
            .collect();
        let keep_hashes = !captured.is_empty()
            && identity_hashes_allowed(&IdentityHashConsentFacts {
                env: &self.config.env,
                cwd: stored.cwd.as_deref(),
            });
        let draft = if keep_hashes || captured.is_empty() {
            stored.draft.clone()
        } else {
            without_identity_hashes(&stored.draft, &captured)
        };
        let result = submit_report(SubmitOptions {
            draft,
            kind: FeedbackKind::from_wire(string_field(input, "kind")),
            description: string_field(input, "description").unwrap_or("").to_string(),
            redact: Arc::clone(redact),
            client: stored.client.clone(),
            env: self.config.env.clone(),
            state_dir: (self.config.state_dir)(),
            api_origin: (self.config.api_origin)(),
            access_token: string_field(input, "accessToken").map(str::to_string),
            transport: Arc::clone(&self.config.transport),
            install_hash: if keep_hashes {
                stored.install_hash.clone()
            } else {
                None
            },
            session_hash: if keep_hashes {
                stored.session_hash.clone()
            } else {
                None
            },
            idempotency_key: string_field(input, "idempotencyKey").map(str::to_string),
            capture,
        })
        .await;
        if let (
            SubmitResult::ServiceRefused {
                code, request_id, ..
            },
            Some(logger),
        ) = (&result, &self.config.logger)
        {
            logger.warn(
                "feedback.report_rejected",
                Some(&serde_json::json!({"code": code, "requestId": request_id})),
            );
        }
        // A refusal a retry cannot fix (a secret, too large) drops the draft; every other one keeps it.
        let keep = match &result {
            SubmitResult::Refused(reason) => !matches!(
                reason,
                FeedbackSubmitRefusal::SecretDetected | FeedbackSubmitRefusal::TooLarge
            ),
            SubmitResult::ServiceRefused { .. } => true,
            _ => false,
        };
        if !keep {
            self.drafts()
                .retain(|(key, _)| *key != stored.draft.draft_id);
        }
        result
    }

    #[cfg(test)]
    fn draft_count(&self) -> usize {
        self.drafts().len()
    }
}

/// The replay context a saved report retry needs. Upstream `FeedbackCommand.replay`.
#[derive(Clone)]
pub struct FeedbackReplay {
    pub state_dir: PathBuf,
    pub redact: UploadRedactor,
    pub transport: ReportTransport,
    pub cwd: Option<String>,
}

/// The three prompts the TUI flow needs; the extension host's UI implements it in `index`.
pub trait FeedbackCommandUi: Send + Sync {
    fn input<'a>(&'a self, title: &'a str, placeholder: &'a str) -> UiFuture<'a, Option<String>>;
    fn select<'a>(&'a self, title: &'a str, options: &'a [String]) -> UiFuture<'a, Option<String>>;
    fn notify(&self, message: &str, kind: NotificationType);
}

pub const CHOICE_SEND: &str = "Send report";
pub const CHOICE_SEE: &str = "See exactly what is sent";
pub const CHOICE_CANCEL: &str = "Cancel";

const SIGNED_OUT_SEND: &str =
    "Your OmO sign-in could not be used, so this report is sent without your account.";

/// The stored access token while it is still valid, else `None` (an anonymous send). It never
/// refreshes: a refresh spends the single-use refresh token, and a report is worth more than its
/// attribution. `fell_back` is a stored sign-in that could not be used.
pub async fn cli_access_token(
    api: &str,
    env: &BTreeMap<String, String>,
    store: Option<Arc<dyn CredentialStore>>,
) -> (Option<String>, bool) {
    if crate::submit::feedback_uploads_disabled(env) || api.trim().is_empty() {
        return (None, false);
    }
    let store = store.unwrap_or_else(|| OsCredentialStore::for_origin(api));
    let current = match store.read().await {
        Ok(Some(current)) => current,
        Ok(None) => return (None, false),
        // Upstream `!(error instanceof SignInError)`: every native store read failure (no usable
        // OS store, a locked keyring, unreadable stored data) is one of upstream's `SignInError`s,
        // so it is a signed-out send, not a stored sign-in that could not be used.
        Err(_) => return (None, false),
    };
    let expires_at = current
        .get("accessTokenExpiresAt")
        .and_then(Value::as_str)
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map_or(0, |at| at.timestamp_millis());
    let valid = current.get("refreshState").and_then(Value::as_str) != Some("uncertain")
        && expires_at > Utc::now().timestamp_millis() + 30_000;
    match current.get("accessToken").and_then(Value::as_str) {
        Some(token) if valid => (Some(token.to_string()), false),
        _ => (None, true),
    }
}

/// Upstream `/^retry(?:\s|$)/` on the trimmed arguments: the key after `retry`, if this is a retry.
pub(crate) fn retry_key(args: &str) -> Option<&str> {
    let rest = args.trim().strip_prefix("retry")?;
    if rest.is_empty() || rest.chars().next().is_some_and(char::is_whitespace) {
        Some(rest.trim())
    } else {
        None
    }
}

/// The TUI flow behind /feedback and /bug: describe, see the notice, optionally see exactly what is
/// sent, then Send. `/bug retry <key>` replays a saved report without starting a new draft.
#[allow(clippy::too_many_arguments)]
pub async fn run_feedback_command<P, PF, S, SF>(
    kind: FeedbackKind,
    args: &str,
    ui: &dyn FeedbackCommandUi,
    env: &BTreeMap<String, String>,
    credential_store: Option<Arc<dyn CredentialStore>>,
    replay: FeedbackReplay,
    prepare: P,
    submit: S,
) where
    P: FnOnce() -> PF,
    PF: Future<Output = Result<FeedbackDraft, String>>,
    S: FnOnce(Value, SubmitCapture) -> SF,
    SF: Future<Output = SubmitResult>,
{
    let api = crate::submit::feedback_service_origin(env);
    if let Some(key) = retry_key(args) {
        let (token, _) = cli_access_token(&api, env, credential_store).await;
        retry_pending(&replay, &api, env, token, key, ui).await;
        return;
    }
    let prepared = match prepare().await {
        Ok(draft) => draft,
        Err(message) => {
            ui.notify(&message, NotificationType::Error);
            return;
        }
    };
    let description = if args.trim().is_empty() {
        match ui
            .input(
                "What went wrong?",
                "What happened, and what did you expect?",
            )
            .await
        {
            Some(description) => description,
            None => return,
        }
    } else {
        args.trim().to_string()
    };
    if description.trim().is_empty() {
        return;
    }
    let notice = notice_for(&prepared);
    let options = [
        CHOICE_SEND.to_string(),
        CHOICE_SEE.to_string(),
        CHOICE_CANCEL.to_string(),
    ];
    loop {
        match ui.select(&notice, &options).await.as_deref() {
            Some(CHOICE_SEE) => {
                let shown = prepared
                    .sections
                    .iter()
                    .filter(|section| section.id != FeedbackSectionId::Description)
                    .map(|section| format!("## {}\n{}", section.title, section.text))
                    .collect::<Vec<_>>()
                    .join("\n\n");
                ui.notify(&shown, NotificationType::Info);
            }
            Some(CHOICE_SEND) => break,
            _ => return,
        }
    }
    let (token, fell_back) = cli_access_token(&api, env, credential_store).await;
    if fell_back {
        ui.notify(SIGNED_OUT_SEND, NotificationType::Warning);
    }
    let signed_in = token.is_some();
    let pending = Arc::new(Mutex::new(None::<PendingReport>));
    let capture: SubmitCapture = {
        let pending = Arc::clone(&pending);
        Arc::new(move |json: &str, key: &str| {
            *pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(PendingReport {
                json: json.to_string(),
                key: key.to_string(),
            });
        })
    };
    let result = submit(
        serde_json::json!({
            "draftId": prepared.draft_id,
            "kind": kind.as_str(),
            "description": description,
            "accessToken": token,
        }),
        capture,
    )
    .await;
    let pending = pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let retryable = matches!(
        &result,
        SubmitResult::Refused(
            FeedbackSubmitRefusal::SignInRequired
                | FeedbackSubmitRefusal::Unavailable
                | FeedbackSubmitRefusal::RateLimited
        ) | SubmitResult::ServiceRefused {
            reason: ServiceRefusal::Unavailable,
            ..
        }
    );
    if retryable && let Some(pending) = pending {
        let saved = save_pending(
            &replay.state_dir,
            &pending,
            &api,
            signed_in,
            replay.cwd.as_deref(),
        );
        let tail = if saved {
            format!("Saved locally. Retry with /bug retry {}", pending.key)
        } else {
            "Could not save locally. Check disk space and permissions before submitting again."
                .to_string()
        };
        ui.notify(
            &format!("{} {tail}", result_message(&result)),
            NotificationType::Error,
        );
        return;
    }
    let level = if matches!(
        &result,
        SubmitResult::Refused(_) | SubmitResult::ServiceRefused { .. }
    ) {
        NotificationType::Error
    } else {
        NotificationType::Info
    };
    ui.notify(&result_message(&result), level);
}

fn section_phrase(id: FeedbackSectionId) -> Option<&'static str> {
    match id {
        FeedbackSectionId::Description => None,
        FeedbackSectionId::Identity => Some("your account and this device"),
        FeedbackSectionId::Environment => Some("app versions"),
        FeedbackSectionId::Session => Some("this conversation's recent messages"),
        FeedbackSectionId::Logs => Some("recent logs"),
        FeedbackSectionId::Crash => Some("crash reports"),
        FeedbackSectionId::Config => Some("your settings"),
    }
}

pub fn notice_for(draft: &FeedbackDraft) -> String {
    let phrases: Vec<&str> = draft
        .sections
        .iter()
        .filter_map(|section| section_phrase(section.id))
        .collect();
    let included = match phrases.split_last() {
        None => String::new(),
        Some((only, [])) => (*only).to_string(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
    };
    match draft.destination {
        FeedbackDestination::Intake => format!(
            "Sending also includes {included}. Passwords, keys and tokens are removed first, and your memory is never sent. Only the OmO team can read it; it is kept {} days.",
            draft.retention_days
        ),
        FeedbackDestination::Local => format!(
            "Uploads are turned off here (OMO_DISABLE_FEEDBACK), so the report, with {included}, is saved as a file you can send yourself."
        ),
    }
}

pub fn result_message(result: &SubmitResult) -> String {
    match result {
        SubmitResult::Sent { report_id } => format!("Thanks. Your report was sent ({report_id})."),
        SubmitResult::Saved { path } => {
            format!("Uploads are off, so the report was saved to {}.", path.display())
        }
        SubmitResult::AlreadySent => {
            "Your earlier report already reached the OmO team, so it was not sent again.".into()
        }
        SubmitResult::ServiceRefused { reason, code, request_id } => {
            if code.as_str() == "reports_disabled" {
                "Anonymous reports are temporarily disabled. Try again later.".to_string()
            } else {
                let request = request_id
                    .as_ref()
                    .map_or_else(String::new, |id| format!(" Request ID: {id}."));
                match reason {
                    ServiceRefusal::Rejected => format!(
                        "The report was rejected by the service ({code}).{request} Update OmO and try again."
                    ),
                    ServiceRefusal::Unavailable => format!(
                        "The OmO service could not take the report right now ({code}).{request} Try again later."
                    ),
                }
            }
        }
        SubmitResult::Refused(reason) => match reason {
            FeedbackSubmitRefusal::SignInRequired => "Sign in to send a report: run omo login",
            FeedbackSubmitRefusal::SecretDetected => "The report still looked like it contained a password or key, so nothing was sent. Remove it from the description and try again.",
            FeedbackSubmitRefusal::TooLarge => "The report is too large to send. Try again from a shorter conversation.",
            FeedbackSubmitRefusal::RateLimited => "Too many reports in a short time. Try again in a few minutes.",
            FeedbackSubmitRefusal::Unavailable => "The report could not be sent right now. Check your connection and try again.",
        }
        .into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::draft::Redaction;
    use crate::submit::{TransportFuture, TransportRequest, TransportResponse};
    use serde_json::json;
    use std::collections::VecDeque;

    fn redactor() -> UploadRedactor {
        Arc::new(|text: &str| Redaction {
            text: text.replace("SECRET", "<redacted>"),
            count: text.matches("SECRET").count(),
        })
    }

    fn unused_replay() -> FeedbackReplay {
        FeedbackReplay {
            state_dir: std::env::temp_dir(),
            redact: redactor(),
            transport: Arc::new(|_: TransportRequest| -> TransportFuture {
                Box::pin(async {
                    Ok(TransportResponse {
                        status: 500,
                        body: String::new(),
                    })
                })
            }),
            cwd: None,
        }
    }

    fn core(dir: &std::path::Path, status: u16, body: &str) -> FeedbackCore {
        let state = dir.to_path_buf();
        let body = body.to_string();
        let mut env = BTreeMap::new();
        env.insert("OMO_NATIVE_INSTALL_ID".to_string(), "b".repeat(64));
        env.insert(
            "OMO_NATIVE_SEND_ANONYMOUS_TELEMETRY".to_string(),
            "0".to_string(),
        );
        env.insert("HOME".to_string(), dir.to_string_lossy().into_owned());
        env.insert(
            "MAHO_CODING_AGENT_DIR".to_string(),
            dir.to_string_lossy().into_owned(),
        );
        FeedbackCore::new(FeedbackCoreConfig {
            env,
            now: Arc::new(Utc::now),
            omo_version: "1.0.0".into(),
            maho_version: "2.0.0".into(),
            channel: "latest".into(),
            state_dir: Arc::new(move || state.clone()),
            api_origin: Arc::new(|| "https://api.test".into()),
            transport: Arc::new(move |_| {
                let body = body.clone();
                Box::pin(async move { Ok(TransportResponse { status, body }) })
            }),
            logger: None,
        })
    }

    #[test]
    fn identity_lines_enforce_shape_and_redactor_cleanliness() {
        let input = json!({"identity": {
            "accountId": "acct_1", "userId": "bad id", "email": "a@example.com",
            "displayName": "Ada\nLovelace", "plan": "SECRET", "deviceName": "x".repeat(121)
        }});
        let lines = client_identity_lines(&input, &redactor());
        assert_eq!(
            lines,
            [
                "account     acct_1".to_string(),
                "email       a@example.com".to_string(),
                "name        Ada Lovelace".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn prepare_merges_client_sections_and_submit_drops_finished_drafts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let core = core(dir.path(), 201, r#"{"id":"rep_9"}"#);
        let redact = redactor();
        let input = json!({"sections": [
            {"id": "logs", "text": "client log SECRET"},
            {"id": "session", "text": "dropped"},
            {"id": "crash", "text": "boom"}
        ], "accessToken": "t", "identity": {"accountId": "acct_1"}});
        let draft = core.prepare(None, &input, &redact);
        let ids: Vec<&str> = draft
            .sections
            .iter()
            .map(|section| section.id.as_str())
            .collect();
        assert_eq!(
            ids,
            [
                "description",
                "identity",
                "environment",
                "logs",
                "crash",
                "config"
            ]
        );
        assert!(draft.signed_in);
        let logs = draft
            .sections
            .iter()
            .find(|s| s.id == FeedbackSectionId::Logs)
            .expect("logs");
        assert_eq!(logs.text, "client log <redacted>");
        let identity = draft
            .sections
            .iter()
            .find(|s| s.id == FeedbackSectionId::Identity)
            .expect("identity");
        assert!(identity.text.starts_with("account     acct_1\ndevice    "));
        assert_eq!(core.draft_count(), 1);

        let result = core
            .submit(
                &json!({"draftId": draft.draft_id, "kind": "feedback", "description": "hi"}),
                &redact,
                None,
            )
            .await;
        assert_eq!(
            result,
            SubmitResult::Sent {
                report_id: "rep_9".into()
            }
        );
        assert_eq!(core.draft_count(), 0);
        let again = core
            .submit(&json!({"draftId": draft.draft_id}), &redact, None)
            .await;
        assert_eq!(
            again,
            SubmitResult::Refused(FeedbackSubmitRefusal::Unavailable)
        );
    }

    #[tokio::test]
    async fn retryable_refusals_keep_the_draft_and_the_store_is_bounded() {
        let dir = tempfile::tempdir().expect("tempdir");
        let core = core(dir.path(), 429, "{}");
        let redact = redactor();
        let first = core.prepare(None, &json!({}), &redact);
        let result = core
            .submit(&json!({"draftId": first.draft_id}), &redact, None)
            .await;
        assert_eq!(
            result,
            SubmitResult::Refused(FeedbackSubmitRefusal::RateLimited)
        );
        assert_eq!(core.draft_count(), 1);
        for _ in 0..(MAX_DRAFTS + 3) {
            core.prepare(None, &json!({}), &redact);
        }
        assert_eq!(core.draft_count(), MAX_DRAFTS);
    }

    struct ScriptedUi {
        inputs: Mutex<VecDeque<Option<String>>>,
        selects: Mutex<VecDeque<Option<String>>>,
        notices: Mutex<Vec<(String, NotificationType)>>,
    }

    impl ScriptedUi {
        fn new(inputs: &[Option<&str>], selects: &[Option<&str>]) -> Self {
            let own = |items: &[Option<&str>]| {
                items
                    .iter()
                    .map(|item| item.map(str::to_string))
                    .collect::<VecDeque<_>>()
            };
            Self {
                inputs: Mutex::new(own(inputs)),
                selects: Mutex::new(own(selects)),
                notices: Mutex::default(),
            }
        }
    }

    impl FeedbackCommandUi for ScriptedUi {
        fn input<'a>(&'a self, _: &'a str, _: &'a str) -> UiFuture<'a, Option<String>> {
            let next = self
                .inputs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop_front()
                .flatten();
            Box::pin(async move { next })
        }
        fn select<'a>(&'a self, _: &'a str, _: &'a [String]) -> UiFuture<'a, Option<String>> {
            let next = self
                .selects
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop_front()
                .flatten();
            Box::pin(async move { next })
        }
        fn notify(&self, message: &str, kind: NotificationType) {
            self.notices
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((message.to_string(), kind));
        }
    }

    fn sample_draft() -> FeedbackDraft {
        let redact = redactor();
        build_draft(BuildDraftOptions {
            draft_id: "drf_1".into(),
            collected: &[CollectedSection::new(FeedbackSectionId::Config, "{}")],
            redact: &redact,
            destination: FeedbackDestination::Intake,
            signed_in: false,
        })
    }

    #[tokio::test]
    async fn command_flow_shows_report_then_sends() {
        let ui = ScriptedUi::new(&[Some("it broke")], &[Some(CHOICE_SEE), Some(CHOICE_SEND)]);
        let submitted: Arc<Mutex<Vec<Value>>> = Arc::default();
        let log = Arc::clone(&submitted);
        run_feedback_command(
            FeedbackKind::Bug,
            "  ",
            &ui,
            &BTreeMap::from([("OMO_DISABLE_FEEDBACK".to_string(), "1".to_string())]),
            None,
            unused_replay(),
            || async { Ok(sample_draft()) },
            move |input, _capture| async move {
                log.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(input);
                SubmitResult::Sent {
                    report_id: "rep_1".into(),
                }
            },
        )
        .await;
        let sent = submitted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            sent[0],
            json!({"draftId": "drf_1", "kind": "bug", "description": "it broke", "accessToken": null})
        );
        let notices = ui
            .notices
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(notices[0].0, "## Settings\n{}");
        assert_eq!(
            notices[1],
            (
                "Thanks. Your report was sent (rep_1).".to_string(),
                NotificationType::Info
            )
        );
    }

    #[tokio::test]
    async fn command_flow_cancel_and_prepare_failure_send_nothing() {
        let ui = ScriptedUi::new(&[], &[Some(CHOICE_CANCEL)]);
        run_feedback_command(
            FeedbackKind::Feedback,
            "hello",
            &ui,
            &BTreeMap::new(),
            None,
            unused_replay(),
            || async { Ok(sample_draft()) },
            |_, _| async { panic!("must not submit") },
        )
        .await;
        assert!(
            ui.notices
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );

        let failing = ScriptedUi::new(&[], &[]);
        run_feedback_command(
            FeedbackKind::Feedback,
            "hello",
            &failing,
            &BTreeMap::new(),
            None,
            unused_replay(),
            || async { Err("nope".to_string()) },
            |_, _| async { panic!("must not submit") },
        )
        .await;
        assert_eq!(
            failing
                .notices
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)[0],
            ("nope".to_string(), NotificationType::Error)
        );
    }

    struct FixedStore(Result<Option<Value>, String>);

    impl CredentialStore for FixedStore {
        fn read(
            &self,
        ) -> maho_omo_memory::device_session::account_source::AccountFuture<'_, Option<Value>>
        {
            let result = self.0.clone();
            Box::pin(async move { result })
        }
        fn write(
            &self,
            _: Value,
        ) -> maho_omo_memory::device_session::account_source::AccountFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn clear(&self) -> maho_omo_memory::device_session::account_source::AccountFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
    }

    async fn send_with_store(
        env: &BTreeMap<String, String>,
        store: FixedStore,
    ) -> Vec<(String, NotificationType)> {
        let ui = ScriptedUi::new(&[Some("it broke")], &[Some(CHOICE_SEND)]);
        run_feedback_command(
            FeedbackKind::Bug,
            "",
            &ui,
            env,
            Some(Arc::new(store)),
            unused_replay(),
            || async { Ok(sample_draft()) },
            |_, _| async {
                SubmitResult::Sent {
                    report_id: "rep_1".into(),
                }
            },
        )
        .await;
        ui.notices
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// One `/bug` send that fails, then `/bug retry <key>` against an intake that accepts it.
    async fn assert_failed_send_is_saved_and_replayed(
        failure: Result<TransportResponse, String>,
        says: &str,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let env = BTreeMap::from([
            (
                "OMO_SERVICE_API_URL".to_string(),
                "https://api.omo.dev".to_string(),
            ),
            ("DO_NOT_TRACK".to_string(), "1".to_string()),
            (
                "HOME".to_string(),
                dir.path().to_string_lossy().into_owned(),
            ),
            (
                "MAHO_CODING_AGENT_DIR".to_string(),
                dir.path().to_string_lossy().into_owned(),
            ),
        ]);
        let requests: Arc<Mutex<Vec<TransportRequest>>> = Arc::default();
        let first_answer = Arc::new(Mutex::new(Some(failure)));
        let log = Arc::clone(&requests);
        let transport: ReportTransport =
            Arc::new(move |request: TransportRequest| -> TransportFuture {
                log.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(request);
                let answer = first_answer
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
                    .unwrap_or_else(|| {
                        Ok(TransportResponse {
                            status: 201,
                            body: r#"{"id":"rep_1"}"#.to_string(),
                        })
                    });
                Box::pin(async move { answer })
            });
        let state = dir.path().to_path_buf();
        let core = Arc::new(FeedbackCore::new(FeedbackCoreConfig {
            env: env.clone(),
            now: Arc::new(Utc::now),
            omo_version: "1.0.0".into(),
            maho_version: "2.0.0".into(),
            channel: "latest".into(),
            state_dir: Arc::new(move || state.clone()),
            api_origin: Arc::new(|| "https://api.omo.dev".into()),
            transport: Arc::clone(&transport),
            logger: None,
        }));
        let redact = redactor();
        let replay = FeedbackReplay {
            state_dir: dir.path().to_path_buf(),
            redact: Arc::clone(&redact),
            transport: Arc::clone(&transport),
            cwd: Some("/tmp/project".into()),
        };

        let ui = ScriptedUi::new(&[Some("it broke")], &[Some(CHOICE_SEND)]);
        let prepare_core = Arc::clone(&core);
        let prepare_redact = Arc::clone(&redact);
        let submit_core = Arc::clone(&core);
        let submit_redact = Arc::clone(&redact);
        run_feedback_command(
            FeedbackKind::Bug,
            "",
            &ui,
            &env,
            Some(Arc::new(FixedStore(Ok(None)))),
            replay.clone(),
            move || async move { Ok(prepare_core.prepare(None, &json!({}), &prepare_redact)) },
            move |input, capture| async move {
                submit_core
                    .submit(&input, &submit_redact, Some(capture))
                    .await
            },
        )
        .await;

        let (key, first_body) = {
            let recorded = requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(recorded.len(), 1);
            let key = recorded[0]
                .headers
                .iter()
                .find(|(name, _)| name == "idempotency-key")
                .expect("idempotency key")
                .1
                .clone();
            (key, recorded[0].body.clone())
        };
        let path = dir.path().join("feedback").join(format!("{key}.json"));
        assert!(path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &std::path::Path| {
                std::fs::metadata(path)
                    .expect("metadata")
                    .permissions()
                    .mode()
                    & 0o777
            };
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(&dir.path().join("feedback")), 0o700);
        }
        let pending: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("saved report"))
                .expect("saved report json");
        assert_eq!(pending["key"].as_str(), Some(key.as_str()));
        assert_eq!(pending["json"].as_str(), Some(first_body.as_str()));
        assert_eq!(pending["signedIn"].as_bool(), Some(false));
        assert_eq!(pending["origin"].as_str().expect("origin").len(), 64);
        assert_eq!(pending["project"].as_str().expect("project").len(), 64);
        {
            let notices = ui
                .notices
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let notice = &notices.last().expect("notice").0;
            assert!(notice.starts_with(says), "{notice}");
            assert!(notice.contains(&format!("/bug retry {key}")));
        }

        let retry_ui = ScriptedUi::new(&[], &[Some(CHOICE_SEND)]);
        let retry_args = format!("retry {key}");
        let prepare_core = Arc::clone(&core);
        let prepare_redact = Arc::clone(&redact);
        let submit_core = Arc::clone(&core);
        let submit_redact = Arc::clone(&redact);
        run_feedback_command(
            FeedbackKind::Bug,
            &retry_args,
            &retry_ui,
            &env,
            Some(Arc::new(FixedStore(Ok(None)))),
            replay,
            move || async move { Ok(prepare_core.prepare(None, &json!({}), &prepare_redact)) },
            move |input, capture| async move {
                submit_core
                    .submit(&input, &submit_redact, Some(capture))
                    .await
            },
        )
        .await;

        let recorded = requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[1].body, first_body);
        assert!(
            recorded[1]
                .headers
                .contains(&("idempotency-key".to_string(), key.clone()))
        );
        drop(recorded);
        assert!(!path.exists());
        assert_eq!(core.draft_count(), 1);
        let notices = retry_ui
            .notices
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            notices,
            [(
                "Thanks. Your report was sent (rep_1).".to_string(),
                NotificationType::Info
            )]
        );
    }

    #[tokio::test]
    async fn a_failed_report_is_saved_and_retried_with_the_same_body_and_key() {
        let refused = |status: u16, code: &str| {
            Ok(TransportResponse {
                status,
                body: format!(r#"{{"error":{{"code":"{code}"}}}}"#),
            })
        };
        for (failure, says) in [
            (
                refused(401, "unauthorized"),
                "Sign in to send a report: run omo login",
            ),
            (
                refused(403, "unauthorized"),
                "Sign in to send a report: run omo login",
            ),
            (
                refused(503, "reports_disabled"),
                "Anonymous reports are temporarily disabled. Try again later.",
            ),
            (
                Err("connection refused".to_string()),
                "The report could not be sent right now. Check your connection and try again.",
            ),
        ] {
            assert_failed_send_is_saved_and_replayed(failure, says).await;
        }
    }

    #[tokio::test]
    async fn a_saved_report_is_never_replayed_under_a_different_identity() {
        let dir = tempfile::tempdir().expect("tempdir");
        let env = BTreeMap::from([
            (
                "OMO_SERVICE_API_URL".to_string(),
                "https://api.omo.dev".to_string(),
            ),
            ("DO_NOT_TRACK".to_string(), "1".to_string()),
            (
                "HOME".to_string(),
                dir.path().to_string_lossy().into_owned(),
            ),
        ]);
        let api = crate::submit::feedback_service_origin(&env);
        let replay = FeedbackReplay {
            state_dir: dir.path().to_path_buf(),
            redact: redactor(),
            transport: Arc::new(|_: TransportRequest| -> TransportFuture {
                panic!("must not send")
            }),
            cwd: Some("/tmp/project".into()),
        };
        for (key, body, signed_in, says) in [
            (
                "feedback-drf_signed",
                r#"{"kind":"bug"}"#,
                true,
                "Run omo login first, then /bug retry feedback-drf_signed. Your report stays local.",
            ),
            (
                "feedback-drf_hashed",
                r#"{"installHash":"ih"}"#,
                false,
                "Identity consent changed. Create a new /bug report instead.",
            ),
        ] {
            let pending = PendingReport {
                json: body.to_string(),
                key: key.to_string(),
            };
            assert!(save_pending(
                dir.path(),
                &pending,
                &api,
                signed_in,
                Some("/tmp/project")
            ));
            let ui = ScriptedUi::new(&[], &[Some(CHOICE_SEND)]);
            run_feedback_command(
                FeedbackKind::Bug,
                &format!("retry {key}"),
                &ui,
                &env,
                Some(Arc::new(FixedStore(Ok(None)))),
                replay.clone(),
                || async { Ok(sample_draft()) },
                |_, _| async { panic!("must not submit") },
            )
            .await;
            assert_eq!(
                ui.notices
                    .into_inner()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                [(says.to_string(), NotificationType::Warning)]
            );
            assert!(
                dir.path()
                    .join("feedback")
                    .join(format!("{key}.json"))
                    .exists()
            );
        }
    }

    /// A service origin, so a stored sign-in is even read (local mode has none to use).
    fn intake_env() -> BTreeMap<String, String> {
        BTreeMap::from([(
            "OMO_SERVICE_API_URL".to_string(),
            "https://api.omo.dev".to_string(),
        )])
    }

    #[tokio::test]
    async fn an_expired_stored_sign_in_warns_before_the_anonymous_send() {
        let expired = json!({"accessToken": "t", "accessTokenExpiresAt": "2000-01-01T00:00:00Z"});
        let notices = send_with_store(&intake_env(), FixedStore(Ok(Some(expired)))).await;
        assert_eq!(
            notices[0],
            (SIGNED_OUT_SEND.to_string(), NotificationType::Warning)
        );
    }

    /// Local mode (no origin configured): no sign-in is consulted and the report is not sent.
    #[tokio::test]
    async fn local_mode_sends_nothing_and_never_warns_about_a_sign_in() {
        let expired = json!({"accessToken": "t", "accessTokenExpiresAt": "2000-01-01T00:00:00Z"});
        let notices = send_with_store(&BTreeMap::new(), FixedStore(Ok(Some(expired)))).await;
        assert_eq!(
            notices,
            [(
                "Thanks. Your report was sent (rep_1).".to_string(),
                NotificationType::Info
            )]
        );
    }

    #[tokio::test]
    async fn a_sign_in_error_from_the_store_sends_without_the_fallback_warning() {
        let notices =
            send_with_store(&intake_env(), FixedStore(Err("keyring locked".into()))).await;
        assert_eq!(
            notices,
            [(
                "Thanks. Your report was sent (rep_1).".to_string(),
                NotificationType::Info
            )]
        );
    }

    #[test]
    fn retry_command_prefix_matches_upstream() {
        assert_eq!(
            retry_key("retry feedback-drf_abcd"),
            Some("feedback-drf_abcd")
        );
        assert_eq!(
            retry_key("  retry \t feedback-drf_abcd  "),
            Some("feedback-drf_abcd")
        );
        assert_eq!(retry_key("retry"), Some(""));
        assert_eq!(retry_key("retryme"), None);
        assert_eq!(retry_key("it broke"), None);
    }

    #[test]
    fn messages_match_upstream() {
        assert_eq!(
            result_message(&SubmitResult::AlreadySent),
            "Your earlier report already reached the OmO team, so it was not sent again."
        );
        assert_eq!(
            result_message(&SubmitResult::ServiceRefused {
                reason: ServiceRefusal::Unavailable,
                code: "reports_disabled".into(),
                request_id: None,
            }),
            "Anonymous reports are temporarily disabled. Try again later."
        );
        assert_eq!(
            notice_for(&sample_draft()),
            "Sending also includes your settings. Passwords, keys and tokens are removed first, and your memory is never sent. Only the OmO team can read it; it is kept 90 days."
        );
    }
}
