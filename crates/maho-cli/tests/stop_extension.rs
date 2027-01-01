//! senpi#7084: `/stop all` and the `stop_session` tool.
use maho_cli::cli::stop_extension::{
    STOP_USAGE, StopExtension, format_stop_report, is_stop_all, stop_notification, stop_tool_result,
};
use maho_ext_api::{
    Extension, ExtensionApi, ExtensionFailure, LoadedExtension, NotificationType, SessionStopReport,
};

fn api() -> ExtensionApi {
    let loaded = LoadedExtension::new(
        "<builtin:stop>",
        std::env::temp_dir(),
        maho_ext_api::SourceInfo {
            path: "<builtin:stop>".into(),
            source: "inline".into(),
            ..Default::default()
        },
    );
    let mut api = ExtensionApi::new(
        loaded,
        maho_ext_api::ExtensionSessionProfile::default(),
        maho_ext_api::EventBus::default(),
        maho_ext_api::ExtensionRuntime::default(),
    );
    StopExtension.register(&mut api);
    api
}

#[test]
fn the_stop_command_and_tool_are_registered() {
    let api = api();
    assert!(
        api.registered
            .commands
            .iter()
            .any(|command| command.name == "stop"),
        "commands: {:?}",
        api.registered
            .commands
            .iter()
            .map(|c| &c.name)
            .collect::<Vec<_>>()
    );
    assert!(
        api.registered
            .tools
            .iter()
            .any(|tool| tool.definition.name == "stop_session"),
        "tools: {:?}",
        api.registered
            .tools
            .iter()
            .map(|t| &t.definition.name)
            .collect::<Vec<_>>()
    );
}

#[test]
fn anything_other_than_all_is_usage() {
    assert!(STOP_USAGE.contains("/stop all"));
}

#[test]
fn the_report_names_what_each_owner_stopped_and_what_failed() {
    let report = SessionStopReport {
        owners: vec![
            maho_ext_api::SessionStopOwnerReport {
                owner: "<builtin:goal>".into(),
                stopped: vec!["goal".into()],
                failed: Vec::new(),
            },
            maho_ext_api::SessionStopOwnerReport {
                owner: "terminal".into(),
                stopped: vec!["2 file monitor(s)".into(), "1 background shell(s)".into()],
                failed: Vec::new(),
            },
            maho_ext_api::SessionStopOwnerReport {
                owner: "tasks".into(),
                stopped: Vec::new(),
                failed: vec!["child 9 did not exit".into()],
            },
        ],
    };
    let text = format_stop_report(&report);
    assert!(text.starts_with("Stopped 3 item(s):"), "{text}");
    // A builtin owner is named by its short id, an extension file by its file name.
    assert!(text.contains("- goal:"), "{text}");
    assert!(text.contains("- terminal:"), "{text}");
    assert!(text.contains("Could not stop 1 item(s):"), "{text}");
    assert!(text.contains("- tasks: child 9 did not exit"), "{text}");
}

#[test]
fn an_empty_stop_says_nothing_was_running() {
    let text = format_stop_report(&SessionStopReport::default());
    assert_eq!(text, "Stopped: nothing was running.");
}

#[test]
fn a_long_label_is_shortened_to_the_report_width() {
    let long = "x".repeat(200);
    let report = SessionStopReport {
        owners: vec![maho_ext_api::SessionStopOwnerReport {
            owner: "tasks".into(),
            stopped: vec![long],
            failed: Vec::new(),
        }],
    };
    let text = format_stop_report(&report);
    let line = text.lines().nth(1).expect("owner line");
    assert!(
        line.len() < 90,
        "a 200-char label must be shortened: {line}"
    );
    assert!(line.ends_with("...\""), "{line}");
}

fn owner(name: &str, stopped: &[&str], failed: &[&str]) -> maho_ext_api::SessionStopOwnerReport {
    maho_ext_api::SessionStopOwnerReport {
        owner: name.into(),
        stopped: stopped.iter().map(|item| (*item).to_owned()).collect(),
        failed: failed.iter().map(|item| (*item).to_owned()).collect(),
    }
}

