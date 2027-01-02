use base64::Engine;
use maho_codemode::tool::{image::*, image_resize::*};
use std::sync::Arc;
struct Sdk;
impl EvalImageSdk for Sdk {
    fn resize_image<'a>(
        &'a self,
        _: Vec<u8>,
        _: &'a str,
        _: Option<usize>,
    ) -> ImageFuture<'a, Option<ResizedImage>> {
        Box::pin(async { Err("unexpected image resize".into()) })
    }
    fn convert_to_png<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> ImageFuture<'a, Option<EvalImageContent>> {
        Box::pin(async { Err("unexpected conversion".into()) })
    }
}
fn collector() -> EvalOutputCollector {
    EvalOutputCollector::new(EvalOutputOptions {
        artifact_path: None,
        head_bytes: 20480,
        tail_bytes: maho_codemode::output::streaming_output::DEFAULT_EVAL_TAIL_BYTES,
        max_columns: 768,
        provider: None,
        api: None,
        image_sdk: Arc::new(Sdk),
    })
}
#[tokio::test]
async fn markdown_and_json_display_are_retained_and_invalid_json_fails() {
    let mut collector = collector();
    collector.push("stdout\n").await.unwrap();
    let encode = |text: &str| base64::engine::general_purpose::STANDARD.encode(text);
    collector
        .display("text/markdown", &encode("# heading"))
        .await
        .unwrap();
    collector
        .display("application/json", &encode("{\"answer\":42}"))
        .await
        .unwrap();
    assert!(
        collector
            .display("application/json", &encode("{"))
            .await
            .is_err()
    );
    let result = collector.finish().await.unwrap();
    assert!(result.has_markdown);
    assert_eq!(result.json_outputs, vec![serde_json::json!({"answer":42})]);
    assert!(result.output.contains("stdout"));
    assert!(result.images.is_empty());
}
#[tokio::test]
async fn json_retention_is_capped_per_cell() {
    let mut collector = collector();
    for _ in 0..66 {
        collector.display("application/json", "NDI=").await.unwrap();
    }
    let result = collector.finish().await.unwrap();
    assert_eq!(result.json_outputs.len(), 64);
    assert!(result.output.contains("2 JSON output(s) elided"));
}

#[tokio::test]
async fn truncation_metadata_distinguishes_columns_from_bytes() {
    for (columns, length, reason) in [
        (8, 20, "columns"),
        (
            0,
            maho_codemode::output::streaming_output::DEFAULT_EVAL_TAIL_BYTES + 10,
            "bytes",
        ),
    ] {
        let mut collector = EvalOutputCollector::new(EvalOutputOptions {
            artifact_path: None,
            head_bytes: 0,
            tail_bytes: maho_codemode::output::streaming_output::DEFAULT_EVAL_TAIL_BYTES,
            max_columns: columns,
            provider: None,
            api: None,
            image_sdk: Arc::new(Sdk),
        });
        collector
            .push(&format!("{}\n", "x".repeat(length)))
            .await
            .unwrap();
        let result = collector.finish().await.unwrap();
        let meta = result.meta.unwrap();
        assert_eq!(meta["truncatedBy"], reason);
        if columns > 0 {
            assert_eq!(meta["maxColumns"], 8);
            assert!(meta.get("maxBytes").is_none());
        } else {
            assert_eq!(
                meta["maxBytes"],
                maho_codemode::output::streaming_output::DEFAULT_EVAL_TAIL_BYTES
            );
        }
    }
}

