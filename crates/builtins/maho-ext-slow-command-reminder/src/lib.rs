//! Port of senpi `builtin/slow-command-reminder/index.ts` (senpi#9393).
//!
//! Claude Opus 5.6 can spend a long time in tests, builds and scripts. Its prompting guide
//! ("Speed up slow commands") sends this text after a command that took longer than 15 seconds,
//! at most once a minute, and leaves each copy in the history.
//! <https://platform.claude.com/docs/en/build-with-claude/prompt-engineering/prompting-claude-opus-5-6#slow-commands>

use maho_ext_api::{
    CustomMessage, DeliverAs, EventKind, EventResult, Extension, ExtensionApi, ExtensionEvent,
    ExtensionFailure, SendMessageOptions, ToolContent,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub const SLOW_COMMAND_REMINDER_CUSTOM_TYPE: &str = "slow-command:reminder";
pub const SLOW_COMMAND_MS: u64 = 15_000;
pub const SLOW_COMMAND_REMINDER_INTERVAL_MS: u64 = 60_000;

/// Tools that run commands or scripts; a command nested in an eval cell reports its own
/// execution events.
pub const COMMAND_TOOLS: &[&str] = &["bash", "powershell", "eval"];

pub const SLOW_COMMAND_REMINDER: &str = "<system-reminder>
One of your commands was slow. From now on, make slow commands finish sooner. Still run every test and check you normally would, just as often, including the slow ones. Split slow commands, such as test suites, into parts that don't depend on each other and run them at the same time in one tool call. When you write a script to check or measure something, make it finish in about a minute, unless you need a longer run to get a reliable answer. Don't save time in a way that could overload the computer, damage the user's project, or make the results less reliable. Before deleting something you didn't create, look at what it contains, and ask first if it holds anything the user didn't mention. Still ask for authorization when you normally would, and keep working if the user asked you to.
</system-reminder>";

pub const CLAUDE_OPUS_56_MARKERS: &[&str] = &["opus-5-6", "opus-5.6"];

/// matchers.ts `normalizeModelId`: lower-case and collapse each whitespace run into `-`.
pub fn normalize_model_id(model_id: &str) -> String {
    let lowered = model_id.to_lowercase();
    let mut normalized = String::with_capacity(lowered.len());
    let mut in_whitespace = false;
    for ch in lowered.chars() {
        if ch.is_whitespace() {
            if !in_whitespace {
                normalized.push('-');
                in_whitespace = true;
            }
        } else {
            normalized.push(ch);
            in_whitespace = false;
        }
    }
    normalized
}

/// matchers.ts `isClaudeOpus56Model`.
pub fn is_claude_opus56_model(model_id: &str) -> bool {
    let normalized = normalize_model_id(model_id);
    CLAUDE_OPUS_56_MARKERS
        .iter()
        .any(|marker| normalized.contains(marker))
}

/// The extension's timing state: start instants of in-flight command tools, and when the last
/// reminder was sent.
#[derive(Default)]
pub struct SlowCommandReminder {
    started_at: HashMap<String, Instant>,
    last_reminder_at: Option<Instant>,
}

impl SlowCommandReminder {
    pub fn reset(&mut self) {
        self.started_at.clear();
        self.last_reminder_at = None;
    }

    pub fn tool_started(&mut self, tool_call_id: &str, tool_name: &str, now: Instant) {
        if COMMAND_TOOLS.contains(&tool_name) {
            self.started_at.insert(tool_call_id.to_owned(), now);
        }
    }

    /// Records the end of a tool call and reports whether the reminder should be sent now.
    /// The interval clock advances only when this returns `true`.
    pub fn tool_finished(
        &mut self,
        tool_call_id: &str,
        model_id: Option<&str>,
        now: Instant,
    ) -> bool {
        let Some(started) = self.started_at.remove(tool_call_id) else {
            return false;
        };
        if now.saturating_duration_since(started) <= Duration::from_millis(SLOW_COMMAND_MS) {
            return false;
        }
        let Some(model_id) = model_id else {
            return false;
        };
        if !is_claude_opus56_model(model_id) {
            return false;
        }
        if let Some(last) = self.last_reminder_at
            && now.saturating_duration_since(last)
                < Duration::from_millis(SLOW_COMMAND_REMINDER_INTERVAL_MS)
        {
            return false;
        }
        self.last_reminder_at = Some(now);
        true
    }
}

pub fn send_slow_command_reminder(api: &ExtensionApi) -> Result<(), ExtensionFailure> {
    api.send_message(
        CustomMessage {
            custom_type: SLOW_COMMAND_REMINDER_CUSTOM_TYPE.into(),
            content: vec![ToolContent::text(SLOW_COMMAND_REMINDER)],
            display: false,
            details: None,
        },
        SendMessageOptions {
            trigger_turn: false,
            deliver_as: Some(DeliverAs::Steer),
        },
    )
}

/// One `tool_execution_end`: updates the state and steers the reminder when it is due.
///
/// The reminder is sent with the state unlocked, so a send that runs other handlers cannot deadlock. The interval
/// is claimed before the send, so two calls ending together steer one reminder, and given back when the send fails.
pub fn finish_tool(
    state: &Mutex<SlowCommandReminder>,
    api: &ExtensionApi,
    tool_call_id: &str,
    model_id: Option<&str>,
    now: Instant,
) -> Result<bool, ExtensionFailure> {
    let previous = {
        let mut state = lock_state(state)?;
        let previous = state.last_reminder_at;
        if !state.tool_finished(tool_call_id, model_id, now) {
            return Ok(false);
        }
        previous
    };
    if let Err(error) = send_slow_command_reminder(api) {
        lock_state(state)?.last_reminder_at = previous;
        return Err(error);
    }
    Ok(true)
}

fn lock_state(
    state: &Mutex<SlowCommandReminder>,
) -> Result<MutexGuard<'_, SlowCommandReminder>, ExtensionFailure> {
    state
        .lock()
        .map_err(|error| ExtensionFailure::new(error.to_string()))
}

