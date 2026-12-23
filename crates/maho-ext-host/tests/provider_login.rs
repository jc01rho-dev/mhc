use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};

use maho_ai::auth::types::{ModelAuth, OAuthAuth, OAuthCredential, ProviderAuthInteraction};
use maho_ai::utils::abort::AbortSignal;
use maho_core::agent_session_runtime::ExtensionModelRuntimeActions;
use maho_core::model_runtime::{CreateModelRuntimeOptions, ModelRuntime};
use maho_ext_api::{
    EventKind, EventResult, Extension, ExtensionApi, ExtensionSessionProfile, ProviderConfig,
    SourceInfo,
};
use maho_ext_host::ExtensionRunner;
use maho_ext_host::loader::{NativeExtensionFactory, load_extensions};
use maho_omo_claude_code::acquire::ClaudeCodeDownloadProgress;
use maho_omo_claude_code::{
    CLAUDE_CODE_EXECUTABLE_ENV, CLAUDE_CODE_PIN_FILE, CLAUDE_CODE_PROVIDER,
    ClaudeCodeComponentOptions, ClaudeCodeEnvironment, create_claude_code_component,
};
use tokio::sync::{Notify, mpsc};

#[path = "provider_login_cases.rs"]
mod cases;

const ARCHIVE: &[u8] = &[
    31, 139, 8, 0, 0, 0, 0, 0, 2, 255, 237, 211, 49, 14, 194, 48, 12, 133, 97, 207, 156, 162, 39,
    0, 167, 40, 244, 60, 38, 184, 8, 209, 161, 42, 137, 212, 227, 19, 88, 16, 93, 152, 64, 72, 253,
    191, 229, 89, 94, 188, 248, 141, 150, 174, 118, 246, 93, 26, 172, 156, 92, 190, 66, 171, 46,
    198, 103, 86, 203, 84, 109, 247, 175, 249, 177, 15, 26, 195, 65, 26, 149, 31, 40, 183, 108, 83,
    61, 47, 235, 212, 95, 230, 92, 38, 111, 124, 246, 84, 178, 29, 7, 223, 8, 214, 99, 124, 235,
    255, 182, 190, 193, 63, 244, 63, 180, 29, 253, 167, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    248, 232, 14, 149, 219, 85, 139, 0, 40, 0, 0,
];
const INTEGRITY: &str = "sha512-XEHkfAnMQ/bBmyrOtKOfzgEQ7NncBg0bEI7agJKo252NajgBqRdTmD4PiFX533I6G/lq7yEGn6OE45pFfab7gA==";
const OTHER_PROVIDER: &str = "other-login-fixture";

type Environment = Arc<Mutex<BTreeMap<String, String>>>;

struct FixtureOAuth {
    environment: Environment,
    requires_executable: bool,
    calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl OAuthAuth for FixtureOAuth {
    fn name(&self) -> &str {
        "fixture"
    }
    async fn login(&self, _: &ProviderAuthInteraction) -> anyhow::Result<OAuthCredential> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.requires_executable {
            let path = self
                .environment
                .lock()
                .expect("environment")
                .get(CLAUDE_CODE_EXECUTABLE_ENV)
                .cloned();
            if !path
                .as_ref()
                .is_some_and(|path| std::path::Path::new(path).is_file())
            {
                anyhow::bail!("executable unavailable at OAuth login");
            }
        }
        Ok(OAuthCredential::new("access", "refresh", f64::MAX))
    }
    async fn refresh(
        &self,
        credential: &OAuthCredential,
        _: &AbortSignal,
    ) -> anyhow::Result<OAuthCredential> {
        Ok(credential.clone())
    }
    async fn to_auth(&self, _: &OAuthCredential) -> anyhow::Result<ModelAuth> {
        Ok(ModelAuth::default())
    }
}

struct FixtureProviders {
    claude: Arc<FixtureOAuth>,
    other: Arc<FixtureOAuth>,
}
impl Extension for FixtureProviders {
    fn register(&self, api: &mut ExtensionApi) {
        for (name, oauth) in [
            (CLAUDE_CODE_PROVIDER, Arc::clone(&self.claude)),
            (OTHER_PROVIDER, Arc::clone(&self.other)),
        ] {
            api.register_provider(
                name,
                ProviderConfig {
                    oauth: Some(oauth),
                    ..Default::default()
                },
            )
            .expect("register fixture provider");
        }
    }
}

/// Records the system prompt each `provider_login_start` handler reads from its context.
struct PromptObserver(Arc<Mutex<Vec<String>>>);
impl Extension for PromptObserver {
    fn register(&self, api: &mut ExtensionApi) {
        let prompts = Arc::clone(&self.0);
        api.on(
            EventKind::ProviderLoginStart,
            Arc::new(move |_, ctx| {
                prompts
                    .lock()
                    .expect("prompts")
                    .push(ctx.get_system_prompt());
                Box::pin(async { Ok(EventResult::None) })
            }),
        );
    }
}