#[tokio::test]
async fn result_builder_finalizes_machine_details() {
    use maho_codemode::tool::{
        cell_runtime::{CellResultBuilder, CellState},
        types::{EvalLanguage, EvalToolInput},
    };
    let state = CellState {
        input: EvalToolInput {
            language: EvalLanguage::Js,
            code: "print(42)".into(),
            summary: "compute result".into(),
            action: None,
            timeout: None,
            on_timeout: None,
            reset: None,
            isolate: None,
        },
        runtime: None,
        started_at: 0.0,
        run_started_at: Some(1.0),
        queued_behind: None,
        on_update: None,
        tool_calls: vec![],
        tool_call_metrics: vec![],
        status_events: vec![],
        active: true,
        output: String::new(),
        phase: None,
        error: None,
        duration_ms: 0.0,
        status: "running".into(),
    };
    let mut builder = CellResultBuilder::new(
        state,
        EvalOutputOptions {
            artifact_path: None,
            head_bytes: 20480,
            tail_bytes: maho_codemode::output::streaming_output::DEFAULT_EVAL_TAIL_BYTES,
            max_columns: 768,
            provider: None,
            api: None,
            image_sdk: Arc::new(Sdk),
        },
    );
    builder.push("42\n").await.unwrap();
    let result = builder
        .finalize(&serde_json::json!({"type":"result","ok":true,"durationMs":12}))
        .await
        .unwrap();
    assert_eq!(result.details["cells"][0]["status"], "complete");
    assert_eq!(result.details["cells"][0]["output"], "42");
    assert_eq!(result.details["durationMs"], 12.0);
    assert!(result.details.get("isError").is_none());
    assert_eq!(result.details["toolCallCount"], 0);
}

#[tokio::test]
async fn cell_handler_dispatches_native_tools_and_blocks_recursive_eval() {
    use maho_codemode::tool::{
        cell_handler::{CellBridgeRuntime, CellHandler},
        cell_runtime::{CellResultBuilder, CellState},
        types::{EvalLanguage, EvalToolInput},
    };
    struct Executor;
    impl maho_codemode::bridges::output_bridge::OutputExecuteTool for Executor {
        fn execute_tool<'a>(
            &'a self,
            name: &'a str,
            _: serde_json::Value,
            _: maho_ext_api::ExecuteToolOptions,
        ) -> maho_ext_api::ExecuteToolFuture<'a> {
            Box::pin(async move {
                if matches!(name, "inactive" | "task_output") {
                    return Err(maho_ext_api::ExecuteToolError {
                        code: if name == "task_output" {
                            maho_ext_api::ExecuteToolErrorCode::Blocked
                        } else {
                            maho_ext_api::ExecuteToolErrorCode::InactiveTool
                        },
                        tool_name: name.into(),
                        message: "failure fixture".into(),
                        active_tools: vec!["echo".into()],
                    });
                }
                assert_eq!(name, "echo");
                Ok(maho_ext_api::AgentToolResult::text("reply"))
            })
        }
    }
    let state = CellState {
        input: EvalToolInput {
            language: EvalLanguage::Js,
            code: "tool.echo({})".into(),
            summary: "dispatch tool".into(),
            action: None,
            timeout: None,
            on_timeout: None,
            reset: None,
            isolate: None,
        },
        runtime: None,
        started_at: 0.0,
        run_started_at: None,
        queued_behind: None,
        on_update: None,
        tool_calls: vec![],
        tool_call_metrics: vec![],
        status_events: vec![],
        active: true,
        output: String::new(),
        phase: None,
        error: None,
        duration_ms: 0.0,
        status: "running".into(),
    };
    let builder = CellResultBuilder::new(
        state,
        EvalOutputOptions {
            artifact_path: None,
            head_bytes: 20480,
            tail_bytes: maho_codemode::output::streaming_output::DEFAULT_EVAL_TAIL_BYTES,
            max_columns: 768,
            provider: None,
            api: None,
            image_sdk: Arc::new(Sdk),
        },
    );
    let (sender, mut replies) = tokio::sync::mpsc::unbounded_channel();
    let controller = maho_ai::utils::abort::AbortController::new();
    let mut handler = CellHandler::new(
        builder,
        CellBridgeRuntime {
            binding_cell: None,
            resolve_secret_for_fill: None,
            completion_handles: std::sync::Arc::new(Default::default()),
            eval_handle_host: None,
            owner_session_id: None,
            executor: Arc::new(Executor),
            tools: None,
            complete: None,
            settings: maho_codemode::config::settings::CodemodeSettings::default(),
            signal: controller.signal(),
            deliver_reply: Arc::new(move |reply| {
                sender.send(reply).expect("reply receiver");
            }),
        },
    );
    handler
        .handle(
            &serde_json::json!({"type":"tool-call","toolName":"echo","callId":"call","args":{}}),
        )
        .await
        .unwrap();
    let reply = replies.recv().await.unwrap();
    assert_eq!(reply["value"]["text"], "reply");
    assert_eq!(handler.builder.state.tool_calls.len(), 1);
    assert_eq!(handler.builder.state.tool_call_metrics[0].ok, Some(true));
    handler.handle(&serde_json::json!({"type":"tool-call","toolName":"eval","callId":"recursive","args":{}})).await.unwrap();
    assert_eq!(replies.recv().await.unwrap()["ok"], false);
    assert_eq!(handler.builder.state.tool_calls[1]["ok"], false);
    handler.handle(&serde_json::json!({"type":"tool-call","toolName":"inactive","callId":"inactive-call","args":{}})).await.unwrap();
    let failed = replies.recv().await.unwrap();
    assert_eq!(failed["error"]["code"], "inactive_tool");
    handler.handle(&serde_json::json!({"type":"tool-call","toolName":"__output__","callId":"reserved-inactive","args":{"ids":["st_fixture"]}})).await.unwrap();
    assert_eq!(replies.recv().await.unwrap()["error"]["code"], "blocked");
    let state = handler.builder.state;
    let builder = CellResultBuilder::new(
        state,
        EvalOutputOptions {
            artifact_path: None,
            head_bytes: 20480,
            tail_bytes: maho_codemode::output::streaming_output::DEFAULT_EVAL_TAIL_BYTES,
            max_columns: 768,
            provider: None,
            api: None,
            image_sdk: Arc::new(Sdk),
        },
    );
    let mut handler = CellHandler::new(
        builder,
        CellBridgeRuntime {
            binding_cell: None,
            resolve_secret_for_fill: None,
            completion_handles: std::sync::Arc::new(Default::default()),
            eval_handle_host: None,
            owner_session_id: None,
            executor: Arc::new(Executor),
            tools: Some(Arc::new(|| Err("native catalog unavailable".into()))),
            complete: None,
            settings: Default::default(),
            signal: controller.signal(),
            deliver_reply: Arc::new(|_| {
                panic!("a failed schema-hint lookup cannot publish a reply")
            }),
        },
    );
    let failure=handler.handle(&serde_json::json!({"type":"tool-call","toolName":"__schema__","callId":"schema-failure","args":{}})).await;
    assert_eq!(failure, Err("native catalog unavailable".into()));
}

