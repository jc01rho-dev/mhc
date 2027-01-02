//! Persists a host-applied runtime model fallback (`manager/runtime-fallback-event.ts`).

use crate::manager::child_handle::ManagedChildEvent;
use crate::state::{
    EffectiveModelRecord, EffectiveModelSource, ResolvedModelRecord, ResolvedModelSource,
    TaskRecord, inherit_reasoning,
};

/// The optional `load`/`replace` pair of `RuntimeFallbackStore`.
pub trait RuntimeFallbackStore {
    fn load_record(&self, _task_id: &str) -> Option<TaskRecord> {
        None
    }
    /// `false` when the store has no `replace` (the event is then ignored).
    fn supports_replace(&self) -> bool {
        false
    }
    fn replace_record(&self, _record: &TaskRecord) {}
}

pub fn apply_runtime_fallback_event(
    store: &dyn RuntimeFallbackStore,
    task_id: &str,
    event: &ManagedChildEvent,
) {
    if !store.supports_replace() {
        return;
    }
    if event.event_type == "retry_fallback_reverted" {
        let Some(mut record) = store.load_record(task_id) else {
            return;
        };
        let restored = event
            .to
            .as_deref()
            .and_then(|s| {
                parse_model_selector(
                    s,
                    record
                        .resolved_model
                        .as_ref()
                        .map_or(ResolvedModelSource::Category, |m| m.source),
                )
            })
            .or_else(|| record.fallback_attempts.as_ref()?.first().cloned());
        let Some(original) = restored else {
            return;
        };
        let attempt = record
            .fallback_attempts
            .as_deref()
            .and_then(|attempts| attempts.iter().find(|model| same_model(model, &original)));
        let restored = inherit_reasoning(at_reported_level(&original, &record), attempt);
        without_stale_parent_fallback(&mut record, &restored.provider, &restored.model_id);
        record.model = restored.display.clone();
        record.effective_model = Some(to_effective_record(
            &restored,
            EffectiveModelSource::FallbackRevert,
        ));
        record.resolved_model = Some(restored);
        store.replace_record(&record);
        return;
    }
    if event.event_type == "model_changed" {
        if !matches!(
            event.source.as_deref(),
            Some("set" | "cycle" | "restore" | "fallback" | "fallback-revert")
        ) {
            return;
        }
        let Some(model) = event.model.as_ref() else {
            return;
        };
        let (Some(provider), Some(id)) = (
            model.get("provider").and_then(serde_json::Value::as_str),
            model.get("id").and_then(serde_json::Value::as_str),
        ) else {
            return;
        };
        if let Some(mut record) = store.load_record(task_id) {
            let source = match event.source.as_deref() {
                Some("set") => EffectiveModelSource::Set,
                Some("cycle") => EffectiveModelSource::Cycle,
                Some("restore") => EffectiveModelSource::Restore,
                Some("fallback-revert") => EffectiveModelSource::FallbackRevert,
                _ => EffectiveModelSource::Fallback,
            };
            let mut effective = to_effective_record(
                &ResolvedModelRecord::new(ResolvedModelSource::Category, provider, id),
                source,
            );
            effective.reasoning = event.thinking_level.clone();
            effective.switched_by_operator = matches!(
                source,
                EffectiveModelSource::Set | EffectiveModelSource::Cycle
            )
            .then_some(true);
            if let Some(previous) = &record.effective_model
                && previous.provider == provider
                && previous.model_id == id
            {
                effective.service_tier = previous.service_tier.clone();
            }
            record.effective_model = Some(effective);
            without_stale_parent_fallback(&mut record, provider, id);
            store.replace_record(&record);
        }
        return;
    }
    if event.event_type != "retry_fallback_applied" {
        return;
    }
    let (Some(selector), Some(record)) = (event.to.as_deref(), store.load_record(task_id)) else {
        return;
    };
    let source = record
        .resolved_model
        .as_ref()
        .map_or(ResolvedModelSource::Category, |model| model.source);
    let Some(applied) = parse_model_selector(selector, source) else {
        return;
    };
    // The event names the model without its level. Without a reported one it is the chain entry's own, else the running one.
    let entry = record
        .fallback_models
        .as_deref()
        .and_then(|models| models.iter().find(|model| same_model(model, &applied)))
        .cloned();
    let resolved_model = inherit_reasoning(
        inherit_reasoning(at_reported_level(&applied, &record), entry.as_ref()),
        record.resolved_model.as_ref(),
    );
    let fallback_models = record
        .fallback_models
        .as_deref()
        .map(|candidates| remaining_fallbacks(candidates, &resolved_model));
    let fallback_attempts = append_fallback_attempts(
        record.fallback_attempts.as_deref(),
        record.resolved_model.as_ref(),
        &resolved_model,
    );
    store.replace_record(&TaskRecord {
        effective_model: Some(to_effective_record(
            &resolved_model,
            EffectiveModelSource::Fallback,
        )),
        model: resolved_model.display.clone(),
        fallback_attempts: Some(fallback_attempts),
        updated_at: chrono::Utc::now()
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string(),
        fallback_models: fallback_models.or(record.fallback_models.clone()),
        resolved_model: Some(resolved_model),
        ..record
    });
}