struct Fixture {
    _directory: tempfile::TempDir,
    runner: ExtensionRunner,
    runtime: ModelRuntime,
    environment: Environment,
    requests: Arc<AtomicUsize>,
    login_calls: Arc<AtomicUsize>,
    fail_next_download: Arc<AtomicBool>,
    started: mpsc::UnboundedReceiver<()>,
    release: Arc<Notify>,
    oauth: Weak<FixtureOAuth>,
    login_prompts: Arc<Mutex<Vec<String>>>,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("temporary directory");
        std::fs::write(
            directory.path().join(CLAUDE_CODE_PIN_FILE),
            serde_json::json!({
                "name": "@fixture/claude", "version": "1.0.0", "integrity": INTEGRITY,
                "claudeCodeVersion": "1.0.0"
            })
            .to_string(),
        )
        .expect("write pin");
        let models_path = directory.path().join("models.json");
        std::fs::write(&models_path, serde_json::json!({"providers": {
            "anthropic-subscription": {"api":"openai-completions","baseUrl":"http://localhost/v1","models":[{"id":"fixture"}]},
            "other-login-fixture": {"api":"openai-completions","baseUrl":"http://localhost/v1","models":[{"id":"fixture"}]}
        }}).to_string()).expect("write provider configuration");
        let runtime = ModelRuntime::create_sync(CreateModelRuntimeOptions {
            models_path: Some(models_path),
            agent_dir: Some(directory.path().to_owned()),
            providers: Some(Vec::new()),
            ..Default::default()
        })
        .expect("model runtime");
        let environment: Environment = Arc::default();
        let get_environment = Arc::clone(&environment);
        let set_environment = Arc::clone(&environment);
        let env = ClaudeCodeEnvironment {
            get: Arc::new(move |key| {
                get_environment
                    .lock()
                    .expect("environment")
                    .get(key)
                    .cloned()
            }),
            set: Arc::new(move |key, value| {
                set_environment
                    .lock()
                    .expect("environment")
                    .insert(key.to_owned(), value.to_owned());
            }),
        };
        let requests = Arc::new(AtomicUsize::new(0));
        let fetch_requests = Arc::clone(&requests);
        let fail_next_download = Arc::new(AtomicBool::new(false));
        let fetch_failure = Arc::clone(&fail_next_download);
        let release = Arc::new(Notify::new());
        let fetch_release = Arc::clone(&release);
        let (started_tx, started) = mpsc::unbounded_channel();
        let component = create_claude_code_component(ClaudeCodeComponentOptions {
            env: Some(env),
            exec_path: Some(directory.path().to_owned()),
            which: Some(Arc::new(|_| None)),
            fetch: Some(Arc::new(move |_, progress| {
                let requests = Arc::clone(&fetch_requests);
                let release = Arc::clone(&fetch_release);
                let fail_next = Arc::clone(&fetch_failure);
                let started = started_tx.clone();
                Box::pin(async move {
                    requests.fetch_add(1, Ordering::SeqCst);
                    started.send(()).expect("test observes download start");
                    release.notified().await;
                    if fail_next.swap(false, Ordering::SeqCst) {
                        return Err("fixture download failed".to_owned());
                    }
                    progress(ClaudeCodeDownloadProgress {
                        received_bytes: ARCHIVE.len() as u64,
                        total_bytes: Some(ARCHIVE.len() as u64),
                    });
                    Ok(ARCHIVE.to_vec())
                })
            })),
        });
        let login_calls = Arc::new(AtomicUsize::new(0));
        let claude = Arc::new(FixtureOAuth {
            environment: Arc::clone(&environment),
            requires_executable: true,
            calls: Arc::clone(&login_calls),
        });
        let oauth = Arc::downgrade(&claude);
        let other = Arc::new(FixtureOAuth {
            environment: Arc::clone(&environment),
            requires_executable: false,
            calls: Arc::new(AtomicUsize::new(0)),
        });
        let login_prompts: Arc<Mutex<Vec<String>>> = Arc::default();
        let loaded = load_extensions(
            vec![
                NativeExtensionFactory {
                    path: "claude-code".into(),
                    source_info: SourceInfo::default(),
                    extension: Box::new(component),
                },
                NativeExtensionFactory {
                    path: "providers".into(),
                    source_info: SourceInfo::default(),
                    extension: Box::new(FixtureProviders { claude, other }),
                },
                NativeExtensionFactory {
                    path: "prompt-observer".into(),
                    source_info: SourceInfo::default(),
                    extension: Box::new(PromptObserver(Arc::clone(&login_prompts))),
                },
            ],
            directory.path(),
            ExtensionSessionProfile::default(),
        );
        assert!(loaded.errors.is_empty(), "extension loading failed");
        let mut runner = ExtensionRunner::new(
            loaded.extensions,
            loaded.runtime,
            loaded.events,
            super::runner::context(),
        );
        runner
            .bind_providers(Arc::new(ExtensionModelRuntimeActions(Mutex::new(
                runtime.clone(),
            ))))
            .expect("bind providers");
        Self {
            _directory: directory,
            runner,
            runtime,
            environment,
            requests,
            login_calls,
            fail_next_download,
            started,
            release,
            oauth,
            login_prompts,
        }
    }
}