#[test]
fn only_the_word_all_stops_everything() {
    assert!(is_stop_all("all"));
    assert!(is_stop_all("  ALL "));
    assert!(!is_stop_all(""));
    assert!(!is_stop_all("goal"));
    assert!(!is_stop_all("all goal"));
}

#[test]
fn a_clean_stop_is_an_info_notice_and_a_partial_one_a_warning() {
    let clean = SessionStopReport {
        owners: vec![owner("<builtin:goal>", &["goal"], &[])],
    };
    let (text, severity) = stop_notification(Ok(clean));
    assert!(text.starts_with("Stopped 1 item(s):"), "{text}");
    assert!(matches!(severity, NotificationType::Info));

    let partial = SessionStopReport {
        owners: vec![owner(
            "terminal",
            &["1 background shell(s)"],
            &["remove monitor state dir m1: permission denied"],
        )],
    };
    let (text, severity) = stop_notification(Ok(partial));
    assert!(text.starts_with("Stopped 1 item(s):"), "{text}");
    assert!(text.contains("Could not stop 1 item(s):"), "{text}");
    assert!(
        text.contains("- terminal: remove monitor state dir m1: permission denied"),
        "{text}"
    );
    assert!(matches!(severity, NotificationType::Warning));
}

#[test]
fn a_stop_that_cannot_run_is_an_error_notice() {
    let (text, severity) = stop_notification(Err(ExtensionFailure::new(
        "This session cannot be stopped from an extension",
    )));
    assert_eq!(text, "This session cannot be stopped from an extension");
    assert!(matches!(severity, NotificationType::Error));
}

#[test]
fn the_tool_result_ends_the_turn_and_flags_a_partial_failure() {
    let partial = SessionStopReport {
        owners: vec![owner(
            "terminal",
            &["1 background shell(s)"],
            &["stop background shells: exit 1"],
        )],
    };
    let result = stop_tool_result(&partial);
    assert_eq!(result.terminate, Some(true));
    assert_eq!(result.is_error, Some(true));
    assert_eq!(result.details["owners"][0]["owner"], "terminal");
    assert_eq!(
        result.details["owners"][0]["failed"][0],
        "stop background shells: exit 1"
    );

    let clean = SessionStopReport {
        owners: vec![owner("tasks", &["task t1"], &[])],
    };
    let result = stop_tool_result(&clean);
    assert_eq!(result.terminate, Some(true));
    assert_eq!(result.is_error, Some(false));
}