/// senpi 903b8336 eval-display-json-bounds.test.ts: a displayed value is bounded inside before it is
/// stored in jsonOutputs, so a wide value keeps its leading keys and a visible marker.
#[tokio::test]
async fn stored_display_json_is_bounded_with_visible_markers() {
    let mut collector = collector();
    let encode = |value: &serde_json::Value| {
        base64::engine::general_purpose::STANDARD.encode(value.to_string())
    };
    let records:Vec<_>=(0..300).map(|index|serde_json::json!({"id":index,"name":format!("user-{index}"),"email":format!("user-{index}@example.com"),"active":index%2==0})).collect();
    collector
        .display("application/json", &encode(&serde_json::json!(records)))
        .await
        .unwrap();
    collector
        .display(
            "application/json",
            &encode(&serde_json::json!({"payload":"x".repeat(200_000),"width":1,"height":1})),
        )
        .await
        .unwrap();
    let result = collector.finish().await.unwrap();
    let stored = result.json_outputs[0].as_array().expect("a partial array");
    assert_eq!(
        stored[0],
        serde_json::json!({"id":0,"name":"user-0","email":"user-0@example.com","active":true})
    );
    assert!(
        stored
            .last()
            .and_then(|last| last.as_str())
            .is_some_and(|last| last.contains("more items"))
    );
    assert!(result.json_outputs[0].to_string().encode_utf16().count() <= 8_000);
    assert_eq!(result.json_outputs[1]["width"], 1);
    assert!(
        result.json_outputs[1]["payload"]
            .as_str()
            .is_some_and(|payload| payload.contains("elided"))
    );
}

