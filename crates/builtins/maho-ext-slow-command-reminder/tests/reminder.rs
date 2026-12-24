//! Port of senpi `test/suite/slow-command-reminder.test.ts`.
use maho_ext_api::*;
use maho_ext_slow_command_reminder::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Capture(Mutex<Vec<(CustomMessage, SendMessageOptions)>>, AtomicBool);
impl ExtensionActions for Capture {
    fn send_message(
        &self,
        message: CustomMessage,
        options: SendMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        if self.1.load(Ordering::SeqCst) {
            return Err("send refused".into());
        }
        self.0.lock().expect("capture").push((message, options));
        Ok(())
    }
    fn send_user_message(
        &self,
        _: UserMessageContent,
        _: SendUserMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        Err("unexpected user message".into())
    }
    fn append_entry(&self, _: &str, _: Option<serde_json::Value>) -> Result<(), ExtensionFailure> {
        Err("unexpected entry".into())
    }
    fn get_all_tools(&self) -> Result<Vec<ToolInfo>, ExtensionFailure> {
        Ok(Vec::new())
    }
}

fn api_with_capture() -> (ExtensionApi, Arc<Capture>) {
    let capture = Arc::new(Capture::default());
    let runtime = ExtensionRuntime::default();
    runtime.bind(capture.clone());
    let api = ExtensionApi::new(
        LoadedExtension::new(
            "slow-command-reminder",
            "/tmp".into(),
            SourceInfo::default(),
        ),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        runtime,
    );
    (api, capture)
}

struct Harness {
    state: Mutex<SlowCommandReminder>,
    api: ExtensionApi,
    capture: Arc<Capture>,
    base: Instant,
    calls: u64,
}

impl Harness {
    fn new() -> Self {
        let (api, capture) = api_with_capture();
        Self {
            state: Mutex::default(),
            api,
            capture,
            base: Instant::now(),
            calls: 0,
        }
    }

    /// Runs one tool call for `ms`, starting at `elapsed_ms` from the harness origin.
    fn run(&mut self, tool_name: &str, ms: u64, model_id: Option<&str>, at_ms: u64) -> bool {
        self.calls += 1;
        let id = format!("call-{}", self.calls);
        let start = self.base + Duration::from_millis(at_ms);
        let end = start + Duration::from_millis(ms);
        self.state
            .lock()
            .expect("state")
            .tool_started(&id, tool_name, start);
        finish_tool(&self.state, &self.api, &id, model_id, end).expect("finish tool")
    }

    fn sent(&self) -> Vec<(String, bool, Option<DeliverAs>, bool)> {
        self.capture
            .0
            .lock()
            .expect("capture")
            .iter()
            .map(|(message, options)| {
                (
                    message.custom_type.clone(),
                    message.display,
                    options.deliver_as,
                    options.trigger_turn,
                )
            })
            .collect()
    }
}

const OPUS_56: Option<&str> = Some("claude-opus-5-6");

#[test]
fn steers_one_hidden_reminder_after_a_slow_command_call() {
    for tool_name in ["bash", "powershell", "eval"] {
        let mut harness = Harness::new();
        assert!(!harness.run(tool_name, SLOW_COMMAND_MS, OPUS_56, 0));
        assert!(harness.sent().is_empty());
        assert!(harness.run(tool_name, SLOW_COMMAND_MS + 1, OPUS_56, 0));
        assert_eq!(
            harness.sent(),
            vec![(
                SLOW_COMMAND_REMINDER_CUSTOM_TYPE.to_owned(),
                false,
                Some(DeliverAs::Steer),
                false,
            )]
        );
    }
}

