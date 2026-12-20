//! What a session hands the children it starts: its permission mode, read when each run starts.
//! Runs are driven by a fake runner; every wait is on an exact event with a bounded timeout.
use super::*;
use crate::record::TaskRecord;
use crate::runner::{BoxFuture, ProcessRunner, RunOutcome, RunSpec};

const LIMIT: Duration = Duration::from_secs(10);

/// Writes `echo:<prompt>` and exits 0; a prompt containing `hold` first waits for
/// [`Fake::release`] (or a cancel). Each run's spec is kept.
struct Fake {
    specs: Mutex<Vec<RunSpec>>,
    release: tokio::sync::Semaphore,
}

impl TaskRunner for Fake {
    fn run<'a>(
        &'a self,
        spec: &'a RunSpec,
        cancel: CancelToken,
        on_start: Box<dyn FnOnce(Option<u32>) + Send + 'a>,
    ) -> BoxFuture<'a, RunOutcome> {
        Box::pin(async move {
            on_start(None);
            lock(&self.specs).push(spec.clone());
            if spec.prompt.contains("hold") {
                tokio::select! {
                    permit = self.release.acquire() => permit.expect("semaphore open").forget(),
                    () = cancel.cancelled() => {
                        return RunOutcome { cancelled: true, ..RunOutcome::default() };
                    }
                }
            }
            std::fs::write(&spec.output_path, format!("echo:{}", spec.prompt)).expect("output");
            RunOutcome {
                exit_code: Some(0),
                ..RunOutcome::default()
            }
        })
    }
}

fn config(dir: &Path, runner: Arc<dyn TaskRunner>) -> TaskExtension {
    TaskExtension {
        agent_dir: Some(dir.join("agent")),
        runner,
        available_models: Arc::new(|| vec!["p/m".to_owned()]),
        isolation: None,
        observers: Vec::new(),
        hooks: HookChain::default(),
        addons: Vec::new(),
        project_trusted: false,
    }
}

struct Harness {
    _dir: tempfile::TempDir,
    scope: TaskScope,
    fake: Arc<Fake>,
}

impl Harness {
    /// A session with the configuration `view` and `runtime` (its flags), as a live session has.
    fn with_runtime(view: Value, runtime: ExtensionRuntime) -> Self {
        let dir = tempfile::tempdir().expect("tmp");
        let fake = Arc::new(Fake {
            specs: Mutex::default(),
            release: tokio::sync::Semaphore::new(0),
        });
        let runner: Arc<dyn TaskRunner> = fake.clone();
        let mut scope = TaskScope::detached(
            config(dir.path(), runner),
            dir.path().to_path_buf(),
            "S",
            view,
        );
        Arc::get_mut(&mut scope.shared)
            .expect("a new scope is not shared yet")
            .runtime = Some(runtime);
        Self {
            _dir: dir,
            scope,
            fake,
        }
    }

    /// Starts `task` on `p/m` from the session's `task`-shaped request; returns its id.
    fn start(&self, task: &str) -> String {
        let request = self
            .scope
            .request(&json!({"task": task, "model": "p/m"}), None)
            .expect("request");
        self.scope.manager().start(request).expect("start").id
    }

    async fn settle(&self, id: &str) -> TaskRecord {
        let record = tokio::time::timeout(LIMIT, self.scope.manager().wait(id, Some(LIMIT)))
            .await
            .expect("settled in time")
            .expect("record");
        assert!(!record.status.is_active(), "{id} still {:?}", record.status);
        record
    }

    fn spec_of(&self, id: &str) -> RunSpec {
        lock(&self.fake.specs)
            .iter()
            .rev()
            .find(|spec| spec.task_id == id)
            .cloned()
            .expect("run spec")
    }
}

fn argv(spec: &RunSpec) -> Vec<String> {
    ProcessRunner::args(spec)
        .into_iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

fn value_of(args: &[String], flag: &str) -> Option<String> {
    let end = args.iter().position(|arg| arg == "--").expect("--");
    let at = args[..end].iter().position(|arg| arg == flag)?;
    Some(args[at + 1].clone())
}

/// F4: a child runs under the permission preset and rules of the session that started it, read
/// when each run starts, so neither the first run nor a resume escapes a stricter mode.
#[tokio::test]
async fn children_inherit_the_session_permission_mode() {
    let runtime = ExtensionRuntime::default();
    runtime.set_flag(
        PERMISSION_PRESET_FLAG,
        FlagValue::String("read-only".into()),
    );
    runtime.set_flag(
        PERMISSION_RULES_FLAG,
        FlagValue::String("bash=deny,edit=ask".into()),
    );
    let harness = Harness::with_runtime(json!({}), runtime.clone());
    let id = harness.start("where is it");
    harness.settle(&id).await;
    let args = argv(&harness.spec_of(&id));
    assert_eq!(
        value_of(&args, "--permission-preset").as_deref(),
        Some("read-only")
    );
    assert_eq!(
        value_of(&args, "--permission").as_deref(),
        Some("bash=deny,edit=ask")
    );

    runtime.set_flag(PERMISSION_PRESET_FLAG, FlagValue::String("ask".into()));
    harness
        .scope
        .manager()
        .resume(&id, Some("more"), true)
        .expect("resumed");
    harness.settle(&id).await;
    assert_eq!(
        value_of(&argv(&harness.spec_of(&id)), "--permission-preset").as_deref(),
        Some("ask")
    );
}