fn stop_test_context(
    initially_idle: bool,
    hang_wait: bool,
    fail_abort_once: bool,
) -> (
    maho_ext_api::ExtensionContext,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    use maho_ext_api::{ModelRegistry, SessionManager, ToolSessionManager};
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    struct S;
    impl ToolSessionManager for S {
        fn session_id(&self) -> &str {
            "s"
        }
        fn session_file(&self) -> Option<&Path> {
            None
        }
    }
    impl SessionManager for S {
        fn get_entries(&self) -> Vec<maho_ext_api::SessionEntry> {
            Vec::new()
        }
        fn get_branch(&self) -> Vec<maho_ext_api::SessionEntry> {
            Vec::new()
        }
        fn get_leaf_id(&self) -> Option<String> {
            None
        }
        fn get_session_name(&self) -> Option<String> {
            None
        }
    }
    struct R;
    impl ModelRegistry for R {
        fn get_all(&self) -> Vec<maho_ext_api::Model> {
            Vec::new()
        }
        fn get_available(&self) -> Vec<maho_ext_api::Model> {
            Vec::new()
        }
        fn find(&self, _: &str, _: &str) -> Option<maho_ext_api::Model> {
            None
        }
        fn has_configured_auth(&self, _: &maho_ext_api::Model) -> bool {
            false
        }
        fn get_api_key_for_provider<'a>(
            &'a self,
            _: &'a str,
        ) -> maho_ext_api::ExtensionFuture<'a, Option<String>> {
            Box::pin(async { Ok(None) })
        }
    }
    struct Ui;
    impl maho_ext_api::ExtensionUi for Ui {
        fn select<'a>(
            &'a self,
            _: &'a str,
            _: &'a [String],
            _: maho_ext_api::ExtensionUiDialogOptions,
        ) -> maho_ext_api::UiFuture<'a, Option<String>> {
            Box::pin(async { None })
        }
        fn confirm<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: maho_ext_api::ExtensionUiDialogOptions,
        ) -> maho_ext_api::UiFuture<'a, bool> {
            Box::pin(async { false })
        }
        fn input<'a>(
            &'a self,
            _: &'a str,
            _: Option<&'a str>,
            _: maho_ext_api::ExtensionUiDialogOptions,
        ) -> maho_ext_api::UiFuture<'a, Option<String>> {
            Box::pin(async { None })
        }
        fn notify(&self, _: &str, _: maho_ext_api::NotificationType) {}
        fn set_status(&self, _: &str, _: Option<&str>) {}
        fn set_widget(
            &self,
            _: &str,
            _: Option<maho_ext_api::WidgetContent>,
            _: maho_ext_api::ExtensionWidgetOptions,
        ) {
        }
        fn set_header(&self, _: Option<maho_ext_api::ComponentFactory>) {}
        fn set_footer(&self, _: Option<maho_ext_api::ComponentFactory>) {}
        fn set_title(&self, _: &str) {}
        fn paste_to_editor(&self, _: &str) {}
        fn set_editor_text(&self, _: &str) {}
        fn get_editor_text(&self) -> String {
            String::new()
        }
        fn custom(
            &self,
            _: maho_ext_api::ComponentFactory,
            _: maho_ext_api::CustomUiOptions,
        ) -> maho_ext_api::ExtensionFuture<'_, serde_json::Value> {
            Box::pin(async { Ok(serde_json::Value::Null) })
        }
        fn theme(&self) -> maho_ext_api::Theme {
            maho_ext_api::Theme::default()
        }
    }
    #[derive(Clone, Default)]
    struct A {
        idle: Arc<std::sync::atomic::AtomicBool>,
        log: Arc<Mutex<Vec<String>>>,
        saw_is_idle: Arc<std::sync::atomic::AtomicBool>,
    }
    impl maho_ext_api::ExtensionSessionSettings for A {
        fn get_retry_fallback_settings(&self) -> maho_ext_api::RetryFallbackSettings {
            maho_ext_api::RetryFallbackSettings {
                model_fallback: false,
                chains: BTreeMap::new(),
                revert_policy: maho_ext_api::FallbackRevertPolicy::Never,
            }
        }
        fn set_fallback_chain<'a>(
            &'a self,
            _: &'a str,
            _: &'a [String],
        ) -> maho_ext_api::ExtensionFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn remove_fallback_chain<'a>(
            &'a self,
            _: &'a str,
        ) -> maho_ext_api::ExtensionFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn set_model_fallback_enabled(&self, _: bool) -> maho_ext_api::ExtensionFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn set_fallback_revert_policy(
            &self,
            _: maho_ext_api::FallbackRevertPolicy,
        ) -> maho_ext_api::ExtensionFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn reload(&self) -> maho_ext_api::ExtensionFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn get_fallback_status(&self) -> Option<maho_ext_api::RetryFallbackStatus> {
            None
        }
    }
    impl maho_ext_api::ExtensionContextActions for A {
        fn get_model(&self) -> Option<maho_ext_api::Model> {
            None
        }
        fn get_service_tier(&self) -> Option<maho_ext_api::ServiceTier> {
            None
        }
        fn get_effective_service_tier(&self) -> Option<maho_ext_api::ServiceTier> {
            None
        }
        fn get_signal(&self) -> Option<maho_ext_api::AbortSignal> {
            None
        }
        fn get_steering_signal(&self) -> Option<maho_ext_api::AbortSignal> {
            None
        }
        fn get_thinking_level(&self) -> Option<maho_ext_api::ThinkingLevel> {
            None
        }
        fn get_scoped_models(&self) -> Vec<maho_ext_api::ScopedModel> {
            Vec::new()
        }
        fn get_agent_dir(&self) -> std::path::PathBuf {
            std::env::temp_dir()
        }
        fn is_idle(&self) -> bool {
            self.saw_is_idle
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self.idle.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn is_project_trusted(&self) -> bool {
            true
        }
        fn is_compacting(&self) -> bool {
            false
        }
        fn get_system_prompt(&self) -> String {
            String::new()
        }
        fn get_system_prompt_options(&self) -> maho_ext_api::BuildSystemPromptOptions {
            maho_ext_api::BuildSystemPromptOptions::default()
        }
        fn abort(&self, source: Option<maho_ext_api::AbortSource>) {
            assert_eq!(
                source, None,
                "stop_all should run full abort (suppressing queued drain), not keep-queued"
            );
            self.log.lock().expect("lock log").push("abort".into());
        }
        fn has_queued_person_input(&self) -> bool {
            false
        }
        fn todo_turn_end_backstop_enabled(&self) -> bool {
            false
        }
        fn has_pending_messages(&self) -> bool {
            false
        }
        fn shutdown(&self) {}
        fn get_context_usage(&self) -> Option<maho_ext_api::ContextUsage> {
            None
        }
        fn get_compaction_settings(&self) -> maho_ext_api::CompactionSettings {
            maho_ext_api::CompactionSettings {
                enabled: false,
                reserve_tokens: 0,
                keep_recent_tokens: 0,
            }
        }
        fn get_resolved_compaction_settings(
            &self,
        ) -> Option<maho_ext_api::ResolvedCompactionSettings> {
            None
        }
        fn get_compaction_preparation(&self) -> Option<maho_ext_api::CompactionPreparationDetails> {
            None
        }
        fn get_prompt_cache_safe_wait_seconds(&self) -> Option<f64> {
            None
        }
        fn get_prompt_cache_goal_backstop_max_seconds(&self) -> Option<f64> {
            None
        }
        fn get_prompt_cache_keep_alive_settings(
            &self,
        ) -> maho_ext_api::PromptCacheKeepAliveSettings {
            maho_ext_api::PromptCacheKeepAliveSettings {
                enabled: false,
                max_requests_per_session: 0,
                max_cost_usd_per_session: 0.0,
                margin_seconds: 0.0,
            }
        }
        fn get_prompt_cache_prefix_request(
            &self,
            _: maho_ext_api::PromptCachePrefixRequestOptions,
        ) -> maho_ext_api::ExtensionFuture<'_, maho_ext_api::PromptCachePrefixResult> {
            Box::pin(async { Err(maho_ext_api::ExtensionFailure::new("no")) })
        }
        fn get_look_at_settings(&self) -> maho_ext_api::LookAtSettings {
            maho_ext_api::LookAtSettings {
                enabled: false,
                models: None,
            }
        }
        fn get_ask_user_settings(&self) -> maho_ext_api::AskUserSettings {
            maho_ext_api::AskUserSettings {
                enabled: false,
                timeout_minutes: 0.0,
            }
        }
        fn get_image_settings(&self) -> maho_ext_api::ImageSettings {
            maho_ext_api::ImageSettings {
                auto_resize: false,
                block_images: false,
                max_historical_images: None,
            }
        }
        fn session_settings(&self) -> &dyn maho_ext_api::ExtensionSessionSettings {
            self
        }
        fn compact(&self, _: maho_ext_api::CompactOptions) {}
        fn prepare_provider_request(
            &self,
            _: Vec<maho_ext_api::AgentMessage>,
        ) -> maho_ext_api::ExtensionFuture<'_, maho_ext_api::ProviderRequestPreparation> {
            Box::pin(async { Err(maho_ext_api::ExtensionFailure::new("no")) })
        }
        fn get_kill_guard_session_env(
            &self,
            base: &BTreeMap<String, String>,
        ) -> Result<BTreeMap<String, String>, String> {
            Ok(base.clone())
        }
        fn check_reload_veto(
            &self,
        ) -> maho_ext_api::ExtensionFuture<'_, maho_ext_api::ReloadVetoDecision> {
            Box::pin(async {
                Ok(maho_ext_api::ReloadVetoDecision {
                    cancelled: false,
                    reason: None,
                })
            })
        }
        fn get_message_revision(&self) -> u64 {
            0
        }
        fn apply_compaction(
            &self,
            _: maho_ext_api::CompactionResult,
            _: maho_ext_api::ApplyCompactionOptions,
        ) -> maho_ext_api::ExtensionFuture<'_, maho_ext_api::ApplyCompactionResult> {
            Box::pin(async { Ok(maho_ext_api::ApplyCompactionResult::Applied) })
        }
        fn begin_compaction(
            &self,
            _: maho_ext_api::BeginCompactionOptions,
        ) -> Option<maho_ext_api::AbortSignal> {
            None
        }
        fn update_compaction(&self, _: maho_ext_api::UpdateCompactionOptions) {}
        fn end_compaction(&self, _: maho_ext_api::EndCompactionOptions) {}
        fn get_loaded_hook_sources(&self) -> maho_ext_api::LoadedHookSources {
            maho_ext_api::LoadedHookSources {
                cwd: std::env::temp_dir(),
                agent_dir: std::env::temp_dir(),
                global_hooks_path: std::env::temp_dir(),
                project_hooks_path: std::env::temp_dir(),
                global_settings_hooks: None,
                project_settings_hooks: None,
                global_hook_source_paths: Vec::new(),
                project_hook_source_paths: Vec::new(),
                pre_session_hook_source_paths: Vec::new(),
                runtime_hook_source_paths: Vec::new(),
            }
        }
        fn kernel_tools(&self) -> Option<&dyn maho_ext_api::ExtensionKernelTools> {
            None
        }
        fn request_reload(&self) -> maho_ext_api::ExtensionFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn stop_session(
            &self,
            _source: &str,
        ) -> maho_ext_api::ExtensionFuture<'_, maho_ext_api::SessionStopReport> {
            let log = self.log.clone();
            Box::pin(async move {
                log.lock().expect("lock log").push("stop".into());
                Ok(maho_ext_api::SessionStopReport::default())
            })
        }
    }

    let saw_is_idle = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let a = A {
        idle: Arc::new(std::sync::atomic::AtomicBool::new(initially_idle)),
        log: Arc::new(Mutex::new(Vec::new())),
        saw_is_idle: saw_is_idle.clone(),
    };
    struct SM {
        inner: Arc<dyn SessionManager>,
        actions: Arc<dyn maho_ext_api::ExtensionContextActions>,
        fail_abort_once: bool,
        saw_is_idle: Arc<std::sync::atomic::AtomicBool>,
    }
    impl ToolSessionManager for SM {
        fn session_id(&self) -> &str {
            self.inner.session_id()
        }
        fn session_file(&self) -> Option<&Path> {
            self.inner.session_file()
        }
    }
    impl SessionManager for SM {
        fn get_entries(&self) -> Vec<maho_ext_api::SessionEntry> {
            self.inner.get_entries()
        }
        fn get_branch(&self) -> Vec<maho_ext_api::SessionEntry> {
            self.inner.get_branch()
        }
        fn get_leaf_id(&self) -> Option<String> {
            self.inner.get_leaf_id()
        }
        fn get_session_name(&self) -> Option<String> {
            self.inner.get_session_name()
        }
        fn extension_context_actions(&self) -> Option<&dyn maho_ext_api::ExtensionContextActions> {
            // Once `ctx.is_idle()` has observed the busy turn through `A::is_idle()`, refuse the
            // very next action lookup (`ctx.abort()`) so the test proves `stop_session()` still runs.
            if self.fail_abort_once
                && self
                    .saw_is_idle
                    .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return None;
            }
            Some(self.actions.as_ref())
        }
    }
    let ctx = maho_ext_api::ExtensionContext {
        ui: Arc::new(Ui),
        mode: maho_ext_api::ExtensionMode::Tui,
        has_ui: true,
        cwd: std::env::temp_dir(),
        agent_dir: std::env::temp_dir(),
        session_manager: Arc::new(SM {
            inner: Arc::new(S),
            actions: Arc::new(a.clone()),
            fail_abort_once,
            saw_is_idle,
        }),
        model_registry: Arc::new(R),
        model: None,
        thinking_level: None,
        service_tier: None,
        effective_service_tier: None,
        scoped_models: Vec::new(),
        goal_store_file: None,
        loaded_extension_paths: Vec::new(),
        signal: None,
        steering_signal: None,
        is_idle_fn: {
            let idle = a.idle.clone();
            Arc::new(move || idle.load(std::sync::atomic::Ordering::SeqCst))
        },
        // `ExtensionContext::wait_for_idle` waits on this closure, not on the actions trait, so the row 18
        // ordering is recorded where the host actually waits.
        wait_for_idle_fn: {
            let log = a.log.clone();
            Arc::new(move || {
                let log = log.clone();
                if hang_wait {
                    Box::pin(async move { std::future::pending::<()>().await })
                } else {
                    Box::pin(async move { log.lock().expect("lock log").push("wait".into()) })
                }
            })
        },
        is_project_trusted_fn: Arc::new(|| true),
        is_compacting_fn: Arc::new(|| false),
        get_system_prompt_fn: Arc::new(String::new),
        get_system_prompt_options_fn: Arc::new(maho_ext_api::BuildSystemPromptOptions::default),
        registered_mcp_servers: Vec::new(),
        update_tool_hook_status: None,
        idle_coordinator: None,
        logger: None,
        defer_macrotask: None,
        compaction_signal: Default::default(),
    };

    (ctx, a.log)
}

