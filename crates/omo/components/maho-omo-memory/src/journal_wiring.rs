use crate::journal_residency::JournalResidency;
use memory_core::journal::{
    entries::{ProjectedReasoning, ProjectedToolCall, TranscriptProjection},
    store::{AppendResult, JournalError, TranscriptJournal},
};
use serde_json::Value;
use std::{collections::BTreeMap, path::PathBuf};
fn message(entry: &Value) -> Option<(&str, &str, &Value)> {
    if entry.get("type")?.as_str()? != "message" {
        return None;
    }
    let id = entry.get("id")?.as_str()?;
    let body = entry.get("message")?;
    if !body.is_object() {
        return None;
    }
    Some((id, body.get("role")?.as_str()?, body))
}
fn text_blocks(content: Option<&Value>) -> Vec<String> {
    content
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
        .collect()
}
const EXCLUDED_CUSTOM_TYPES: [&str; 3] = [
    "omo-kibitzer:recall",
    "omo-memorian:recall",
    "omo-senpi:memory-notice",
];
fn is_hidden_memory_message(body: &Value) -> bool {
    body.get("role").and_then(Value::as_str) == Some("custom")
        && body
            .get("customType")
            .and_then(Value::as_str)
            .is_some_and(|kind| EXCLUDED_CUSTOM_TYPES.contains(&kind))
}
/// Projects messages handed over newest first, so a reader needs only one of them at a time.
#[derive(Default)]
struct ProjectionBuilder {
    /// Text and success of each tool call's newest result.
    results: BTreeMap<String, (String, bool)>,
    newest_first: Vec<TranscriptProjection>,
}
impl ProjectionBuilder {
    fn push(&mut self, entry: &Value) {
        let Some((id, role, body)) = message(entry) else {
            return;
        };
        let content = body.get("content");
        if role == "toolResult" {
            if let Some(call_id) = body.get("toolCallId").and_then(Value::as_str) {
                self.results.entry(call_id.to_owned()).or_insert_with(|| {
                    (
                        text_blocks(content).join("\n"),
                        body.get("isError") != Some(&Value::Bool(true)),
                    )
                });
            }
            return;
        }
        if is_hidden_memory_message(body) {
            return;
        }
        if role == "user" {
            self.newest_first.push(TranscriptProjection::User {
                message_id: id.into(),
                text: content
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| text_blocks(content).join("\n")),
            });
            return;
        }
        if role != "assistant" {
            return;
        }
        // The error row follows its message, so newest first it comes before it.
        if let Some(error) = body
            .get("errorMessage")
            .and_then(Value::as_str)
            .filter(|error| !error.trim().is_empty())
        {
            self.newest_first.push(TranscriptProjection::Error {
                message_id: id.into(),
                text: error.into(),
            });
        }
        let texts = content
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .map(|text| vec![text.to_owned()])
            .unwrap_or_else(|| text_blocks(content));
        let mut reasoning = Vec::new();
        let mut tools = Vec::new();
        for block in content.and_then(Value::as_array).into_iter().flatten() {
            match block.get("type").and_then(Value::as_str) {
                Some("thinking") => {
                    if block.get("redacted") == Some(&Value::Bool(true)) {
                        reasoning.push(ProjectedReasoning::redacted());
                    } else if let Some(text) = block.get("thinking").and_then(Value::as_str) {
                        reasoning.push(ProjectedReasoning::Text(text.into()));
                    }
                }
                Some("toolCall") => {
                    let Some(call_id) = block.get("id").and_then(Value::as_str) else {
                        continue;
                    };
                    tools.push(ProjectedToolCall {
                        call_id: call_id.into(),
                        name: block.get("name").and_then(Value::as_str).map(str::to_owned),
                        args_text: block.get("arguments").map(|value| {
                            value
                                .as_str()
                                .map(str::to_owned)
                                .unwrap_or_else(|| value.to_string())
                        }),
                        result_text: None,
                        result_ok: None,
                    });
                }
                _ => {}
            }
        }
        self.newest_first.push(TranscriptProjection::Assistant {
            message_id: id.into(),
            text_blocks: texts,
            reasoning_blocks: reasoning,
            tool_calls: tools,
        });
    }

    /// The projections oldest first, each tool call joined with its newest result on the branch,
    /// wherever that result stands.
    fn finish(self) -> Vec<TranscriptProjection> {
        let Self {
            results,
            newest_first: mut projections,
        } = self;
        projections.reverse();
        for projection in &mut projections {
            let TranscriptProjection::Assistant { tool_calls, .. } = projection else {
                continue;
            };
            for call in tool_calls {
                if let Some((text, ok)) = results.get(&call.call_id) {
                    call.result_text = Some(text.clone());
                    call.result_ok = Some(*ok);
                }
            }
        }
        projections
    }
}
pub fn project_session_entries(entries: &[Value]) -> Vec<TranscriptProjection> {
    let mut builder = ProjectionBuilder::default();
    for entry in entries.iter().rev() {
        builder.push(entry);
    }
    builder.finish()
}
/// What a journal reconcile reads of a session's branch.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BranchConversation {
    has_entries: bool,
    /// `None` when the messages were not read: such a branch journals nothing, unlike one that was
    /// read and has none.
    projections: Option<Vec<TranscriptProjection>>,
}
impl BranchConversation {
    /// The conversation of the session's branch.
    // PERF-DIVERGENCE(omo journal-wiring.ts): upstream reads the live branch objects; the port copied
    // every branch entry (tool details, images and bookkeeping included) on each settle. This
    // materializes one user, assistant or tool-result message at a time and keeps only its text.
    pub fn read(session: &dyn maho_ext_api::SessionManager) -> Self {
        let has_entries = std::cell::Cell::new(false);
        let mut builder = ProjectionBuilder::default();
        session.for_each_branch_entry_rev_where(
            &|data| {
                has_entries.set(true);
                data.get("type").and_then(Value::as_str) == Some("message")
                    && matches!(
                        data.pointer("/message/role").and_then(Value::as_str),
                        Some("user" | "assistant" | "toolResult")
                    )
            },
            &mut |entry| {
                builder.push(&entry.data);
                std::ops::ControlFlow::Continue(())
            },
        );
        Self {
            has_entries: has_entries.get(),
            projections: Some(builder.finish()),
        }
    }
    /// Only whether the branch has entries, for a session whose messages are not journaled.
    pub fn unread(session: &dyn maho_ext_api::SessionManager) -> Self {
        Self {
            has_entries: session.get_branch_tail(0, &mut |_| true).0 > 0,
            projections: None,
        }
    }
    /// Whether the branch has no entry at all, not even one that is no message.
    pub fn is_empty(&self) -> bool {
        !self.has_entries
    }
}
impl<T: AsRef<[Value]> + ?Sized> From<&T> for BranchConversation {
    /// A whole branch.
    fn from(entries: &T) -> Self {
        let entries = entries.as_ref();
        Self {
            has_entries: !entries.is_empty(),
            projections: Some(project_session_entries(entries)),
        }
    }
}
pub struct MemoryJournalWiring {
    residency: JournalResidency,
}
pub type JournalWarning = std::sync::Arc<dyn Fn(&str, &JournalError) + Send + Sync>;
impl MemoryJournalWiring {
    pub fn new(transcripts: PathBuf) -> Self {
        Self {
            residency: JournalResidency::new(transcripts),
        }
    }
    pub fn journal_for(&mut self, session_id: &str) -> &TranscriptJournal {
        self.journal_for_at(session_id, memory_core::support::time::now_millis())
    }
    pub fn journal_for_at(&mut self, session_id: &str, now: i64) -> &TranscriptJournal {
        self.residency.journal_for(session_id, now)
    }
    /// Drops the session's cached transcript; its journal on disk is kept.
    pub fn release(&mut self, session_id: &str) {
        self.residency.release(session_id);
    }
    #[cfg(test)]
    pub(crate) fn is_resident(&self, session_id: &str) -> bool {
        self.residency.resident.contains_key(session_id)
    }
    /// `reconcileSession(eventCtx, signal)`: an aborted observer never starts or publishes a reconcile.
    /// Cross-lane dependency: memory-core's `TranscriptJournal::reconcile` taking the signal into its
    /// locked section (upstream `reconcile(messages, signal)`); until it lands the abort is honoured at
    /// the entry and exit of this call.
    pub fn reconcile_session_with_signal(
        &mut self,
        session_id: Option<&str>,
        conversation: impl Into<BranchConversation>,
        signal: Option<&maho_ext_api::AbortSignal>,
        warn: impl FnOnce(&str, &JournalError),
    ) -> Result<AppendResult, JournalError> {
        // The abort is honoured before and while the journal lock is awaited, not only at entry; an
        // aborted reconcile reports nothing appended and never warns.
        let cancel = signal.map(|signal| move || signal.is_aborted());
        match self.reconcile_session_with_cancel(
            session_id,
            &conversation.into(),
            cancel.as_ref().map(|cancel| cancel as &dyn Fn() -> bool),
            warn,
        ) {
            Err(JournalError::Aborted) => Ok(AppendResult {
                appended: 0,
                skipped: 0,
            }),
            result => result,
        }
    }
    pub fn reconcile_session(
        &mut self,
        session_id: Option<&str>,
        conversation: impl Into<BranchConversation>,
        warn: impl FnOnce(&str, &JournalError),
    ) -> Result<AppendResult, JournalError> {
        self.reconcile_session_with_cancel(session_id, &conversation.into(), None, warn)
    }
    fn reconcile_session_with_cancel(
        &mut self,
        session_id: Option<&str>,
        conversation: &BranchConversation,
        cancel: Option<&dyn Fn() -> bool>,
        warn: impl FnOnce(&str, &JournalError),
    ) -> Result<AppendResult, JournalError> {
        if cancel.is_some_and(|cancel| cancel()) {
            return Err(JournalError::Aborted);
        }
        let (Some(id), Some(projections)) = (
            session_id.filter(|id| !id.is_empty()),
            conversation.projections.as_deref(),
        ) else {
            return Ok(AppendResult {
                appended: 0,
                skipped: 0,
            });
        };
        match self
            .journal_for(id)
            .reconcile_with_cancel(projections, cancel)
        {
            Err(error)
                if matches!(&error, JournalError::LockTimeout(_))
                    || matches!(&error,JournalError::Io(error) if error.kind()==std::io::ErrorKind::AlreadyExists) =>
            {
                warn(id, &error);
                Ok(AppendResult {
                    appended: 0,
                    skipped: 0,
                })
            }
            result => result,
        }
    }
    pub fn register(
        wiring: std::sync::Arc<std::sync::Mutex<Self>>,
        api: &mut maho_ext_api::ExtensionApi,
        warn: JournalWarning,
    ) {
        for event in [
            maho_ext_api::EventKind::SessionStart,
            maho_ext_api::EventKind::AgentSettled,
        ] {
            let wiring = wiring.clone();
            let warn = warn.clone();
            api.on(
                event,
                std::sync::Arc::new(move |_, context| {
                    let conversation = BranchConversation::read(context.session_manager.as_ref());
                    let result = wiring
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .reconcile_session(
                            Some(context.session_manager.session_id()),
                            conversation,
                            |id, error| warn(id, error),
                        );
                    Box::pin(async move {
                        result
                            .map(|_| maho_ext_api::EventResult::None)
                            .map_err(|error| maho_ext_api::ExtensionFailure::new(error.to_string()))
                    })
                }),
            );
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn block_user_and_split_assistant_text_are_preserved() {
        let values = project_session_entries(&[
            serde_json::json!({"type":"message","id":"u","message":{"role":"user","content":[{"type":"text","text":"one"},{"type":"image"},{"type":"text","text":"two"}]}}),
            serde_json::json!({"type":"message","id":"a","message":{"role":"assistant","content":[{"type":"text","text":"alpha"},{"type":"text","text":"beta"}]}}),
        ]);
        let TranscriptProjection::User { text, .. } = &values[0] else {
            panic!("user")
        };
        assert_eq!(text, "one\ntwo");
        let TranscriptProjection::Assistant { text_blocks, .. } = &values[1] else {
            panic!("assistant")
        };
        assert_eq!(text_blocks.as_slice(), ["alpha", "beta"]);
    }
    #[test]
    fn visible_and_redacted_reasoning_preserve_order() {
        let values = project_session_entries(&[
            serde_json::json!({"type":"message","id":"a","message":{"role":"assistant","content":[{"type":"thinking","thinking":"visible"},{"type":"thinking","redacted":true},{"type":"text","text":"answer"}]}}),
        ]);
        let TranscriptProjection::Assistant {
            reasoning_blocks, ..
        } = &values[0]
        else {
            panic!("assistant")
        };
        assert_eq!(
            reasoning_blocks.as_slice(),
            [
                ProjectedReasoning::Text("visible".into()),
                ProjectedReasoning::redacted()
            ]
        );
    }
    #[test]
    fn assistant_error_remains_journal_projection() {
        let values = project_session_entries(&[
            serde_json::json!({"type":"message","id":"a","message":{"role":"assistant","content":"partial","errorMessage":"aborted"}}),
        ]);
        assert_eq!(values.len(), 2);
        let TranscriptProjection::Error { text, .. } = &values[1] else {
            panic!("error")
        };
        assert_eq!(text, "aborted");
    }
    #[test]
    fn native_journal_registers_only_start_and_settled() {
        let mut api = maho_ext_api::ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("memory", Default::default(), Default::default()),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        MemoryJournalWiring::register(
            std::sync::Arc::new(std::sync::Mutex::new(MemoryJournalWiring::new(
                Default::default(),
            ))),
            &mut api,
            std::sync::Arc::new(|_, _| {}),
        );
        assert_eq!(api.registered.handlers.len(), 2);
        assert!(
            api.registered
                .handlers
                .contains_key(&maho_ext_api::EventKind::SessionStart)
        );
        assert!(
            api.registered
                .handlers
                .contains_key(&maho_ext_api::EventKind::AgentSettled)
        );
    }
    #[test]
    fn three_completed_turns_advance_three_steps() {
        let root = tempfile::tempdir().unwrap();
        let mut values = vec![];
        for index in 0..3 {
            values.push(serde_json::json!({"type":"message","id":format!("u{index}"),"message":{"role":"user","content":"question"}}));
            values.push(serde_json::json!({"type":"message","id":format!("a{index}"),"message":{"role":"assistant","content":"answer"}}));
        }
        let mut wiring = MemoryJournalWiring::new(root.path().into());
        wiring
            .reconcile_session(Some("session"), &values, |_, _| panic!("warn"))
            .unwrap();
        assert_eq!(
            wiring
                .journal_for("session")
                .get_state()
                .unwrap()
                .total_completed_steps,
            3
        );
    }
    #[test]
    fn crash_partial_branch_appends_only_missing_rows() {
        let root = tempfile::tempdir().unwrap();
        let values = entries();
        let mut wiring = MemoryJournalWiring::new(root.path().into());
        wiring
            .reconcile_session(Some("session"), &values[..1], |_, _| panic!("warn"))
            .unwrap();
        let result = MemoryJournalWiring::new(root.path().into())
            .reconcile_session(Some("session"), &values, |_, _| panic!("warn"))
            .unwrap();
        assert_eq!(result.appended, 3);
        assert_eq!(result.skipped, 1);
    }
    #[test]
    fn a_contended_journal_lock_degrades_to_a_noop_and_warns_instead_of_failing() {
        // Given: the session's journal lock is held by a live foreign owner past the wait budget.
        let root = tempfile::tempdir().unwrap();
        let mut wiring = MemoryJournalWiring::new(root.path().into());
        let mut options = memory_core::journal::store::TranscriptJournalOptions::new(
            root.path().join("session-contended"),
        );
        options.lock = Some(std::sync::Arc::new(
            |path: &std::path::Path,
             _: &mut dyn FnMut() -> Result<(), JournalError>,
             _: Option<&dyn Fn() -> bool>| {
                Err(JournalError::LockTimeout(
                    memory_core::journal::lock::JournalLockTimeoutError::new(path),
                ))
            },
        ));
        wiring.residency.journal_for("session-contended", 0);
        wiring.residency.resident.insert(
            "session-contended".to_string(),
            crate::journal_residency::Resident {
                journal: TranscriptJournal::new(options),
                last_used_at: 0,
            },
        );
        let mut warnings = Vec::new();
        // When
        let result = wiring
            .reconcile_session(Some("session-contended"), &entries(), |id, error| {
                warnings.push((id.to_owned(), matches!(error, JournalError::LockTimeout(_))))
            })
            .unwrap();
        // Then
        assert_eq!(
            result,
            AppendResult {
                appended: 0,
                skipped: 0
            }
        );
        assert_eq!(warnings, [("session-contended".to_owned(), true)]);
    }
    #[test]
    fn empty_session_never_creates_journal() {
        let root = tempfile::tempdir().unwrap();
        let mut wiring = MemoryJournalWiring::new(root.path().join("absent"));
        assert_eq!(
            wiring
                .reconcile_session(Some(""), &entries(), |_, _| panic!("warn"))
                .unwrap()
                .appended,
            0
        );
        assert!(!root.path().join("absent").exists());
    }
    fn entries() -> Vec<Value> {
        vec![
            serde_json::json!({"type":"message","id":"u1","message":{"role":"user","content":"question"}}),
            serde_json::json!({"type":"message","id":"a1","message":{"role":"assistant","content":[{"type":"text","text":"answer"},{"type":"thinking","redacted":true},{"type":"toolCall","id":"call1","name":"read","arguments":{"path":"/tmp/x"}}]}}),
            serde_json::json!({"type":"message","id":"tr1","message":{"role":"toolResult","toolCallId":"call1","content":[{"type":"text","text":"file body"}],"isError":true}}),
        ]
    }
    #[test]
    fn projection_joins_tool_result_and_redacts_reasoning() {
        let values = project_session_entries(&entries());
        assert_eq!(values.len(), 2);
        let TranscriptProjection::Assistant {
            reasoning_blocks,
            tool_calls,
            ..
        } = &values[1]
        else {
            panic!("assistant")
        };
        assert_eq!(
            reasoning_blocks.as_slice(),
            [ProjectedReasoning::redacted()]
        );
        assert_eq!(
            tool_calls[0].args_text.as_deref(),
            Some("{\"path\":\"/tmp/x\"}")
        );
        assert_eq!(tool_calls[0].result_text.as_deref(), Some("file body"));
        assert_eq!(tool_calls[0].result_ok, Some(false));
    }
    /// A host that hands out one branch entry at a time and counts them; a whole copy fails.
    struct OneAtATime(Vec<Value>, std::sync::atomic::AtomicUsize);
    impl maho_ext_api::ToolSessionManager for OneAtATime {
        fn session_id(&self) -> &str {
            "session"
        }
        fn session_file(&self) -> Option<&std::path::Path> {
            None
        }
    }
    impl maho_ext_api::SessionManager for OneAtATime {
        fn get_entries(&self) -> Vec<maho_ext_api::SessionEntry> {
            panic!("copied the whole history")
        }
        fn get_branch(&self) -> Vec<maho_ext_api::SessionEntry> {
            panic!("copied the whole branch")
        }
        fn for_each_branch_entry_rev_where(
            &self,
            keep: &maho_ext_api::SessionEntryFilter<'_>,
            visit: &mut dyn FnMut(maho_ext_api::SessionEntry) -> std::ops::ControlFlow<()>,
        ) {
            for data in self.0.iter().rev().filter(|data| keep(data)) {
                self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let entry = maho_ext_api::SessionEntry {
                    id: data["id"].as_str().unwrap_or_default().to_owned(),
                    parent_id: None,
                    timestamp: String::new(),
                    kind: data["type"].as_str().unwrap_or_default().to_owned(),
                    data: data.clone(),
                };
                if visit(entry).is_break() {
                    return;
                }
            }
        }
        fn get_leaf_id(&self) -> Option<String> {
            None
        }
        fn get_session_name(&self) -> Option<String> {
            None
        }
    }
    #[test]
    fn a_branch_read_one_message_at_a_time_projects_the_whole_branch() {
        let mut values = entries();
        values.extend([
            serde_json::json!({"type":"custom","id":"c1","customType":"note","data":{"text":"x"}}),
            serde_json::json!({"type":"message","id":"h1","message":{"role":"custom","customType":"other","content":"x"}}),
            // The call id is used again: every call with it is joined with the newest result.
            serde_json::json!({"type":"message","id":"tr2","message":{"role":"toolResult","toolCallId":"call1","content":[{"type":"text","text":"newer"}]}}),
            serde_json::json!({"type":"message","id":"a2","message":{"role":"assistant","content":[{"type":"toolCall","id":"call1","name":"read"}],"errorMessage":"aborted"}}),
        ]);
        let session = OneAtATime(values, Default::default());
        let read = BranchConversation::read(&session);
        assert_eq!(read, BranchConversation::from(&session.0));
        // The user message, both assistant messages and both results; no bookkeeping entry.
        assert_eq!(session.1.load(std::sync::atomic::Ordering::Relaxed), 5);
        let projections = read.projections.as_deref().unwrap();
        let rows: Vec<&str> = projections
            .iter()
            .map(|projection| match projection {
                TranscriptProjection::User { message_id, .. }
                | TranscriptProjection::Assistant { message_id, .. }
                | TranscriptProjection::Error { message_id, .. } => message_id.as_str(),
            })
            .collect();
        assert_eq!(rows, ["u1", "a1", "a2", "a2"]);
        for index in [1, 2] {
            let TranscriptProjection::Assistant { tool_calls, .. } = &projections[index] else {
                panic!("assistant")
            };
            assert_eq!(tool_calls[0].result_text.as_deref(), Some("newer"));
            assert_eq!(tool_calls[0].result_ok, Some(true));
        }
        assert!(matches!(
            &projections[3],
            TranscriptProjection::Error { text, .. } if text == "aborted"
        ));
    }
    #[test]
    fn a_branch_without_messages_is_not_an_empty_branch() {
        let bookkeeping = OneAtATime(
            vec![serde_json::json!({"type":"custom","id":"c1","customType":"note"})],
            Default::default(),
        );
        let read = BranchConversation::read(&bookkeeping);
        assert!(!read.is_empty());
        assert_eq!(read.projections, Some(Vec::new()));
        assert!(BranchConversation::read(&OneAtATime(Vec::new(), Default::default())).is_empty());
    }
    #[test]
    fn real_journal_restart_reconciles_once() {
        let dir = tempfile::tempdir().unwrap();
        let values = entries();
        let mut before = MemoryJournalWiring::new(dir.path().into());
        let first = before
            .reconcile_session(Some("session"), &values, |_, _| panic!("warning"))
            .unwrap();
        assert_eq!(first.appended, 4);
        let mut after = MemoryJournalWiring::new(dir.path().into());
        let second = after
            .reconcile_session(Some("session"), &values, |_, _| panic!("warning"))
            .unwrap();
        assert_eq!(
            second,
            AppendResult {
                appended: 0,
                skipped: 4
            }
        );
        assert_eq!(
            after
                .journal_for("session")
                .get_state()
                .unwrap()
                .total_completed_steps,
            1
        );
    }
    #[test]
    fn malformed_entries_and_missing_session_are_noop() {
        let values = [
            Value::Null,
            serde_json::json!({"type":"compaction"}),
            serde_json::json!({"type":"message","id":"x","message":{"role":"custom","content":"hidden"}}),
        ];
        assert!(project_session_entries(&values).is_empty());
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            MemoryJournalWiring::new(dir.path().join("absent"))
                .reconcile_session(None, &entries(), |_, _| panic!("warn"))
                .unwrap()
                .appended,
            0
        );
        assert!(!dir.path().join("absent").exists());
    }
    #[test]
    fn memory_owned_custom_channels_are_excluded_but_foreign_custom_is_ignored() {
        let values = project_session_entries(&[
            serde_json::json!({"type":"message","id":"hidden","message":{"role":"custom","customType":"omo-kibitzer:recall","content":"secret"}}),
            serde_json::json!({"type":"message","id":"foreign","message":{"role":"custom","customType":"other:notice","content":"foreign"}}),
            serde_json::json!({"type":"message","id":"answer","message":{"role":"assistant","content":"answer"}}),
        ]);
        assert_eq!(values.len(), 1);
        assert!(
            matches!(&values[0],TranscriptProjection::Assistant{message_id,..} if message_id=="answer")
        );
    }
    #[test]
    fn tool_only_assistant_adds_no_step() {
        let dir = tempfile::tempdir().unwrap();
        let values = [
            serde_json::json!({"type":"message","id":"a1","message":{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"read"}]}}),
        ];
        let mut wiring = MemoryJournalWiring::new(dir.path().into());
        assert_eq!(
            wiring
                .reconcile_session(Some("session"), &values, |_, _| panic!("warn"))
                .unwrap()
                .appended,
            1
        );
        assert_eq!(
            wiring
                .journal_for("session")
                .get_state()
                .unwrap()
                .total_completed_steps,
            0
        );
    }
    #[test]
    fn an_aborted_observer_never_touches_the_journal() {
        let dir = tempfile::tempdir().unwrap();
        let signal = maho_ext_api::AbortSignal::default();
        signal.abort();
        let mut wiring = MemoryJournalWiring::new(dir.path().join("absent"));
        assert_eq!(
            wiring
                .reconcile_session_with_signal(
                    Some("session"),
                    &entries(),
                    Some(&signal),
                    |_, _| panic!("warn")
                )
                .unwrap()
                .appended,
            0
        );
        assert!(!dir.path().join("absent").exists());
    }
}
