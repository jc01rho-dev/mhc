//! A run's prompts are answered only by its designated answerer (senpi `prompt-answerer.ts`, senpi#7572).
//!
//! Opening a new run mints a 32-byte answer key, returned once, in the opener's `open_session` reply. The host keeps
//! only its SHA-256 digest, in memory: never in a file, the environment, a log, a list row or a message to a worker,
//! so a process the run's own tools start cannot read it. The opener's connection is the answerer; another
//! connection becomes one by presenting the key on `attach_session`, and a single answer may carry it
//! (`extension_ui_response.answerKey`, for a relay or a generation route). A connection answers only while it is
//! attached. A run reopened by the host itself (a handover restore) has no key and no answerer.
/// Host capability: only a run's designated answerer resolves its prompts (`answerKey`, `prompt_answerer_required`).
pub const PROMPT_ANSWERER_CAPABILITY: &str = "prompt_answerer";
/// The refusal a non-answerer's answer gets, before the session or its worker sees it.
pub const RPC_ERROR_PROMPT_ANSWERER_REQUIRED: &str = "prompt_answerer_required";

use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

/// Whether a run asks for a designated answerer when its `open_session` does not say.
pub const DESIGNATED_ANSWERER_BY_DEFAULT: bool = false;

/// The answerer of a host with no per-connection identity (stdio): its one client opened every run.
const SOLE_CLIENT: &str = "\u{0}sole-client";

struct Run {
    /// Absent for a run the host reopened on its own: nobody holds a key for it.
    digest: Option<[u8; 32]>,
    designated: HashSet<String>,
    unavailable: Option<AnswererUnavailable>,
}

/// Why a run that asked for the rule has no answerer at all: the host reopened it after a handover.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnswererUnavailable {
    HostHandover,
}
impl AnswererUnavailable {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HostHandover => "host_handover",
        }
    }
}