#[tokio::test]
async fn stop_all_ends_the_turn_before_stopping_owners() {
    let (ctx, log) = stop_test_context(false, false, false);
    let report = maho_cli::cli::stop_extension::stop_all_for_user(&ctx)
        .await
        .unwrap();
    assert!(!report.failed());
    // row 18: end the turn in flight first (abort + wait_for_idle) before stopping owners.
    assert_eq!(log.lock().unwrap().as_slice(), ["abort", "wait", "stop"]);
}

#[tokio::test]
async fn stop_all_skips_abort_and_wait_when_already_idle() {
    let (ctx, log) = stop_test_context(true, false, false);
    let report = maho_cli::cli::stop_extension::stop_all_for_user(&ctx)
        .await
        .unwrap();
    assert!(!report.failed());
    assert_eq!(log.lock().unwrap().as_slice(), ["stop"]);
}

#[tokio::test(start_paused = true)]
async fn stop_all_still_stops_owners_when_wait_for_idle_times_out() {
    let (ctx, log) = stop_test_context(false, true, false);
    let report = maho_cli::cli::stop_extension::stop_all_for_user(&ctx)
        .await
        .unwrap();
    assert!(report.failed());
    assert_eq!(log.lock().unwrap().as_slice(), ["abort", "stop"]);
    let text = format_stop_report(&report);
    assert!(
        text.contains("timed out"),
        "expected timeout failure, got: {text}"
    );
}

#[tokio::test]
async fn stop_all_still_stops_owners_when_abort_fails() {
    let (ctx, log) = stop_test_context(false, false, true);
    let report = maho_cli::cli::stop_extension::stop_all_for_user(&ctx)
        .await
        .unwrap();
    assert!(report.failed());
    assert_eq!(log.lock().unwrap().as_slice(), ["stop"]);
    let text = format_stop_report(&report);
    assert!(
        text.contains("abort failed"),
        "expected abort failure, got: {text}"
    );
}
