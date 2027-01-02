use maho_codemode::{
    kernels::{js::context_manager::JavaScriptKernel, session_env::model_environment_from},
    tool::{
        detached_cell_manager::EvalDetachedCellManager, eval_tool::create_eval_tool,
        eval_tool_options::*, image_resize::*, types::*,
    },
};
use maho_tools::definition::{AbortSignal, ToolCall, ToolContent, ToolContext, ToolSessionManager};
use serde_json::json;
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

struct Manager(Arc<JavaScriptKernel>);
impl EvalKernelManager for Manager {
    fn get_kernel(&self, _: EvalLanguage) -> EvalKernelFuture<'_, Arc<dyn EvalKernel>> {
        Box::pin(async { Ok(self.0.clone() as Arc<dyn EvalKernel>) })
    }
}
struct Context(maho_ai::model::Model);
impl ToolSessionManager for Context {
    fn session_id(&self) -> &str {
        "image-context"
    }
    fn session_file(&self) -> Option<&Path> {
        None
    }
}
impl ToolContext for Context {
    fn cwd(&self) -> &Path {
        Path::new(env!("CARGO_MANIFEST_DIR"))
    }
    fn model(&self) -> Option<&maho_ai::model::Model> {
        Some(&self.0)
    }
    fn thinking_level(&self) -> Option<maho_ai::types::ThinkingLevel> {
        None
    }
    fn session_manager(&self) -> &dyn ToolSessionManager {
        self
    }
    fn goal_store_file(&self) -> Option<&Path> {
        None
    }
}
struct Images;
impl EvalImageSdk for Images {
    fn resize_image<'a>(
        &'a self,
        bytes: Vec<u8>,
        mime: &'a str,
        _: Option<usize>,
    ) -> ImageFuture<'a, Option<ResizedImage>> {
        Box::pin(async move {
            assert!(bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(&b"WEBP"[..]));
            assert_eq!(mime, "image/webp");
            Ok(None)
        })
    }
    fn convert_to_png<'a>(
        &'a self,
        data: &'a str,
        mime: &'a str,
    ) -> ImageFuture<'a, Option<EvalImageContent>> {
        Box::pin(async move {
            assert!(!data.is_empty());
            assert_eq!(mime, "image/webp");
            Ok(Some(EvalImageContent {
                data: "png-fixture".into(),
                mime_type: "image/png".into(),
            }))
        })
    }
}
struct Executor;
impl maho_codemode::bridges::output_bridge::OutputExecuteTool for Executor {
    fn execute_tool<'a>(
        &'a self,
        _: &'a str,
        _: serde_json::Value,
        _: maho_ext_api::ExecuteToolOptions,
    ) -> maho_ext_api::ExecuteToolFuture<'a> {
        Box::pin(async { panic!("display must not call host tools") })
    }
}

