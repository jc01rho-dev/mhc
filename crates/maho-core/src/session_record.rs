//! Port of senpi packages/coding-agent/src/core/session-record.ts.

use maho_agent::agent_loop::ToolCallStage;
use serde_json::Value;

/// Stage boundaries of one nested call, aligned with `NestedCallRecorder::calls`.
struct StageClock {
    started: std::time::Instant,
    execute: Option<std::time::Instant>,
    after: Option<std::time::Instant>,
}

impl StageClock {
    /// `(preflight, execute, after)` in milliseconds, summing to `total_ms`. A boundary the call never reached
    /// leaves its time in the stage before it, so a call blocked before execution is all preflight.
    fn split(&self, now: std::time::Instant, total_ms: u64) -> (u64, u64, u64) {
        let at = |boundary: Option<std::time::Instant>| {
            let elapsed = boundary
                .unwrap_or(now)
                .saturating_duration_since(self.started);
            u64::try_from(elapsed.as_millis())
                .unwrap_or(u64::MAX)
                .min(total_ms)
        };
        let preflight = at(self.execute);
        let before_after = at(self.after).max(preflight);
        (preflight, before_after - preflight, total_ms - before_after)
    }

    /// Writes the call's duration and its stage times as of `now` into `record`.
    fn write_times(
        &self,
        record: &mut maho_ai::types::NestedToolCallRecord,
        now: std::time::Instant,
        total: std::time::Duration,
    ) {
        let total_ms = u64::try_from(total.as_millis()).unwrap_or(u64::MAX);
        let (preflight, execute, after) = self.split(now, total_ms);
        record.duration_ms = Some(total_ms);
        record.preflight_ms = Some(preflight);
        record.execute_ms = Some(execute);
        record.after_ms = Some(after);
    }
}

#[derive(Default)]
pub(crate) struct NestedCallRecorder {
    calls: Vec<maho_ai::types::NestedToolCallRecord>,
    clocks: Vec<StageClock>,
    argument_bytes: usize,
    incomplete: bool,
    pub(crate) usage: Option<maho_ai::types::Usage>,
}

impl NestedCallRecorder {
    pub(crate) fn start(&mut self, id: &str, name: &str, arguments: &Value) -> Option<usize> {
        if self.calls.len() >= 256 {
            self.incomplete = true;
            return None;
        }
        let bytes = arguments.to_string().len();
        let retained = bytes <= 8 * 1024 && self.argument_bytes.saturating_add(bytes) <= 32 * 1024;
        if retained {
            self.argument_bytes += bytes;
        } else {
            self.incomplete = true;
        }
        let index = self.calls.len();
        self.calls.push(maho_ai::types::NestedToolCallRecord {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments: retained.then(|| arguments.as_object().cloned().unwrap_or_default()),
            arguments_bytes: (!retained).then_some(bytes),
            status: maho_ai::types::NestedToolCallStatus::Unfinished,
            duration_ms: None,
            preflight_ms: None,
            execute_ms: None,
            after_ms: None,
            slowest_handlers: Some(Vec::new()),
            error: None,
        });
        self.clocks.push(StageClock {
            started: std::time::Instant::now(),
            execute: None,
            after: None,
        });
        Some(index)
    }

    /// Marks the moment the call enters `stage`.
    pub(crate) fn enter(&mut self, index: usize, stage: ToolCallStage) {
        let Some(clock) = self.clocks.get_mut(index) else {
            return;
        };
        let slot = match stage {
            ToolCallStage::Execute => &mut clock.execute,
            ToolCallStage::After => &mut clock.after,
        };
        *slot = Some(std::time::Instant::now());
    }

