use maho_ext_api::*;
use std::{collections::BTreeMap, sync::Arc};
/// A UI whose grant prompt is observed, not assumed: the grant prompt is the one titled
/// `Project MCP server … wants: …` with `Allow`/`Deny` choices. The first such prompt (during attach) is denied
/// at once; a later one is reported on `entered` and held until its signal aborts. Any other select is answered
/// `None` without being counted as a grant prompt.
struct BlockingUi {
    entered: tokio::sync::mpsc::UnboundedSender<AbortSignal>,
    calls: std::sync::atomic::AtomicUsize,
}
impl ExtensionUi for BlockingUi {
    fn select<'a>(
        &'a self,
        title: &'a str,
        choices: &'a [String],
        options: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, Option<String>> {
        Box::pin(async move {
            let is_grant_prompt = title.starts_with("Project MCP server")
                && title.contains("wants:")
                && choices.iter().any(|choice| choice == "Allow")
                && choices.iter().any(|choice| choice == "Deny");
            if !is_grant_prompt {
                return None;
            }
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.calls.load(std::sync::atomic::Ordering::SeqCst) == 1 {
                return None;
            }
            let signal = options.signal.expect("reauthorization passes signal");
            self.entered
                .send(signal.clone())
                .expect("grant entry observer");
            signal.cancelled().await;
            None
        })
    }
    fn confirm<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, bool> {
        Box::pin(async { true })
    }
    fn input<'a>(
        &'a self,
        _: &'a str,
        _: Option<&'a str>,
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
    fn notify(&self, _: &str, _: NotificationType) {}
    fn set_status(&self, _: &str, _: Option<&str>) {}
    fn set_widget(&self, _: &str, _: Option<WidgetContent>, _: ExtensionWidgetOptions) {}
    fn set_header(&self, _: Option<ComponentFactory>) {}
    fn set_footer(&self, _: Option<ComponentFactory>) {}
    fn set_title(&self, _: &str) {}
    fn paste_to_editor(&self, _: &str) {}
    fn set_editor_text(&self, _: &str) {}
    fn get_editor_text(&self) -> String {
        String::new()
    }
    fn custom(&self, _: ComponentFactory, _: CustomUiOptions) -> ExtensionFuture<'_, JsonValue> {
        Box::pin(async { Err("custom UI must not be used".into()) })
    }
    fn theme(&self) -> Theme {
        Theme::default()
    }
}
/// A trusted project's remote skill server withholds an ungranted reference, so a fresh connect reauthorizes; disabling
/// the server mid-prompt aborts the prompt's signal and the connect fails.
#[tokio::test]
async fn real_service_reauthorization_disable_cancels_prompt_and_prevents_spawn() {
    let root = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("mcp.json"),
        r#"{"probe":{"type":"http","url":"https://example.invalid/mcp","auth":false,"headers":{"X-Probe":"${MISSING_TOKEN}"}}}"#,
    )
    .unwrap();
    let declarations =
        maho_ext_mcp::skills::parse_skill_mcp_declarations(&[maho_ext_mcp::skills::SkillLike {
            name: "fixture".into(),
            file_path: root.path().join("SKILL.md"),
            base_dir: root.path().into(),
            scope: Some("project".into()),
            ..Default::default()
        }])
        .await;
    let registry = Arc::new(maho_ext_mcp::host_registry::HostMcpRegistry::default());
    let mut service = maho_ext_mcp::service::McpService::new(registry.clone(), 73);
    service
        .attach_session(root.path(), agent.path(), &BTreeMap::new(), true, &[])
        .await
        .unwrap();
    let (entered, mut events) = tokio::sync::mpsc::unbounded_channel();
    service.set_elicitation_ui(Some(Arc::new(BlockingUi {
        entered,
        calls: Default::default(),
    })));
    // Initial denial is followed by a fresh-connect reauthorization.
    service
        .attach_skill_mcp_servers(&declarations)
        .await
        .unwrap();
    // The attach races its startup connect with deadline 0, so that connect settles in the
    // background; wait for the deferred attach (and its first materialization) before the
    // fresh-connect reauthorization below.
    service.when_attach_settled().await;
    let connection = service.connections["probe"]
        .entry
        .lock()
        .await
        .connection
        .clone();
    // Attach may have left a connect in flight; joining it would make this connect a no-op and the
    // reauthorization prompt below would never fire. Wait until that attempt has settled (the state leaves
    // `Connecting`), so the connect below is a fresh one that prompts again.
    let mut states = connection.on_state_change();
    while matches!(
        connection.state(),
        maho_ext_mcp::connection::ServerConnectionState::Connecting
    ) {
        match tokio::time::timeout(std::time::Duration::from_secs(10), states.recv()).await {
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => break,
        }
    }
    let pending = tokio::spawn({
        let connection = connection.clone();
        async move { connection.connect().await }
    });
    let signal = tokio::time::timeout(std::time::Duration::from_secs(3), events.recv())
        .await
        .unwrap()
        .unwrap();
    connection.disable().await.unwrap();
    // Disable must synchronously abort the same signal supplied to the UI,
    // without waiting for the pending connect task to be scheduled again.
    assert!(signal.is_aborted());
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(3), pending)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    service.dispose().await.unwrap();
    registry.dispose().await.unwrap();
}

