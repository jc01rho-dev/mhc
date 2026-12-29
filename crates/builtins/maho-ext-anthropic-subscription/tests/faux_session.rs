use maho_ai::auth::{
    credential_store::InMemoryCredentialStore,
    types::{Credential, CredentialStore},
};
use maho_ext_anthropic_subscription::{
    accounts::{AccountSlot, AccountSource, add_account, empty_credential},
    extension::AnthropicSubscriptionExtension,
    oauth_login::AnthropicSubscriptionOAuth,
};
use maho_ext_host::loader::NativeExtensionFactory;
use maho_test_support::{faux::FauxScript, faux_session::FauxSession};
use std::sync::Arc;

#[tokio::test]
async fn queued_registry_handler_rechecks_retirement_after_lock_acquisition() {
    struct RegistryAssertion;
    impl maho_ext_api::Extension for RegistryAssertion {
        fn register(&self, api: &mut maho_ext_api::ExtensionApi) {
            let registry = Arc::new(tokio::sync::Mutex::new(
                maho_ext_anthropic_subscription::session_stream::SessionRegistry::default(),
            ));
            maho_ext_anthropic_subscription::session_registry_wiring::register(
                api,
                registry.clone(),
            );
            let handler =
                api.registered.handlers[&maho_ext_api::EventKind::SessionStart][0].clone();
            let runtime = api.runtime.clone();
            api.register_command(
                "assert-retired-registry",
                None,
                None,
                Arc::new(move |_, ctx| {
                    let registry = registry.clone();
                    let runtime = runtime.clone();
                    let handler = handler.clone();
                    Box::pin(async move {
                        let held = registry.lock().await;
                        let mut event = maho_ext_api::ExtensionEvent::SessionStart(
                            maho_ext_api::SessionStartEvent {
                                sizes_only: false,
                                reason: maho_ext_api::SessionReason::New,
                                initial_model_provenance: None,
                                previous_session_file: None,
                                attended: None,
                            },
                        );
                        let mut pending = handler(&mut event, ctx);
                        std::future::poll_fn(|cx| {
                            assert!(pending.as_mut().poll(cx).is_pending());
                            std::task::Poll::Ready(())
                        })
                        .await;
                        runtime.invalidate("retired queued registry handler");
                        drop(held);
                        assert!(
                            tokio::time::timeout(std::time::Duration::from_secs(5), pending)
                                .await
                                .expect("bounded handler")
                                .is_err()
                        );
                        assert!(registry.lock().await.entries.is_empty());
                        Ok(())
                    })
                }),
            );
        }
    }
    let session = FauxSession::new(FauxScript {
        name: "retired-registry".into(),
        prompt: "/assert-retired-registry".into(),
        responses: Vec::new(),
    })
    .with_native_extension(NativeExtensionFactory {
        path: "<registry-assertion>".into(),
        source_info: Default::default(),
        extension: Box::new(RegistryAssertion),
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), session.run_native())
        .await
        .expect("bounded scenario")
        .expect("scenario");
}