fn digest_of(key: &str) -> [u8; 32] {
    Sha256::digest(key.as_bytes()).into()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// senpi `PromptAnswerers`.
#[derive(Default)]
pub struct PromptAnswerers {
    runs: Mutex<HashMap<String, Run>>,
    /// A key minted at the opener's attach with the opener it belongs to, held until that opener's reply takes it;
    /// never serialized.
    minted: Mutex<HashMap<String, (String, String)>>,
}

impl PromptAnswerers {
    /// Whether a key minted for this run waits for its open's reply.
    pub fn has_minted(&self, session_id: &str) -> bool {
        lock(&self.minted).contains_key(session_id)
    }

    /// The key minted for this run, handed once to the reply of the open that minted it: only the opener's
    /// connection takes it, so another client attaching meanwhile never receives it.
    pub fn take_minted(&self, session_id: &str, connection: Option<&str>) -> Option<String> {
        let mut minted = lock(&self.minted);
        let opener = connection.unwrap_or(SOLE_CLIENT);
        if minted
            .get(session_id)
            .is_none_or(|(minted_for, _)| minted_for != opener)
        {
            return None;
        }
        minted.remove(session_id).map(|(_, key)| key)
    }

    /// The open that minted this run's key failed, so its reply is never sent: the key goes with it.
    pub fn discard_minted(&self, session_id: &str) {
        lock(&self.minted).remove(session_id);
    }

    /// A new run of `session_id`, opened by `opener`. Returns the run's key, which only the opener's reply carries,
    /// or `None` when the run takes answers from any client (`designatedAnswerer: false`).
    pub fn open(&self, session_id: &str, opener: Option<&str>, designated: bool) -> Option<String> {
        lock(&self.minted).remove(session_id);
        if !designated {
            lock(&self.runs).remove(session_id);
            return None;
        }
        let mut key_bytes = [0u8; 32];
        getrandom::fill(&mut key_bytes).expect("a random answer key");
        let key = base64_url(&key_bytes);
        let mut designated_set = HashSet::new();
        designated_set.insert(opener.unwrap_or(SOLE_CLIENT).to_owned());
        lock(&self.runs).insert(
            session_id.to_owned(),
            Run {
                digest: Some(digest_of(&key)),
                designated: designated_set,
                unavailable: None,
            },
        );
        lock(&self.minted).insert(
            session_id.to_owned(),
            (opener.unwrap_or(SOLE_CLIENT).to_owned(), key.clone()),
        );
        Some(key)
    }

    /// A run that asked for the rule, reopened by the host after a handover: no key exists, so no client answers it.
    pub fn open_after_handover(&self, session_id: &str) {
        // The host's own reopen discards any key its open minted: no client may take it.
        lock(&self.minted).remove(session_id);
        lock(&self.runs).insert(
            session_id.to_owned(),
            Run {
                digest: None,
                designated: HashSet::new(),
                unavailable: Some(AnswererUnavailable::HostHandover),
            },
        );
    }

    /// Why nobody can answer this run, when that is the case.
    pub fn unavailable(&self, session_id: &str) -> Option<AnswererUnavailable> {
        lock(&self.runs)
            .get(session_id)
            .and_then(|run| run.unavailable)
    }

    /// Whether `key` is this run's key. A run without a key, or a missing or empty key, never matches.
    fn matches(&self, run: &Run, key: Option<&str>) -> bool {
        let (Some(digest), Some(key)) = (run.digest, key.filter(|key| !key.is_empty())) else {
            return false;
        };
        digest_of(key) == digest
    }

    /// Designates `connection` when it presents the run's key; the result says whether it is an answerer now.
    pub fn present(
        &self,
        session_id: &str,
        connection: Option<&str>,
        key: Option<&str>,
        attached: bool,
    ) -> bool {
        let mut runs = lock(&self.runs);
        let Some(run) = runs.get_mut(session_id) else {
            return true;
        };
        if self.matches(run, key) {
            run.designated
                .insert(connection.unwrap_or(SOLE_CLIENT).to_owned());
        }
        attached && run.designated.contains(connection.unwrap_or(SOLE_CLIENT))
    }

    /// Whether `connection`, attached as `attached` says, answers this run; a run without the rule takes any answer.
    pub fn is_answerer(&self, session_id: &str, connection: Option<&str>, attached: bool) -> bool {
        let runs = lock(&self.runs);
        let Some(run) = runs.get(session_id) else {
            return true;
        };
        attached && run.designated.contains(connection.unwrap_or(SOLE_CLIENT))
    }

    /// Whether one answer is admitted: from an attached answerer, or carrying the run's key.
    pub fn admits(
        &self,
        session_id: &str,
        connection: Option<&str>,
        attached: bool,
        key: Option<&str>,
    ) -> bool {
        let runs = lock(&self.runs);
        let Some(run) = runs.get(session_id) else {
            return true;
        };
        (attached && run.designated.contains(connection.unwrap_or(SOLE_CLIENT)))
            || self.matches(run, key)
    }

    /// Whether this run asked for a designated answerer; a run that did not is never told about answerers.
    pub fn tracks(&self, session_id: &str) -> bool {
        lock(&self.runs).contains_key(session_id)
    }

    /// Whether the run requires a designated answerer and one of `attached_connections` is it.
    pub fn answerer_attached<'a>(
        &self,
        session_id: &str,
        attached_connections: impl IntoIterator<Item = Option<&'a str>>,
    ) -> bool {
        let runs = lock(&self.runs);
        let Some(run) = runs.get(session_id) else {
            return true;
        };
        attached_connections
            .into_iter()
            .any(|connection| run.designated.contains(connection.unwrap_or(SOLE_CLIENT)))
    }

    /// The connection's socket is gone: it is nobody's answerer any more, and a reconnect presents the key.
    pub fn forget_connection(&self, connection: &str) -> Vec<String> {
        let mut affected = Vec::new();
        for (session_id, run) in lock(&self.runs).iter_mut() {
            if run.designated.remove(connection) {
                affected.push(session_id.clone());
            }
        }
        affected
    }

    pub fn forget_session(&self, session_id: &str) {
        lock(&self.minted).remove(session_id);
        lock(&self.runs).remove(session_id);
    }
}