#[tokio::test]
async fn callable_eval_uses_each_invocations_model_for_display_images() {
    let kernel = Arc::new(
        JavaScriptKernel::start(
            Path::new(env!("CARGO_MANIFEST_DIR")),
            "image-context",
            4,
            None,
        )
        .await
        .unwrap(),
    );
    let options = Arc::new(CreateEvalToolOptions {
        bindings: None,
        completion_handles: std::sync::Arc::new(Default::default()),
        resolve_secret_for_fill: None,
        eval_handle_host: None,
        owner_session_id: None,
        register_detached_cell_job: None,
        kernel_manager: Arc::new(Manager(kernel.clone())),
        executor: Arc::new(Executor),
        list_tools: None,
        complete: None,
        settings: Default::default(),
        artifacts_dir: None,
        image_sdk: Arc::new(Images),
        cell_manager: Arc::new(Mutex::new(EvalDetachedCellManager::new(Default::default()))),
        on_cell_settled: None,
        prompt: Default::default(),
        runtimes: HashMap::new(),
        mode: "print".into(),
        active_kernel_preludes: None,
    });
    let tool = create_eval_tool(options).unwrap();
    let mut results = Vec::new();
    for (id, provider, api, expected) in [
        ("provider", "ollama", "openai-responses", "image/png"),
        ("api", "other", "ollama-chat", "image/png"),
        ("normal", "openai", "openai-responses", "image/webp"),
    ] {
        let context=Context(serde_json::from_value(json!({"id":id,"name":id,"provider":provider,"api":api,"baseUrl":"http://localhost","reasoning":false,"input":["text","image"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":4096,"maxTokens":100})).unwrap());
        let result=tokio::time::timeout(Duration::from_secs(10),(tool.execute)(ToolCall {id,params:json!({"language":"js","code":"display({type:'image',mimeType:'image/webp',data:'UklGRiQAAABXRUJQVlA4IBgAAAAwAQCdASoBAAEAAUAmJaQAA3AA/v89WAAAAA=='})","summary":"display image","on_timeout":"error"}),signal:AbortSignal::default(),on_update:None,context:Some(&context)})).await;
        results.push((result, expected));
    }
    kernel.close().await.unwrap();
    assert!(kernel.pid().is_none());
    eprintln!("cleanup: model-context worker closed; pid None");
    for (result, expected) in results {
        let result = result.unwrap().unwrap();
        let image = result.content.iter().find_map(|content| match content {
            ToolContent::Image { mime_type, .. } => Some(mime_type.as_str()),
            _ => None,
        });
        assert_eq!(image, Some(expected), "{result:?}");
    }
}

#[tokio::test]
async fn callable_eval_refreshes_model_env_per_invocation() {
    struct EnvContext {
        model: maho_ai::model::Model,
        thinking_level: Option<maho_ai::types::ThinkingLevel>,
    }
    impl ToolSessionManager for EnvContext {
        fn session_id(&self) -> &str {
            "model-env-tool"
        }
        fn session_file(&self) -> Option<&Path> {
            None
        }
    }
    impl ToolContext for EnvContext {
        fn cwd(&self) -> &Path {
            Path::new(env!("CARGO_MANIFEST_DIR"))
        }
        fn model(&self) -> Option<&maho_ai::model::Model> {
            Some(&self.model)
        }
        fn thinking_level(&self) -> Option<maho_ai::types::ThinkingLevel> {
            self.thinking_level
        }
        fn session_manager(&self) -> &dyn ToolSessionManager {
            self
        }
        fn goal_store_file(&self) -> Option<&Path> {
            None
        }
    }
    let make_model = |provider: &str, id: &str| -> maho_ai::model::Model {
        serde_json::from_value(json!({"id":id,"name":id,"provider":provider,"api":"openai-responses","baseUrl":"http://localhost","reasoning":false,"input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":4096,"maxTokens":100})).unwrap()
    };
    let kernel = Arc::new(
        JavaScriptKernel::start(
            Path::new(env!("CARGO_MANIFEST_DIR")),
            "model-env-tool",
            4,
            Some(model_environment_from(
                Some(("alpha", "initial")),
                Some("high"),
            )),
        )
        .await
        .unwrap(),
    );
    let options = Arc::new(CreateEvalToolOptions {
        bindings: None,
        completion_handles: std::sync::Arc::new(Default::default()),
        resolve_secret_for_fill: None,
        eval_handle_host: None,
        owner_session_id: None,
        register_detached_cell_job: None,
        kernel_manager: Arc::new(Manager(kernel.clone())),
        executor: Arc::new(Executor),
        list_tools: None,
        complete: None,
        settings: Default::default(),
        artifacts_dir: None,
        image_sdk: Arc::new(Images),
        cell_manager: Arc::new(Mutex::new(EvalDetachedCellManager::new(Default::default()))),
        on_cell_settled: None,
        prompt: Default::default(),
        runtimes: HashMap::new(),
        mode: "print".into(),
        active_kernel_preludes: None,
    });
    let tool = create_eval_tool(options).unwrap();
    let code = "print([process.env.PI_PROVIDER, process.env.PI_MODEL, process.env.PI_REASONING_LEVEL].map(String).join('|'))";
    let contexts = [
        Some(EnvContext {
            model: make_model("beta", "next"),
            thinking_level: None,
        }),
        Some(EnvContext {
            model: make_model("gamma", "last"),
            thinking_level: Some(maho_ai::types::ThinkingLevel::Low),
        }),
        Some(EnvContext {
            model: make_model("delta", "last"),
            thinking_level: None,
        }),
        None,
    ];
    let mut outputs = Vec::new();
    for (idx, ctx) in contexts.iter().enumerate() {
        let id = format!("env-{idx}");
        let result = tokio::time::timeout(
            Duration::from_secs(15),
            (tool.execute)(ToolCall {
                id: &id,
                params: json!({"language":"js","code":code,"summary":"model env","on_timeout":"error"}),
                signal: AbortSignal::default(),
                on_update: None,
                context: ctx.as_ref().map(|c| c as &dyn ToolContext),
            }),
        )
        .await;
        outputs.push(result);
    }
    kernel.close().await.unwrap();
    let texts: Vec<String> = outputs
        .into_iter()
        .map(|result| {
            let result = result.expect("bounded").expect("cell");
            result
                .content
                .into_iter()
                .filter_map(|content| match content {
                    ToolContent::Text { text, .. } => Some(text),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect();
    for (text, expected) in texts.iter().zip([
        "beta|next|undefined",
        "gamma|last|low",
        "delta|last|undefined",
        "delta|last|undefined",
    ]) {
        assert!(text.contains(expected), "expected {expected} in {text:?}");
    }
}

/// senpi#8614 extension-session-env.test.ts "keeps js bindings but refreshes the model environment on each
/// call": one warm kernel started on `alpha/initial/high` sees each cell's own model environment, a
/// provider-only switch drops the level, and a cell without one keeps the previous values.
#[tokio::test]
async fn kernel_refreshes_model_env_per_cell() {
    let kernel = JavaScriptKernel::start(
        Path::new(env!("CARGO_MANIFEST_DIR")),
        "model-env",
        4,
        Some(model_environment_from(
            Some(("alpha", "initial")),
            Some("high"),
        )),
    )
    .await
    .unwrap();
    let mut reprs = Vec::new();
    for (cell_id, model_env) in [
        (
            "first",
            Some(model_environment_from(Some(("beta", "next")), None)),
        ),
        (
            "warm",
            Some(model_environment_from(Some(("gamma", "last")), Some("low"))),
        ),
        (
            "provider-only",
            Some(model_environment_from(Some(("delta", "last")), None)),
        ),
        ("unchanged", None),
    ] {
        let result = tokio::time::timeout(
            Duration::from_secs(15),
            kernel.run_eval(EvalKernelRunInput {
                model_env,
                cell_id: cell_id.into(),
                code: "[process.env.PI_PROVIDER, process.env.PI_MODEL, process.env.PI_REASONING_LEVEL].map(String).join('|')".into(),
                ..Default::default()
            }),
        )
        .await;
        reprs.push(result.map(|result| result.map(|value| value["valueRepr"].clone())));
    }
    kernel.close().await.unwrap();
    let reprs: Vec<_> = reprs
        .into_iter()
        .map(|repr| repr.expect("bounded").expect("cell"))
        .collect();
    assert_eq!(
        reprs,
        [
            "\"beta|next|undefined\"",
            "\"gamma|last|low\"",
            "\"delta|last|undefined\"",
            "\"delta|last|undefined\"",
        ]
    );
}