/// senpi#8433 (upstream 3796 "offers no grant and spawns nothing"): an untrusted project's skill server is refused at
/// attach, before any grant prompt, spawn or grant write, and every later re-read refuses it again without a new warning.
#[tokio::test]
async fn real_service_refuses_an_untrusted_project_skill_server_before_any_prompt() {
    let root = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("mcp.json"),
        r#"{"probe":{"command":"${MISSING_TOKEN}"}}"#,
    )
    .unwrap();
    let declarations =
        maho_ext_mcp::skills::parse_skill_mcp_declarations(&[maho_ext_mcp::skills::SkillLike {
            name: "fixture".into(),
            file_path: root.path().join("SKILL.md"),
            base_dir: root.path().into(),
            scope: Some("project".into()),
            ..Default::default()
        }])
        .await;
    let registry = Arc::new(maho_ext_mcp::host_registry::HostMcpRegistry::default());
    let mut service = maho_ext_mcp::service::McpService::new(registry.clone(), 73);
    service
        .attach_session(root.path(), agent.path(), &BTreeMap::new(), false, &[])
        .await
        .unwrap();
    let (entered, mut events) = tokio::sync::mpsc::unbounded_channel();
    let ui = Arc::new(BlockingUi {
        entered,
        calls: Default::default(),
    });
    let presented: Arc<dyn ExtensionUi> = ui.clone();
    service.set_elicitation_ui(Some(presented));
    let warnings = service
        .attach_skill_mcp_servers(&declarations)
        .await
        .unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("not trusted"), "{}", warnings[0]);
    assert!(warnings[0].contains("(skill fixture)"), "{}", warnings[0]);
    assert!(!service.connections.contains_key("probe"));
    assert!(
        service
            .config
            .as_ref()
            .is_none_or(|config| !config.servers.contains_key("probe"))
    );
    assert!(
        service
            .attach_skill_mcp_servers(&declarations)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(!service.connections.contains_key("probe"));
    assert_eq!(ui.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(events.try_recv().is_err());
    assert!(!agent.path().join("mcp-env-grants.json").exists());
    service.dispose().await.unwrap();
    registry.dispose().await.unwrap();
}

/// A trusted project's skill server (the only kind that starts, senpi#8433) keeps one authority across re-reads, and
/// an edit to its declaration is seen before the next spawn.
#[tokio::test]
async fn service_reload_reuses_identity_but_an_edit_is_seen_before_spawn() {
    use maho_ext_mcp::project_skill_policy::*;
    let root = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let source = root.path().join("mcp.json");
    std::fs::write(
        &source,
        r#"{"probe":{"command":"server","args":["${TOKEN}"]}}"#,
    )
    .unwrap();
    let skill = maho_ext_mcp::skills::SkillLike {
        name: "fixture".into(),
        file_path: root.path().join("SKILL.md"),
        base_dir: root.path().into(),
        scope: Some("project".into()),
        ..Default::default()
    };
    let registry = Arc::new(maho_ext_mcp::host_registry::HostMcpRegistry::default());
    let mut service = maho_ext_mcp::service::McpService::new(registry.clone(), 74);
    service
        .attach_session(
            root.path(),
            agent.path(),
            &BTreeMap::from([("TOKEN".into(), "secret".into())]),
            true,
            &[],
        )
        .await
        .unwrap();
    let declarations =
        maho_ext_mcp::skills::parse_skill_mcp_declarations(std::slice::from_ref(&skill)).await;
    service
        .attach_skill_mcp_servers(&declarations)
        .await
        .unwrap();
    let config = service.config.as_ref().unwrap().servers["probe"]
        .config
        .as_ref()
        .unwrap();
    let authority = get_project_mcp_authority(config).unwrap();
    let connection = service.connections["probe"]
        .entry
        .lock()
        .await
        .connection
        .clone();
    service
        .attach_skill_mcp_servers(&declarations)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(
        &authority,
        &get_project_mcp_authority(
            service.config.as_ref().unwrap().servers["probe"]
                .config
                .as_ref()
                .unwrap()
        )
        .unwrap()
    ));
    assert!(Arc::ptr_eq(
        &connection,
        &service.connections["probe"].entry.lock().await.connection
    ));
    assert_eq!(
        authority.resolve().await.unwrap().config.args.unwrap(),
        ["secret"]
    );
    std::fs::write(
        &source,
        r#"{"probe":{"command":"changed","args":["${TOKEN}"]}}"#,
    )
    .unwrap();
    assert!(authority.resolve().await.is_err());
    let declarations = maho_ext_mcp::skills::parse_skill_mcp_declarations(&[skill]).await;
    service
        .attach_skill_mcp_servers(&declarations)
        .await
        .unwrap();
    assert!(!Arc::ptr_eq(
        &connection,
        &service.connections["probe"].entry.lock().await.connection
    ));
    service.dispose().await.unwrap();
    registry.dispose().await.unwrap();
}