/// senpi#7572 `answererGate`: the refusal of an answer that is not this run's designated answerer's. It is
/// acknowledged under the answer frame's own `id`, string or number, so the sender matches it as it matches any
/// answer; the prompt stays pending.
pub fn answerer_refusal(
    command: &serde_json::Value,
    session_id: &str,
    unavailable: Option<AnswererUnavailable>,
) -> serde_json::Value {
    let handover = unavailable == Some(AnswererUnavailable::HostHandover);
    let mut refusal = serde_json::json!({
        "type":"response",
        "command":command["type"].as_str().unwrap_or_default(),
        "success":false,
        "error":RPC_ERROR_PROMPT_ANSWERER_REQUIRED,
        "errorCode":RPC_ERROR_PROMPT_ANSWERER_REQUIRED,
        "errorData":{
            "reason": if handover { "host_handover" } else { "not_answerer" },
            "detail": if handover {
                "the host reopened this run after a handover, so no client holds its key"
            } else {
                "only this run's designated answerer answers its prompts"
            },
            "action": if handover {
                "close_session and open_session again to take a new answerKey"
            } else {
                "answer from the client that opened the run, or attach_session with its answerKey"
            },
        },
        "sessionId": session_id,
    });
    if let Some(id) = command
        .get("id")
        .filter(|id| id.is_string() || id.is_number())
    {
        refusal["id"] = id.clone();
    }
    refusal
}

