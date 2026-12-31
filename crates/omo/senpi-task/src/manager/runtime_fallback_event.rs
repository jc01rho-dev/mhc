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
        let restored = inherit_reasoning(
            original.clone(),
            record
                .fallback_attempts
                .as_deref()
                .and_then(|attempts| attempts.iter().find(|model| same_model(model, &original))),
        );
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
    // The engine names the model without its level: that is the chain entry's own, else the one it kept running at.
    let entry = record
        .fallback_models
        .as_deref()
        .and_then(|models| models.iter().find(|model| same_model(model, &applied)))
        .cloned();
    let resolved_model = inherit_reasoning(
        inherit_reasoning(applied, entry.as_ref()),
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
}