fn png_crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffff_u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    crc ^ 0xffff_ffff
}

fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut chunk = (data.len() as u32).to_be_bytes().to_vec();
    chunk.extend_from_slice(kind);
    chunk.extend_from_slice(data);
    chunk.extend_from_slice(&png_crc32(&chunk[4..]).to_be_bytes());
    chunk
}

fn zlib(raw: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(raw).expect("in-memory zlib write");
    encoder.finish().expect("in-memory zlib finish")
}

/// An RGBA PNG whose IDAT inflates from `raw` (upstream eval-image-payload-guard.test.ts buildValidPng).
fn png_with_pixels(width: u32, height: u32, raw: &[u8]) -> Vec<u8> {
    let mut ihdr = width.to_be_bytes().to_vec();
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    let mut png = vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
    png.extend(png_chunk(b"IHDR", &ihdr));
    png.extend(png_chunk(b"IDAT", &zlib(raw)));
    png.extend(png_chunk(b"IEND", &[]));
    png
}

fn valid_png(width: u32, height: u32) -> Vec<u8> {
    let row = 1 + width as usize * 4;
    let mut raw = vec![0_u8; row * height as usize];
    for y in 0..height as usize {
        for x in 0..width as usize {
            let offset = y * row + 1 + x * 4;
            raw[offset..offset + 4].copy_from_slice(&[(x * 60) as u8, (y * 60) as u8, 180, 255]);
        }
    }
    png_with_pixels(width, height, &raw)
}

struct PassThrough;
impl EvalImageSdk for PassThrough {
    fn resize_image<'a>(
        &'a self,
        _: Vec<u8>,
        _: &'a str,
        _: Option<usize>,
    ) -> ImageFuture<'a, Option<ResizedImage>> {
        Box::pin(async { Ok(None) })
    }
    fn convert_to_png<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> ImageFuture<'a, Option<EvalImageContent>> {
        Box::pin(async { Err("unexpected conversion".into()) })
    }
}

fn cell_builder(
    image_sdk: Arc<dyn EvalImageSdk>,
    artifact_path: Option<std::path::PathBuf>,
    head_bytes: usize,
    tail_bytes: usize,
) -> maho_codemode::tool::cell_runtime::CellResultBuilder {
    use maho_codemode::tool::{
        cell_runtime::{CellResultBuilder, CellState},
        types::{EvalLanguage, EvalToolInput},
    };
    let state = CellState {
        input: EvalToolInput {
            language: EvalLanguage::Js,
            code: "display(image)".into(),
            summary: "display".into(),
            action: None,
            timeout: None,
            on_timeout: None,
            reset: None,
            isolate: None,
        },
        runtime: None,
        started_at: 0.0,
        run_started_at: Some(0.0),
        queued_behind: None,
        on_update: None,
        tool_calls: vec![],
        tool_call_metrics: vec![],
        status_events: vec![],
        active: true,
        output: String::new(),
        phase: None,
        error: None,
        duration_ms: 0.0,
        status: "running".into(),
    };
    CellResultBuilder::new(
        state,
        EvalOutputOptions {
            artifact_path,
            head_bytes,
            tail_bytes,
            max_columns: 768,
            provider: None,
            api: None,
            image_sdk,
        },
    )
}