fn base64_url(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// senpi#7572: an admitted answer reaches its run without the `answerKey` it carried, so the key never travels to a
/// worker process or into the session's own records. Every other command passes through untouched.
pub fn without_answer_key(command: &serde_json::Value) -> std::borrow::Cow<'_, serde_json::Value> {
    let gated = matches!(
        command["type"].as_str(),
        Some("extension_ui_response" | "extension_ui_progress")
    );
    if !gated || command.get("answerKey").is_none() {
        return std::borrow::Cow::Borrowed(command);
    }
    let mut stripped = command.clone();
    if let Some(object) = stripped.as_object_mut() {
        object.remove("answerKey");
    }
    std::borrow::Cow::Owned(stripped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_admitted_answer_loses_its_answer_key_and_other_commands_pass_untouched() {
        let answer = serde_json::json!({"type":"extension_ui_response","id":"r","answerKey":"k","value":"yes"});
        assert_eq!(
            super::without_answer_key(&answer).into_owned(),
            serde_json::json!({"type":"extension_ui_response","id":"r","value":"yes"})
        );
        let attach = serde_json::json!({"type":"attach_session","answerKey":"k"});
        assert!(matches!(
            super::without_answer_key(&attach),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    /// senpi#7572 (7572-prompt-answerer.test.ts): only the opener answers; another connection needs the key.
    #[tokio::test]
    async fn answerer_gate_refuses_other_connections_and_their_answers_stay_pending() {
        let answerers = PromptAnswerers::default();
        let key = answerers
            .open("run-1", Some("opener"), true)
            .expect("a key");
        assert!(!key.is_empty());
        assert!(answerers.admits("run-1", Some("opener"), true, None));
        assert!(!answerers.admits("run-1", Some("intruder"), true, None));
        assert!(!answerers.admits("run-1", Some("intruder"), true, Some("not-the-key")));
        assert!(answerers.admits("run-1", Some("intruder"), true, Some(&key)));
        assert!(answerers.present("run-1", Some("intruder"), Some(&key), true));
        assert!(answerers.is_answerer("run-1", Some("intruder"), true));
        assert!(
            answerers.answerer_attached("run-1", [Some("nobody"), Some("intruder")].into_iter(),)
        );
        assert!(!answerers.answerer_attached("run-1", [Some("nobody")].into_iter(),));
    }

    #[test]
    fn only_the_designated_answerer_or_the_key_admits_an_answer() {
        let answerers = PromptAnswerers::default();
        assert!(answerers.admits("s", Some("anyone"), false, None));
        let key = answerers.open("s", Some("opener"), true).expect("key");
        assert!(answerers.is_answerer("s", Some("opener"), true));
        assert!(!answerers.is_answerer("s", Some("opener"), false));
        assert!(!answerers.is_answerer("s", Some("other"), true));
        assert!(!answerers.admits("s", Some("other"), true, None));
        assert!(answerers.admits("s", Some("other"), true, Some(&key)));
        assert!(!answerers.admits("s", Some("other"), true, Some("wrong")));
        assert!(answerers.present("s", Some("other"), Some(&key), true));
        assert!(answerers.is_answerer("s", Some("other"), true));
        assert_eq!(answerers.forget_connection("opener"), vec!["s"]);
        assert!(!answerers.is_answerer("s", Some("opener"), true));
        // The key goes only to the reply of the open that minted it, once.
        assert_eq!(answerers.take_minted("s", Some("other")), None);
        assert_eq!(
            answerers.take_minted("s", Some("opener")).as_deref(),
            Some(key.as_str())
        );
        assert_eq!(answerers.take_minted("s", Some("opener")), None);
    }

    /// senpi#7572 review: a minted key is never left for a later attacher - not after the open failed, not after
    /// the host's own handover reopen.
    #[test]
    fn a_minted_key_is_dropped_when_its_open_never_answers() {
        let answerers = PromptAnswerers::default();
        answerers.open("s", Some("opener"), true).expect("key");
        answerers.discard_minted("s");
        assert!(!answerers.has_minted("s"));
        assert_eq!(answerers.take_minted("s", Some("opener")), None);
        answerers.open("h", None, true).expect("key");
        answerers.open_after_handover("h");
        assert!(!answerers.has_minted("h"));
        assert_eq!(answerers.take_minted("h", None), None);
    }

    /// The refusal echoes the answer frame's own id, string or number.
    #[test]
    fn a_refused_answer_is_acknowledged_under_its_own_id() {
        for id in [serde_json::json!("frame-1"), serde_json::json!(7)] {
            let refusal = answerer_refusal(
                &serde_json::json!({"type":"extension_ui_response","id":id}),
                "s",
                None,
            );
            assert_eq!(refusal["id"], id);
            assert_eq!(refusal["errorCode"], RPC_ERROR_PROMPT_ANSWERER_REQUIRED);
            assert_eq!(refusal["errorData"]["reason"], "not_answerer");
        }
        let handover = answerer_refusal(
            &serde_json::json!({"type":"extension_ui_progress"}),
            "s",
            Some(AnswererUnavailable::HostHandover),
        );
        assert!(handover.get("id").is_none());
        assert_eq!(handover["command"], "extension_ui_progress");
        assert_eq!(handover["errorData"]["reason"], "host_handover");
    }

    #[test]
    fn a_run_reopened_after_a_handover_has_no_answerer() {
        let answerers = PromptAnswerers::default();
        answerers.open_after_handover("s");
        assert_eq!(
            answerers.unavailable("s"),
            Some(AnswererUnavailable::HostHandover)
        );
        assert!(!answerers.admits("s", Some("anyone"), true, Some("anything")));
        answerers.forget_session("s");
        assert!(!answerers.tracks("s"));
        assert!(answerers.admits("s", Some("anyone"), false, None));
    }

    #[test]
    fn a_run_that_did_not_ask_takes_any_answer_and_mints_nothing() {
        let answerers = PromptAnswerers::default();
        assert_eq!(
            answerers.open("s", Some("opener"), DESIGNATED_ANSWERER_BY_DEFAULT),
            None
        );
        assert!(!answerers.tracks("s"));
        assert!(!answerers.has_minted("s"));
    }
}
