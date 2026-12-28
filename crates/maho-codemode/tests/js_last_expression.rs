//! The block and `using` cases of senpi kernel-js-last-expression.test.ts (senpi#7381).
use maho_codemode::kernels::{
    js::context_manager::JavaScriptKernel, shared::subprocess_contract::KernelRunInput,
};
use serde_json::Value;
use std::path::Path;

async fn values(session: &str, cells: &[&str]) -> Vec<Option<Value>> {
    let kernel = JavaScriptKernel::start(Path::new(env!("CARGO_MANIFEST_DIR")), session, 2, None)
        .await
        .expect("kernel");
    let mut values = Vec::new();
    for (index, code) in cells.iter().enumerate() {
        let input = KernelRunInput {
            cell_id: format!("cell-{index}"),
            code: (*code).to_owned(),
            timeout_ms: Some(10_000),
        };
        let result = kernel.run(input, |_| {}).await.expect("result");
        assert_eq!(result["ok"], true, "{code}: {result}");
        values.push(
            result["valueRepr"]
                .as_str()
                .and_then(|repr| serde_json::from_str(repr).ok()),
        );
    }
    kernel.close().await.expect("close");
    values
}

#[tokio::test]
async fn a_block_statement_ends_at_its_brace() {
    let values = values(
        "using-blocks",
        &[
            r#"var usingEvents = []; { await using x = { async [Symbol.asyncDispose]() { usingEvents.push("closed"); } }; usingEvents.push("used"); } usingEvents"#,
            r#"globalThis.usingBlock = []; { using x = { [Symbol.dispose]() { usingBlock.push("closed"); } }; usingBlock.push("used"); }"#,
            "usingBlock",
        ],
    )
    .await;
    let used_then_closed = serde_json::json!(["used", "closed"]);
    assert_eq!(values[0], Some(used_then_closed.clone()));
    assert_eq!(values[2], Some(used_then_closed));
}

#[tokio::test]
async fn bare_using_declarations_dispose_when_the_cell_ends() {
    let values = values(
        "bare-using",
        &[
            r#"globalThis.bareUsing = [];
using syncRes = { [Symbol.dispose]() { bareUsing.push("sync"); } }
await using asyncRes = { async [Symbol.asyncDispose]() { bareUsing.push("async"); } }"#,
            "bareUsing",
            "const using = 40;\nusing + 2",
        ],
    )
    .await;
    assert_eq!(values[1], Some(serde_json::json!(["async", "sync"])));
    assert_eq!(values[2], Some(serde_json::json!(42)));
}

#[tokio::test]
async fn a_bracket_indexes_an_object_but_starts_an_array_after_a_block() {
    let results = values(
        "computed-member",
        &["{ a: 1 }['a']", "{ using x = null; } [5]"],
    )
    .await;
    assert_eq!(
        results,
        [Some(serde_json::json!(1)), Some(serde_json::json!([5]))]
    );
}

#[tokio::test]
async fn a_decimal_can_start_after_a_block() {
    assert_eq!(
        values("decimal", &["{ using x = null; } .5"]).await,
        [Some(serde_json::json!(0.5))]
    );
}

/// mhc keeps showing a bare object literal, which upstream runs as a block since senpi#7489.
#[tokio::test]
async fn a_bare_object_literal_is_still_displayed() {
    let values = values("object-literal", &["{ a: 1 }", "{ a: 1 }.a"]).await;
    assert_eq!(
        values,
        [
            Some(serde_json::json!({"a": 1})),
            Some(serde_json::json!(1))
        ]
    );
}