/// senpi#9269: an ended session leaves no continuity state behind; a reload keeps it.
#[tokio::test]
async fn an_ended_sessions_continuity_state_is_released_and_a_reloaded_ones_is_kept() {
    struct ShutdownAssertion(Arc<std::sync::atomic::AtomicBool>);
    impl maho_ext_api::Extension for ShutdownAssertion {
        fn register(&self, api: &mut maho_ext_api::ExtensionApi) {
            let registry = Arc::new(tokio::sync::Mutex::new(
                maho_ext_anthropic_subscription::session_stream::SessionRegistry::default(),
            ));
            maho_ext_anthropic_subscription::session_registry_wiring::register(
                api,
                registry.clone(),
            );
            let handler =
                api.registered.handlers[&maho_ext_api::EventKind::SessionShutdown][0].clone();
            let removed_handler = api.registered.handlers
                [&maho_ext_api::EventKind::SessionExtensionsRemoved][0]
                .clone();
            let own_path = api.registered.identity.path.clone();
            let checked = self.0.clone();
            api.register_command(
                "assert-shutdown-release",
                None,
                None,
                Arc::new(move |_, ctx| {
                    let registry = registry.clone();
                    let handler = handler.clone();
                    let removed_handler = removed_handler.clone();
                    let checked = checked.clone();
                    let own_path = own_path.clone();
                    Box::pin(async move {
                        use maho_ext_anthropic_subscription::guidance::PRESET_APPEND_DEPRECATION;
                        let session = ctx.session_manager.session_id().to_owned();
                        // `Some` when the session had not been warned yet; the call arms it.
                        let warn = |id: &str| {
                            PRESET_APPEND_DEPRECATION
                                .lock()
                                .expect("prompt guidance")
                                .guidance("preset-append", false, id)
                        };
                        let binding =
                            maho_ext_anthropic_subscription::session_continuity::Snapshot::default(
                            );
                        {
                            let mut held = registry.lock().await;
                            for id in [session.as_str(), "other"] {
                                held.bindings.remember(id, &binding);
                                held.bindings.remember_invalidation(id, Some("compaction"));
                                held.dispatch_shapes.insert(id.into(), Default::default());
                                held.last_decisions.insert(id.into(), Default::default());
                                held.checkpoint_recoveries.insert(id.into(), (1, 2));
                                assert!(warn(id).is_some());
                            }
                        }
                        for (reason, kept) in [
                            (maho_ext_api::SessionReason::Reload, true),
                            (maho_ext_api::SessionReason::Quit, false),
                        ] {
                            let mut event = maho_ext_api::ExtensionEvent::SessionShutdown(
                                maho_ext_api::SessionShutdownEvent {
                                    reason,
                                    target_session_file: None,
                                    signal: None,
                                    closed: false,
                                },
                            );
                            handler(&mut event, ctx).await.expect("shutdown");
                            let held = registry.lock().await;
                            assert_eq!(held.bindings.get(&session).is_some(), kept);
                            assert_eq!(held.bindings.invalidation_reason(&session).is_some(), kept);
                            assert_eq!(held.dispatch_shapes.contains_key(&session), kept);
                            assert_eq!(held.last_decisions.contains_key(&session), kept);
                            assert_eq!(held.checkpoint_recoveries.contains_key(&session), kept);
                            assert_eq!(warn(&session).is_none(), kept);
                            assert!(held.bindings.get("other").is_some());
                            assert!(held.dispatch_shapes.contains_key("other"));
                            assert!(warn("other").is_none());
                        }
                        // Another extension going away leaves this session and its binding alone (senpi#9634).
                        registry.lock().await.bindings.remember(&session, &binding);
                        let mut other =
                            maho_ext_api::ExtensionEvent::SessionExtensionsRemoved {
                                reason: maho_ext_api::SessionReason::Reload,
                                removed: vec![maho_ext_api::ExtensionIdentity {
                                    path: "<other-extension>".into(),
                                    resolved_path: "<other-extension>".into(),
                                }],
                            };
                        removed_handler(&mut other, ctx).await.expect("other removed");
                        assert!(registry.lock().await.bindings.get(&session).is_some());
                        for (reason, kept) in [
                            (
                                maho_ext_api::SessionReason::Reload,
                                Some("extensions_removed"),
                            ),
                            (maho_ext_api::SessionReason::Quit, None),
                        ] {
                            registry.lock().await.bindings.remember(&session, &binding);
                            let mut event =
                                maho_ext_api::ExtensionEvent::SessionExtensionsRemoved {
                                    reason,
                                    removed: vec![maho_ext_api::ExtensionIdentity {
                                        path: own_path.clone(),
                                        resolved_path: own_path.clone(),
                                    }],
                                };
                            removed_handler(&mut event, ctx).await.expect("removed");
                            let held = registry.lock().await;
                            assert!(held.bindings.get(&session).is_none());
                            assert_eq!(held.bindings.invalidation_reason(&session), kept);
                        }
                        // A close that fails has dropped the entry already; the ended records still go.
                        #[cfg(unix)]
                        {
                            use maho_ext_anthropic_subscription::{
                                session_registry::{CreateEntry, SessionEntry},
                                session_registry_state::SessionState,
                            };
                            use std::os::unix::fs::PermissionsExt;
                            let directory = tempfile::tempdir().expect("directory");
                            let executable = directory.path().join("claude");
                            std::fs::write(&executable, "#!/usr/bin/python3\nimport json,sys\nf=json.loads(sys.stdin.readline())\nprint(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':f['request_id'],'response':{}}}),flush=True)\nsys.stdin.read()\n").expect("script");
                            std::fs::set_permissions(
                                &executable,
                                std::fs::Permissions::from_mode(0o700),
                            )
                            .expect("permissions");
                            let mut entry = SessionEntry::create(CreateEntry {
                                session_id: &session,
                                sdk_session_id: "sdk",
                                account_name: "default",
                                model_id: "test",
                                system_prompt_hash: "prompt",
                                toolset_hash: "tools",
                                executable: &executable,
                                options: &serde_json::json!({"cwd": directory.path()}),
                                environment: &Default::default(),
                                generation: 1,
                                now: 0,
                                resume_at: None,
                                verify_initialization: false,
                            })
                            .await
                            .expect("entry");
                            // No transition leaves `Closed`, so closing this entry is refused.
                            entry.pump.state = SessionState::Closed;
                            {
                                let mut held = registry.lock().await;
                                held.entries.insert(session.clone(), entry);
                                held.dispatch_shapes
                                    .insert(session.clone(), Default::default());
                            }
                            let mut event = maho_ext_api::ExtensionEvent::SessionShutdown(
                                maho_ext_api::SessionShutdownEvent {
                                    reason: maho_ext_api::SessionReason::Quit,
                                    target_session_file: None,
                                    signal: None,
                                    closed: false,
                                },
                            );
                            assert!(handler(&mut event, ctx).await.is_err());
                            let held = registry.lock().await;
                            assert!(held.bindings.get(&session).is_none());
                            assert!(!held.dispatch_shapes.contains_key(&session));
                        }
                        checked.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok(())
                    })
                }),
            );
        }
    }
    let checked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let session = FauxSession::new(FauxScript {
        name: "shutdown-release".into(),
        prompt: "/assert-shutdown-release".into(),
        responses: Vec::new(),
    })
    .with_native_extension(NativeExtensionFactory {
        path: "<shutdown-assertion>".into(),
        source_info: Default::default(),
        extension: Box::new(ShutdownAssertion(checked.clone())),
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), session.run_native())
        .await
        .expect("bounded scenario")
        .expect("scenario");
    assert!(checked.load(std::sync::atomic::Ordering::SeqCst));
}