    /// Keeps the call's five slowest hook runs, slowest first; the call is found by its id.
    pub(crate) fn record_hook(
        &mut self,
        tool_call_id: &str,
        hook_name: maho_ai::types::NestedHookName,
        extension_path: &str,
        duration_ms: u64,
    ) {
        let Some(top) = self
            .calls
            .iter_mut()
            .rev()
            .find(|call| call.id == tool_call_id)
            .and_then(|call| call.slowest_handlers.as_mut())
        else {
            return;
        };
        if top.len() == 5 && duration_ms <= top[4].duration_ms {
            return;
        }
        top.push(maho_ai::types::NestedSlowHandler {
            hook_name,
            extension_path: extension_path.to_owned(),
            duration_ms,
        });
        top.sort_by_key(|hook| std::cmp::Reverse(hook.duration_ms));
        top.truncate(5);
    }

    pub(crate) fn finish(
        &mut self,
        index: Option<usize>,
        elapsed: std::time::Duration,
        result: &maho_agent::types::AgentToolResult,
    ) {
        if let Some(usage) = &result.usage {
            self.usage = Some(match &self.usage {
                Some(previous) => crate::compaction::combine_usage(previous, usage),
                None => *usage,
            });
        }
        if let Some(index) = index {
            let record = &mut self.calls[index];
            let failed = result.is_error == Some(true);
            record.status = if failed {
                maho_ai::types::NestedToolCallStatus::Error
            } else {
                maho_ai::types::NestedToolCallStatus::Ok
            };
            self.clocks[index].write_times(record, std::time::Instant::now(), elapsed);
            if failed {
                let text = maho_ai::utils::text::content_text(&result.content, "\n");
                if !text.is_empty() {
                    record.error = Some(text.chars().take(500).collect());
                }
            }
        }
    }