fn to_effective_record(
    model: &ResolvedModelRecord,
    source: EffectiveModelSource,
) -> EffectiveModelRecord {
    EffectiveModelRecord {
        provider: model.provider.clone(),
        model_id: model.model_id.clone(),
        display: model.display.clone(),
        source,
        switched_by_operator: None,
        variant: model.variant.clone(),
        reasoning_effort: model.reasoning_effort.clone(),
        reasoning: model.reasoning.clone(),
        service_tier: model.service_tier.clone(),
    }
}

fn without_stale_parent_fallback(record: &mut TaskRecord, provider: &str, model_id: &str) {
    if record.parent_model.as_deref() != Some(format!("{provider}/{model_id}").as_str()) {
        record.parent_model_fallback = None;
    }
}

fn same_model(left: &ResolvedModelRecord, right: &ResolvedModelRecord) -> bool {
    left.provider == right.provider && left.model_id == right.model_id
}

/// `model` at the level the engine named for it in `model_changed` just before: only the engine knows what it lowered it to.
fn at_reported_level(model: &ResolvedModelRecord, record: &TaskRecord) -> ResolvedModelRecord {
    let running = record.effective_model.as_ref();
    match running {
        Some(running)
            if running.reasoning.is_some()
                && running.provider == model.provider
                && running.model_id == model.model_id =>
        {
            let mut reported = model.clone();
            reported.reasoning = running.reasoning.clone();
            reported.reasoning_effort = running.reasoning.clone();
            reported
        }
        _ => model.clone(),
    }
}

fn parse_model_selector(
    selector: &str,
    source: ResolvedModelSource,
) -> Option<ResolvedModelRecord> {
    let decorators = crate::senpi::split_model_decorators(selector, false);
    let display = decorators.base.as_str();
    let slash = display
        .find('/')
        .filter(|&slash| slash > 0 && slash < display.len() - 1)?;
    Some(ResolvedModelRecord {
        provider: display[..slash].to_string(),
        model_id: display[slash + 1..].to_string(),
        display: display.to_string(),
        source,
        variant: None,
        reasoning_effort: decorators.thinking_level.clone(),
        reasoning: decorators.thinking_level,
        service_tier: decorators.service_tier,
    })
}

fn remaining_fallbacks(
    candidates: &[ResolvedModelRecord],
    selected: &ResolvedModelRecord,
) -> Vec<ResolvedModelRecord> {
    match candidates
        .iter()
        .position(|candidate| same_model(candidate, selected))
    {
        Some(index) => candidates[index + 1..].to_vec(),
        None => candidates.to_vec(),
    }
}

fn append_fallback_attempts(
    attempts: Option<&[ResolvedModelRecord]>,
    previous: Option<&ResolvedModelRecord>,
    selected: &ResolvedModelRecord,
) -> Vec<ResolvedModelRecord> {
    let mut next = attempts.unwrap_or_default().to_vec();
    for candidate in [previous, Some(selected)].into_iter().flatten() {
        if !next.iter().any(|attempt| same_model(attempt, candidate)) {
            next.push(candidate.clone());
        }
    }
    next
}

#[cfg(test)]
mod parity_tests {
    use super::*;
    #[test]
    fn selectors_keep_colons_inside_model_ids() {
        let plain = parse_model_selector("bedrock/model-v2:0", ResolvedModelSource::Category)
            .expect("selector");
        assert_eq!(plain.model_id, "model-v2:0");
        let decorated =
            parse_model_selector("bedrock/model-v2:0:high", ResolvedModelSource::Category)
                .expect("selector");
        assert_eq!(decorated.model_id, "model-v2:0");
        assert_eq!(decorated.reasoning.as_deref(), Some("high"));
    }