pub struct SlowCommandReminderExtension;

impl Extension for SlowCommandReminderExtension {
    fn register(&self, api: &mut ExtensionApi) {
        let state = Arc::new(Mutex::new(SlowCommandReminder::default()));
        let actions = Arc::new(ExtensionApi::new(
            api.registered.clone(),
            api.profile.clone(),
            api.events.clone(),
            api.runtime.clone(),
        ));
        let start = Arc::clone(&state);
        api.on(
            EventKind::SessionStart,
            Arc::new(move |event, _ctx| {
                let state = Arc::clone(&start);
                Box::pin(async move {
                    if matches!(event, ExtensionEvent::SessionStart(_)) {
                        state
                            .lock()
                            .map_err(|error| ExtensionFailure::new(error.to_string()))?
                            .reset();
                    }
                    Ok(EventResult::None)
                })
            }),
        );
        let start = Arc::clone(&state);
        api.on(
            EventKind::ToolExecutionStart,
            Arc::new(move |event, _ctx| {
                let state = Arc::clone(&start);
                Box::pin(async move {
                    if let ExtensionEvent::ToolExecutionStart {
                        tool_call_id,
                        tool_name,
                        ..
                    } = event
                    {
                        state
                            .lock()
                            .map_err(|error| ExtensionFailure::new(error.to_string()))?
                            .tool_started(
                                tool_call_id.as_str(),
                                tool_name.as_str(),
                                Instant::now(),
                            );
                    }
                    Ok(EventResult::None)
                })
            }),
        );
        let end = Arc::clone(&state);
        api.on(
            EventKind::ToolExecutionEnd,
            Arc::new(move |event, ctx| {
                let state = Arc::clone(&end);
                let actions = Arc::clone(&actions);
                Box::pin(async move {
                    if let ExtensionEvent::ToolExecutionEnd { tool_call_id, .. } = event {
                        let model_id = ctx.model.as_ref().map(|model| model.id.as_str());
                        finish_tool(
                            &state,
                            &actions,
                            tool_call_id.as_str(),
                            model_id,
                            Instant::now(),
                        )?;
                    }
                    Ok(EventResult::None)
                })
            }),
        );
    }
}
