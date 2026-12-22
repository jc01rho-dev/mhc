//! Hosted open validation and durable identity (`open-session.ts`).
use super::handle_port::{HostSessionIdentity, HostSessionPort};
use crate::child_model_scope::{ChildModelScopePort, ChildScopedModel, apply_child_model_scope};
use crate::host::HostError;
use crate::runners::pinned_model_equivalence::*;
use crate::runners::types::RpcRunnerSpec;
use std::sync::Arc;
pub struct OpenedHostSession {
    pub session: HostSessionIdentity,
    pub attached: bool,
    pub durable_session_id: Option<String>,
    pub reported_model: Option<EffectiveModel>,
}
pub fn with_durable_id(value: &serde_json::Value) -> Option<String> {
    value
        .as_str()
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}
pub fn open_task_host_session(
    client: Arc<dyn HostSessionPort>,
    mut opened: OpenedHostSession,
    pinned: Option<&CatalogModelIdentity>,
    spec: &RpcRunnerSpec,
) -> Result<OpenedHostSession, HostError> {
    hold_task_host_model_scope(client.as_ref(), spec)?;
    if opened.attached {
        return Ok(opened);
    }
    match client.get_state() {
        Ok(state) => {
            opened.durable_session_id = with_durable_id(&state["sessionId"]);
            let effective = state
                .get("model")
                .cloned()
                .and_then(|model| serde_json::from_value::<CatalogModelIdentity>(model).ok());
            if let Some(pin) = pinned {
                let pinned_identity = pin.identity();
                let pin_entry = CatalogModelIdentity::new(pin.provider.clone(), pin.id.clone());
                let mut honoured = effective.as_ref().is_some_and(|model| {
                    started_on_pinned_model(model, &pinned_identity, Some(&pin_entry), None)
                });
                if let Some(model) = &effective
                    && differs_only_by_priority_alias(&model.identity(), &pinned_identity)
                {
                    let catalog = match client.get_available_models() {
                        Ok(catalog) => catalog,
                        Err(error) => {
                            if let Err(close) = client.close() {
                                eprintln!("failed pinned-session cleanup: {close}");
                            }
                            return Err(error);
                        }
                    };
                    let started_entry = find_catalog_model(&catalog, &model.identity());
                    let pinned_entry = find_catalog_model(&catalog, &pinned_identity);
                    honoured = started_entry.is_some_and(|started_entry| {
                        (model.api.is_none() || model.api == started_entry.api)
                            && started_on_pinned_model(
                                started_entry,
                                &pinned_identity,
                                pinned_entry,
                                None,
                            )
                    });
                }
                if !honoured {
                    if let Err(error) = client.close() {
                        eprintln!("failed pinned-session cleanup: {error}");
                    }
                    return Err(HostError {
                        message: "model_unavailable: refusing unverified or substituted host model"
                            .into(),
                    });
                }
            }
            opened.reported_model = effective.as_ref().and_then(|model| {
                reported_effective_model(Some(&model.identity()), state["serviceTier"].as_str())
            });
        }
        Err(error) => {
            if pinned.is_some() {
                if let Err(close) = client.close() {
                    eprintln!("failed pinned-session cleanup: {close}");
                }
                return Err(HostError {
                    message: format!("model_unavailable: effective model unreadable: {error}"),
                });
            }
            eprintln!("host session open state read failed: {error}");
        }
    }
    Ok(opened)
}

struct HostScopePort<'a> {
    client: &'a dyn HostSessionPort,
}

impl ChildModelScopePort for HostScopePort<'_> {
    fn set(&self, models: &[ChildScopedModel]) -> Result<(), String> {
        self.client
            .send(serde_json::json!({
                "type": "set_scoped_models",
                "models": models
                    .iter()
                    .map(ChildScopedModel::to_wire)
                    .collect::<Vec<_>>(),
            }))
            .map_err(|error| error.message)
    }

    fn read(&self) -> Result<serde_json::Value, String> {
        self.client
            .get_state()
            .map(|state| {
                state
                    .get("scopedModels")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null)
            })
            .map_err(|error| error.message)
    }
}