    #[test]
    fn a_tagged_model_name_stays_whole_on_a_fallback_hop_and_back() {
        use crate::state::{TaskRecordInput, create_task_record};
        struct Store(std::sync::Mutex<TaskRecord>);
        impl RuntimeFallbackStore for Store {
            fn load_record(&self, _: &str) -> Option<TaskRecord> {
                Some(self.0.lock().expect("store").clone())
            }
            fn supports_replace(&self) -> bool {
                true
            }
            fn replace_record(&self, record: &TaskRecord) {
                *self.0.lock().expect("store") = record.clone();
            }
        }
        for (selector, reasoning) in [
            ("ollama/deepseek-v4.1-flash:1214", None),
            ("ollama/deepseek-v4.1-flash:1214:high", Some("high")),
        ] {
            let base = ResolvedModelRecord::new(ResolvedModelSource::Category, "kimi", "kimi-k2");
            let record = create_task_record(
                TaskRecordInput {
                    resolved_model: Some(base),
                    ..TaskRecordInput::default()
                },
                None,
            )
            .expect("record");
            let store = Store(std::sync::Mutex::new(record));
            for kind in ["retry_fallback_applied", "retry_fallback_reverted"] {
                let event = ManagedChildEvent {
                    event_type: kind.to_string(),
                    from: Some("kimi/kimi-k2".to_string()),
                    to: Some(selector.to_string()),
                    ..ManagedChildEvent::default()
                };
                apply_runtime_fallback_event(&store, "st_test", &event);
                let resolved = store
                    .load_record("st_test")
                    .and_then(|record| record.resolved_model)
                    .expect("resolved");
                assert_eq!(resolved.provider, "ollama", "{kind} {selector}");
                assert_eq!(
                    resolved.model_id, "deepseek-v4.1-flash:1214",
                    "{kind} {selector}"
                );
                assert_eq!(
                    resolved.display, "ollama/deepseek-v4.1-flash:1214",
                    "{kind} {selector}"
                );
                assert_eq!(
                    resolved.reasoning.as_deref(),
                    reasoning,
                    "{kind} {selector}"
                );
            }
        }
    }

    #[test]
    fn a_hop_keeps_the_running_reasoning_level_when_the_next_model_has_none() {
        let running = ResolvedModelRecord {
            reasoning: Some("high".to_string()),
            ..ResolvedModelRecord::new(ResolvedModelSource::Category, "kimi", "kimi-k2")
        };
        let next = ResolvedModelRecord::new(ResolvedModelSource::Category, "alt", "rung");
        let kept = inherit_reasoning(next.clone(), Some(&running));
        assert_eq!(kept.reasoning.as_deref(), Some("high"));
        let own = ResolvedModelRecord {
            reasoning: Some("low".to_string()),
            ..next
        };
        assert_eq!(
            inherit_reasoning(own, Some(&running)).reasoning.as_deref(),
            Some("low")
        );
        assert_eq!(
            inherit_reasoning(kept, None).reasoning.as_deref(),
            Some("high")
        );
    }