#[tokio::test]
async fn retired_account_mutations_cannot_write_after_waiting_for_store_lock() {
    for action in ["pin work", "unpin", "remove work"] {
        let store = Arc::new(InMemoryCredentialStore::new());
        let credential = add_account(
            &empty_credential(),
            AccountSlot {
                name: "work".into(),
                display_name: None,
                access: "fixture".into(),
                refresh: "fixture".into(),
                expires: 10000.0,
                source: AccountSource::Login,
                blocked_until: None,
                block_reason: None,
                ..Default::default()
            },
        )
        .expect("slot");
        let credential =
            maho_ext_anthropic_subscription::accounts::pin_account(&credential, "work");
        store
            .modify(
                "anthropic-subscription",
                Box::new(move |_| Box::pin(async move { Ok(Some(Credential::OAuth(credential))) })),
                None,
            )
            .await
            .expect("seed");
        struct RetiredMutation {
            store: Arc<InMemoryCredentialStore>,
            action: &'static str,
        }
        impl maho_ext_api::Extension for RetiredMutation {
            fn register(&self, api: &mut maho_ext_api::ExtensionApi) {
                let settings = Arc::new(|| {
                    maho_ext_anthropic_subscription::settings::load(
                        &serde_json::json!({}),
                        &serde_json::Value::Null,
                        &Default::default(),
                    )
                });
                let oauth = Arc::new(AnthropicSubscriptionOAuth::native_with_resolver(
                    self.store.clone(),
                    settings,
                    Arc::new(|| anyhow::bail!("retired command cannot spawn Claude Code")),
                ));
                maho_ext_anthropic_subscription::account_command::register(
                    api,
                    oauth,
                    Arc::new(Default::default()),
                );
                let handler = api
                    .registered
                    .commands
                    .iter()
                    .find(|command| command.name == "claude-account")
                    .expect("command")
                    .handler
                    .clone();
                let runtime = api.runtime.clone();
                let store = self.store.clone();
                let action = self.action;
                api.register_command(
                    "assert-retired-mutation",
                    None,
                    None,
                    Arc::new(move |_, ctx| {
                        let handler = handler.clone();
                        let runtime = runtime.clone();
                        let store = store.clone();
                        Box::pin(async move {
                            let before = serde_json::to_value(
                                store
                                    .read("anthropic-subscription", None)
                                    .await
                                    .expect("before"),
                            )
                            .expect("serialize");
                            let (entered, entry) = tokio::sync::oneshot::channel();
                            let (release, released) = tokio::sync::oneshot::channel();
                            let locked = store.clone();
                            let holder = tokio::spawn(async move {
                                locked
                                    .modify(
                                        "anthropic-subscription",
                                        Box::new(move |current| {
                                            Box::pin(async move {
                                                entered.send(()).expect("entry");
                                                released.await.expect("release");
                                                Ok(current)
                                            })
                                        }),
                                        None,
                                    )
                                    .await
                            });
                            tokio::time::timeout(std::time::Duration::from_secs(5), entry)
                                .await
                                .expect("bounded entry")
                                .expect("entered");
                            let mut mutation = handler(action, ctx);
                            std::future::poll_fn(|cx| {
                                assert!(mutation.as_mut().poll(cx).is_pending());
                                std::task::Poll::Ready(())
                            })
                            .await;
                            runtime.invalidate("retired while mutation queued");
                            release.send(()).expect("release");
                            tokio::time::timeout(std::time::Duration::from_secs(5), holder)
                                .await
                                .expect("bounded holder")
                                .expect("join")
                                .expect("mutation");
                            assert!(
                                tokio::time::timeout(std::time::Duration::from_secs(5), mutation)
                                    .await
                                    .expect("bounded command")
                                    .is_err()
                            );
                            assert_eq!(
                                serde_json::to_value(
                                    store
                                        .read("anthropic-subscription", None)
                                        .await
                                        .expect("after")
                                )
                                .expect("serialize"),
                                before
                            );
                            Ok(())
                        })
                    }),
                );
            }
        }
        let session = FauxSession::new(FauxScript {
            name: "retired-account".into(),
            prompt: "/assert-retired-mutation".into(),
            responses: Vec::new(),
        })
        .with_native_extension(NativeExtensionFactory {
            path: "<anthropic-subscription>".into(),
            source_info: Default::default(),
            extension: Box::new(RetiredMutation { store, action }),
        });
        tokio::time::timeout(std::time::Duration::from_secs(15), session.run_native())
            .await
            .expect("bounded scenario")
            .expect("scenario");
    }
}