#[test]
fn reminder_content_matches_upstream_verbatim() {
    let mut harness = Harness::new();
    assert!(harness.run("bash", SLOW_COMMAND_MS + 1, OPUS_56, 0));
    let messages = harness.capture.0.lock().expect("capture");
    assert_eq!(
        messages[0].0.content,
        vec![ToolContent::text(SLOW_COMMAND_REMINDER)]
    );
    assert_eq!(
        SLOW_COMMAND_REMINDER,
        "<system-reminder>\nOne of your commands was slow. From now on, make slow commands finish sooner. Still run every test and check you normally would, just as often, including the slow ones. Split slow commands, such as test suites, into parts that don't depend on each other and run them at the same time in one tool call. When you write a script to check or measure something, make it finish in about a minute, unless you need a longer run to get a reliable answer. Don't save time in a way that could overload the computer, damage the user's project, or make the results less reliable. Before deleting something you didn't create, look at what it contains, and ask first if it holds anything the user didn't mention. Still ask for authorization when you normally would, and keep working if the user asked you to.\n</system-reminder>"
    );
}

#[test]
fn repeats_at_most_once_a_minute_and_starts_over_with_a_new_session() {
    let mut harness = Harness::new();
    assert!(harness.run("bash", SLOW_COMMAND_MS + 1, OPUS_56, 0));
    assert!(!harness.run("bash", SLOW_COMMAND_MS + 1, OPUS_56, SLOW_COMMAND_MS + 1));
    assert_eq!(harness.sent().len(), 1);
    // A minute-long command ends well after the interval since the first reminder.
    let third = 2 * (SLOW_COMMAND_MS + 1);
    assert!(harness.run("bash", SLOW_COMMAND_REMINDER_INTERVAL_MS, OPUS_56, third));
    assert_eq!(harness.sent().len(), 2);
    harness.state.lock().expect("state").reset();
    assert!(harness.run(
        "bash",
        SLOW_COMMAND_MS + 1,
        OPUS_56,
        third + SLOW_COMMAND_REMINDER_INTERVAL_MS
    ));
    assert_eq!(harness.sent().len(), 3);
}

#[test]
fn a_refused_send_does_not_use_up_the_interval() {
    let mut harness = Harness::new();
    let end = harness.base + Duration::from_millis(SLOW_COMMAND_MS + 1);
    harness
        .state
        .lock()
        .expect("state")
        .tool_started("refused", "bash", harness.base);
    harness.capture.1.store(true, Ordering::SeqCst);
    assert!(finish_tool(&harness.state, &harness.api, "refused", OPUS_56, end).is_err());
    assert!(harness.sent().is_empty());
    harness.capture.1.store(false, Ordering::SeqCst);
    assert!(harness.run("bash", SLOW_COMMAND_MS + 1, OPUS_56, SLOW_COMMAND_MS + 1));
    assert_eq!(harness.sent().len(), 1);
}

#[test]
fn stays_quiet_for_other_models_and_non_command_tools() {
    for (model_id, tool_name) in [
        (Some("claude-opus-5-5"), "bash"),
        (Some("gpt-6.3-astra"), "bash"),
        (None, "bash"),
        (OPUS_56, "ask_user_question"),
        (OPUS_56, "task"),
    ] {
        let mut harness = Harness::new();
        assert!(
            !harness.run(tool_name, SLOW_COMMAND_MS * 10, model_id, 0),
            "{model_id:?} {tool_name}"
        );
        assert!(harness.sent().is_empty());
    }
}

#[test]
fn opus_56_matcher_matches_upstream_markers() {
    for id in [
        "claude-opus-5-6",
        "claude-opus-5.6",
        "Claude Opus 5.6",
        "anthropic/claude-opus-5-6-fast",
    ] {
        assert!(is_claude_opus56_model(id), "{id}");
    }
    for id in [
        "claude-opus-5-5",
        "claude-opus-5",
        "gpt-6.3-astra",
        "opus-5",
    ] {
        assert!(!is_claude_opus56_model(id), "{id}");
    }
}

#[test]
fn registration_hooks_session_start_and_tool_events() {
    let (mut api, _capture) = api_with_capture();
    SlowCommandReminderExtension.register(&mut api);
    assert_eq!(api.registered.handlers.len(), 3);
    for kind in [
        EventKind::SessionStart,
        EventKind::ToolExecutionStart,
        EventKind::ToolExecutionEnd,
    ] {
        assert_eq!(api.registered.handlers[&kind].len(), 1);
    }
}