    #[test]
    fn a_fallback_hop_records_the_kept_reasoning_level_and_reverts_to_the_original() {
        use crate::state::{TaskRecordInput, create_task_record};
        struct Store(std::sync::Mutex<TaskRecord>);
        impl RuntimeFallbackStore for Store {
            fn load_record(&self, _: &str) -> Option<TaskRecord> {
                Some(self.0.lock().expect("store").clone())
            }
            fn supports_replace(&self) -> bool {
                true
            }
            fn replace_record(&self, record: &TaskRecord) {
                *self.0.lock().expect("store") = record.clone();
            }
        }
        let running = ResolvedModelRecord {
            reasoning: Some("high".into()),
            reasoning_effort: Some("high".into()),
            ..ResolvedModelRecord::new(ResolvedModelSource::Category, "kimi", "kimi-k2")
        };
        let record = create_task_record(
            TaskRecordInput {
                resolved_model: Some(running),
                fallback_models: Some(vec![
                    ResolvedModelRecord::new(ResolvedModelSource::Category, "alt", "rung"),
                    ResolvedModelRecord::new(ResolvedModelSource::Category, "alt", "next"),
                ]),
                ..TaskRecordInput::default()
            },
            None,
        )
        .expect("record");
        let store = Store(std::sync::Mutex::new(record));
        apply_runtime_fallback_event(
            &store,
            "st_test",
            &ManagedChildEvent {
                event_type: "retry_fallback_applied".into(),
                from: Some("kimi/kimi-k2".into()),
                to: Some("alt/rung".into()),
                ..ManagedChildEvent::default()
            },
        );
        let after = store.load_record("st_test").expect("record");
        let resolved = after.resolved_model.clone().expect("resolved");
        assert_eq!(resolved.provider, "alt");
        assert_eq!(resolved.model_id, "rung");
        assert_eq!(resolved.reasoning.as_deref(), Some("high"));
        assert_eq!(resolved.reasoning_effort.as_deref(), Some("high"));
        let effective = after.effective_model.clone().expect("effective");
        assert_eq!(effective.source, EffectiveModelSource::Fallback);
        assert_eq!(effective.reasoning.as_deref(), Some("high"));
        assert_eq!(effective.reasoning_effort.as_deref(), Some("high"));
        let remaining = after.fallback_models.clone().expect("remaining");
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].model_id, "next");
        let attempts = after.fallback_attempts.clone().expect("attempts");
        assert!(
            attempts
                .iter()
                .any(|model| model.provider == "kimi" && model.model_id == "kimi-k2")
        );
        assert!(
            attempts
                .iter()
                .any(|model| model.provider == "alt" && model.model_id == "rung")
        );
        apply_runtime_fallback_event(
            &store,
            "st_test",
            &ManagedChildEvent {
                event_type: "retry_fallback_reverted".into(),
                from: Some("alt/rung".into()),
                to: Some("kimi/kimi-k2".into()),
                ..ManagedChildEvent::default()
            },
        );
        let back = store.load_record("st_test").expect("record");
        let resolved = back.resolved_model.clone().expect("resolved");
        assert_eq!(resolved.provider, "kimi");
        assert_eq!(resolved.model_id, "kimi-k2");
        assert_eq!(resolved.reasoning.as_deref(), Some("high"));
        assert_eq!(resolved.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(
            back.effective_model.map(|model| model.source),
            Some(EffectiveModelSource::FallbackRevert)
        );
    }

    #[test]
    fn a_chain_entrys_own_level_wins_over_the_running_one() {
        use crate::state::{TaskRecordInput, create_task_record};
        struct Store(std::sync::Mutex<TaskRecord>);
        impl RuntimeFallbackStore for Store {
            fn load_record(&self, _: &str) -> Option<TaskRecord> {
                Some(self.0.lock().expect("store").clone())
            }
            fn supports_replace(&self) -> bool {
                true
            }
            fn replace_record(&self, record: &TaskRecord) {
                *self.0.lock().expect("store") = record.clone();
            }
        }
        let running = ResolvedModelRecord {
            reasoning: Some("high".into()),
            reasoning_effort: Some("high".into()),
            ..ResolvedModelRecord::new(ResolvedModelSource::Category, "kimi", "kimi-k2")
        };
        let rung = ResolvedModelRecord {
            reasoning: Some("low".into()),
            reasoning_effort: Some("low".into()),
            ..ResolvedModelRecord::new(ResolvedModelSource::Category, "alt", "rung")
        };
        let record = create_task_record(
            TaskRecordInput {
                resolved_model: Some(running),
                fallback_models: Some(vec![rung]),
                ..TaskRecordInput::default()
            },
            None,
        )
        .expect("record");
        let store = Store(std::sync::Mutex::new(record));
        apply_runtime_fallback_event(
            &store,
            "st_test",
            &ManagedChildEvent {
                event_type: "retry_fallback_applied".into(),
                from: Some("kimi/kimi-k2".into()),
                to: Some("alt/rung".into()),
                ..ManagedChildEvent::default()
            },
        );
        let resolved = store
            .load_record("st_test")
            .and_then(|record| record.resolved_model)
            .expect("resolved");
        assert_eq!(resolved.reasoning.as_deref(), Some("low"));
        assert_eq!(resolved.reasoning_effort.as_deref(), Some("low"));
    }

    use crate::state::{TaskRecordInput, create_task_record};
    use std::sync::Mutex;

    struct MemStore {
        record: Mutex<Option<TaskRecord>>,
    }

    impl MemStore {
        fn new(record: TaskRecord) -> Self {
            Self {
                record: Mutex::new(Some(record)),
            }
        }
        fn load(&self) -> TaskRecord {
            self.record.lock().expect("record").clone().expect("record")
        }
        fn resolved(&self) -> (String, Option<String>) {
            let record = self.load();
            let resolved = record.resolved_model.expect("resolved model");
            (resolved.model_id, resolved.reasoning)
        }
    }

    impl RuntimeFallbackStore for MemStore {
        fn load_record(&self, _task_id: &str) -> Option<TaskRecord> {
            self.record.lock().expect("record").clone()
        }
        fn supports_replace(&self) -> bool {
            true
        }
        fn replace_record(&self, record: &TaskRecord) {
            *self.record.lock().expect("record") = Some(record.clone());
        }
    }

    fn start_record(reasoning: Option<&str>) -> TaskRecord {
        let mut resolved =
            ResolvedModelRecord::new(ResolvedModelSource::Category, "omo-mock", "mock-1");
        resolved.reasoning_effort = reasoning.map(str::to_string);
        let mut record = create_task_record(TaskRecordInput::default(), Some(1)).expect("record");
        record.model = resolved.display.clone();
        record.resolved_model = Some(resolved);
        record
    }

    fn changed(source: &str, model_id: &str, thinking_level: Option<&str>) -> ManagedChildEvent {
        ManagedChildEvent {
            event_type: "model_changed".to_string(),
            source: Some(source.to_string()),
            model: Some(serde_json::json!({"provider":"omo-mock","id":model_id})),
            thinking_level: thinking_level.map(str::to_string),
            ..Default::default()
        }
    }

    fn hopped(event_type: &str, model_id: &str) -> ManagedChildEvent {
        ManagedChildEvent {
            event_type: event_type.to_string(),
            to: Some(format!("omo-mock/{model_id}")),
            ..Default::default()
        }
    }

    // #given the engine lowers the level for the next model #when the child moves on by itself and back #then the record names what it runs at
    #[test]
    fn engine_reported_level_is_recorded_across_self_moves_and_revert() {
        let store = MemStore::new(start_record(None));
        apply_runtime_fallback_event(
            &store,
            "st_1",
            &changed("fallback", "mock-2", Some("medium")),
        );
        apply_runtime_fallback_event(&store, "st_1", &hopped("retry_fallback_applied", "mock-2"));
        assert_eq!(
            store.resolved(),
            ("mock-2".to_string(), Some("medium".to_string()))
        );
        apply_runtime_fallback_event(&store, "st_1", &changed("fallback", "mock-1", Some("low")));
        apply_runtime_fallback_event(&store, "st_1", &hopped("retry_fallback_applied", "mock-1"));
        assert_eq!(
            store.resolved(),
            ("mock-1".to_string(), Some("low".to_string()))
        );
        apply_runtime_fallback_event(
            &store,
            "st_1",
            &changed("fallback-revert", "mock-1", Some("high")),
        );
        apply_runtime_fallback_event(&store, "st_1", &hopped("retry_fallback_reverted", "mock-1"));
        assert_eq!(
            store.resolved(),
            ("mock-1".to_string(), Some("high".to_string()))
        );
    }

    // #given the engine last named another model #when the child moves on by itself #then the record takes the chain's level
    #[test]
    fn another_models_reported_level_is_not_used_for_the_hop() {
        let store = MemStore::new(start_record(Some("low")));
        apply_runtime_fallback_event(&store, "st_1", &changed("set", "mock-3", Some("minimal")));
        apply_runtime_fallback_event(&store, "st_1", &hopped("retry_fallback_applied", "mock-2"));
        assert_eq!(
            store.resolved(),
            ("mock-2".to_string(), Some("low".to_string()))
        );
    }

    // #given the engine last named the next model without its level #when the child moves on by itself #then the record takes the chain's level
    #[test]
    fn a_hop_without_a_reported_level_takes_the_chain_level() {
        let store = MemStore::new(start_record(Some("low")));
        apply_runtime_fallback_event(&store, "st_1", &changed("fallback", "mock-2", None));
        apply_runtime_fallback_event(&store, "st_1", &hopped("retry_fallback_applied", "mock-2"));
        assert_eq!(
            store.resolved(),
            ("mock-2".to_string(), Some("low".to_string()))
        );
        let resolved = store.load().resolved_model.expect("resolved model");
        assert_eq!(resolved.reasoning_effort.as_deref(), Some("low"));
    }

    // #given the original model's legacy effort field names a higher level #when the engine reports a lower one before a revert #then both fields carry the reported level
    #[test]
    fn revert_syncs_both_reasoning_fields_to_the_reported_level() {
        let mut record = start_record(Some("high"));
        let original = record.resolved_model.clone();
        record.fallback_attempts = original.map(|model| vec![model]);
        let store = MemStore::new(record);
        apply_runtime_fallback_event(
            &store,
            "st_1",
            &changed("fallback-revert", "mock-1", Some("medium")),
        );
        apply_runtime_fallback_event(
            &store,
            "st_1",
            &ManagedChildEvent {
                event_type: "retry_fallback_reverted".to_string(),
                ..Default::default()
            },
        );
        let record = store.load();
        let resolved = record.resolved_model.expect("resolved model");
        assert_eq!(resolved.reasoning.as_deref(), Some("medium"));
        assert_eq!(resolved.reasoning_effort.as_deref(), Some("medium"));
    }
}