    /// Copy of the record so far; a call still running carries the times it has spent up to now.
    pub(crate) fn snapshot(&self) -> Option<maho_ai::types::NestedToolCalls> {
        if self.calls.is_empty() && !self.incomplete {
            return None;
        }
        let now = std::time::Instant::now();
        let mut calls = self.calls.clone();
        for (call, clock) in calls.iter_mut().zip(&self.clocks) {
            if call.status == maho_ai::types::NestedToolCallStatus::Unfinished {
                clock.write_times(call, now, now.saturating_duration_since(clock.started));
            }
        }
        Some(maho_ai::types::NestedToolCalls {
            calls,
            complete: !self.incomplete
                && self
                    .calls
                    .iter()
                    .all(|call| call.status != maho_ai::types::NestedToolCallStatus::Unfinished),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleMessage {
    pub text: String,
    pub role: String,
    pub time: Option<i64>,
}

/// Deserializes one JSONL line. Malformed lines are skipped, matching full-file session loading,
/// except for a whole entry another writer appended after a torn fragment (senpi#3904).
pub fn parse_entry_line(line: &str) -> Option<Value> {
    if line.trim().is_empty() {
        return None;
    }
    match serde_json::from_str(line) {
        Ok(entry) => Some(entry),
        Err(_) => crate::session_torn_line::entry_after_torn_prefix(line).map(|(entry, _)| entry),
    }
}

fn extract_text_content(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

/// The record's visible message, or None when it is not a user/assistant message.
pub fn visible_message(entry: &Value) -> Option<VisibleMessage> {
    if entry.get("type").and_then(Value::as_str) != Some("message") {
        return None;
    }
    let message = entry.get("message")?;
    let role = message.get("role").and_then(Value::as_str)?;
    if role != "user" && role != "assistant" {
        return None;
    }
    message.get("content")?;
    let message_time = message.get("timestamp").and_then(Value::as_i64);
    let entry_time = entry
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(|stamp| chrono::DateTime::parse_from_rfc3339(stamp).ok())
        .map(|parsed| parsed.timestamp_millis());
    let time = message_time.or(entry_time);
    Some(VisibleMessage {
        text: extract_text_content(message),
        role: role.to_owned(),
        time,
    })
}

/// The record's display name, or None when the record is not a session_info entry.
pub fn session_info_name(entry: &Value) -> Option<Option<String>> {
    if entry.get("type").and_then(Value::as_str) != Some("session_info") {
        return None;
    }
    let name = entry
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    Some(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nested_arguments_total_budget_omits_only_over_budget_payloads() {
        // Given
        let mut recorder = NestedCallRecorder::default();
        let arguments = json!({"data": "x".repeat(7000)});
        let result = maho_agent::types::AgentToolResult::text("ok");
        // When
        for index in 0..5 {
            let record = recorder.start(&format!("root/{index}"), "read", &arguments);
            recorder.finish(record, std::time::Duration::ZERO, &result);
        }
        // Then
        let snapshot = recorder.snapshot().expect("nested calls");
        assert_eq!(snapshot.calls.len(), 5);
        assert!(
            snapshot.calls[..4]
                .iter()
                .all(|call| call.arguments.is_some())
        );
        assert!(snapshot.calls[4].arguments.is_none());
        assert!(!snapshot.complete);
    }

    #[test]
    fn nested_recorder_bounds_arguments_calls_and_errors_without_fabrication() {
        // Given
        let mut recorder = NestedCallRecorder::default();
        assert!(recorder.snapshot().is_none());
        let args = json!({"value": "x".repeat(8192)});
        let first = recorder.start("parent/1", "read", &args);
        let mut result = maho_agent::types::AgentToolResult::text("e".repeat(600));
        result.is_error = Some(true);
        // When
        recorder.finish(first, std::time::Duration::from_millis(23), &result);
        for index in 1..257 {
            recorder.start(&format!("parent/{index}"), "read", &json!({}));
        }
        // Then
        let snapshot = recorder.snapshot().expect("calls were made");
        assert!(!snapshot.complete);
        assert_eq!(snapshot.calls.len(), 256);
        let first = &snapshot.calls[0];
        assert!(first.arguments.is_none());
        assert_eq!(first.arguments_bytes, Some(args.to_string().len()));
        assert_eq!(first.duration_ms, Some(23));
        assert_eq!(first.error.as_ref().expect("bounded error").len(), 500);
        assert_eq!(first.status, maho_ai::types::NestedToolCallStatus::Error);
        assert_eq!(
            snapshot.calls[1].status,
            maho_ai::types::NestedToolCallStatus::Unfinished
        );
    }

    #[test]
    fn nested_stage_times_split_a_finished_call_into_its_duration() {
        // Given
        let mut recorder = NestedCallRecorder::default();
        let result = maho_agent::types::AgentToolResult::text("ok");
        let record = recorder.start("root/1", "read", &json!({}));
        let index = record.expect("recorded");
        recorder.enter(index, ToolCallStage::Execute);
        recorder.enter(index, ToolCallStage::After);
        // When
        recorder.finish(record, std::time::Duration::from_millis(40), &result);
        // Then
        let snapshot = recorder.snapshot().expect("nested calls");
        let call = &snapshot.calls[0];
        assert_eq!(call.duration_ms, Some(40));
        let stages = [call.preflight_ms, call.execute_ms, call.after_ms];
        assert!(stages.iter().all(Option::is_some));
        assert_eq!(stages.iter().flatten().sum::<u64>(), 40);
        assert_eq!(call.slowest_handlers, Some(Vec::new()));
    }

    #[test]
    fn a_snapshot_times_the_calls_that_are_still_running() {
        // Given: one call still in preflight and one whose tool is running.
        let mut recorder = NestedCallRecorder::default();
        recorder.start("root/1", "read", &json!({}));
        let running = recorder.start("root/2", "bash", &json!({}));
        recorder.enter(running.expect("recorded"), ToolCallStage::Execute);
        // When
        let snapshot = recorder.snapshot().expect("nested calls");
        // Then: time lands in the stage each call is in, and no later stage has any.
        assert!(!snapshot.complete);
        let [waiting, running] = snapshot.calls.as_slice() else {
            panic!("two calls");
        };
        assert!(waiting.duration_ms.is_some());
        assert_eq!(waiting.preflight_ms, waiting.duration_ms);
        assert_eq!((waiting.execute_ms, waiting.after_ms), (Some(0), Some(0)));
        let spent = running.preflight_ms.expect("preflight") + running.execute_ms.expect("execute");
        assert_eq!(running.duration_ms, Some(spent));
        assert_eq!(running.after_ms, Some(0));
    }

    #[test]
    fn a_call_that_never_executed_is_all_preflight() {
        // Given
        let started = std::time::Instant::now();
        let clock = StageClock {
            started,
            execute: None,
            after: None,
        };
        // When
        let split = clock.split(started + std::time::Duration::from_millis(30), 5);
        // Then
        assert_eq!(split, (5, 0, 0));
    }

    #[test]
    fn stage_boundaries_split_the_duration_in_order() {
        // Given
        let started = std::time::Instant::now();
        let at = |ms| started + std::time::Duration::from_millis(ms);
        let clock = StageClock {
            started,
            execute: Some(at(10)),
            after: Some(at(25)),
        };
        // When
        let split = clock.split(at(40), 40);
        // Then
        assert_eq!(split, (10, 15, 15));
    }

    #[test]
    fn the_five_slowest_hook_runs_stay_on_their_own_call() {
        // Given
        let mut recorder = NestedCallRecorder::default();
        recorder.start("root/1", "read", &json!({}));
        recorder.start("root/2", "write", &json!({}));
        // When
        for (index, duration) in [4, 9, 1, 7, 3, 8, 2].into_iter().enumerate() {
            let hook = if index % 2 == 0 {
                maho_ai::types::NestedHookName::PreToolUse
            } else {
                maho_ai::types::NestedHookName::PostToolUse
            };
            recorder.record_hook("root/1", hook, &format!("hook-{index}"), duration);
        }
        recorder.record_hook(
            "root/unknown",
            maho_ai::types::NestedHookName::PreToolUse,
            "ignored",
            99,
        );
        // Then
        let snapshot = recorder.snapshot().expect("nested calls");
        let durations: Vec<u64> = snapshot.calls[0]
            .slowest_handlers
            .iter()
            .flatten()
            .map(|hook| hook.duration_ms)
            .collect();
        assert_eq!(durations, [9, 8, 7, 4, 3]);
        let first = &snapshot.calls[0].slowest_handlers.as_ref().expect("top")[0];
        assert_eq!(first.extension_path, "hook-1");
        assert_eq!(first.hook_name, maho_ai::types::NestedHookName::PostToolUse);
        assert_eq!(snapshot.calls[1].slowest_handlers, Some(Vec::new()));
    }

    #[test]
    fn malformed_and_blank_lines_are_skipped() {
        assert!(parse_entry_line("").is_none());
        assert!(parse_entry_line("   ").is_none());
        assert!(parse_entry_line("not json").is_none());
        assert_eq!(
            parse_entry_line(r#"{"type":"message"}"#).and_then(|v| v.get("type").cloned()),
            Some(json!("message"))
        );
    }

    #[test]
    fn a_user_message_is_visible() {
        let entry = json!({ "type": "message", "message": { "role": "user", "content": [{ "type": "text", "text": "hi" }] } });
        let visible = visible_message(&entry).expect("visible");
        assert_eq!(visible.role, "user");
        assert_eq!(visible.text, "hi");
    }

    #[test]
    fn a_tool_result_is_not_visible() {
        let entry =
            json!({ "type": "message", "message": { "role": "toolResult", "content": [] } });
        assert!(visible_message(&entry).is_none());
    }

    #[test]
    fn a_non_message_entry_is_not_visible() {
        assert!(visible_message(&json!({ "type": "custom" })).is_none());
    }

    #[test]
    fn the_message_timestamp_wins_over_the_entry_timestamp() {
        let entry = json!({ "type": "message", "timestamp": "2020-01-01T00:00:00.000Z",
            "message": { "role": "assistant", "content": "x", "timestamp": 42 } });
        assert_eq!(visible_message(&entry).expect("visible").time, Some(42));
    }

    #[test]
    fn session_info_name_returns_none_for_other_entries() {
        assert!(session_info_name(&json!({ "type": "message" })).is_none());
        assert_eq!(
            session_info_name(&json!({ "type": "session_info", "name": "  " })),
            Some(None)
        );
        assert_eq!(
            session_info_name(&json!({ "type": "session_info", "name": "named" })),
            Some(Some("named".into()))
        );
    }
}