#[tokio::test]
async fn native_builtin_command_pins_and_removes_accounts_through_bound_session() {
    let store = Arc::new(InMemoryCredentialStore::new());
    let credential = add_account(
        &empty_credential(),
        AccountSlot {
            name: "work".into(),
            display_name: None,
            access: "synthetic".into(),
            refresh: "synthetic".into(),
            expires: 999999.0,
            source: AccountSource::Login,
            blocked_until: Some(123.0),
            block_reason: Some("rate_limit".into()),
            ..Default::default()
        },
    )
    .expect("slot");
    store
        .modify(
            "anthropic-subscription",
            Box::new(move |_| Box::pin(async move { Ok(Some(Credential::OAuth(credential))) })),
            None,
        )
        .await
        .expect("seed");
    for prompt in [
        "/claude-account rename work Primary account",
        "/claude-account clear-name work",
        "/claude-account pin work",
        "/claude-account remove work",
    ] {
        let settings = Arc::new(|| {
            maho_ext_anthropic_subscription::settings::load(
                &serde_json::json!({}),
                &serde_json::Value::Null,
                &Default::default(),
            )
        });
        let oauth = Arc::new(AnthropicSubscriptionOAuth::native_with_resolver(
            store.clone(),
            settings.clone(),
            Arc::new(|| anyhow::bail!("account management fixture has no Claude executable")),
        ));
        let session = FauxSession::new(FauxScript {
            name: "anthropic-account".into(),
            prompt: prompt.into(),
            responses: Vec::new(),
        })
        .with_native_extension(NativeExtensionFactory {
            path: "<anthropic-subscription>".into(),
            source_info: Default::default(),
            extension: Box::new(AnthropicSubscriptionExtension {
                oauth,
                settings,
                registry: Arc::new(tokio::sync::Mutex::new(Default::default())),
                watch: Arc::new(std::sync::Mutex::new(Default::default())),
                stream: Arc::new(|_, _, _| panic!("account command must not stream")),
                project_trusted: Default::default(),
            }),
        });
        let result = tokio::time::timeout(std::time::Duration::from_secs(10), session.run_native())
            .await
            .expect("bounded command")
            .expect("native builtin");
        assert_eq!(result["messages"], serde_json::json!([]));
        let credential = store
            .read("anthropic-subscription", None)
            .await
            .expect("read")
            .expect("credential")
            .into_oauth()
            .expect("oauth");
        if prompt.contains("rename work") {
            assert_eq!(
                credential.extra["accounts"][0]["displayName"],
                "Primary account"
            );
            assert_eq!(credential.extra["accounts"][0]["blockedUntil"], 123.0);
            assert_eq!(credential.extra["accounts"][0]["blockReason"], "rate_limit");
        } else if prompt.contains("clear-name") {
            assert!(credential.extra["accounts"][0].get("displayName").is_none());
        } else if prompt.contains("pin work") {
            assert_eq!(credential.get_extra_str("pinned"), Some("work"));
        } else {
            assert!(credential.get_extra_str("pinned").is_none());
            assert!(
                maho_ext_anthropic_subscription::accounts::list_accounts(&credential, None)
                    .expect("slots")
                    .is_empty()
            );
        }
    }
}