fn result_text(result: &maho_ext_api::AgentToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            maho_ext_api::ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn has_image(result: &maho_ext_api::AgentToolResult) -> bool {
    result
        .content
        .iter()
        .any(|block| matches!(block, maho_ext_api::ContentBlock::Image(_)))
}

/// senpi#8092 eval-image-payload-guard.test.ts (omo#14884): a truncated or corrupted PNG and a PNG
/// decompression bomb end the cell as an error and never become image content; the resizer (which
/// fails the cell if called) never sees them.
#[tokio::test]
async fn broken_display_png_ends_the_cell_as_an_error_without_image_content() {
    let valid = valid_png(32, 32);
    let truncated = valid[..valid.len() * 6 / 10].to_vec();
    let mut corrupted = valid.clone();
    let idat = corrupted
        .windows(4)
        .position(|window| window == b"IDAT")
        .expect("IDAT chunk");
    corrupted[idat + 8] ^= 0xff;
    corrupted[idat + 9] ^= 0xff;
    let bomb = png_with_pixels(4, 4, &vec![0_u8; 5 * 1024 * 1024]);
    for broken in [truncated, corrupted, bomb] {
        let mut builder = cell_builder(Arc::new(Sdk), None, 20_480, 16_384);
        builder
            .display(
                "image/png",
                &base64::engine::general_purpose::STANDARD.encode(&broken),
            )
            .await
            .unwrap();
        let result = builder
            .finalize(&serde_json::json!({"type":"result","ok":true,"durationMs":1}))
            .await
            .unwrap();
        assert!(!has_image(&result));
        assert_eq!(result.details["isError"], true);
        assert_eq!(result.details["cells"][0]["status"], "error");
        assert!(result_text(&result).contains("could not be decoded"));
    }
    let mut builder = cell_builder(Arc::new(PassThrough), None, 20_480, 16_384);
    builder
        .display(
            "image/png",
            &base64::engine::general_purpose::STANDARD.encode(&valid),
        )
        .await
        .unwrap();
    let result = builder
        .finalize(&serde_json::json!({"type":"result","ok":true,"durationMs":1}))
        .await
        .unwrap();
    assert!(has_image(&result));
    assert!(result.details.get("isError").is_none());
}

/// senpi#8092 artifact-cap-and-inline-cap.test.ts (C6): a 10 MB cell's inline text stays within
/// 36,864 B (20,480 head + 16,384 tail) and names the kept/total sizes and the artifact path.
#[tokio::test]
async fn inline_cell_text_is_capped_at_head_plus_tail_bytes() {
    let defaults = maho_codemode::config::settings::CodemodeOutputSink::default();
    assert_eq!(defaults.head_bytes as usize, 20_480);
    assert_eq!(defaults.tail_bytes as usize, 16_384);
    let dir = tempfile::tempdir().unwrap();
    let mut builder = cell_builder(
        Arc::new(Sdk),
        Some(dir.path().join("eval.log")),
        defaults.head_bytes as usize,
        defaults.tail_bytes as usize,
    );
    let line = format!("{}\n", "0123456789".repeat(10));
    for index in 0..10 {
        builder
            .push(&format!(
                "CHUNK-{index}-START\n{}CHUNK-{index}-END\n",
                line.repeat(10_200)
            ))
            .await
            .unwrap();
    }
    let result = builder
        .finalize(&serde_json::json!({"type":"result","ok":true,"durationMs":1}))
        .await
        .unwrap();
    let text = result_text(&result);
    let meta = &result.details["meta"];
    assert!(text.len() <= 36_864, "{}", text.len());
    assert!(text.contains("CHUNK-0-START"));
    assert!(text.contains("CHUNK-9-END"));
    assert!(text.contains(&format!(
        "kept {} of {} bytes",
        meta["outputBytes"], meta["totalBytes"]
    )));
    let artifact = meta["artifactId"].as_str().expect("artifact path");
    assert!(text.contains(artifact));
}

/// senpi#8092 (C6): with `outputSink.tailBytes` 0 the head stays intact and the text fits the head cap.
#[tokio::test]
async fn zero_tail_bytes_keeps_the_head_within_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let mut builder = cell_builder(Arc::new(Sdk), Some(dir.path().join("eval.log")), 2_048, 0);
    builder
        .push(&format!("HEAD-ZERO-TAIL\n{}\n", "x".repeat(40)).repeat(1_000))
        .await
        .unwrap();
    let result = builder
        .finalize(&serde_json::json!({"type":"result","ok":true,"durationMs":1}))
        .await
        .unwrap();
    let text = result_text(&result);
    assert!(text.contains("HEAD-ZERO-TAIL"));
    assert!(text.len() <= 2_048, "{}", text.len());
}
