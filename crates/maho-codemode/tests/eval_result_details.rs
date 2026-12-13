//! senpi#8079 eval-result-truncation-notice.test.ts (`details.truncation`) and senpi#8106
//! js-kernel-globals-ledger.test.ts (`details.kernel`) contracts on `CellResultBuilder`.

use maho_codemode::tool::{
    cell_runtime::{CellResultBuilder, CellState},
    image::EvalOutputOptions,
    image_resize::*,
    types::{EvalLanguage, EvalToolInput},
};
use serde_json::json;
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

fn builder(artifact_path: Option<std::path::PathBuf>) -> CellResultBuilder {
    let state = CellState {
        input: EvalToolInput {
            language: EvalLanguage::Js,
            code: "1".into(),
            summary: "probe".into(),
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
    let defaults = maho_codemode::config::settings::CodemodeOutputSink::default();
    CellResultBuilder::new(
        state,
        EvalOutputOptions {
            artifact_path,
            head_bytes: defaults.head_bytes as usize,
            tail_bytes: defaults.tail_bytes as usize,
            max_columns: 768,
            provider: None,
            api: None,
            image_sdk: Arc::new(Sdk),
        },
    )
}

#[tokio::test]
async fn a_value_within_the_budget_carries_no_truncation_details() {
    let mut builder = builder(None);
    let result = builder
        .finalize(&json!({"type":"result","ok":true,"valueRepr":"\"small\"","durationMs":1}))
        .await
        .unwrap();
    assert_eq!(result.details["truncated"], false);
    assert!(result.details.get("truncation").is_none());
}

#[tokio::test]
async fn a_truncated_result_reports_kept_and_total_bytes_and_the_artifact_path() {
    let dir = tempfile::tempdir().unwrap();
    let artifact = dir.path().join("eval.log");
    let mut builder = builder(Some(artifact.clone()));
    let line = format!("{}\n", "0123456789".repeat(10));
    builder.push(&line.repeat(2_000)).await.unwrap();
    let result = builder
        .finalize(&json!({"type":"result","ok":true,"durationMs":1}))
        .await
        .unwrap();
    let meta = &result.details["meta"];
    let written = std::fs::read(&artifact).unwrap();
    assert_eq!(
        result.details["truncation"],
        json!({
            "keptBytes": meta["outputBytes"],
            "totalBytes": written.len(),
            "artifactPath": artifact.to_string_lossy(),
        })
    );
    assert!(meta["outputBytes"].as_u64().unwrap() < written.len() as u64);
}

#[tokio::test]
async fn a_restarted_kernel_populates_details_kernel_and_a_normal_cell_omits_it() {
    let normal = builder(None)
        .finalize(&json!({"type":"result","cellId":"c1","ok":true,"durationMs":1}))
        .await
        .unwrap();
    assert!(normal.details.get("kernel").is_none());

    let restarted = builder(None)
        .finalize(&json!({
            "type":"result","cellId":"c2","ok":true,"durationMs":1,
            "kernelState":"restarted","lostGlobals":["alpha","beta","gamma"],
            "notice":"[js kernel was restarted after forced restart; every global is lost. Lost: alpha, beta, gamma]"
        }))
        .await
        .unwrap();
    assert_eq!(
        restarted.details["kernel"],
        json!({"restarted":true,"lostGlobals":["alpha","beta","gamma"]})
    );
    assert_eq!(restarted.details["kernelState"], "restarted");

    let lost = builder(None)
        .finalize(&json!({
            "type":"result","cellId":"c3","ok":false,"error":{"message":"died"},
            "durationMs":1,"kernelState":"lost"
        }))
        .await
        .unwrap();
    assert_eq!(
        lost.details["kernel"],
        json!({"restarted":false,"lostGlobals":[]})
    );
}
