use maho_ext_api::{BusSubscription, EventBus};
use serde_json::Value;
use std::sync::Arc;
pub const TERMINAL_MONITORS_WAKE_SOURCE: &str = "terminal-monitors";
/// A paused watch drops its lines, so nothing comes from it until it is re-armed (senpi dbe3480ea).
/// Upstream keeps this next to `isTerminalMonitorStateEvent` in builtin/monitor-state-event.ts; the
/// terminal extension builds its own copy for the wake-source state it publishes.
pub fn paused_monitor_stalls(monitors: &Value) -> Vec<Value> {
    monitors.as_array().map_or_else(Vec::new, |monitors| {
        monitors
            .iter()
            .filter(|monitor| monitor.get("paused").and_then(Value::as_bool) == Some(true))
            .filter_map(|monitor| {
                let id = monitor.get("id").and_then(Value::as_str)?;
                let mut item = serde_json::json!({
                    "id": id,
                    "reason": "the monitor is paused and drops its output"
                });
                if let Some(description) = monitor.get("description").and_then(Value::as_str) {
                    item["description"] = serde_json::json!(description);
                }
                Some(item)
            })
            .collect()
    })
}
pub type WakeSourceCallback = Arc<dyn Fn(&str, f64, Option<&Value>) + Send + Sync>;
pub type ContinuationHoldCallback = Arc<dyn Fn(&str, bool) + Send + Sync>;
pub fn subscribe_goal_channel_state(
    events: &EventBus,
    on_wake_source: WakeSourceCallback,
    on_continuation_hold: ContinuationHoldCallback,
) -> Vec<BusSubscription> {
    let monitor = Arc::clone(&on_wake_source);
    vec![
        events.on(
            "terminal_monitor_state",
            Arc::new(move |data| {
                if let Some(count) = data
                    .get("activeCount")
                    .and_then(Value::as_f64)
                    .filter(|count| count.is_finite() && count.fract() == 0.0 && *count >= 0.0)
                {
                    let source = TERMINAL_MONITORS_WAKE_SOURCE;
                    let mut event = serde_json::json!({"source": source, "activeCount": count});
                    event["stalled"] = Value::Array(paused_monitor_stalls(
                        data.get("monitors").unwrap_or(&Value::Null),
                    ));
                    monitor(source, count, Some(&event));
                }
            }),
        ),
        events.on(
            "wake_source_state",
            Arc::new(move |data| {
                if let Some(source) = data
                    .get("source")
                    .and_then(Value::as_str)
                    .filter(|source| !source.is_empty())
                    && let Some(count) = data
                        .get("activeCount")
                        .and_then(Value::as_f64)
                        .filter(|count| count.is_finite())
                {
                    on_wake_source(source, count, Some(data));
                }
            }),
        ),
        events.on(
            "continuation_hold_state",
            Arc::new(move |data| {
                if let Some(source) = data
                    .get("source")
                    .and_then(Value::as_str)
                    .filter(|source| !source.is_empty())
                    && let Some(active) = data.get("active").and_then(Value::as_bool)
                {
                    on_continuation_hold(source, active);
                }
            }),
        ),
    ]
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    #[test]
    fn monitor_validates_integer_count_and_unsubscribes_on_drop() {
        let events = EventBus::default();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&seen);
        let subscriptions = subscribe_goal_channel_state(
            &events,
            Arc::new(move |source, count, event| {
                captured
                    .lock()
                    .unwrap()
                    .push((source.to_owned(), count, event.is_some()))
            }),
            Arc::new(|_, _| {}),
        );
        events.emit(
            "terminal_monitor_state",
            &serde_json::json!({"activeCount":1.5}),
        );
        events.emit(
            "terminal_monitor_state",
            &serde_json::json!({"activeCount":-1}),
        );
        events.emit(
            "terminal_monitor_state",
            &serde_json::json!({"activeCount":2}),
        );
        assert_eq!(
            *seen.lock().unwrap(),
            [("terminal-monitors".into(), 2.0, true)]
        );
        drop(subscriptions);
        events.emit(
            "terminal_monitor_state",
            &serde_json::json!({"activeCount":3}),
        );
        assert_eq!(seen.lock().unwrap().len(), 1);
    }
    #[test]
    fn wake_preserves_fractional_counts_and_full_payload() {
        let events = EventBus::default();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&seen);
        let _subscriptions = subscribe_goal_channel_state(
            &events,
            Arc::new(move |source, count, event| {
                captured
                    .lock()
                    .unwrap()
                    .push((source.to_owned(), count, event.cloned()))
            }),
            Arc::new(|_, _| {}),
        );
        let payload = serde_json::json!({"source":"task","activeCount":1.5,"items":[]});
        events.emit("wake_source_state", &payload);
        events.emit(
            "wake_source_state",
            &serde_json::json!({"source":"","activeCount":1}),
        );
        assert_eq!(*seen.lock().unwrap(), [("task".into(), 1.5, Some(payload))]);
    }
    #[test]
    fn paused_monitors_become_stalled_channels_in_the_monitor_event() {
        let monitors = serde_json::json!([
            {"id":"m1","description":"build","paused":true},
            {"id":"m2","description":"tests","paused":false},
            {"description":"no id","paused":true}
        ]);
        assert_eq!(
            paused_monitor_stalls(&monitors),
            vec![serde_json::json!({
                "id": "m1",
                "description": "build",
                "reason": "the monitor is paused and drops its output"
            })]
        );
        let events = EventBus::default();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&seen);
        let _subscriptions = subscribe_goal_channel_state(
            &events,
            Arc::new(move |_, _, event| captured.lock().unwrap().push(event.cloned())),
            Arc::new(|_, _| {}),
        );
        events.emit(
            "terminal_monitor_state",
            &serde_json::json!({
                "activeCount": 2,
                "monitors": [
                    {"id":"m1","description":"build","paused":true},
                    {"id":"m2","paused":false}
                ]
            }),
        );
        events.emit(
            "terminal_monitor_state",
            &serde_json::json!({
                "activeCount": 1,
                "monitors": [{"id":"m2","paused":false}]
            }),
        );
        let seen = seen.lock().unwrap();
        let paused = seen[0].as_ref().expect("paused event");
        assert_eq!(
            paused["stalled"],
            serde_json::json!([{
                "id": "m1",
                "description": "build",
                "reason": "the monitor is paused and drops its output"
            }])
        );
        let normal = seen[1].as_ref().expect("normal event");
        assert_eq!(normal["stalled"], serde_json::json!([]));
    }
    #[test]
    fn hold_requires_boolean_not_truthy_string() {
        let events = EventBus::default();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&seen);
        let _subscriptions = subscribe_goal_channel_state(
            &events,
            Arc::new(|_, _, _| {}),
            Arc::new(move |source, active| {
                captured.lock().unwrap().push((source.to_owned(), active))
            }),
        );
        events.emit(
            "continuation_hold_state",
            &serde_json::json!({"source":"guard","active":"true"}),
        );
        events.emit(
            "continuation_hold_state",
            &serde_json::json!({"source":"guard","active":true}),
        );
        assert_eq!(*seen.lock().unwrap(), [("guard".into(), true)]);
    }
}
