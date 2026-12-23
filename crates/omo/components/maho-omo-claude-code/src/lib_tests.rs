use super::*;
use maho_ext_api::{
    EventBus, ExtensionRuntime, ExtensionSessionProfile, LoadedExtension, SourceInfo,
};

#[test]
fn login_handler_is_registered_only_when_a_pin_exists() {
    let directory = tempfile::tempdir().expect("temporary runtime directory");
    let environment = ClaudeCodeEnvironment {
        get: Arc::new(|_| None),
        set: Arc::new(|_, _| {}),
    };
    let component = create_claude_code_component(ClaudeCodeComponentOptions {
        env: Some(environment),
        exec_path: Some(directory.path().to_owned()),
        ..Default::default()
    });
    let api = || {
        ExtensionApi::new(
            LoadedExtension::new(
                "claude-code",
                directory.path().to_owned(),
                SourceInfo::default(),
            ),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            ExtensionRuntime::default(),
        )
    };
    let mut without_pin = api();
    component.register(&mut without_pin);
    assert!(
        !without_pin
            .registered
            .handlers
            .contains_key(&EventKind::ProviderLoginStart)
    );

    std::fs::write(
        directory.path().join(CLAUDE_CODE_PIN_FILE),
        r#"{"name":"@test/claude","version":"1.0.0","integrity":"sha512-test"}"#,
    )
    .expect("write pin");
    let mut with_pin = api();
    component.register(&mut with_pin);
    assert!(
        with_pin
            .registered
            .handlers
            .contains_key(&EventKind::ProviderLoginStart)
    );
}