/// Holds `spec`'s `task.allowedProviders` model scope on an opened host session; a scope the
/// session does not hold closes it and fails `model_unavailable`.
pub fn hold_task_host_model_scope(
    client: &dyn HostSessionPort,
    spec: &RpcRunnerSpec,
) -> Result<(), HostError> {
    let Some(scope) = spec.scoped_models.as_deref() else {
        return Ok(());
    };
    if let Err(error) = apply_child_model_scope(&spec.task_id, scope, &HostScopePort { client }) {
        if let Err(close) = client.close() {
            eprintln!("failed model scope cleanup: {close}");
        }
        return Err(HostError {
            message: format!("model_unavailable: ChildModelScopeNotAppliedError: {error}"),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::manager::child_handle::{ManagedChildListener, Unsubscribe};

    struct Port;
    impl HostSessionPort for Port {
        fn send(&self, _: serde_json::Value) -> Result<(), HostError> {
            Ok(())
        }
        fn get_state(&self) -> Result<serde_json::Value, HostError> {
            Ok(serde_json::json!({"sessionId":"durable"}))
        }
        fn on_event(&self, _: ManagedChildListener) -> Unsubscribe {
            Box::new(|| {})
        }
        fn close(&self) -> Result<(), HostError> {
            Ok(())
        }
        fn detach(&self) -> Result<(), HostError> {
            Ok(())
        }
    }

    #[test]
    fn fresh_unpinned_open_carries_nonempty_durable_id() {
        let opened = OpenedHostSession {
            session: HostSessionIdentity {
                routing_id: "route".into(),
                session_path: "path".into(),
                instance_id: "instance".into(),
            },
            attached: false,
            durable_session_id: None,
            reported_model: None,
        };
        let spec = RpcRunnerSpec {
            task_id: "st_open".into(),
            ..RpcRunnerSpec::default()
        };
        let opened = open_task_host_session(Arc::new(Port), opened, None, &spec).unwrap();
        assert_eq!(opened.durable_session_id.as_deref(), Some("durable"));
        assert_eq!(with_durable_id(&serde_json::json!("")), None);
    }

    struct ScopePort {
        sent: Mutex<Vec<serde_json::Value>>,
        holds_scope: bool,
        closes: AtomicUsize,
    }

    impl HostSessionPort for ScopePort {
        fn send(&self, command: serde_json::Value) -> Result<(), HostError> {
            if command["type"] == "set_scoped_models" {
                self.sent
                    .lock()
                    .expect("sent")
                    .push(command["models"].clone());
            }
            Ok(())
        }
        fn get_state(&self) -> Result<serde_json::Value, HostError> {
            let scoped: Vec<serde_json::Value> = if self.holds_scope {
                scope().iter().map(ChildScopedModel::to_wire).collect()
            } else {
                Vec::new()
            };
            Ok(serde_json::json!({"sessionId": "sess-1", "scopedModels": scoped}))
        }
        fn on_event(&self, _: ManagedChildListener) -> Unsubscribe {
            Box::new(|| {})
        }
        fn close(&self) -> Result<(), HostError> {
            self.closes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn detach(&self) -> Result<(), HostError> {
            Ok(())
        }
    }

    fn scope() -> Vec<ChildScopedModel> {
        vec![ChildScopedModel {
            model: serde_json::json!({"provider": "opencodex", "id": "gpt-6"}),
        }]
    }

    fn opened(attached: bool) -> OpenedHostSession {
        OpenedHostSession {
            session: HostSessionIdentity {
                routing_id: "route".into(),
                session_path: "path".into(),
                instance_id: "instance".into(),
            },
            attached,
            durable_session_id: None,
            reported_model: None,
        }
    }

    #[test]
    fn scope_is_applied_on_open_and_reattach_and_fails_closed_when_not_held() {
        for attached in [false, true] {
            let spec = RpcRunnerSpec {
                task_id: "st_scope".into(),
                scoped_models: Some(scope()),
                ..RpcRunnerSpec::default()
            };
            let port = Arc::new(ScopePort {
                sent: Mutex::new(Vec::new()),
                holds_scope: true,
                closes: AtomicUsize::new(0),
            });
            open_task_host_session(port.clone(), opened(attached), None, &spec)
                .expect("scoped open");
            {
                let sent = port.sent.lock().expect("sent");
                assert_eq!(sent.len(), 1);
                assert_eq!(
                    sent[0],
                    serde_json::Value::Array(scope().iter().map(|e| e.to_wire()).collect())
                );
            }
            assert_eq!(port.closes.load(Ordering::SeqCst), 0);
            let port = Arc::new(ScopePort {
                sent: Mutex::new(Vec::new()),
                holds_scope: false,
                closes: AtomicUsize::new(0),
            });
            let error = open_task_host_session(port.clone(), opened(attached), None, &spec)
                .err()
                .expect("refused");
            assert!(error.message.starts_with("model_unavailable:"));
            assert_eq!(port.closes.load(Ordering::SeqCst), 1);
        }
    }

    struct PriorityAliasPort {
        reported_api: Option<&'static str>,
        catalog: Vec<CatalogModelIdentity>,
        closes: AtomicUsize,
    }

    impl HostSessionPort for PriorityAliasPort {
        fn get_available_models(&self) -> Result<Vec<CatalogModelIdentity>, HostError> {
            Ok(self.catalog.clone())
        }
        fn send(&self, _: serde_json::Value) -> Result<(), HostError> {
            Ok(())
        }
        fn get_state(&self) -> Result<serde_json::Value, HostError> {
            let mut model = serde_json::json!({
                "provider": "openai",
                "id": "gpt-5.4-fast"
            });
            if let Some(api) = self.reported_api {
                model["api"] = serde_json::Value::String(api.to_owned());
            }
            Ok(serde_json::json!({
                "sessionId": "sess-alias",
                "model": model,
                "serviceTier": "priority"
            }))
        }
        fn on_event(&self, _: ManagedChildListener) -> Unsubscribe {
            Box::new(|| {})
        }
        fn close(&self) -> Result<(), HostError> {
            self.closes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn detach(&self) -> Result<(), HostError> {
            Ok(())
        }
    }

    fn alias_catalog(started_api: &str, pinned_api: &str) -> Vec<CatalogModelIdentity> {
        vec![
            CatalogModelIdentity {
                provider: "openai".into(),
                id: "gpt-5.4".into(),
                api: Some(pinned_api.into()),
                service_tier: None,
                upstream_model_id: Some("gpt-5.4".into()),
            },
            CatalogModelIdentity {
                provider: "openai".into(),
                id: "gpt-5.4-fast".into(),
                api: Some(started_api.into()),
                service_tier: Some("priority".into()),
                upstream_model_id: Some("gpt-5.4".into()),
            },
        ]
    }

    #[test]
    fn priority_alias_open_requires_matching_api_and_closes_on_mismatch() {
        let pinned = CatalogModelIdentity::new("openai", "gpt-5.4");
        let spec = RpcRunnerSpec {
            task_id: "st_alias".into(),
            ..RpcRunnerSpec::default()
        };
        // Shared upstreamModelId and matching API across state and catalog passes.
        let ok_port = Arc::new(PriorityAliasPort {
            reported_api: Some("openai-responses"),
            catalog: alias_catalog("openai-responses", "openai-responses"),
            closes: AtomicUsize::new(0),
        });
        let accepted = open_task_host_session(ok_port.clone(), opened(false), Some(&pinned), &spec)
            .expect("matching priority alias passes");
        assert_eq!(ok_port.closes.load(Ordering::SeqCst), 0);
        assert_eq!(
            accepted.reported_model.as_ref().map(|m| m.id.as_str()),
            Some("gpt-5.4-fast")
        );

        // Session-reported model.api mismatching catalog started entry is refused and closed.
        let bad_reported = Arc::new(PriorityAliasPort {
            reported_api: Some("openai-completions"),
            catalog: alias_catalog("openai-responses", "openai-responses"),
            closes: AtomicUsize::new(0),
        });
        let err = open_task_host_session(bad_reported.clone(), opened(false), Some(&pinned), &spec)
            .err()
            .expect("reported api mismatch refused");
        assert!(err.message.starts_with("model_unavailable:"));
        assert_eq!(bad_reported.closes.load(Ordering::SeqCst), 1);

        // Catalog started entry API mismatching catalog pinned entry API is refused and closed.
        let bad_catalog = Arc::new(PriorityAliasPort {
            reported_api: Some("openai-completions"),
            catalog: alias_catalog("openai-completions", "openai-responses"),
            closes: AtomicUsize::new(0),
        });
        let err = open_task_host_session(bad_catalog.clone(), opened(false), Some(&pinned), &spec)
            .err()
            .expect("catalog api mismatch refused");
        assert!(err.message.starts_with("model_unavailable:"));
        assert_eq!(bad_catalog.closes.load(Ordering::SeqCst), 1);
    }
}
